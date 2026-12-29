#![allow(clippy::unwrap_used)]

use super::super::SessionEngine;
use super::super::steering::{BUNDLE, SteerOutcome};
use super::super::{AdmittedTurn, AgentSpec, fixture};
use crate::core_kernel::CoreError;
use crate::engine::hooks::{
    NativeCommandBeforeInput, NativeCommandBeforeOutcome, NativeToolBeforeInput,
    NativeToolBeforeOutcome,
};
use crate::engine::{
    EventBus,
    test_support::{runtime, stand_in_registry},
};
use crate::provider::{
    Capabilities, CompletionRequest, EventStream, Provider, ProviderError, ProviderRouter,
};
use crate::provider_test_support::{FakeProvider, FakeStep};
use crate::tool::host_runtime::{HookPoint, HostError, NativeHook};
use crate::tool::{
    Action, Decision, PermissionInterceptor, PermissionModel, PermissionPlane, PermissionPolicy,
    PermissionRuleSpec, PermissionToolCall, Resource, Tool, ToolCtx, ToolError, ToolPermission,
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

pub(in crate::engine::engine) struct HeldModel(
    pub(in crate::engine::engine) mpsc::UnboundedSender<CompletionRequest>,
);

#[derive(Default)]
pub(in crate::engine::engine) struct UnknownTool {
    pub(in crate::engine::engine) entered: Notify,
    pub(in crate::engine::engine) release: Notify,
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
            Some("spawn") => Some(FakeStep::tool_round("spawn_child", json!({}))),
            Some("redirect" | "done") => Some(FakeStep::text_round("answer")),
            Some("refuse") => Some(vec![
                FakeStep::Text("no".into()),
                FakeStep::Finish(FinishReason::Refusal),
            ]),
            Some(text) if text.starts_with("[Execution updates]\n") => {
                Some(FakeStep::text_round("complete"))
            }
            // `call [[name, input], …]` makes these calls once, then answers.
            Some(text) if text.starts_with("call ") => Some(match req.messages.last() {
                Some(Message::User { .. }) => {
                    let calls: Vec<(String, Value)> = serde_json::from_str(&text[5..]).unwrap();
                    let mut steps: Vec<_> = calls
                        .into_iter()
                        .map(|(name, input)| FakeStep::tool(name, input))
                        .collect();
                    steps.push(FakeStep::Finish(FinishReason::ToolCalls));
                    steps
                }
                _ => FakeStep::text_round("answer"),
            }),
            // Feedback on the calls' errors gets an answer too.
            _ if user_texts(&req).iter().any(|t| t.starts_with("call ")) => {
                Some(FakeStep::text_round("answer"))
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
        for pure in [false, true] {
            for cut in ["normal", "finished", "pending"] {
                check_recovered_notice(&events, s, &agent, &id, notice, cut, pure).await;
            }
        }
    }).await.unwrap();
}

async fn check_recovered_notice(
    events: &[hya_domain::domain::Envelope],
    s: SessionId,
    agent: &AgentSpec,
    id: &str,
    notice: &str,
    cut: &str,
    pure: bool,
) {
    use crate::store::SessionStore;
    use hya_domain::domain::OwnerRunId;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.db");
    let path = path.to_str().unwrap();
    let finished = events
        .iter()
        .position(|e| {
            matches!(&e.event,
                Event::Extension { bundle, kind, .. } if bundle == BUNDLE && kind == "finished"
            )
        })
        .unwrap();
    let end = match cut {
        "pending" => finished,
        "finished" => finished + 1,
        _ => events.len(),
    };
    let prefix = events[..end].iter().map(|e| e.event.clone()).collect();
    SessionStore::connect(path)
        .await
        .unwrap()
        .append_events(s, prefix)
        .await
        .unwrap();
    let store = SessionStore::connect(path).await.unwrap();
    let owner = OwnerRunId::new();
    store.claim_runtime_owner(owner).unwrap();
    let report = store.recover_interrupted_turns(owner).await.unwrap();
    assert_eq!(
        report.events,
        match cut {
            "pending" => 2,
            "finished" => 1,
            _ => 0,
        }
    );
    assert_eq!(
        store.recover_interrupted_turns(owner).await.unwrap().events,
        0
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    let engine = SessionEngine::new(
        store,
        Arc::new(ProviderRouter::new().with(Arc::new(HeldModel(tx)))),
        runtime(stand_in_registry()),
        PermissionPlane::new(PermissionPolicy::default()).0,
        EventBus::default(),
    )
    .with_runtime_owner(owner)
    .with_pure_context(pure);
    for _ in 0..2 {
        engine.admit_user_prompt(s, "done".into()).await.unwrap();
        engine
            .run_turn(s, agent, CancellationToken::new())
            .await
            .unwrap();
        let req = rx.recv().await.unwrap();
        let body = serde_json::to_string(&req.messages).unwrap();
        let texts = user_texts(&req);
        let updates: Vec<_> = texts
            .iter()
            .filter(|t| t.starts_with("[Execution updates]\n"))
            .collect();
        assert!(body.contains("running"));
        assert_eq!(body.matches(id).count(), 2, "{cut}");
        assert_eq!(updates.len(), 1);
        if cut == "pending" {
            assert!(updates[0].contains(&format!("{id} lost")));
        } else {
            assert_eq!(*updates[0], notice);
        }
    }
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
        let proj = engine.read_projection_shared(s).await.unwrap();
        assert!(super::super::steering::Delivery::pending(&proj).is_none());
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

/// Holds a call whose input has `"hold"` set to the point it is held at:
/// `hook` in its before hook, `ask` while its approval is decided.
#[derive(Default)]
struct Hold {
    entered: Notify,
}

impl Hold {
    async fn at(&self, input: &Value, point: &str) {
        if input.get("hold").and_then(Value::as_str) == Some(point) {
            self.entered.notify_one();
            std::future::pending::<()>().await;
        }
    }
}

impl NativeHook for Hold {
    fn id(&self) -> &str {
        "hold"
    }
    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::ToolExecuteBefore]
    }
    fn tool_execute_before<'a>(
        &'a self,
        i: NativeToolBeforeInput,
    ) -> futures::future::BoxFuture<'a, Result<NativeToolBeforeOutcome, HostError>> {
        Box::pin(async move {
            self.at(&i.input, "hook").await;
            Ok(NativeToolBeforeOutcome::Continue { input: i.input })
        })
    }
}

impl PermissionInterceptor for Hold {
    fn intercept<'a>(
        &'a self,
        _: Option<SessionId>,
        call: Option<&'a Arc<PermissionToolCall>>,
        _: Action,
        _: &'a Resource,
    ) -> futures::future::BoxFuture<'a, Option<Decision>> {
        Box::pin(async move {
            if let Some(c) = call {
                self.at(&c.input, "ask").await;
            }
            None
        })
    }
}

/// How a step of `A, todo, B` ends. `A` and `B` run in separate chunks and
/// both ask; every prompt the row answers is approved.
#[derive(Clone, Copy, Debug, PartialEq)]
enum StepEnd {
    /// The last chunk ends the step.
    Completes,
    /// A steer while `A` runs detaches it.
    SteerWhileFirstRuns,
    /// A steer after `A` committed ends the step between its chunks.
    SteerAfterFirstChunk,
    /// A steer while a before hook checks `B`.
    SteerWhileSecondIsHooked,
    /// A steer while `B`'s approval is decided.
    SteerWhileSecondIsDecided,
    /// A steer while `B` waits for its prompt.
    SteerWhileSecondAsks,
    /// A cancel while `B` waits for its prompt.
    CancelWhileSecondAsks,
}

/// Runs a step that ends as `end`. Returns the turn's finish, the settled
/// permission records, the calls they and other records allowed, and the
/// calls that ran.
async fn mixed_step_records(end: StepEnd) -> (FinishReason, usize, usize, usize) {
    let dir = tempfile::tempdir().unwrap();
    let held = Arc::new(UnknownTool::default());
    let hold = Arc::new(Hold::default());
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
        plane.append_interceptor(hold.clone()),
        EventBus::default(),
    )
    .with_pure_context(true)
    .with_hooks(hold.clone());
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
    let second = match end {
        StepEnd::SteerWhileSecondIsHooked => r#"{"hold":"hook"}"#,
        StepEnd::SteerWhileSecondIsDecided => r#"{"hold":"ask"}"#,
        _ => "{}",
    };
    let first =
        format!(r#"call [["hold_unknown",{{}}],["todo",{{"ops":[]}}],["hold_unknown",{second}]]"#);
    let admitted = engine
        .admit_turn::<CoreError>(s, TurnStart::IfIdle, &CancellationToken::new(), async {
            engine.admit_user_prompt(s, first).await.map(Some)
        })
        .await
        .unwrap()
        .unwrap();
    admitted.enable_steering();
    let turn = admitted.prompt();
    let cancel = CancellationToken::new();
    let run = engine.run_admitted_turn(admitted, &agent, cancel.clone(), &[], None, None);
    let steer = || async {
        assert!(matches!(
            engine
                .steer_turn(s, turn, "redirect".into(), vec![], None)
                .await
                .unwrap(),
            SteerOutcome::Injected { .. }
        ));
    };
    let control = async {
        asks.recv()
            .await
            .unwrap()
            .reply
            .send(Decision::AllowOnce)
            .unwrap();
        held.entered.notified().await;
        match end {
            StepEnd::Completes => {
                held.release.notify_one();
                asks.recv()
                    .await
                    .unwrap()
                    .reply
                    .send(Decision::AllowOnce)
                    .unwrap();
                held.entered.notified().await;
                held.release.notify_one();
            }
            StepEnd::SteerWhileFirstRuns => {
                steer().await;
                held.release.notify_one();
            }
            StepEnd::SteerAfterFirstChunk => {
                // `A` ends but cannot commit until the steer is in.
                let completion = engine
                    .lock_tool_completion(s, &CancellationToken::new())
                    .await
                    .unwrap();
                held.release.notify_one();
                tokio::time::sleep(Duration::from_millis(300)).await;
                let inbox = super::super::locks::lock(&engine.turn_gate.state).active[&s]
                    .steering
                    .clone()
                    .unwrap();
                let steered = steer();
                tokio::pin!(steered);
                while super::super::locks::lock(&inbox.state).inputs.is_empty() {
                    tokio::select! {
                        () = &mut steered => panic!("steer answered before `A` committed"),
                        () = tokio::time::sleep(Duration::from_millis(5)) => {}
                    }
                }
                drop(completion);
                steered.await;
            }
            StepEnd::SteerWhileSecondIsHooked | StepEnd::SteerWhileSecondIsDecided => {
                held.release.notify_one();
                hold.entered.notified().await;
                steer().await;
            }
            StepEnd::SteerWhileSecondAsks | StepEnd::CancelWhileSecondAsks => {
                held.release.notify_one();
                let _second = asks.recv().await.unwrap();
                if end == StepEnd::CancelWhileSecondAsks {
                    cancel.cancel();
                } else {
                    steer().await;
                }
            }
        }
    };
    let (finish, ()) = tokio::join!(run, control);
    let finish = finish.unwrap();
    let events = engine.replay(s).await.unwrap();
    let (mut settled, mut allowed) = (0, 0);
    for e in &events {
        if let Event::PermissionBatchDecided { batch, .. } = &e.event {
            settled += usize::from(batch.settled);
            allowed += batch.allowed_count;
        }
    }
    let ran = held.starts.load(std::sync::atomic::Ordering::SeqCst);
    (finish, settled, allowed, ran)
}

/// However a step ends, it writes one settled permission record, and the
/// records allow exactly the approved calls that ran.
#[tokio::test]
async fn every_step_end_writes_one_settled_permission_record() {
    use StepEnd::*;
    tokio::time::timeout(Duration::from_secs(60), async {
        let mut failed = Vec::new();
        for (end, finish, ran) in [
            (Completes, FinishReason::Stop, 2),
            (SteerWhileFirstRuns, FinishReason::Stop, 1),
            (SteerAfterFirstChunk, FinishReason::Stop, 1),
            (SteerWhileSecondIsHooked, FinishReason::Stop, 1),
            (SteerWhileSecondIsDecided, FinishReason::Stop, 1),
            (SteerWhileSecondAsks, FinishReason::Stop, 1),
            (CancelWhileSecondAsks, FinishReason::Cancelled, 1),
        ] {
            let got = mixed_step_records(end).await;
            if got != (finish, 1, ran, ran) {
                failed.push(format!(
                    "{end:?}: (finish, settled, allowed, ran) = {got:?}"
                ));
            }
        }
        assert!(failed.is_empty(), "failing rows:\n{}", failed.join("\n"));
    })
    .await
    .unwrap();
}

/// A tool that returns at once.
struct Quick(&'static str);

impl Tool for Quick {
    fn name(&self) -> &str {
        self.0
    }
    fn schema(&self) -> hya_domain::domain::ToolSchema {
        hya_domain::domain::ToolSchema {
            name: self.0.into(),
            description: "quick tool".into(),
            input_schema: json!({"type":"object"}),
            output_schema: None,
        }
    }
    fn execute<'a>(
        &'a self,
        _: &'a ToolCtx,
        _: Value,
    ) -> futures::future::BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async { Ok(json!({})) })
    }
}

/// Vetoes every call whose input has a `veto` field.
struct Veto;

impl NativeHook for Veto {
    fn id(&self) -> &str {
        "veto"
    }
    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::ToolExecuteBefore]
    }
    fn tool_execute_before<'a>(
        &'a self,
        i: NativeToolBeforeInput,
    ) -> futures::future::BoxFuture<'a, Result<NativeToolBeforeOutcome, HostError>> {
        Box::pin(async move {
            Ok(if i.input.get("veto").is_some() {
                NativeToolBeforeOutcome::Veto {
                    reason: "vetoed".into(),
                }
            } else {
                NativeToolBeforeOutcome::Continue { input: i.input }
            })
        })
    }
}

/// Rejects every permission prompt before the user sees it, as a permission
/// hook can.
struct RejectingHook;

impl PermissionInterceptor for RejectingHook {
    fn intercept<'a>(
        &'a self,
        _: Option<SessionId>,
        _: Option<&'a Arc<PermissionToolCall>>,
        _: Action,
        _: &'a Resource,
    ) -> futures::future::BoxFuture<'a, Option<Decision>> {
        Box::pin(async {
            Some(Decision::Reject {
                feedback: Some("hook refusal".into()),
            })
        })
    }
}

/// How the test answers the prompts of a row.
#[derive(Clone, Copy)]
enum Answer {
    Reject,
    Approve,
    /// Drops the prompt unanswered, as a client that goes away does.
    Drop,
}

/// The permissions a row runs under.
#[derive(Clone, Copy)]
struct Perm {
    mode: PermissionModel,
    deny: &'static [&'static str],
    allow: &'static [&'static str],
    hook: bool,
    answer: Answer,
}

const PROMPT: Perm = Perm {
    mode: PermissionModel::Default,
    deny: &[],
    allow: &[],
    hook: false,
    answer: Answer::Reject,
};

const ASK_TOOL: &str = r#"["ask_tool",{}]"#;

/// Calls that end without running their tool, with a word of their error.
const CANNOT_RUN: [(&str, &str, Perm, &str); 8] = [
    (
        "unknown tool",
        r#"["no_such_tool",{}]"#,
        PROMPT,
        "no_such_tool",
    ),
    (
        "input rejected on resolution",
        r#"["bash",{}]"#,
        PROMPT,
        "command must be a string",
    ),
    (
        "vetoed by a hook",
        r#"["hold_unknown",{"veto":true}]"#,
        PROMPT,
        "vetoed",
    ),
    ("refused by the user", ASK_TOOL, PROMPT, "permission denied"),
    (
        "prompt dropped unanswered",
        ASK_TOOL,
        Perm {
            answer: Answer::Drop,
            ..PROMPT
        },
        "unavailable",
    ),
    // The user would approve: only the hook refuses.
    (
        "refused by a permission hook",
        ASK_TOOL,
        Perm {
            hook: true,
            answer: Answer::Approve,
            ..PROMPT
        },
        "hook refusal",
    ),
    (
        "denied by a deny rule",
        ASK_TOOL,
        Perm {
            deny: &["ask_tool"],
            ..PROMPT
        },
        "blocked by deny rule ask_tool",
    ),
    (
        "denied by dont_ask",
        ASK_TOOL,
        Perm {
            mode: PermissionModel::DontAsk,
            ..PROMPT
        },
        "permission denied",
    ),
];

/// Calls that run their tool, and so wait for the held call.
const RUNS: [(&str, Perm); 2] = [
    // The user would refuse: only the rule allows.
    (
        "allowed by a rule",
        Perm {
            allow: &["ask_tool"],
            ..PROMPT
        },
    ),
    (
        "approved by the user",
        Perm {
            answer: Answer::Approve,
            ..PROMPT
        },
    ),
];

/// A user's own call of a tool that writes the path another session's call
/// writes, with a word of its error, or `None` when it runs and so waits.
/// `ask_mcp` prompts a user's call too; `ask_tool` does not.
const USER_CALLS: [(&str, &str, Perm, Option<&str>); 4] = [
    (
        "user call denied by a deny rule",
        "ask_tool",
        Perm {
            deny: &["ask_tool"],
            ..PROMPT
        },
        Some("blocked by deny rule ask_tool"),
    ),
    (
        "user call denied by dont_ask",
        "ask_tool",
        Perm {
            mode: PermissionModel::DontAsk,
            ..PROMPT
        },
        Some("permission denied"),
    ),
    (
        "user call refused at its prompt",
        "ask_mcp",
        PROMPT,
        Some("permission denied"),
    ),
    ("user call allowed", "ask_tool", PROMPT, None),
];

/// Runs a user's `!` command as a call of the tool it names, on the path
/// `out`, as a bundle's `command.execute.before` hook can.
struct RunNamedTool;

impl NativeHook for RunNamedTool {
    fn id(&self) -> &str {
        "run-named-tool"
    }
    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::CommandExecuteBefore]
    }
    fn command_execute_before<'a>(
        &'a self,
        i: NativeCommandBeforeInput,
    ) -> futures::future::BoxFuture<'a, Result<NativeCommandBeforeOutcome, HostError>> {
        Box::pin(async move {
            Ok(NativeCommandBeforeOutcome::ExecuteUserTool {
                tool: i.text,
                input: json!({"path": "out"}),
            })
        })
    }
}

/// Makes a user's own call of `tool` under `perm` in one session while a model
/// call of another session writes the same declared path. Returns how the
/// call ended within two seconds, while the other call still ran, and how it
/// ended after the release.
async fn user_call_while_written(tool: &str, perm: Perm) -> (Option<String>, String) {
    use hya_domain::domain::effects::{EffectClass, EffectSelector, Exclusivity};
    let dir = tempfile::tempdir().unwrap();
    let writes = || {
        Some(EffectSelector {
            effect_class: EffectClass::WorkspaceWrite,
            exclusivity: Some(Exclusivity::Concurrent),
            read_set: vec![],
            write_set: vec!["/path".into()],
        })
    };
    let held = Arc::new(UnknownTool::default());
    let registry = stand_in_registry();
    let tools: [(Arc<dyn Tool>, ToolPermission); 3] = [
        (held.clone(), ToolPermission::Tool),
        (Arc::new(Quick("ask_tool")), ToolPermission::Tool),
        (Arc::new(Quick("ask_mcp")), ToolPermission::Mcp),
    ];
    for (tool, permission) in tools {
        registry
            .register_resolved(
                crate::tool::ResolvedTool::new(tool, permission).with_effect_selector(writes()),
                &[],
                None,
            )
            .unwrap();
    }
    let (tx, _requests) = mpsc::unbounded_channel();
    let rules = |r: &[&str]| r.iter().map(|s| (*s).to_owned()).collect();
    let policy = PermissionPolicy::compile(PermissionRuleSpec {
        default_mode: perm.mode,
        deny: rules(perm.deny),
        allow: rules(&["hold_unknown"]),
        ..Default::default()
    })
    .unwrap();
    let (plane, mut asks) = PermissionPlane::new(policy);
    let engine = SessionEngine::new(
        crate::store::SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new().with(Arc::new(HeldModel(tx)))),
        runtime(registry),
        plane,
        EventBus::default(),
    )
    .with_pure_context(true)
    .with_hooks(Arc::new(RunNamedTool));
    let agent = fixture::agent("resident", "fake", dir.path().to_path_buf());
    let project = || {
        fixture::project(
            None,
            agent.name.clone(),
            agent.model.clone(),
            agent.workdir.to_string_lossy().into_owned(),
        )
    };
    let (a, b) = (
        engine.create(project()).await.unwrap(),
        engine.create(project()).await.unwrap(),
    );
    let admitted = engine
        .admit_turn::<CoreError>(a, TurnStart::IfIdle, &CancellationToken::new(), async {
            engine
                .admit_user_prompt(a, r#"call [["hold_unknown",{"path":"out"}]]"#.into())
                .await
                .map(Some)
        })
        .await
        .unwrap()
        .unwrap();
    let run = engine.run_admitted_turn(admitted, &agent, CancellationToken::new(), &[], None, None);
    let control = async {
        held.entered.notified().await;
        let call = async {
            let claimed = engine.claim_shell_command(b, tool.into()).await.unwrap();
            let out = engine
                .run_claimed_shell(
                    b,
                    MessageId::new(),
                    &agent,
                    claimed,
                    CancellationToken::new(),
                    None,
                )
                .await
                .unwrap();
            format!("{:?} {}", out.finish, out.error.unwrap_or_default())
        };
        tokio::pin!(call);
        let ends = async {
            let during = tokio::select! {
                e = &mut call => Some(e),
                () = tokio::time::sleep(Duration::from_secs(2)) => None,
            };
            held.release.notify_one();
            let after = match &during {
                Some(e) => e.clone(),
                None => call.await,
            };
            (during, after)
        };
        let answer = async {
            while let Some(ask) = asks.recv().await {
                let _ = ask.reply.send(Decision::Reject { feedback: None });
            }
        };
        tokio::select! {
            ends = ends => ends,
            () = answer => unreachable!("the engine keeps its prompt channel"),
        }
    };
    let (result, ends) = tokio::join!(run, control);
    assert_eq!(result.unwrap(), FinishReason::Stop);
    ends
}

/// How the call made after the held one ended: `Err` with its error, `Ok`
/// when it completed, `None` while it has not ended. The held call is the
/// first tool call in both columns.
fn probe_end(p: &Projection) -> Option<Result<(), String>> {
    let state = p
        .session
        .messages
        .iter()
        .flat_map(|m| &m.parts)
        .filter_map(|p| match p {
            hya_domain::domain::PartProjection::Tool { state, .. } => Some(state),
            _ => None,
        })
        .nth(1)?;
    match state {
        hya_domain::domain::ToolPartState::Completed { .. } => Some(Ok(())),
        hya_domain::domain::ToolPartState::Error { message, .. } => Some(Err(message.clone())),
        _ => None,
    }
}

/// Makes `call` under `perm` while `hold_unknown` runs: in the same batch, or
/// after a steer detached `hold_unknown`. Returns how the call ended within
/// two seconds, while `hold_unknown` still ran, and how it ended after the
/// release. An error within the two seconds also counts only if the model got
/// it before the release.
async fn while_held(
    call: &str,
    steered: bool,
    perm: Perm,
) -> (Option<Result<(), String>>, Option<Result<(), String>>) {
    let dir = tempfile::tempdir().unwrap();
    let held = Arc::new(UnknownTool::default());
    let registry = stand_in_registry();
    registry
        .register_with_permission(held.clone(), ToolPermission::ReadOnly)
        .unwrap();
    registry
        .register_with_permission(Arc::new(Quick("ask_tool")), ToolPermission::Tool)
        .unwrap();
    let (tx, mut requests) = mpsc::unbounded_channel();
    let rules = |r: &[&str]| r.iter().map(|s| (*s).to_owned()).collect();
    let policy = PermissionPolicy::compile(PermissionRuleSpec {
        default_mode: perm.mode,
        deny: rules(perm.deny),
        allow: rules(perm.allow),
        ..Default::default()
    })
    .unwrap();
    let (mut plane, mut asks) = PermissionPlane::new(policy);
    if perm.hook {
        plane = plane.append_interceptor(Arc::new(RejectingHook));
    }
    let engine = SessionEngine::new(
        crate::store::SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new().with(Arc::new(HeldModel(tx)))),
        runtime(registry),
        plane,
        EventBus::default(),
    )
    .with_pure_context(true)
    .with_hooks(Arc::new(Veto));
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
    let first = if steered {
        "run".to_owned()
    } else {
        format!(r#"call [["hold_unknown",{{}}],{call}]"#)
    };
    let admitted = engine
        .admit_turn::<CoreError>(s, TurnStart::IfIdle, &CancellationToken::new(), async {
            engine.admit_user_prompt(s, first).await.map(Some)
        })
        .await
        .unwrap()
        .unwrap();
    admitted.enable_steering();
    let turn = admitted.prompt();
    let run = engine.run_admitted_turn(admitted, &agent, CancellationToken::new(), &[], None, None);
    let control = async {
        held.entered.notified().await;
        if steered {
            let steer = format!("call [{call}]");
            assert!(matches!(
                engine
                    .steer_turn(s, turn, steer, vec![], None)
                    .await
                    .unwrap(),
                SteerOutcome::Injected { .. }
            ));
        }
        let ended = async {
            loop {
                if let Some(end) = probe_end(&engine.read_projection_shared(s).await.unwrap()) {
                    break end;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let answer = async {
            while let Some(ask) = asks.recv().await {
                let _ = match perm.answer {
                    Answer::Reject => ask.reply.send(Decision::Reject { feedback: None }),
                    Answer::Approve => ask.reply.send(Decision::AllowOnce),
                    Answer::Drop => Ok(()),
                };
            }
        };
        let during = tokio::select! {
            e = ended => Some(e),
            () = answer => None,
            () = tokio::time::sleep(Duration::from_secs(2)) => None,
        };
        // After a steer the model also gets the error before the release: its
        // third request follows `run` and the steer.
        let answered = !steered
            || during.as_ref().is_none_or(Result::is_ok)
            || tokio::time::timeout(Duration::from_secs(2), async {
                for _ in 0..3 {
                    requests.recv().await.unwrap();
                }
            })
            .await
            .is_ok();
        held.release.notify_one();
        during.filter(|_| answered)
    };
    let (result, during) = tokio::join!(run, control);
    assert_eq!(result.unwrap(), FinishReason::Stop);
    let after = probe_end(&engine.read_projection_shared(s).await.unwrap());
    (during, after)
}

/// A call that will not run does not wait for another call: not for a call
/// of its batch, nor for an execution a steer detached, nor, made by the
/// user, for another session's call. A call that runs still waits for each.
#[tokio::test]
async fn a_call_that_cannot_run_returns_its_error_at_once() {
    tokio::time::timeout(Duration::from_secs(90), async {
        let mut failed = Vec::new();
        for steered in [true, false] {
            for (row, call, perm, word) in CANNOT_RUN {
                let (during, _) = while_held(call, steered, perm).await;
                if !during
                    .as_ref()
                    .is_some_and(|e| e.as_ref().is_err_and(|e| e.to_lowercase().contains(word)))
                {
                    failed.push(format!("{row} (steered: {steered}): {during:?}"));
                }
            }
            for (row, perm) in RUNS {
                let ends = while_held(ASK_TOOL, steered, perm).await;
                if ends != (None, Some(Ok(()))) {
                    failed.push(format!("{row} (steered: {steered}): {ends:?}"));
                }
            }
        }
        for (row, tool, perm, word) in USER_CALLS {
            let (during, after) = user_call_while_written(tool, perm).await;
            let ok = match word {
                Some(word) => during
                    .as_ref()
                    .is_some_and(|e| e.to_lowercase().contains(word)),
                None => during.is_none() && after.starts_with("Stop"),
            };
            if !ok {
                failed.push(format!("{row}: within 2s {during:?}, at the end {after}"));
            }
        }
        assert!(failed.is_empty(), "failing rows:\n{}", failed.join("\n"));
    })
    .await
    .unwrap();
}

/// A `bash` call slow to stop: after its turn is cancelled it runs 100 ms
/// more. As `bash`, its body is not raced against the cancellation.
#[derive(Default)]
struct SlowStop {
    entered: Notify,
    finished: std::sync::atomic::AtomicUsize,
}

impl Tool for SlowStop {
    fn name(&self) -> &str {
        "bash"
    }
    fn schema(&self) -> hya_domain::domain::ToolSchema {
        hya_domain::domain::ToolSchema {
            name: "bash".into(),
            description: "slow to stop".into(),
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
            self.entered.notify_one();
            ctx.cancel.cancelled().await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            self.finished
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(ToolError::Cancelled)
        })
    }
}

/// Stops a turn while its first call (`n` 1) is held: a `bash` call running,
/// or held by `Hold`, with any other call waiting for a tool slot. When
/// `committing`, the first call (`quick`) has finished and the gate commits
/// it, while the second (`slotted`) waits for its bundle slot. When
/// `steered`, Stop comes right after a steer was accepted, and while
/// committing only after the batch saw the steer. Returns how many calls
/// finished stopping, and how the turn ended with the tool records, each call
/// named by its input.
async fn stop_while_held(calls: &str, committing: bool, steered: bool) -> (usize, Vec<String>) {
    use super::super::stream_governor::StreamGovernorPolicy;
    let dir = tempfile::tempdir().unwrap();
    let tool = Arc::new(SlowStop::default());
    let hold = Arc::new(Hold::default());
    let registry = crate::tool::ToolRegistry::default();
    registry
        .register_with_permission(tool.clone(), ToolPermission::ReadOnly)
        .unwrap();
    registry
        .register_with_permission(Arc::new(Quick("ask_tool")), ToolPermission::Tool)
        .unwrap();
    registry
        .register_with_permission(Arc::new(Quick("quick")), ToolPermission::ReadOnly)
        .unwrap();
    // The only bundle slot of `slotted` stays taken.
    let slots = Arc::new(tokio::sync::Semaphore::new(1));
    let _taken = slots.clone().try_acquire_owned().unwrap();
    let mut slotted =
        crate::tool::ResolvedTool::new(Arc::new(Quick("slotted")), ToolPermission::ReadOnly);
    slotted.bundle_slots = Some(slots);
    registry.register_resolved(slotted, &[], None).unwrap();
    let (tx, _requests) = mpsc::unbounded_channel();
    let engine = SessionEngine::new(
        crate::store::SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new().with(Arc::new(HeldModel(tx)))),
        runtime(registry),
        PermissionPlane::new(PermissionPolicy::default())
            .0
            .append_interceptor(hold.clone()),
        EventBus::default(),
    )
    .with_pure_context(true)
    .with_hooks(hold.clone());
    // Another session holds one of the two tool slots.
    let mut policy = StreamGovernorPolicy::default();
    policy.depths[0].tools = 2;
    engine.configure_stream_governor(policy).unwrap();
    let resolved = crate::tool::ResolvedTool::new(tool.clone(), ToolPermission::ReadOnly);
    let _other = engine
        .stream_governor
        .leaf(&resolved, SessionId::new(), 0, true)
        .unwrap();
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
            engine
                .admit_user_prompt(s, format!("call [{calls}]"))
                .await
                .map(Some)
        })
        .await
        .unwrap()
        .unwrap();
    admitted.enable_steering();
    let turn = admitted.prompt();
    // The commit of a call that finished waits for this lock.
    let completion = if committing {
        Some(
            engine
                .lock_tool_completion(s, &CancellationToken::new())
                .await
                .unwrap(),
        )
    } else {
        None
    };
    let run = engine.run_admitted_turn(admitted, &agent, CancellationToken::new(), &[], None, None);
    let control = async {
        if !committing {
            tokio::select! {
                () = tool.entered.notified() => {}
                () = hold.entered.notified() => {}
            }
        }
        // Any other call reaches its wait for a slot.
        tokio::time::sleep(Duration::from_millis(100)).await;
        if !steered {
            assert!(engine.cancel_user_turn_matching(s, turn));
            drop(completion);
            return;
        }
        let preempt = super::super::locks::lock(&engine.turn_gate.state).active[&s]
            .steering
            .clone()
            .unwrap()
            .preempt();
        let steer = engine.steer_turn(s, turn, "redirect".into(), vec![], None);
        tokio::pin!(steer);
        loop {
            assert!(futures::poll!(&mut steer).is_pending());
            if preempt.is_cancelled() {
                break;
            }
            tokio::task::yield_now().await;
        }
        // Stop follows the steer's acceptance with no await between, unless
        // the batch, held in its commit, is to see the steer first.
        if committing {
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
        }
        assert!(engine.cancel_user_turn_matching(s, turn));
        drop(completion);
        assert_eq!(steer.await.unwrap(), SteerOutcome::NoActiveTurn);
    };
    let (result, ()) = tokio::join!(run, control);
    let mut inputs = std::collections::HashMap::new();
    let mut records = vec![format!("turn {result:?}")];
    for e in engine.replay(s).await.unwrap() {
        match e.event {
            Event::ToolCallRequested { call, input, .. } => {
                records.push(format!("requested {}", input["n"]));
                inputs.insert(call, input["n"].clone());
            }
            Event::ToolResult { call, output, .. } => {
                records.push(format!("result {} {output}", inputs[&call]));
            }
            Event::ToolError {
                call, message_text, ..
            } => records.push(format!("error {} {message_text}", inputs[&call])),
            _ => {}
        }
    }
    let finished = tool.finished.load(std::sync::atomic::Ordering::SeqCst);
    (finished, records)
}

/// Stop takes the batch whether or not a steer was accepted just before it:
/// the steer detaches and skips nothing, and Stop awaits every call it
/// started and commits its result, wherever the calls were.
#[tokio::test]
async fn stop_right_after_a_steer_commits_every_started_call() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut failed = Vec::new();
        // (row, calls, whether the gate commits `n` 1 meanwhile, how many
        // `bash` calls finish stopping, and whether the gate commits the
        // stop record)
        for (row, calls, committing, finished, (record, committed)) in [
            (
                "running",
                r#"["bash",{"n":1}]"#,
                false,
                1,
                ("error 1 cancelled", true),
            ),
            (
                "running, another waiting for a slot",
                r#"["bash",{"n":1}],["bash",{"n":2}]"#,
                false,
                1,
                ("error 1 cancelled", true),
            ),
            (
                "in its before hook",
                r#"["bash",{"n":1,"hold":"hook"}]"#,
                false,
                0,
                ("error 1 cancelled", false),
            ),
            (
                "in its approval",
                r#"["ask_tool",{"n":1,"hold":"ask"}]"#,
                false,
                0,
                ("error 1 cancelled", false),
            ),
            (
                "waiting for its bundle slot, stopped by the steer while the gate commits another call",
                r#"["quick",{"n":1}],["slotted",{"n":2}]"#,
                true,
                0,
                ("error 2 cancelled", true),
            ),
        ] {
            let stopped = stop_while_held(calls, committing, false).await;
            if stopped.0 != finished || stopped.1.contains(&record.to_owned()) != committed {
                failed.push(format!("{row}, Stop only: {stopped:?}"));
            }
            let steered = stop_while_held(calls, committing, true).await;
            if steered != stopped {
                failed.push(format!("{row}, steered: {steered:?}"));
            }
        }
        assert!(failed.is_empty(), "failing rows:\n{}", failed.join("\n"));
    })
    .await
    .unwrap();
}
