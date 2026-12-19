#![allow(clippy::unwrap_used)]

use super::super::SessionEngine;
use super::super::steering::{BUNDLE, SteerOutcome};
use super::super::{AdmittedTurn, AgentSpec, fixture};
use crate::core_kernel::CoreError;
use crate::engine::{
    EventBus,
    test_support::{runtime, stand_in_registry},
};
use crate::provider::{
    Capabilities, CompletionRequest, EventStream, Provider, ProviderError, ProviderRouter,
};
use crate::provider_test_support::{FakeProvider, FakeStep};
use crate::tool::{
    PermissionPlane, PermissionPolicy, Tool, ToolCtx, ToolError, ToolPermission,
    host_runtime::TurnStart,
};
use hya_domain::domain::{Event, MessageId, Projection, Role, SessionId};
use hya_domain::domain::{FinishReason, Message, ModelRef, Part};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct HeldModel(mpsc::UnboundedSender<CompletionRequest>);

#[derive(Default)]
struct UnknownTool {
    entered: Notify,
    release: Notify,
    starts: std::sync::atomic::AtomicUsize,
}

impl Tool for UnknownTool {
    fn name(&self) -> &str {
        "hold_unknown"
    }
    fn schema(&self) -> hya_domain::domain::ToolSchema {
        hya_domain::domain::ToolSchema {
            name: self.name().into(),
            description: "held tool".into(),
            input_schema: json!({"type":"object"}),
            output_schema: None,
        }
    }
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        _: Value,
    ) -> futures::future::BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            self.starts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.entered.notify_one();
            tokio::select! {
                () = ctx.cancel.cancelled() => Err(ToolError::Cancelled),
                () = self.release.notified() => Ok(json!({"output":"held tool byte check"})),
            }
        })
    }
}

#[async_trait::async_trait]
impl Provider for HeldModel {
    fn id(&self) -> &str {
        "fake"
    }
    fn capabilities(&self, _: &ModelRef) -> Option<Capabilities> {
        Some(Capabilities {
            max_context: 200_000,
            streaming_tool_calls: true,
            usage_reporting: true,
            ..Default::default()
        })
    }
    async fn stream(
        &self,
        req: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        let steps = match user_texts(&req).last().copied() {
            Some("run") => Some(FakeStep::tool_round("hold_unknown", json!({}))),
            Some("redirect" | "done") => Some(FakeStep::text_round("answer")),
            Some("refuse") => Some(vec![
                FakeStep::Text("no".into()),
                FakeStep::Finish(FinishReason::Refusal),
            ]),
            Some(text) if text.starts_with("[Execution updates]\n") => {
                Some(FakeStep::text_round("complete"))
            }
            _ => None,
        };
        self.0.send(req).unwrap();
        let Some(steps) = steps else {
            return Ok(Box::pin(futures::stream::pending()));
        };
        let evs = FakeProvider::materialize(&steps, session, message);
        Ok(Box::pin(futures::stream::iter(evs.into_iter().map(Ok))))
    }
}

fn user_texts(req: &CompletionRequest) -> Vec<&str> {
    req.messages
        .iter()
        .filter_map(|msg| match msg {
            Message::User { parts, .. } => parts.iter().find_map(|p| match p {
                Part::Text { text, .. } => Some(text.as_str()),
                _ => None,
            }),
            _ => None,
        })
        .collect()
}

async fn fixture() -> (
    SessionEngine,
    SessionId,
    AgentSpec,
    AdmittedTurn,
    mpsc::UnboundedReceiver<CompletionRequest>,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    let engine = SessionEngine::new(
        crate::store::SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new().with(Arc::new(HeldModel(tx)))),
        runtime(stand_in_registry()),
        PermissionPlane::new(PermissionPolicy::default()).0,
        EventBus::default(),
    )
    .with_pure_context(true);
    let agent = fixture::agent("resident", "fake", std::env::temp_dir());
    let s = engine
        .create(fixture::project(
            None,
            agent.name.clone(),
            agent.model.clone(),
            agent.workdir.to_string_lossy().into_owned(),
        ))
        .await
        .unwrap();
    let admitted = engine
        .admit_turn::<CoreError>(s, TurnStart::IfIdle, &CancellationToken::new(), async {
            engine.admit_user_prompt(s, "start".into()).await.map(Some)
        })
        .await
        .unwrap()
        .unwrap();
    admitted.enable_steering();
    (engine, s, agent, admitted, rx)
}

#[tokio::test]
async fn steer_preempts_an_unfinished_stream_and_replays_once() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (engine, s, agent, admitted, mut requests) = fixture().await;
        let turn = admitted.prompt();
        let run =
            engine.run_admitted_turn(admitted, &agent, CancellationToken::new(), &[], None, None);
        let steer = async {
            assert_eq!(user_texts(&requests.recv().await.unwrap()), ["start"]);
            assert_eq!(
                engine
                    .steer_turn(s, MessageId::new(), "wrong turn".into(), vec![], None)
                    .await
                    .unwrap(),
                SteerOutcome::TurnMismatch
            );
            let send =
                || engine.steer_turn(s, turn, "change".into(), vec![], Some("client1".into()));
            let (a, b) = tokio::join!(send(), send());
            let receipt = a.unwrap();
            assert!(matches!(receipt,SteerOutcome::Injected{turn:t,..} if t==turn));
            assert_eq!(b.unwrap(), receipt);
            assert_eq!(
                user_texts(&requests.recv().await.unwrap()),
                ["start", "change"]
            );
            assert!(
                engine
                    .steer_turn(s, turn, "not change".into(), vec![], Some("client1".into()))
                    .await
                    .is_err()
            );
            engine
                .steer_turn(s, turn, "done".into(), vec![], None)
                .await
                .unwrap();
            assert_eq!(
                user_texts(&requests.recv().await.unwrap()),
                ["start", "change", "done"]
            );
            receipt
        };
        let (result, receipt) = tokio::join!(run, steer);
        assert_eq!(result.unwrap(), FinishReason::Stop);
        assert_eq!(
            engine
                .steer_turn(s, turn, "change".into(), vec![], Some("client1".into()))
                .await
                .unwrap(),
            receipt
        );
        assert_eq!(
            engine
                .steer_turn(s, turn, "late".into(), vec![], None)
                .await
                .unwrap(),
            SteerOutcome::NoActiveTurn
        );
        let log = engine.replay(s).await.unwrap();
        let history = Projection::from_events(&log);
        let live = engine.read_projection_shared(s).await.unwrap();
        assert_eq!(history.session.messages, live.session.messages);
        assert_eq!(history.extensions, live.extensions);
        let roles: Vec<_> = history.session.messages.iter().map(|m| m.role).collect();
        assert_eq!(
            roles,
            [
                Role::User,
                Role::Assistant,
                Role::User,
                Role::Assistant,
                Role::User,
                Role::Assistant
            ]
        );
        assert!(
            history
                .session
                .messages
                .iter()
                .all(|m| m.finish.is_some() && m.cause.is_none())
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn steer_stop_targets_opener_after_segment_switch() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (engine, s, agent, admitted, mut requests) = fixture().await;
        let turn = admitted.prompt();
        let run =
            engine.run_admitted_turn(admitted, &agent, CancellationToken::new(), &[], None, None);
        let control = async {
            requests.recv().await.unwrap();
            engine
                .steer_turn(s, turn, "change".into(), vec![], None)
                .await
                .unwrap();
            requests.recv().await.unwrap();
            assert!(engine.cancel_user_turn_matching(s, turn));
        };
        let (out, ()) = tokio::join!(run, control);
        assert_eq!(out.unwrap(), FinishReason::Cancelled);
        let history = engine.read_projection_shared(s).await.unwrap();
        assert_eq!(
            history.session.messages.last().unwrap().finish,
            Some(FinishReason::Cancelled)
        );
        assert_eq!(
            history
                .session
                .messages
                .iter()
                .filter(|m| m.finish == Some(FinishReason::Cancelled))
                .count(),
            1
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn steer_unknown_tool_continues_and_delivers_exactly_one_readable_artifact() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let dir = tempfile::tempdir().unwrap();
        let held = Arc::new(UnknownTool::default());
        let registry = stand_in_registry();
        registry.register_with_permission(held.clone(), ToolPermission::ReadOnly).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let model = Arc::new(HeldModel(tx));
        let engine = SessionEngine::new(
            crate::store::SessionStore::connect_memory().await.unwrap(),
            Arc::new(ProviderRouter::new().with(model.clone())),runtime(registry),
            PermissionPlane::new(PermissionPolicy::default()).0,EventBus::default(),
        ).with_pure_context(true);
        let agent = fixture::agent("resident", "fake", dir.path().to_path_buf());
        let s = engine.create(fixture::project(None,agent.name.clone(),agent.model.clone(),agent.workdir.to_string_lossy().into_owned())).await.unwrap();
        let admitted = engine.admit_turn::<CoreError>(s,TurnStart::IfIdle,&CancellationToken::new(),async {
            engine.admit_user_prompt(s,"run".into()).await.map(Some)
        }).await.unwrap().unwrap();
        admitted.enable_steering();
        let turn = admitted.prompt();
        let run = engine.run_admitted_turn(admitted,&agent,CancellationToken::new(),&[],None,None);
        let control = async {
            held.entered.notified().await;
            assert!(matches!(engine.steer_turn(s,turn,"redirect".into(),vec![],None).await.unwrap(),SteerOutcome::Injected{..}));
            // A request cannot be caused by the still-closed tool gate.
            assert_eq!(user_texts(&rx.recv().await.unwrap()), ["run"]);
            let redirected = rx.recv().await.unwrap();
            assert_eq!(user_texts(&redirected),["run","redirect"]);
            let projected = engine.read_projection_shared(s).await.unwrap();
            let receipts:Vec<_> = projected.session.messages.iter().flat_map(|m| &m.parts).filter_map(|p| match p {
                hya_domain::domain::PartProjection::Tool {state:hya_domain::domain::ToolPartState::Completed { output,.. },..} => Some(output),
                _ => None,
            }).collect();
            assert_eq!(receipts.len(),1);
            assert_eq!(receipts[0]["status"],"running");
            let id = receipts[0]["executionId"].as_str().unwrap().to_owned();
            assert!(serde_json::to_string(&redirected.messages).unwrap().contains(&id));
            let controls = engine.job_hub().executions().unwrap();
            assert_eq!(controls.list_detached(s)[0].id,id);
            assert!(!controls.request_stop(SessionId::new(), &id));
            held.release.notify_one();
            id
        };
        let (result,id) = tokio::join!(run,control);
        assert_eq!(result.unwrap(),FinishReason::Stop);
        assert_eq!(held.starts.load(std::sync::atomic::Ordering::SeqCst),1);
        let completed = rx.recv().await.unwrap();
        assert!(rx.try_recv().is_err());
        let notice = user_texts(&completed).into_iter().find(|t|t.starts_with("[Execution updates]\n")).unwrap();
        assert!(notice.contains(&id));
        let uri = notice.split_whitespace().find_map(|x|x.strip_prefix("artifact://")).unwrap();
        let artifact = crate::tool::handle::ArtifactId::parse(uri).unwrap();
        let (_,body) = engine.artifacts.store(dir.path()).load(&artifact).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["output"], "held tool byte check");
        let events = engine.replay(s).await.unwrap();
        assert_eq!(events.iter().filter(|e|matches!(&e.event,Event::ToolResult{..})).count(),1);
        for k in ["detached","finished","delivered"] {
            assert_eq!(events.iter().filter(|e|matches!(&e.event,Event::Extension{bundle,kind,payload,..} if bundle==BUNDLE && kind==k && payload["executionId"]==id)).count(),1);
        }
        // The record links the notice row to its turn, so a refusal can drop it.
        let notice_id = events.iter().find_map(|e| match &e.event {
            Event::Extension{bundle,kind,payload,..} if bundle==BUNDLE && kind=="delivered" => payload["noticeId"].as_str().map(str::to_owned),
            _ => None,
        }).unwrap();
        let projected = engine.read_projection_shared(s).await.unwrap();
        let row = projected.session.messages.iter().find(|m| m.id.to_string()==notice_id).unwrap();
        assert_eq!(row.role, Role::System);
    }).await.unwrap();
}

#[tokio::test]
async fn steered_turn_ending_in_refusal_stops_its_detached_execution() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let dir = tempfile::tempdir().unwrap();
        let held = Arc::new(UnknownTool::default());
        let registry = stand_in_registry();
        registry
            .register_with_permission(held.clone(), ToolPermission::ReadOnly)
            .unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let engine = SessionEngine::new(
            crate::store::SessionStore::connect_memory().await.unwrap(),
            Arc::new(ProviderRouter::new().with(Arc::new(HeldModel(tx)))),
            runtime(registry),
            PermissionPlane::new(PermissionPolicy::default()).0,
            EventBus::default(),
        )
        .with_pure_context(true);
        let agent = fixture::agent("resident", "fake", dir.path().to_path_buf());
        let s = engine
            .create(fixture::project(
                None,
                agent.name.clone(),
                agent.model.clone(),
                agent.workdir.to_string_lossy().into_owned(),
            ))
            .await
            .unwrap();
        let admitted = engine
            .admit_turn::<CoreError>(s, TurnStart::IfIdle, &CancellationToken::new(), async {
                engine.admit_user_prompt(s, "run".into()).await.map(Some)
            })
            .await
            .unwrap()
            .unwrap();
        admitted.enable_steering();
        let turn = admitted.prompt();
        let run =
            engine.run_admitted_turn(admitted, &agent, CancellationToken::new(), &[], None, None);
        let control = async {
            held.entered.notified().await;
            assert!(matches!(
                engine
                    .steer_turn(s, turn, "refuse".into(), vec![], None)
                    .await
                    .unwrap(),
                SteerOutcome::Injected { .. }
            ));
        };
        let (result, ()) = tokio::join!(run, control);
        assert_eq!(result.unwrap(), FinishReason::Refusal);
        let controls = engine.job_hub().executions().unwrap();
        let detached = controls.list_detached(s);
        assert_eq!(detached.len(), 1);
        assert_eq!(detached[0].status, "cancelled");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn steered_turn_keeps_a_restorable_workspace_history() {
    use crate::engine::{RevertTarget, RuntimeSource, RuntimeSourceId, RuntimeSourceOwner};
    use crate::tool::host_runtime::{DriverReport, DriverRequest, HostError, NativeDriver};
    use std::sync::Mutex;
    #[derive(Default)]
    struct Driver(Mutex<(usize, Vec<Value>)>);
    impl NativeDriver for Driver {
        fn name(&self) -> &str {
            "hya.workspace.v1"
        }
        fn run<'a>(
            &'a self,
            r: DriverRequest,
            _: CancellationToken,
        ) -> futures::future::BoxFuture<'a, Result<DriverReport, HostError>> {
            let mut state = self.0.lock().unwrap();
            let revision = format!("rev{}", state.0);
            state.0 += 1;
            state.1.push(r.args);
            Box::pin(async move {
                Ok(DriverReport {
                    stdout: revision,
                    ..Default::default()
                })
            })
        }
    }
    struct Owner(Vec<Arc<dyn NativeDriver>>);
    impl RuntimeSourceOwner for Owner {
        fn drivers(&self) -> &[Arc<dyn NativeDriver>] {
            &self.0
        }
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        let driver = Arc::new(Driver::default());
        let registry = runtime(stand_in_registry());
        registry
            .refresh(|cand| {
                cand.upsert_sources(vec![RuntimeSource::new(
                    RuntimeSourceId::bundle("acme/files"),
                    [1; 32],
                    Arc::new(Owner(vec![driver.clone()])),
                    vec![],
                )])
            })
            .unwrap();
        let (tx, mut requests) = mpsc::unbounded_channel();
        let engine = SessionEngine::new(
            crate::store::SessionStore::connect_memory().await.unwrap(),
            Arc::new(ProviderRouter::new().with(Arc::new(HeldModel(tx)))),
            registry,
            PermissionPlane::new(PermissionPolicy::default()).0,
            EventBus::default(),
        )
        .with_pure_context(true);
        let agent = fixture::agent("resident", "fake", std::env::temp_dir());
        let s = engine
            .create(fixture::project(
                None,
                agent.name.clone(),
                agent.model.clone(),
                agent.workdir.to_string_lossy().into_owned(),
            ))
            .await
            .unwrap();
        let admitted = engine
            .admit_turn::<CoreError>(s, TurnStart::IfIdle, &CancellationToken::new(), async {
                engine.admit_user_prompt(s, "start".into()).await.map(Some)
            })
            .await
            .unwrap()
            .unwrap();
        admitted.enable_steering();
        let turn = admitted.prompt();
        let run =
            engine.run_admitted_turn(admitted, &agent, CancellationToken::new(), &[], None, None);
        let steer = async {
            requests.recv().await.unwrap();
            engine
                .steer_turn(s, turn, "redirect".into(), vec![], None)
                .await
                .unwrap();
        };
        let (result, ()) = tokio::join!(run, steer);
        assert_eq!(result.unwrap(), FinishReason::Stop);
        engine
            .revert_session(s, RevertTarget::Message(turn))
            .await
            .unwrap();
        let calls = driver.0.lock().unwrap().1.clone();
        let restore = calls.last().unwrap();
        assert_eq!(
            (&restore["action"], &restore["target"]),
            (&json!("restore"), &json!("rev0"))
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn keyed_prompt_records_its_key_without_a_steer() {
    let (engine, s, _agent, admitted, _requests) = fixture().await;
    drop(admitted);
    let n1 = MessageId::new();
    let admitted = engine
        .admit_turn::<CoreError>(s, TurnStart::IfIdle, &CancellationToken::new(), async {
            engine
                .admit_user_prompt_with_key(s, n1, "next".into(), vec![], "k1".into())
                .await
                .map(Some)
        })
        .await
        .unwrap()
        .unwrap();
    admitted.enable_steering();
    let proj = engine.read_projection_shared(s).await.unwrap();
    let kinds: Vec<_> = proj.extensions[BUNDLE]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["kind"].clone(), e["payload"]["turnId"].clone()))
        .collect();
    assert_eq!(kinds, [(json!("opened"), json!(n1.to_string()))]);
    drop(proj);
    assert_eq!(
        engine
            .steer_turn(s, n1, "next".into(), vec![], Some("k1".into()))
            .await
            .unwrap(),
        SteerOutcome::Injected {
            turn: n1,
            message: n1
        }
    );
    assert!(
        engine
            .steer_turn(s, n1, "other".into(), vec![], Some("k1".into()))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn stop_after_the_harness_took_a_steer_withdraws_it_like_other_stops() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (engine, s, agent, admitted, mut requests) = fixture().await;
        let turn = admitted.prompt();
        let run =
            engine.run_admitted_turn(admitted, &agent, CancellationToken::new(), &[], None, None);
        let stop = async {
            requests.recv().await.unwrap();
            let inbox = super::super::locks::lock(&engine.turn_gate.state).active[&s]
                .steering
                .clone()
                .unwrap();
            // Hold the message lock so the harness waits after taking the batch.
            let guard = engine.turn_gate.message_guard(s).await.unwrap();
            let first = inbox.preempt();
            let steer = engine.steer_turn(s, turn, "redirect".into(), vec![], None);
            tokio::pin!(steer);
            // Taking the batch renews the preempt token in the same locked step.
            while !(first.is_cancelled() && !inbox.preempt().is_cancelled()) {
                tokio::select! {
                    r = &mut steer => panic!("steer answered before Stop: {r:?}"),
                    () = tokio::time::sleep(Duration::from_millis(5)) => {}
                }
            }
            assert!(super::super::locks::lock(&inbox.state).inputs.is_empty());
            assert!(engine.cancel_user_turn_matching(s, turn));
            drop(guard);
            steer.await
        };
        let (run, receipt) = tokio::join!(run, stop);
        assert_eq!(run.unwrap(), FinishReason::Cancelled);
        assert_eq!(receipt.unwrap(), SteerOutcome::NoActiveTurn);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_detached_call_records_the_approval_it_ran_under_once() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let dir = tempfile::tempdir().unwrap();
        let held = Arc::new(UnknownTool::default());
        let registry = stand_in_registry();
        registry
            .register_with_permission(held.clone(), ToolPermission::Tool)
            .unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let (plane, mut asks) = PermissionPlane::new(PermissionPolicy::default());
        let engine = SessionEngine::new(
            crate::store::SessionStore::connect_memory().await.unwrap(),
            Arc::new(ProviderRouter::new().with(Arc::new(HeldModel(tx)))),
            runtime(registry),
            plane,
            EventBus::default(),
        )
        .with_pure_context(true);
        let agent = fixture::agent("resident", "fake", dir.path().to_path_buf());
        let s = engine
            .create(fixture::project(
                None,
                agent.name.clone(),
                agent.model.clone(),
                agent.workdir.to_string_lossy().into_owned(),
            ))
            .await
            .unwrap();
        engine.set_permission_mode(s, "manual").await.unwrap();
        let admitted = engine
            .admit_turn::<CoreError>(s, TurnStart::IfIdle, &CancellationToken::new(), async {
                engine.admit_user_prompt(s, "run".into()).await.map(Some)
            })
            .await
            .unwrap()
            .unwrap();
        admitted.enable_steering();
        let turn = admitted.prompt();
        let run =
            engine.run_admitted_turn(admitted, &agent, CancellationToken::new(), &[], None, None);
        let control = async {
            let ask = asks.recv().await.unwrap();
            ask.reply.send(crate::tool::Decision::AllowOnce).unwrap();
            held.entered.notified().await;
            assert!(matches!(
                engine
                    .steer_turn(s, turn, "redirect".into(), vec![], None)
                    .await
                    .unwrap(),
                SteerOutcome::Injected { .. }
            ));
            held.release.notify_one();
        };
        let (result, ()) = tokio::join!(run, control);
        assert_eq!(result.unwrap(), FinishReason::Stop);
        assert_eq!(held.starts.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Wait for the detached call to report.
        let delivered = |events: &[hya_domain::domain::Envelope]| {
            events.iter().any(|e| {
                matches!(&e.event, Event::Extension { bundle, kind, .. }
                    if bundle == BUNDLE && kind == "delivered")
            })
        };
        while !delivered(&engine.replay(s).await.unwrap()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let events = engine.replay(s).await.unwrap();
        let allowed: usize = events
            .iter()
            .filter_map(|e| match &e.event {
                Event::PermissionBatchDecided { batch, .. } => Some(batch.allowed_count),
                _ => None,
            })
            .sum();
        let receipts: Vec<_> = events
            .iter()
            .filter_map(|e| match &e.event {
                Event::ToolResult { authorization, .. } => Some(authorization.is_some()),
                _ => None,
            })
            .collect();
        assert_eq!((allowed, receipts), (1, vec![true]));
    })
    .await
    .unwrap();
}

/// What `steer_turn` answers, by what the session runs and what the request
/// names (`SteerTurn` always names one). A recorded key replays its receipt
/// first; the target is then compared with the running turn's public id
/// before steerability. Targets: P the running turn's public id, X an earlier
/// turn, Z an id unknown to the session, N a prompt recorded under key `k1`,
/// `note` the direct shell turn's note row.
const ENGINE_STEER_ROWS: &[(&str, &str, Option<&str>, &str, &str)] = &[
    ("idle", "X", None, "redirect", "noActiveTurn"),
    ("idle", "Z", None, "redirect", "noActiveTurn"),
    ("idle", "N", Some("k1"), "redirect", "replayed"),
    ("idle", "N", Some("k1"), "other", "invalid"),
    ("idle", "Z", Some("k1"), "redirect", "invalid"),
    // An exclusive command or a restore turn: admitted without an inbox.
    ("command", "P", None, "redirect", "notSteerable"),
    ("command", "X", None, "redirect", "turnMismatch"),
    ("command", "Z", None, "redirect", "turnMismatch"),
    ("command", "N", Some("k1"), "redirect", "replayed"),
    ("stopping", "P", None, "redirect", "noActiveTurn"),
    ("stopping", "X", None, "redirect", "turnMismatch"),
    // Compaction holds the turn without a public id.
    ("no id", "X", None, "redirect", "turnMismatch"),
    ("no id", "Z", None, "redirect", "turnMismatch"),
    // A bundle-driven turn whose admission callback admits the prompt.
    ("driven", "P", None, "redirect", "notSteerable"),
    ("driven", "X", None, "redirect", "turnMismatch"),
    ("shell", "P", None, "redirect", "notSteerable"),
    ("shell", "note", None, "redirect", "turnMismatch"),
    ("shell", "X", None, "redirect", "turnMismatch"),
    ("prompt", "X", None, "redirect", "turnMismatch"),
    ("prompt", "Z", None, "redirect", "turnMismatch"),
    ("prompt", "N", Some("k1"), "redirect", "replayed"),
    ("prompt", "P", None, "redirect", "injected"),
];

async fn admit_prompt(engine: &SessionEngine, s: SessionId, text: &str) -> AdmittedTurn {
    engine
        .admit_turn::<CoreError>(s, TurnStart::IfIdle, &CancellationToken::new(), async {
            engine.admit_user_prompt(s, text.into()).await.map(Some)
        })
        .await
        .unwrap()
        .unwrap()
}

async fn last_user_row(engine: &SessionEngine, s: SessionId) -> MessageId {
    let proj = engine.read_projection_shared(s).await.unwrap();
    let last = proj.session.messages.iter().rev();
    last.filter(|m| m.role == Role::User)
        .map(|m| m.id)
        .next()
        .unwrap()
}

#[tokio::test]
async fn a_steer_is_answered_by_the_running_turn_and_its_target() {
    use crate::engine::{ClaimedUserTool, DrivenTurn, DrivenTurnAdmission, FencedSidecars};
    tokio::time::timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let held = Arc::new(UnknownTool::default());
        let registry = stand_in_registry();
        registry
            .register_with_permission(held.clone(), ToolPermission::ReadOnly)
            .unwrap();
        let (tx, mut requests) = mpsc::unbounded_channel();
        let engine = Arc::new(
            SessionEngine::new(
                crate::store::SessionStore::connect_memory().await.unwrap(),
                Arc::new(ProviderRouter::new().with(Arc::new(HeldModel(tx)))),
                runtime(registry),
                PermissionPlane::new(PermissionPolicy::default()).0,
                EventBus::default(),
            )
            .with_pure_context(true),
        );
        let agent = fixture::agent("resident", "fake", dir.path().to_path_buf());
        let s = engine
            .create(fixture::project(
                None,
                agent.name.clone(),
                agent.model.clone(),
                agent.workdir.to_string_lossy().into_owned(),
            ))
            .await
            .unwrap();
        let earlier = admit_prompt(&engine, s, "done").await;
        let x = earlier.prompt();
        let run =
            engine.run_admitted_turn(earlier, &agent, CancellationToken::new(), &[], None, None);
        assert_eq!(run.await.unwrap(), FinishReason::Stop);
        // Each later state waits for its own model request.
        requests.recv().await.unwrap();
        let n = MessageId::new();
        drop(
            engine
                .admit_turn::<CoreError>(s, TurnStart::IfIdle, &CancellationToken::new(), async {
                    let key = "k1".to_owned();
                    engine
                        .admit_user_prompt_with_key(s, n, "redirect".into(), vec![], key)
                        .await
                        .map(Some)
                })
                .await
                .unwrap(),
        );
        let (z, mut failed) = (MessageId::new(), Vec::new());
        let check = async |state: &str, p: Option<MessageId>, note: Option<MessageId>| {
            let mut failed = Vec::new();
            for &(_, target, key, text, want) in ENGINE_STEER_ROWS.iter().filter(|r| r.0 == state) {
                let id = match target {
                    "P" => p.unwrap(),
                    "X" => x,
                    "Z" => z,
                    "N" => n,
                    _ => note.unwrap(),
                };
                let got = match engine
                    .steer_turn(s, id, text.into(), vec![], key.map(Into::into))
                    .await
                {
                    Ok(SteerOutcome::Injected { turn, message }) if (turn, message) == (n, n) => {
                        "replayed"
                    }
                    Ok(SteerOutcome::Injected { turn, .. }) if Some(turn) == p => "injected",
                    Ok(SteerOutcome::NoActiveTurn) => "noActiveTurn",
                    Ok(SteerOutcome::TurnMismatch) => "turnMismatch",
                    Ok(SteerOutcome::NotSteerable) => "notSteerable",
                    Err(CoreError::Invalid(_)) => "invalid",
                    other => panic!("{state} {target}: {other:?}"),
                };
                if got != want {
                    failed.push(format!(
                        "{state} {target} {key:?} {text}: {got}, want {want}"
                    ));
                }
            }
            failed
        };
        failed.extend(check("idle", None, None).await);

        let command = admit_prompt(&engine, s, "start").await;
        failed.extend(check("command", Some(command.prompt()), None).await);
        drop(command);

        let stopping = admit_prompt(&engine, s, "start").await;
        stopping.enable_steering();
        assert!(engine.cancel_user_turn(s));
        failed.extend(check("stopping", Some(stopping.prompt()), None).await);
        drop(stopping);

        let lease = engine.try_begin_turn(s).unwrap();
        failed.extend(check("no id", None, None).await);
        drop(lease);

        let lease = engine.try_begin_session_turn(s).await.unwrap();
        let binding = engine.prepare_turn_runtime(&lease).await.unwrap();
        let admit_engine = engine.clone();
        let admission: DrivenTurnAdmission = Box::new(move |_| {
            Box::pin(async move {
                admit_engine
                    .admit_user_prompt(s, "start".into())
                    .await
                    .map(Some)
            })
        });
        let turn = DrivenTurn {
            agent: agent.clone(),
            binding,
            resolved: None,
            claim: None,
            guidance: None,
            route: None,
            lease: Some(lease),
            admitted_prompt: None,
        };
        let (sidecars, cancel) = (FencedSidecars::default(), CancellationToken::new());
        let driven = engine.run_driven_turn_with_admission(
            s,
            turn,
            &sidecars,
            Some(admission),
            cancel.clone(),
            MessageId::new(),
        );
        let control = async {
            requests.recv().await.unwrap();
            let rows = check("driven", Some(last_user_row(&engine, s).await), None).await;
            cancel.cancel();
            rows
        };
        let (driven, rows) = tokio::join!(driven, control);
        driven.unwrap();
        failed.extend(rows);

        let m = MessageId::new();
        let claimed = ClaimedUserTool {
            tool: hya_domain::domain::ToolName::new("hold_unknown"),
            input: json!({}),
        };
        let shell =
            engine.run_claimed_shell(s, m, &agent, None, claimed, CancellationToken::new(), None);
        let control = async {
            held.entered.notified().await;
            let note = last_user_row(&engine, s).await;
            let rows = check("shell", Some(m), Some(note)).await;
            held.release.notify_one();
            rows
        };
        let (shell, rows) = tokio::join!(shell, control);
        assert_eq!(shell.unwrap().finish, FinishReason::Stop);
        failed.extend(rows);

        let prompt = admit_prompt(&engine, s, "start").await;
        prompt.enable_steering();
        let p = prompt.prompt();
        let run =
            engine.run_admitted_turn(prompt, &agent, CancellationToken::new(), &[], None, None);
        let control = async {
            requests.recv().await.unwrap();
            check("prompt", Some(p), None).await
        };
        let (run, rows) = tokio::join!(run, control);
        assert_eq!(run.unwrap(), FinishReason::Stop);
        failed.extend(rows);

        assert!(failed.is_empty(), "failing cells:\n{}", failed.join("\n"));
    })
    .await
    .unwrap();
}
