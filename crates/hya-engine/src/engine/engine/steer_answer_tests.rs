#![allow(clippy::unwrap_used)]
//! What `steer_turn` answers in every kind of turn the engine runs, and how a
//! nested child's early lease reports a refusal. It lives outside `admission`
//! because it starts bundle-driven, shell and nested turns too.

use super::admission::steering_tests::{HeldModel, UnknownTool};
use super::steering::SteerOutcome;
use super::{AdmittedTurn, SessionEngine, fixture, locks::lock};
use crate::core_kernel::CoreError;
use crate::engine::hooks::NativeMessageUserBeforeInput;
use crate::engine::test_support::{runtime, stand_in_registry};
use crate::engine::{ClaimedUserTool, DrivenTurn, DrivenTurnAdmission, EventBus, FencedSidecars};
use crate::provider::ProviderRouter;
use crate::provider_test_support::{FakeProvider, FakeStep};
use crate::tool::host_runtime::{HookPoint, HostError, NativeHook};
use crate::tool::{
    NestedAgentRunRequest, PermissionModel, PermissionPlane, PermissionPolicy, Tool, ToolCtx,
    ToolError, ToolPermission, host_runtime::TurnStart,
};
use hya_domain::domain::{FinishReason, MessageId, Role, SessionId};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

/// What `steer_turn` answers, by what the session runs and what the request
/// names (`SteerTurn` always names one). A recorded key replays its receipt
/// first; the target is then compared with the running turn's public id
/// before steerability. Targets: P the running turn's public id, X an earlier
/// turn, Z an id unknown to the session, N a prompt recorded under key `k1`,
/// `note` the direct shell turn's note row. The nested state steers the child
/// session a `resident` turn started through nested tools.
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
    // A prompt published while its admission has not returned yet. P is last:
    // its answer arrives once the run takes the input.
    ("admitting", "X", None, "redirect", "turnMismatch"),
    ("admitting", "N", Some("k1"), "redirect", "replayed"),
    ("admitting", "P", None, "redirect", "injected"),
    // Stop arrives after the steer and before the admission returns.
    ("admitting stopped", "P", None, "redirect", "noActiveTurn"),
    // A command published while its admission has not returned yet.
    ("command admitting", "P", None, "redirect", "notSteerable"),
    ("command admitting", "X", None, "redirect", "turnMismatch"),
    ("nested", "P", None, "redirect", "notSteerable"),
    ("nested", "Z", None, "redirect", "turnMismatch"),
    // A steer keyed q1 for P waits in the inbox while the admission holds. Its
    // key is looked up before the target; the same request joins it, last.
    ("queued key", "P", Some("q1"), "other", "invalid"),
    ("queued key", "X", Some("q1"), "redirect", "invalid"),
    ("queued key", "Z", Some("q1"), "redirect", "invalid"),
    ("queued key", "P", Some("q1"), "redirect", "injected"),
    // The prompt P is admitted under key q2 and held in its user-message hook
    // before the record is written. The key names a prompt, which no steer
    // is, so every steer with it is invalid at once, the hook still held.
    ("keyed admitting", "X", Some("q2"), "done", "invalid"),
    ("keyed admitting", "P", Some("q2"), "redirect", "invalid"),
    ("keyed admitting", "P", Some("q2"), "done", "invalid"),
    // The prompt P keyed q3 holds the session before its admission goes on.
    ("keyed early", "X", Some("q3"), "done", "invalid"),
    ("keyed early", "P", Some("q3"), "done", "invalid"),
];

/// Holds the first user message after `armed` is set in its user-message
/// hook until `release`, as a bundle's hook can.
#[derive(Default)]
pub(super) struct HoldUserText {
    pub(super) armed: AtomicBool,
    pub(super) entered: Notify,
    pub(super) release: Notify,
}

impl NativeHook for HoldUserText {
    fn id(&self) -> &str {
        "hold-user-text"
    }
    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::MessageUserBefore]
    }
    fn message_user_before<'a>(
        &'a self,
        input: NativeMessageUserBeforeInput,
    ) -> futures::future::BoxFuture<'a, Result<String, HostError>> {
        Box::pin(async move {
            if self.armed.swap(false, Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(input.text)
        })
    }
}

/// Starts a `reviewer` child through nested tools and reports its status.
struct SpawnChild;

impl Tool for SpawnChild {
    fn name(&self) -> &str {
        "spawn_child"
    }
    fn schema(&self) -> hya_domain::domain::ToolSchema {
        hya_domain::domain::ToolSchema {
            name: self.name().into(),
            description: "start a child".into(),
            input_schema: json!({"type":"object"}),
            output_schema: None,
        }
    }
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        _: serde_json::Value,
    ) -> futures::future::BoxFuture<'a, Result<serde_json::Value, ToolError>> {
        Box::pin(async move {
            let req = NestedAgentRunRequest {
                agent: "reviewer".into(),
                prompt: "start".into(),
                description: None,
                model: None,
                effort: None,
                timeout_secs: None,
            };
            let out = ctx.nested.run_agent(req).await?;
            Ok(json!({ "status": out.status }))
        })
    }
}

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
    tokio::time::timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let held = Arc::new(UnknownTool::default());
        let registry = stand_in_registry();
        registry
            .register_with_permission(held.clone(), ToolPermission::ReadOnly)
            .unwrap();
        registry
            .register_with_permission(Arc::new(SpawnChild), ToolPermission::Task)
            .unwrap();
        let (tx, mut requests) = mpsc::unbounded_channel();
        let hold = Arc::new(HoldUserText::default());
        let engine = Arc::new(
            SessionEngine::new(
                crate::store::SessionStore::connect_memory().await.unwrap(),
                Arc::new(ProviderRouter::new().with(Arc::new(HeldModel(tx)))),
                runtime(registry),
                PermissionPlane::new(PermissionPolicy::with_mode(PermissionModel::Bypass)).0,
                EventBus::default(),
            )
            .with_pure_context(true)
            .with_hooks(hold.clone()),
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
        let check = async |state: &str,
                           s: SessionId,
                           p: Option<MessageId>,
                           note: Option<MessageId>| {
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
                    // The receipt of a prompt recorded under the key.
                    Ok(SteerOutcome::Injected { turn, message }) if turn == message => "replayed",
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
        failed.extend(check("idle", s, None, None).await);

        let command = admit_prompt(&engine, s, "start").await;
        failed.extend(check("command", s, Some(command.prompt()), None).await);
        drop(command);

        let stopping = admit_prompt(&engine, s, "start").await;
        stopping.enable_steering();
        assert!(engine.cancel_user_turn(s));
        failed.extend(check("stopping", s, Some(stopping.prompt()), None).await);
        drop(stopping);

        let lease = engine.try_begin_turn(s).unwrap();
        failed.extend(check("no id", s, None, None).await);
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
            let rows = check("driven", s, Some(last_user_row(&engine, s).await), None).await;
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
            let rows = check("shell", s, Some(m), Some(note)).await;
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
            check("prompt", s, Some(p), None).await
        };
        let (run, rows) = tokio::join!(run, control);
        assert_eq!(run.unwrap(), FinishReason::Stop);
        failed.extend(rows);

        // A child the prompt starts through nested tools runs its own prompt.
        while requests.try_recv().is_ok() {}
        let parent = admit_prompt(&engine, s, "spawn").await;
        let cancel = CancellationToken::new();
        let run = engine.run_admitted_turn(parent, &agent, cancel.clone(), &[], None, None);
        let control = async {
            requests.recv().await.unwrap();
            requests.recv().await.unwrap();
            let child = engine.list_child_sessions(s).await.unwrap()[0];
            let rows = check(
                "nested",
                child,
                Some(last_user_row(&engine, child).await),
                None,
            )
            .await;
            cancel.cancel();
            rows
        };
        let (run, rows) = tokio::join!(run, control);
        assert_eq!(run.unwrap(), FinishReason::Cancelled);
        failed.extend(rows);

        // The admission publishes P, then waits before it returns.
        for state in ["admitting", "admitting stopped", "command admitting"] {
            let (published, release) = (Notify::new(), Notify::new());
            let (p, steerable) = (MessageId::new(), state != "command admitting");
            let admitted = async {
                let admitted = engine
                    .admit_prompt_turn::<CoreError>(
                        s,
                        TurnStart::IfIdle,
                        &CancellationToken::new(),
                        p,
                        steerable,
                        None,
                        async {
                            engine
                                .admit_user_prompt_with_id(s, p, "done".into())
                                .await?;
                            published.notify_one();
                            release.notified().await;
                            Ok(Some(p))
                        },
                    )
                    .await
                    .unwrap()
                    .unwrap();
                engine
                    .run_admitted_turn(admitted, &agent, CancellationToken::new(), &[], None, None)
                    .await
            };
            let control = async {
                published.notified().await;
                if !steerable {
                    let rows = check(state, s, Some(p), None).await;
                    release.notify_one();
                    return rows;
                }
                let rows = check(state, s, Some(p), None);
                let queued = async {
                    // The steer for P waits in the inbox; then the admission goes on.
                    for _ in 0..200 {
                        let inbox = lock(&engine.turn_gate.state)
                            .active
                            .get(&s)
                            .and_then(|t| t.steering.clone());
                        if inbox.is_some_and(|i| !lock(&i.state).inputs.is_empty()) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    if state == "admitting stopped" {
                        assert!(engine.cancel_user_turn(s));
                    }
                    release.notify_one();
                };
                tokio::join!(rows, queued).0
            };
            let (run, rows) = tokio::join!(admitted, control);
            run.unwrap();
            failed.extend(rows);
            while requests.try_recv().is_ok() {}
        }

        // The admission publishes P and waits while a steer keyed q1 is queued.
        let (published, release) = (Notify::new(), Notify::new());
        let p = MessageId::new();
        let replies = || {
            let inbox = lock(&engine.turn_gate.state)
                .active
                .get(&s)
                .and_then(|t| t.steering.clone());
            inbox.map_or_else(Vec::new, |i| {
                lock(&i.state)
                    .inputs
                    .iter()
                    .map(|i| i.replies.len())
                    .collect()
            })
        };
        let until = async |want: &[usize]| {
            for _ in 0..200 {
                if replies() == want {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("inbox replies {:?}, want {want:?}", replies());
        };
        let admitted = async {
            let admitted = engine
                .admit_prompt_turn::<CoreError>(
                    s,
                    TurnStart::IfIdle,
                    &CancellationToken::new(),
                    p,
                    true,
                    None,
                    async {
                        engine
                            .admit_user_prompt_with_id(s, p, "done".into())
                            .await?;
                        published.notify_one();
                        release.notified().await;
                        Ok(Some(p))
                    },
                )
                .await
                .unwrap()
                .unwrap();
            engine
                .run_admitted_turn(admitted, &agent, CancellationToken::new(), &[], None, None)
                .await
        };
        let control = async {
            published.notified().await;
            let first = engine.steer_turn(s, p, "redirect".into(), vec![], Some("q1".into()));
            let rows = async {
                until(&[1]).await;
                check("queued key", s, Some(p), None).await
            };
            // The last row joins the queued input; then the admission goes on.
            let joined = async {
                until(&[2]).await;
                release.notify_one();
            };
            let (first, rows, ()) = tokio::join!(first, rows, joined);
            assert!(
                matches!(first, Ok(SteerOutcome::Injected { turn, .. }) if turn == p),
                "{first:?}"
            );
            rows
        };
        let (run, rows) = tokio::join!(admitted, control);
        run.unwrap();
        failed.extend(rows);
        while requests.try_recv().is_ok() {}

        // The admission records P under key q2 and is held in its hook.
        hold.armed.store(true, Ordering::SeqCst);
        let p = MessageId::new();
        let admitted = async {
            let admitted = engine
                .admit_prompt_turn::<CoreError>(
                    s,
                    TurnStart::IfIdle,
                    &CancellationToken::new(),
                    p,
                    true,
                    Some("q2".into()),
                    async {
                        let key = "q2".to_owned();
                        engine
                            .admit_user_prompt_with_key(s, p, "done".into(), vec![], key)
                            .await
                            .map(Some)
                    },
                )
                .await
                .unwrap()
                .unwrap();
            engine
                .run_admitted_turn(admitted, &agent, CancellationToken::new(), &[], None, None)
                .await
        };
        let control = async {
            hold.entered.notified().await;
            // Every row is answered while the hook still holds the prompt.
            let rows = tokio::time::timeout(
                Duration::from_secs(5),
                check("keyed admitting", s, Some(p), None),
            );
            let rows = rows
                .await
                .unwrap_or_else(|_| vec!["keyed admitting: a steer waits for the hook".into()]);
            hold.release.notify_one();
            rows
        };
        let (run, rows) = tokio::join!(admitted, control);
        run.unwrap();
        failed.extend(rows);

        // The keyed prompt P holds the session; its admission has not reached
        // the record yet. P's key names it from then on, whatever the target.
        let (entered, gate) = (Notify::new(), Notify::new());
        let p = MessageId::new();
        let admit_keyed = |p: MessageId, key: &'static str| {
            let (entered, gate, engine, agent) = (&entered, &gate, &engine, &agent);
            async move {
                let admitted = engine
                    .admit_prompt_turn::<CoreError>(
                        s,
                        TurnStart::IfIdle,
                        &CancellationToken::new(),
                        p,
                        true,
                        Some(key.into()),
                        async {
                            entered.notify_one();
                            gate.notified().await;
                            engine
                                .admit_user_prompt_with_key(s, p, "done".into(), vec![], key.into())
                                .await
                                .map(Some)
                        },
                    )
                    .await
                    .unwrap()
                    .unwrap();
                engine
                    .run_admitted_turn(admitted, agent, CancellationToken::new(), &[], None, None)
                    .await
            }
        };
        let control = async {
            entered.notified().await;
            let rows = check("keyed early", s, Some(p), None).await;
            gate.notify_one();
            rows
        };
        let (run, rows) = tokio::join!(admit_keyed(p, "q3"), control);
        run.unwrap();
        failed.extend(rows);
        while requests.try_recv().is_ok() {}

        // A steer keyed q4 for P in that window writes nothing: P alone is
        // recorded under q4, and the steer's retry stays invalid.
        let p = MessageId::new();
        let control = async {
            entered.notified().await;
            let mut steer = std::pin::pin!(engine.steer_turn(
                s,
                p,
                "redirect".into(),
                vec![],
                Some("q4".into())
            ));
            tokio::select! {
                biased;
                first = &mut steer => { gate.notify_one(); first }
                () = until(&[1]) => { gate.notify_one(); steer.await }
            }
        };
        let (run, first) = tokio::join!(admit_keyed(p, "q4"), control);
        run.unwrap();
        let retry = engine
            .steer_turn(s, p, "redirect".into(), vec![], Some("q4".into()))
            .await;
        let proj = engine.read_projection_shared(s).await.unwrap();
        let records: Vec<_> = proj.extensions["hya.steer"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["payload"]["clientMessageId"] == "q4")
            .map(|e| e["kind"].as_str().unwrap().to_owned())
            .collect();
        for (cell, got) in [("first steer", &first), ("its retry", &retry)] {
            if !matches!(got, Err(CoreError::Invalid(_))) {
                failed.push(format!(
                    "keyed early P q4 redirect, {cell}: {got:?}, want invalid"
                ));
            }
        }
        if records != ["opened"] {
            failed.push(format!(
                "keyed early: records under q4 {records:?}, want [\"opened\"]"
            ));
        }

        assert!(failed.is_empty(), "failing cells:\n{}", failed.join("\n"));
    })
    .await
    .unwrap();
}

/// Pins three large sessions, so the projection cache is under pressure, then
/// starts a `reviewer` child and returns its error as output, as code mode does.
struct PressureSpawn {
    store: crate::store::SessionStore,
    pins: std::sync::Mutex<Vec<hya_store::store::ProjectionPinGuard>>,
}

impl Tool for PressureSpawn {
    fn name(&self) -> &str {
        "pressure_spawn"
    }
    fn schema(&self) -> hya_domain::domain::ToolSchema {
        hya_domain::domain::ToolSchema {
            name: self.name().into(),
            description: "start a child under cache pressure".into(),
            input_schema: json!({"type":"object"}),
            output_schema: None,
        }
    }
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        _: serde_json::Value,
    ) -> futures::future::BoxFuture<'a, Result<serde_json::Value, ToolError>> {
        Box::pin(async move {
            for _ in 0..3 {
                let s = SessionId::new();
                self.pins.lock().unwrap().push(self.store.pin_projection(s));
                let title = crate::events::title(s, "x".repeat(40_000));
                self.store.append_event(s, &title).await.unwrap();
                self.store.read_projection_shared(s).await.unwrap();
            }
            assert!(self.store.projection_cache_under_pressure());
            let req = NestedAgentRunRequest {
                agent: "reviewer".into(),
                prompt: "start".into(),
                description: None,
                model: None,
                effort: None,
                timeout_secs: None,
            };
            let error = ctx.nested.run_agent(req).await.err();
            Ok(json!({ "error": error.map(|e| e.to_string()) }))
        })
    }
}

/// The nested child takes its lease before its prompt is admitted. A lease
/// refused for capacity still tells the parent turn, which backs off once
/// and then ends overloaded when the next attempt is refused too.
#[tokio::test]
async fn a_nested_child_refused_for_capacity_makes_the_parent_back_off() {
    let dir = tempfile::tempdir().unwrap();
    let store = crate::store::SessionStore::connect_memory()
        .await
        .unwrap()
        .with_projection_cache_budget(std::num::NonZeroUsize::new(100_000).unwrap());
    let registry = stand_in_registry();
    let tool = Arc::new(PressureSpawn {
        store: store.clone(),
        pins: std::sync::Mutex::default(),
    });
    registry
        .register_with_permission(tool, ToolPermission::Task)
        .unwrap();
    let spawn = || FakeStep::tool_round("pressure_spawn", json!({}));
    let provider =
        FakeProvider::scripted_turns(vec![spawn(), spawn(), FakeStep::text_round("done")]);
    let engine = SessionEngine::new(
        store,
        provider.router(),
        runtime(registry),
        PermissionPlane::new(PermissionPolicy::with_mode(PermissionModel::Bypass)).0,
        EventBus::default(),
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
    let parent = admit_prompt(&engine, s, "spawn").await;
    let res = engine
        .run_admitted_turn(parent, &agent, CancellationToken::new(), &[], None, None)
        .await;
    assert!(
        matches!(&res, Err(CoreError::Tool(t)) if matches!(&**t, ToolError::Overloaded(_))),
        "{res:?}"
    );
}
