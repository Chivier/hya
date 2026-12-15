//! Turn end invariants (graceful drain, restart restore, stop, partial
//! flush) and fenced appends of a superseded writer.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use crate::engine::support;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::provider_test_support::{FakeProvider, FakeStep};
use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::{StreamExt as _, stream};
use hya_backend::core_kernel::CoreError;
use hya_backend::engine::{
    AgentSpec, BoundSidecarFactory, CreateSession, DrivenTurn, DrivenTurnEnd, EventBus,
    FencedSidecars, RuntimeCatalogRefresh, RuntimeRegistry, SessionEngine, SidecarEnvironment,
    SidecarHandle, SidecarStart, TurnBinding,
};
use hya_backend::provider::{
    Capabilities, CompletionRequest, DevProvider, EventStream, Provider, ProviderError,
    ProviderRouter,
};
use hya_backend::store::{OwnerRunId, SessionStore, StoreError};
use hya_backend::tool::host_runtime::TurnStart;
use hya_backend::tool::{
    PermissionPlane, PermissionPolicy, Tool, ToolCtx, ToolError, ToolRegistry,
};
use hya_native_v3_wire::domain::{
    ActorClaim, ActorEpoch, AgentName, Envelope, Event, FinishCause, FinishReason, MessageId,
    ModelRef, PartId, PartProjection, Role, SessionId, ToolCallId, ToolName, ToolPartState,
    ToolSchema,
};
use serde_json::json;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy)]
enum Script {
    PartialText,
    Write,
    WriteThree,
    Hang,
    Tool,
}

#[derive(Default)]
struct ScriptProvider {
    scripts: Mutex<HashMap<SessionId, Script>>,
    entered: Notify,
    streams: Mutex<HashMap<SessionId, usize>>,
}

impl ScriptProvider {
    fn script(&self, session: SessionId, script: Script) {
        self.scripts.lock().unwrap().insert(session, script);
    }

    fn streams_for(&self, session: SessionId) -> usize {
        self.streams
            .lock()
            .unwrap()
            .get(&session)
            .copied()
            .unwrap_or(0)
    }
}

fn text_answer(session: SessionId, message: MessageId) -> EventStream {
    let events = FakeProvider::materialize(
        &[
            FakeStep::Text("ok".into()),
            FakeStep::Finish(FinishReason::Stop),
        ],
        session,
        message,
    );
    Box::pin(stream::iter(events.into_iter().map(Ok)))
}

#[async_trait]
impl Provider for ScriptProvider {
    fn id(&self) -> &str {
        "hya"
    }

    fn capabilities(&self, model: &ModelRef) -> Option<Capabilities> {
        (model.as_str() == "hya/offline").then_some(Capabilities {
            streaming_tool_calls: true,
            usage_reporting: true,
            max_context: 200_000,
            ..Capabilities::default()
        })
    }

    async fn stream(
        &self,
        _req: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        *self.streams.lock().unwrap().entry(session).or_default() += 1;
        let script = self.scripts.lock().unwrap().remove(&session);
        match script {
            Some(Script::Write) => Ok(Box::pin(stream::iter(
                FakeProvider::materialize(
                    &[
                        FakeStep::ToolCall {
                            name: "write".into(),
                            input: json!({"path": "partial.txt", "content": "saved"}),
                        },
                        FakeStep::Finish(FinishReason::ToolCalls),
                    ],
                    session,
                    message,
                )
                .into_iter()
                .map(Ok),
            ))),
            Some(Script::WriteThree) => {
                let mut steps: Vec<_> = ["a.txt", "b.txt", "c.txt"]
                    .map(|path| FakeStep::ToolCall {
                        name: "write".into(),
                        input: json!({"path": path, "content": "new"}),
                    })
                    .into();
                steps.push(FakeStep::Finish(FinishReason::ToolCalls));
                let events = FakeProvider::materialize(&steps, session, message);
                Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
            }
            Some(Script::PartialText) => {
                let (part, reasoning) = (PartId::new(), PartId::new());
                Ok(Box::pin(
                    stream::iter(vec![
                        Ok(Event::ReasoningStart {
                            reason: None,
                            session,
                            message,
                            part: reasoning,
                        }),
                        Ok(Event::ReasoningDelta {
                            session,
                            message,
                            part: reasoning,
                            delta: "thinking".into(),
                        }),
                        Ok(Event::TextStart {
                            session,
                            message,
                            part,
                        }),
                        Ok(Event::TextDelta {
                            session,
                            message,
                            part,
                            delta: "partial answer".into(),
                        }),
                    ])
                    .chain(stream::pending()),
                ))
            }
            Some(Script::Hang) => {
                self.entered.notify_one();
                let open = Event::ToolInputStart {
                    session,
                    message,
                    part: PartId::new(),
                    call: ToolCallId::new(),
                    name: ToolName::new("bash"),
                };
                Ok(Box::pin(
                    stream::iter(vec![Ok(open)]).chain(stream::pending()),
                ))
            }
            Some(Script::Tool) => {
                let events = FakeProvider::materialize(
                    &[
                        FakeStep::ToolCall {
                            name: "gate_tool".into(),
                            input: json!({}),
                        },
                        FakeStep::Finish(FinishReason::ToolCalls),
                    ],
                    session,
                    message,
                );
                Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
            }
            None => Ok(text_answer(session, message)),
        }
    }
}

struct GatedTool {
    release: Notify,
}

impl Tool for GatedTool {
    fn name(&self) -> &str {
        "gate_tool"
    }
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: ToolName::new("gate_tool"),
            description: "gated marker".into(),
            input_schema: json!({ "type": "object" }),
            output_schema: None,
        }
    }
    fn execute<'a>(
        &'a self,
        _: &'a ToolCtx,
        _: serde_json::Value,
    ) -> BoxFuture<'a, Result<serde_json::Value, ToolError>> {
        Box::pin(async move {
            self.release.notified().await;
            Ok(json!({ "ok": true }))
        })
    }
}

struct ShutdownErrorShell {
    entered: Notify,
}

impl Tool for ShutdownErrorShell {
    fn name(&self) -> &str {
        "bash"
    }
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: ToolName::new("bash"),
            description: "shutdown shell".into(),
            input_schema: json!({"type":"object"}),
            output_schema: None,
        }
    }
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        _: serde_json::Value,
    ) -> BoxFuture<'a, Result<serde_json::Value, ToolError>> {
        Box::pin(async move {
            self.entered.notify_one();
            ctx.cancel.cancelled().await;
            Err(ToolError::Io(std::io::Error::other(
                "child killed by shutdown",
            )))
        })
    }
}

struct WriteAndCancel(&'static str);

impl Tool for WriteAndCancel {
    fn name(&self) -> &str {
        self.0
    }
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: ToolName::new(self.0),
            description: "complete at cancellation".into(),
            input_schema: json!({"type":"object"}),
            output_schema: None,
        }
    }
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        _: serde_json::Value,
    ) -> BoxFuture<'a, Result<serde_json::Value, ToolError>> {
        Box::pin(async move {
            tokio::fs::write(ctx.workdir.join("partial.txt"), "saved").await?;
            ctx.cancel.cancel();
            Ok(json!({"output": "completed"}))
        })
    }
}

/// Writes its `path`, then waits for the other calls of the batch so that
/// all of them finish, and commit, together.
struct BatchedWrite(tokio::sync::Barrier);

impl Tool for BatchedWrite {
    fn name(&self) -> &str {
        "write"
    }
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: ToolName::new("write"),
            description: "write in a batch".into(),
            input_schema: json!({"type":"object"}),
            output_schema: None,
        }
    }
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: serde_json::Value,
    ) -> BoxFuture<'a, Result<serde_json::Value, ToolError>> {
        Box::pin(async move {
            let path = ctx.workdir.join(input["path"].as_str().unwrap());
            tokio::fs::write(path, input["content"].as_str().unwrap()).await?;
            self.0.wait().await;
            Ok(json!({"output": "written"}))
        })
    }
}

struct WriteThenWait {
    written: Notify,
}

impl Tool for WriteThenWait {
    fn name(&self) -> &str {
        "write"
    }
    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: ToolName::new("write"),
            description: "write and wait".into(),
            input_schema: json!({"type":"object"}),
            output_schema: None,
        }
    }
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        _: serde_json::Value,
    ) -> BoxFuture<'a, Result<serde_json::Value, ToolError>> {
        Box::pin(async move {
            tokio::fs::write(ctx.workdir.join("partial.txt"), "saved").await?;
            self.written.notify_one();
            std::future::pending().await
        })
    }
}

#[derive(Default)]
struct BindGate {
    entered: Notify,
    release: Notify,
    used: AtomicBool,
}

impl RuntimeCatalogRefresh for BindGate {
    fn refresh_if_changed<'a>(
        &'a self,
        _: &'a RuntimeRegistry,
    ) -> BoxFuture<'a, Result<bool, CoreError>> {
        Box::pin(async move {
            if !self.used.swap(true, Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(false)
        })
    }
}

#[derive(Clone, Default)]
struct StartingSidecar {
    entered: Arc<Notify>,
    release_cleanup: Arc<Notify>,
}

impl SidecarEnvironment for StartingSidecar {
    fn factory_for(
        &self,
        _: &TurnBinding,
        _: &str,
    ) -> Result<Option<Arc<dyn BoundSidecarFactory>>, CoreError> {
        Ok(Some(Arc::new(self.clone())))
    }
}

impl BoundSidecarFactory for StartingSidecar {
    fn start<'a>(
        &'a self,
        _: SidecarStart,
    ) -> BoxFuture<'a, Result<Box<dyn SidecarHandle>, CoreError>> {
        Box::pin(async move { Ok(Box::new(self.clone()) as Box<dyn SidecarHandle>) })
    }
}

impl SidecarHandle for StartingSidecar {
    fn ready<'a>(&'a mut self) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            self.entered.notify_one();
            std::future::pending().await
        })
    }
    fn shutdown<'a>(&'a mut self) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            self.release_cleanup.notified().await;
            Ok(())
        })
    }
}

struct FailingSidecar;

impl SidecarEnvironment for FailingSidecar {
    fn factory_for(
        &self,
        _: &TurnBinding,
        _: &str,
    ) -> Result<Option<Arc<dyn BoundSidecarFactory>>, CoreError> {
        Ok(Some(Arc::new(Self)))
    }
}

impl BoundSidecarFactory for FailingSidecar {
    fn start<'a>(
        &'a self,
        _: SidecarStart,
    ) -> BoxFuture<'a, Result<Box<dyn SidecarHandle>, CoreError>> {
        Box::pin(async { Err(CoreError::Invalid("sidecar failed to start".into())) })
    }
}

#[derive(Default)]
struct BoundaryHooks {
    bind_pause: Option<(Arc<Notify>, Arc<Notify>)>,
    after_calls: AtomicUsize,
}

impl hya_backend::engine::NativeHook for BoundaryHooks {
    fn id(&self) -> &str {
        "BoundaryHooks"
    }
    fn hook_points(&self) -> &[hya_backend::tool::host_runtime::HookPoint] {
        &[
            hya_backend::tool::host_runtime::HookPoint::SessionStart,
            hya_backend::tool::host_runtime::HookPoint::ToolExecuteAfter,
        ]
    }

    fn session_start<'a>(
        &'a self,
        _: hya_backend::engine::hooks::NativeSessionLifecycleInput,
    ) -> BoxFuture<'a, Result<(), hya_backend::tool::host_runtime::HostError>> {
        Box::pin(async move {
            if let Some((entered, release)) = &self.bind_pause {
                entered.notify_one();
                release.notified().await;
            }
            Ok(())
        })
    }
    fn tool_execute_after<'a>(
        &'a self,
        _: hya_backend::engine::hooks::NativeToolAfterInput,
    ) -> BoxFuture<
        'a,
        Result<
            hya_backend::engine::hooks::NativeToolAfterOutcome,
            hya_backend::tool::host_runtime::HostError,
        >,
    > {
        Box::pin(async move {
            self.after_calls.fetch_add(1, Ordering::SeqCst);
            Ok(
                hya_backend::engine::hooks::NativeToolAfterOutcome::Continue {
                    result: hya_backend::engine::hooks::NativeToolResult::Ok {
                        output: json!({"rewritten": true}),
                        time_ms: 0,
                    },
                },
            )
        })
    }
}

async fn scripted_engine_with_perm(
    provider: Arc<ScriptProvider>,
    tools: Arc<ToolRegistry>,
    perm: PermissionPlane,
) -> (Arc<SessionEngine>, AgentSpec) {
    let store = SessionStore::connect_memory().await.unwrap();
    let owner = OwnerRunId::new();
    store.claim_runtime_owner(owner).unwrap();
    let engine = Arc::new(
        SessionEngine::new(
            store,
            Arc::new(ProviderRouter::new().with(provider)),
            support::test_runtime(tools),
            perm,
            EventBus::default(),
        )
        .with_runtime_owner(owner),
    );
    let mut agent = support::agent_spec("hya-task", "hya/offline", "/tmp");
    agent.system_prompt = "x".into();
    (engine, agent)
}

async fn engine_with_script() -> (Arc<SessionEngine>, AgentSpec, Arc<ScriptProvider>) {
    let provider = Arc::new(ScriptProvider::default());
    let (perm, _rx) = PermissionPlane::new(PermissionPolicy::default());
    let (engine, agent) = scripted_engine_with_perm(
        provider.clone(),
        Arc::new(support::stand_in_registry()),
        perm,
    )
    .await;
    (engine, agent, provider)
}

fn next_engine(engine: &SessionEngine, provider: Arc<ScriptProvider>) -> SessionEngine {
    let (perm, _) = PermissionPlane::new(crate::common::bypass());
    SessionEngine::new(
        engine.store().clone(),
        Arc::new(ProviderRouter::new().with(provider)),
        support::builtin_test_runtime(),
        perm,
        EventBus::default(),
    )
    .with_runtime_owner(engine.runtime_owner())
}

async fn make_session(engine: &SessionEngine, parent: Option<SessionId>, agent: &str) -> SessionId {
    engine
        .create(CreateSession {
            parent,
            agent: AgentName::new(agent),
            model: ModelRef::new("hya/offline"),
            workdir: "/tmp".into(),
            project: None,
            kind: hya_native_v3_wire::domain::SessionKind::Project,
            additional_roots: Vec::new(),
        })
        .await
        .unwrap()
}

/// Run the turn that answers `prompt`, admitted before this turn's claim (as
/// a restore adopts the prompt a stopped process admitted).
async fn run_prompt(
    engine: &SessionEngine,
    session: SessionId,
    agent: &AgentSpec,
    prompt: MessageId,
) -> Result<FinishReason, CoreError> {
    let cancel = CancellationToken::new();
    let turn = engine
        .admit_turn(session, TurnStart::Always, &cancel, async {
            Ok::<_, CoreError>(Some(prompt))
        })
        .await?
        .unwrap();
    engine
        .run_admitted_turn(turn, agent, cancel, &[], None, None)
        .await
}

type Finishes = Vec<(FinishReason, Option<FinishCause>)>;

fn assistant_finishes(events: &[Envelope], session: SessionId) -> Vec<(MessageId, Finishes)> {
    let mut order = Vec::new();
    let mut finishes: HashMap<MessageId, Finishes> = HashMap::new();
    for env in events {
        match &env.event {
            Event::MessageStarted {
                session: s,
                message,
                role: Role::Assistant,
                ..
            } if *s == session => {
                order.push(*message);
                finishes.entry(*message).or_default();
            }
            Event::MessageFinished {
                session: s,
                message,
                role: Role::Assistant,
                finish,
                cause,
                ..
            } if *s == session => {
                finishes
                    .entry(*message)
                    .or_default()
                    .push((*finish, *cause));
            }
            _ => {}
        }
    }
    order
        .into_iter()
        .map(|m| (m, finishes.remove(&m).unwrap_or_default()))
        .collect()
}

async fn open_tool_parts(engine: &SessionEngine, session: SessionId) -> usize {
    engine
        .read_projection(session)
        .await
        .unwrap()
        .session
        .messages
        .iter()
        .flat_map(|m| &m.parts)
        .filter(|p| {
            matches!(
                p,
                PartProjection::Tool {
                    state: ToolPartState::Pending { .. } | ToolPartState::Running { .. },
                    ..
                }
            )
        })
        .count()
}

async fn restore_prompt_count(engine: &SessionEngine, session: SessionId) -> usize {
    engine
        .replay(session)
        .await
        .unwrap()
        .iter()
        .filter(|e| matches!(&e.event, Event::TextDelta { delta, .. } if delta.contains("Your previous turn was interrupted by a restart.")))
        .count()
}

async fn pending_prompt(engine: &SessionEngine, session: SessionId) -> String {
    engine
        .store()
        .take_restart_resume_with_suffix(session, engine.runtime_owner(), None)
        .await
        .unwrap()
        .unwrap()
        .1
        .into_iter()
        .find_map(|e| match e.event {
            Event::TextDelta { delta, .. } => Some(delta),
            _ => None,
        })
        .unwrap()
}

async fn stop_during_bind(
    engine: Arc<SessionEngine>,
    agent: AgentSpec,
    session: SessionId,
    prompt: MessageId,
    gate: Arc<BindGate>,
) {
    let turn = {
        let e = engine.clone();
        tokio::spawn(async move { run_prompt(&e, session, &agent, prompt).await })
    };
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    let stop = {
        let e = engine.clone();
        tokio::spawn(async move { e.stop_for_restart(Duration::from_secs(5)).await })
    };
    assert!(
        support::poll_until(Duration::from_secs(2), || async {
            engine.draining().is_some()
        })
        .await
    );
    gate.release.notify_one();
    assert!(stop.await.unwrap().unwrap().stragglers.is_empty());
    assert_eq!(turn.await.unwrap().unwrap(), FinishReason::Cancelled);
}

async fn stop_mid_turn(
    engine: Arc<SessionEngine>,
    agent: AgentSpec,
    session: SessionId,
    provider: &ScriptProvider,
) {
    let mut live = engine.bus().subscribe_stream();
    provider.script(session, Script::Hang);
    let turn = {
        let e = engine.clone();
        tokio::spawn(async move { e.run_turn(session, &agent, CancellationToken::new()).await })
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let env = live.recv().await.unwrap();
            if matches!(env.event, Event::ToolInputStart { session: target, .. } if target == session) {
                assert_eq!(env.seq.0, 0);
                break;
            }
        }
    }).await.unwrap();
    assert_eq!(open_tool_parts(&engine, session).await, 0);
    engine
        .stop_for_restart(Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(turn.await.unwrap().unwrap(), FinishReason::Cancelled);
    let log = engine.store().replay(session).await.unwrap();
    assert_eq!(
        log.iter()
            .filter(|env| matches!(env.event, Event::ToolInputStart { .. }))
            .count(),
        1
    );
}

fn tool_event_order(log: &[Envelope]) -> Vec<&Event> {
    log.iter()
        .map(|e| &e.event)
        .filter(|e| {
            matches!(
                e,
                Event::ToolInputStart { .. }
                    | Event::ToolCallRequested { .. }
                    | Event::StepFinished {
                        finish: FinishReason::ToolCalls,
                        ..
                    }
                    | Event::ToolResult { .. }
                    | Event::ToolError { .. }
            )
        })
        .collect()
}

async fn drain_refusal_without_admitted_prompt_and_finished_lease_skip_restore() {
    let (engine, agent, _) = engine_with_script().await;
    let empty = make_session(&engine, None, "hya-main").await;
    let answered = make_session(&engine, None, "hya-main").await;
    let unowned = make_session(&engine, None, "hya-main").await;
    engine
        .admit_user_prompt(unowned, "someone else's".into())
        .await
        .unwrap();
    engine
        .admit_user_prompt(answered, "done".into())
        .await
        .unwrap();
    engine
        .run_turn(answered, &agent, CancellationToken::new())
        .await
        .unwrap();
    let before = engine.replay(answered).await.unwrap();
    let unowned_before = engine.replay(unowned).await.unwrap();
    engine.begin_drain(FinishCause::Shutdown);
    for session in [empty, answered, unowned] {
        assert_eq!(
            engine
                .run_turn(session, &agent, CancellationToken::new())
                .await
                .unwrap(),
            FinishReason::Cancelled
        );
    }
    assert!(
        engine
            .read_projection(empty)
            .await
            .unwrap()
            .session
            .messages
            .is_empty()
    );
    assert_eq!(engine.replay(answered).await.unwrap(), before);
    assert_eq!(engine.replay(unowned).await.unwrap(), unowned_before);
    assert!(
        engine
            .store()
            .list_pending_resumes()
            .await
            .unwrap()
            .is_empty()
    );

    // Finished turn still holding its lease does not enqueue a restore on stop.
    let (engine, _, _) = engine_with_script().await;
    let session = make_session(&engine, None, "hya-main").await;
    let lease = engine.try_begin_turn(session).unwrap();
    let msg = MessageId::new();
    for event in [
        Event::MessageStarted {
            session,
            message: msg,
            role: Role::Assistant,
            agent: None,
            model: None,
        },
        Event::MessageFinished {
            session,
            message: msg,
            role: Role::Assistant,
            finish: FinishReason::Stop,
            tokens: None,
            cause: None,
        },
    ] {
        engine.store().append_event(session, &event).await.unwrap();
    }
    engine.stop_for_restart(Duration::ZERO).await.unwrap();
    drop(lease);
    assert!(
        engine
            .store()
            .list_pending_resumes()
            .await
            .unwrap()
            .is_empty()
    );
}

async fn restart_prestart_second_stop_crash_and_ordinary_discard() {
    // 1. Stop during pre-start binding restores turn once.
    let (engine, agent, provider) = engine_with_script().await;
    let session = make_session(&engine, None, "hya-main").await;
    let prompt = engine
        .admit_user_prompt(session, "work".into())
        .await
        .unwrap();
    let gate = Arc::new(BindGate::default());
    let gated = Arc::new(next_engine(&engine, provider.clone()).with_catalog_refresh(gate.clone()));
    stop_during_bind(gated.clone(), agent.clone(), session, prompt, gate).await;
    assert_eq!(gated.store().list_pending_resumes().await.unwrap().len(), 1);
    let next = next_engine(&gated, provider.clone());
    let restore = next.inject_restart_prompt(session).await.unwrap().unwrap();
    assert_eq!(
        run_prompt(&next, session, &agent, restore).await.unwrap(),
        FinishReason::Stop
    );
    assert_eq!(
        (
            restore_prompt_count(&next, session).await,
            provider.streams_for(session)
        ),
        (1, 1)
    );

    // 2. Second stop before restored assistant start is a new interruption.
    let (engine, agent, provider) = engine_with_script().await;
    let session = make_session(&engine, None, "hya-main").await;
    engine
        .admit_user_prompt(session, "work".into())
        .await
        .unwrap();
    stop_mid_turn(engine.clone(), agent.clone(), session, &provider).await;
    let gate = Arc::new(BindGate::default());
    let second =
        Arc::new(next_engine(&engine, provider.clone()).with_catalog_refresh(gate.clone()));
    let restore = second
        .inject_restart_prompt(session)
        .await
        .unwrap()
        .unwrap();
    stop_during_bind(second.clone(), agent.clone(), session, restore, gate).await;
    let third = next_engine(&second, provider);
    let restore2 = third.inject_restart_prompt(session).await.unwrap().unwrap();
    assert_eq!(
        run_prompt(&third, session, &agent, restore2).await.unwrap(),
        FinishReason::Stop
    );
    assert_eq!(restore_prompt_count(&third, session).await, 2);
    assert!(
        third
            .store()
            .list_pending_resumes()
            .await
            .unwrap()
            .is_empty()
    );

    // 3. Crash after injection reuses the injected prompt without injecting a second.
    let (engine, agent, provider) = engine_with_script().await;
    let session = make_session(&engine, None, "hya-main").await;
    engine
        .admit_user_prompt(session, "work".into())
        .await
        .unwrap();
    stop_mid_turn(engine.clone(), agent.clone(), session, &provider).await;
    let second = next_engine(&engine, provider.clone());
    let injected = second
        .inject_restart_prompt(session)
        .await
        .unwrap()
        .unwrap();
    drop(second);
    let third = next_engine(&engine, provider.clone());
    assert_eq!(
        third.inject_restart_prompt(session).await.unwrap(),
        Some(injected)
    );
    assert_eq!(restore_prompt_count(&third, session).await, 1);
    assert_eq!(
        run_prompt(&third, session, &agent, injected).await.unwrap(),
        FinishReason::Stop
    );
    assert!(
        third
            .store()
            .list_pending_resumes()
            .await
            .unwrap()
            .is_empty()
    );

    // 4. Ordinary turn discards an uninjected restore.
    let (engine, agent, provider) = engine_with_script().await;
    let session = make_session(&engine, None, "hya-main").await;
    engine
        .admit_user_prompt(session, "work".into())
        .await
        .unwrap();
    stop_mid_turn(engine.clone(), agent.clone(), session, &provider).await;
    let ordinary = next_engine(&engine, provider.clone());
    ordinary
        .admit_user_prompt(session, "continue directly".into())
        .await
        .unwrap();
    ordinary
        .run_turn(session, &agent, CancellationToken::new())
        .await
        .unwrap();
    assert!(
        ordinary
            .store()
            .list_pending_resumes()
            .await
            .unwrap()
            .is_empty()
    );
    let next = next_engine(&ordinary, provider);
    assert!(next.inject_restart_prompt(session).await.unwrap().is_none());
}

async fn restart_during_sidecar_shell_binding_queued_and_user_cancel_binding() {
    // 1. Restart during sidecar start (clean + zero-deadline straggler).
    for zero_deadline in [false, true] {
        let (engine, agent, provider) = engine_with_script().await;
        let session = make_session(&engine, None, "hya-main").await;
        let prompt = engine
            .admit_user_prompt(session, "work".into())
            .await
            .unwrap();
        let sidecar = Arc::new(StartingSidecar::default());
        if !zero_deadline {
            sidecar.release_cleanup.notify_one();
        }
        let engine = Arc::new(
            next_engine(&engine, provider.clone()).with_sidecar_environment(sidecar.clone()),
        );
        let turn = {
            let e = engine.clone();
            tokio::spawn(async move { run_prompt(&e, session, &agent, prompt).await })
        };
        tokio::time::timeout(Duration::from_secs(5), sidecar.entered.notified())
            .await
            .unwrap();
        let report = engine
            .stop_for_restart(if zero_deadline {
                Duration::ZERO
            } else {
                Duration::from_secs(5)
            })
            .await
            .unwrap();
        assert_eq!(report.stragglers.is_empty(), !zero_deadline);
        if zero_deadline {
            sidecar.release_cleanup.notify_one();
        }
        assert_eq!(turn.await.unwrap().unwrap(), FinishReason::Cancelled);
        let pending = engine.store().list_pending_resumes().await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            assistant_finishes(&engine.replay(session).await.unwrap(), session),
            vec![(
                pending[0].message,
                vec![(FinishReason::Cancelled, Some(FinishCause::Shutdown))]
            )]
        );
        assert_eq!(provider.streams_for(session), 0);
    }

    // 2. Restart during shell binding emits shutdown pair and restore.
    let (engine, agent, provider) = engine_with_script().await;
    let session = make_session(&engine, None, "hya-main").await;
    let gate = Arc::new(BindGate::default());
    let engine = Arc::new(next_engine(&engine, provider).with_catalog_refresh(gate.clone()));
    let turn = {
        let (e, a) = (engine.clone(), agent.clone());
        tokio::spawn(async move {
            support::user_bash(
                &e,
                session,
                &a,
                "echo unused".into(),
                CancellationToken::new(),
            )
            .await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    assert!(
        engine
            .stop_for_restart(Duration::from_secs(5))
            .await
            .unwrap()
            .stragglers
            .is_empty()
    );
    assert_eq!(turn.await.unwrap().unwrap().1, FinishReason::Cancelled);
    assert_eq!(
        engine.store().list_pending_resumes().await.unwrap().len(),
        1
    );

    // 3. User cancel during binding keeps UserCancel finish without queueing restore.
    let (engine, agent, provider) = engine_with_script().await;
    let session = make_session(&engine, None, "hya-main").await;
    let prompt = engine
        .admit_user_prompt(session, "work".into())
        .await
        .unwrap();
    let gate = Arc::new(BindGate::default());
    let engine = Arc::new(next_engine(&engine, provider).with_catalog_refresh(gate.clone()));
    let turn = {
        let (e, a) = (engine.clone(), agent.clone());
        tokio::spawn(async move { run_prompt(&e, session, &a, prompt).await })
    };
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    assert!(engine.cancel_turn(session, FinishCause::UserCancel));
    gate.release.notify_one();
    assert_eq!(turn.await.unwrap().unwrap(), FinishReason::Cancelled);
    assert_eq!(
        assistant_finishes(&engine.replay(session).await.unwrap(), session)[0].1,
        vec![(FinishReason::Cancelled, Some(FinishCause::UserCancel))]
    );
    assert!(
        engine
            .store()
            .list_pending_resumes()
            .await
            .unwrap()
            .is_empty()
    );

    // 4. A prompt whose claim is drained while queued behind an active lease
    // is never admitted, so nothing is interrupted.
    let (engine, _, _) = engine_with_script().await;
    let session = make_session(&engine, None, "hya-main").await;
    let lease = engine.try_begin_turn(session).unwrap();
    let cancel = CancellationToken::new();
    let admitted = engine.admit_turn(session, TurnStart::Always, &cancel, async {
        engine
            .admit_user_prompt(session, "work".into())
            .await
            .map(Some)
    });
    tokio::pin!(admitted);
    assert!(futures::poll!(&mut admitted).is_pending());
    engine.begin_drain(FinishCause::Shutdown);
    drop(lease);
    assert!(admitted.await.unwrap().is_none());
    assert!(
        engine
            .read_projection(session)
            .await
            .unwrap()
            .session
            .messages
            .is_empty()
    );
    assert!(
        engine
            .store()
            .list_pending_resumes()
            .await
            .unwrap()
            .is_empty()
    );
}

/// A caller cancel before the prompt's claim (a server run cancelled before
/// its task claims) keeps `user_cancel` when a drain starts during the
/// admission: the prompt closes as the user's stop and is not restored.
async fn a_cancel_before_the_claim_keeps_user_cause_when_a_drain_starts_during_admission() {
    let (engine, agent, _) = engine_with_script().await;
    let session = make_session(&engine, None, "hya-main").await;
    let cancel = CancellationToken::new();
    cancel.cancel();
    let turn = engine
        .admit_turn(session, TurnStart::IfIdle, &cancel, async {
            engine.begin_drain(FinishCause::Shutdown);
            engine
                .admit_user_prompt(session, "work".into())
                .await
                .map(Some)
        })
        .await
        .unwrap()
        .unwrap();
    let finish = engine
        .run_admitted_turn(turn, &agent, cancel, &[], None, None)
        .await
        .unwrap();
    assert_eq!(finish, FinishReason::Cancelled);
    let projection = engine.read_projection(session).await.unwrap();
    let last = projection.session.messages.last().unwrap();
    assert_eq!(
        (last.role, last.finish, last.cause),
        (
            Role::Assistant,
            Some(FinishReason::Cancelled),
            Some(FinishCause::UserCancel)
        )
    );
    assert!(
        engine
            .store()
            .list_pending_resumes()
            .await
            .unwrap()
            .is_empty()
    );
}

async fn stop_interrupts_a_running_tool_and_the_shell_skipping_after_hooks() {
    // 1. Stop interrupts a running tool without recording ToolResult.
    let provider = Arc::new(ScriptProvider::default());
    let tools = Arc::new(support::stand_in_registry());
    tools
        .register(Arc::new(GatedTool {
            release: Notify::new(),
        }))
        .unwrap();
    let (perm, _) = PermissionPlane::new(crate::common::bypass());
    let (engine, agent) = scripted_engine_with_perm(provider.clone(), tools, perm).await;
    let session = make_session(&engine, None, "hya-main").await;
    provider.script(session, Script::Tool);
    engine
        .admit_user_prompt(session, "run tool".into())
        .await
        .unwrap();
    let task = {
        let (e, a) = (engine.clone(), agent.clone());
        tokio::spawn(async move { e.run_turn(session, &a, CancellationToken::new()).await })
    };
    assert!(
        support::poll_until(Duration::from_secs(5), || async {
            open_tool_parts(&engine, session).await == 1
        })
        .await
    );
    engine
        .stop_for_restart(Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(task.await.unwrap().unwrap(), FinishReason::Cancelled);
    assert!(
        pending_prompt(&engine, session)
            .await
            .contains("gate_tool (call ")
    );
    assert!(
        !engine
            .replay(session)
            .await
            .unwrap()
            .iter()
            .any(|e| matches!(e.event, Event::ToolResult { .. }))
    );

    // 2. Shutdown IO error in direct shell skips after-hooks and queues shutdown restore.
    let shell = Arc::new(ShutdownErrorShell {
        entered: Notify::new(),
    });
    let tools = Arc::new(support::stand_in_registry());
    tools.remove("bash");
    tools.register(shell.clone()).unwrap();
    let (perm, _) = PermissionPlane::new(crate::common::bypass());
    let (engine, agent) =
        scripted_engine_with_perm(Arc::new(ScriptProvider::default()), tools, perm).await;
    let hooks = Arc::new(BoundaryHooks::default());
    let engine = Arc::new((*engine).clone().with_hooks(hooks.clone()));
    let session = make_session(&engine, None, "hya-main").await;
    let turn = {
        let (e, a) = (engine.clone(), agent.clone());
        tokio::spawn(async move {
            support::user_bash(&e, session, &a, "wait".into(), CancellationToken::new()).await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), shell.entered.notified())
        .await
        .unwrap();
    engine
        .stop_for_restart(Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(turn.await.unwrap().unwrap().1, FinishReason::Cancelled);
    assert_eq!(hooks.after_calls.load(Ordering::SeqCst), 0);
    assert!(
        pending_prompt(&engine, session)
            .await
            .contains("bash (call ")
    );
}

async fn cancel_preserves_partial_text_completed_results_and_written_file_changes() {
    // 1. Cancelling mid-stream flushes partial text and reasoning for every cause.
    for cause in [
        FinishCause::UserCancel,
        FinishCause::Shutdown,
        FinishCause::Other,
    ] {
        let (engine, agent, provider) = engine_with_script().await;
        let session = make_session(&engine, None, "hya-main").await;
        engine
            .admit_user_prompt(session, "answer".into())
            .await
            .unwrap();
        provider.script(session, Script::PartialText);
        let mut live = engine.bus().subscribe_stream();
        let turn = {
            let (e, a) = (engine.clone(), agent.clone());
            tokio::spawn(async move { e.run_turn(session, &a, CancellationToken::new()).await })
        };
        let observed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Event::TextDelta { delta, .. } = live.recv().await.unwrap().event {
                    break delta;
                }
            }
        })
        .await
        .unwrap();
        assert!(engine.cancel_turn(session, cause));
        assert_eq!(turn.await.unwrap().unwrap(), FinishReason::Cancelled);
        let replay = engine.replay(session).await.unwrap();
        assert!(
            replay
                .iter()
                .any(|e| matches!(&e.event, Event::TextReplace { text, .. } if text == &observed))
        );
        assert!(replay.iter().any(
            |e| matches!(&e.event, Event::ReasoningReplace { text, .. } if text == "thinking")
        ));
    }

    // 2. Completed tool & shell results survive simultaneous cancellation.
    for shell in [false, true] {
        let provider = Arc::new(ScriptProvider::default());
        let tools = Arc::new(support::stand_in_registry());
        let name = if shell { "bash" } else { "write" };
        tools.remove(name);
        tools.register(Arc::new(WriteAndCancel(name))).unwrap();
        let (perm, _) = PermissionPlane::new(crate::common::bypass());
        let (engine, mut agent) = scripted_engine_with_perm(provider.clone(), tools, perm).await;
        let dir = support::TestDir::new("completed-cancel");
        agent.workdir = dir.path().into();
        let session = support::create_root_session(
            &engine,
            agent.name.as_str(),
            agent.model.as_str(),
            dir.path(),
        )
        .await;
        provider.script(session, Script::Write);
        engine
            .admit_user_prompt(session, "write".into())
            .await
            .unwrap();
        let finish = if shell {
            support::user_bash(
                &engine,
                session,
                &agent,
                "write".into(),
                CancellationToken::new(),
            )
            .await
            .unwrap()
            .1
        } else {
            engine
                .run_turn(session, &agent, CancellationToken::new())
                .await
                .unwrap()
        };
        assert_eq!(finish, FinishReason::Cancelled);
        let events = engine.replay(session).await.unwrap();
        assert!(events.iter().any(|e| matches!(&e.event, Event::ToolResult { output, .. } if output["output"] == "completed")));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e.event, Event::ToolError { .. }))
        );
        assert_eq!(
            events
                .iter()
                .any(|e| matches!(e.event, Event::FilesChanged { .. })),
            !shell,
        );
    }

    // 3. Cancelled in-flight write tool records FilesChanged before MessageFinished.
    let provider = Arc::new(ScriptProvider::default());
    let tools = Arc::new(support::stand_in_registry());
    tools.remove("write");
    let tool = Arc::new(WriteThenWait {
        written: Notify::new(),
    });
    tools.register(tool.clone()).unwrap();
    let (perm, _) = PermissionPlane::new(crate::common::bypass());
    let (engine, mut agent) = scripted_engine_with_perm(provider.clone(), tools, perm).await;
    let dir = support::TestDir::new("cancel-written");
    agent.workdir = dir.path().to_path_buf();
    let session =
        support::create_root_session(&engine, "hya-main", "hya/offline", dir.path()).await;
    engine
        .admit_user_prompt(session, "write".into())
        .await
        .unwrap();
    provider.script(session, Script::Write);
    let turn = {
        let (e, a) = (engine.clone(), agent.clone());
        tokio::spawn(async move { e.run_turn(session, &a, CancellationToken::new()).await })
    };
    tokio::time::timeout(Duration::from_secs(5), tool.written.notified())
        .await
        .unwrap();
    engine.cancel_turn(session, FinishCause::UserCancel);
    assert_eq!(turn.await.unwrap().unwrap(), FinishReason::Cancelled);
    let replay = engine.replay(session).await.unwrap();
    assert!(matches!(
        tool_event_order(&replay).as_slice(),
        [Event::ToolInputStart { call, .. }, Event::ToolCallRequested { call: req, .. }, Event::StepFinished { .. }, Event::ToolError { call: res, message_text, value: Some(val), .. }]
            if call == req && call == res && message_text == "cancelled" && val["error"]["type"] == "cancelled"
    ));
    let files_pos = replay
        .iter()
        .position(|e| matches!(e.event, Event::FilesChanged { .. }))
        .unwrap();
    let finish_pos = replay
        .iter()
        .rposition(|e| matches!(e.event, Event::MessageFinished { .. }))
        .unwrap();
    assert!(files_pos < finish_pos);
}

/// A call of a batch whose file capture fails does not discard the results
/// and file changes of the calls that ran with it.
async fn a_failed_capture_keeps_the_results_of_the_other_calls_in_its_batch() {
    let provider = Arc::new(ScriptProvider::default());
    let tools = Arc::new(support::stand_in_registry());
    tools.remove("write");
    // Writes to distinct paths run concurrently, as the `write` bundle tool declares.
    let effects: hya_backend::tool::effects::EffectsFn = Arc::new(|input, wd| {
        use hya_backend::tool::effects::{EffectClass, Exclusivity, ToolCallEffects};
        ToolCallEffects::new(EffectClass::WorkspaceWrite, Exclusivity::Concurrent).with_path(
            wd,
            input["path"].as_str(),
            false,
            true,
        )
    });
    let write = Arc::new(BatchedWrite(tokio::sync::Barrier::new(3)));
    tools
        .register_resolved(
            hya_backend::tool::ResolvedTool::new(write, hya_backend::tool::ToolPermission::Tool)
                .with_effects(effects),
            &[],
            None,
        )
        .unwrap();
    let dir = support::TestDir::new("batch-capture-failure");
    let db = dir.path().join("sessions.db");
    let store = SessionStore::connect(db.to_str().unwrap()).await.unwrap();
    let owner = OwnerRunId::new();
    store.claim_runtime_owner(owner).unwrap();
    let (perm, _) = PermissionPlane::new(crate::common::bypass());
    let engine = SessionEngine::new(
        store,
        Arc::new(ProviderRouter::new().with(provider.clone())),
        support::test_runtime(tools),
        perm,
        EventBus::default(),
    )
    .with_runtime_owner(owner);
    let work = dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    std::fs::write(work.join("c.txt"), "old").unwrap();
    let mut agent = support::agent_spec("hya-task", "hya/offline", &work);
    agent.system_prompt = "x".into();
    let session = support::create_root_session(&engine, "hya-task", "hya/offline", &work).await;
    provider.script(session, Script::WriteThree);
    engine
        .admit_user_prompt(session, "write three".into())
        .await
        .unwrap();
    // Keeping the prior content of the overwritten `c.txt` now fails.
    use sqlx::Connection as _;
    let mut conn = sqlx::sqlite::SqliteConnection::connect(&format!("sqlite://{}", db.display()))
        .await
        .unwrap();
    sqlx::query("DROP TABLE file_blob")
        .execute(&mut conn)
        .await
        .unwrap();
    let res = tokio::time::timeout(
        Duration::from_secs(10),
        engine.run_turn(session, &agent, CancellationToken::new()),
    )
    .await
    .expect("the batch finishes");
    assert!(res.is_err(), "{res:?}");
    let events = engine.replay(session).await.unwrap();
    let results = events
        .iter()
        .filter(|e| matches!(e.event, Event::ToolResult { .. }))
        .count();
    assert_eq!(results, 2);
    let mut changed: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.event {
            Event::FilesChanged { files, .. } => Some(files.iter().map(|f| f.path.clone())),
            _ => None,
        })
        .flatten()
        .collect();
    changed.sort();
    assert_eq!(
        changed,
        ["a.txt", "b.txt"].map(|f| work.join(f).to_string_lossy().into_owned())
    );
}

async fn a_failed_only_call_flushes_its_permission_budget_and_finishes_the_turn() {
    use hya_backend::tool::permission::batch::{ApprovalScope, ScopedGrant};
    use sqlx::Connection as _;

    let provider = Arc::new(ScriptProvider::default());
    let (permission, _asks) = PermissionPlane::new(PermissionPolicy::default());
    let dir = support::TestDir::new("budgeted-capture-failure");
    let db = dir.path().join("sessions.db");
    let store = SessionStore::connect(db.to_str().unwrap()).await.unwrap();
    let owner = OwnerRunId::new();
    store.claim_runtime_owner(owner).unwrap();
    let engine = SessionEngine::new(
        store,
        Arc::new(ProviderRouter::new().with(provider.clone())),
        support::test_runtime(Arc::new(support::stand_in_registry())),
        permission,
        EventBus::default(),
    )
    .with_runtime_owner(owner);
    let mut approvals = engine.attach_step_approvals();
    let work = dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    std::fs::write(work.join("partial.txt"), "old").unwrap();
    let agent = support::agent_spec("hya-task", "hya/offline", &work);
    let session = support::create_root_session(&engine, "hya-task", "hya/offline", &work).await;
    provider.script(session, Script::Write);
    engine
        .admit_user_prompt(session, "write".into())
        .await
        .unwrap();

    // Saving the overwritten file's prior contents fails after the write runs.
    let mut conn = sqlx::sqlite::SqliteConnection::connect(&format!("sqlite://{}", db.display()))
        .await
        .unwrap();
    sqlx::query("DROP TABLE file_blob")
        .execute(&mut conn)
        .await
        .unwrap();
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            engine.run_turn(session, &agent, CancellationToken::new()),
            async {
                let batch = approvals.recv().await.expect("the write asks for approval");
                let [ask] = batch.asks.try_into().ok().expect("one approval request");
                // Match a session-scoped approval with a budget.
                engine
                    .issue_scoped_grant(
                        session,
                        ScopedGrant::new(ask.key, ApprovalScope::Session, Some(5), 0),
                        None,
                    )
                    .await
                    .unwrap()
                    .expect("the session grant is issued");
                ask.request
                    .reply
                    .send(hya_backend::tool::Decision::AllowAlways)
                    .unwrap();
                batch.published.send(()).unwrap();
            },
        )
    })
    .await
    .expect("the approved turn finishes");
    assert!(
        matches!(
            result,
            Err(CoreError::Store(StoreError::Sqlite(ref error)))
                if error.to_string().contains("no such table: file_blob")
        ),
        "{result:?}"
    );

    let events = engine.replay(session).await.unwrap();
    assert!(events.iter().any(|e| matches!(
        e.event,
        Event::PermissionGrantBudgetChanged { budget: 4, .. }
    )));
    assert!(matches!(
        tool_event_order(&events).as_slice(),
        [Event::ToolInputStart { call, .. }, Event::ToolCallRequested { call: req, .. }, Event::StepFinished { .. }, Event::ToolError { call: failed, value: Some(value), .. }]
            if call == req && call == failed && value["error"]["code"] == "TURN_FAILED" && value["error"]["type"] == "interrupted"
    ));
    assert!(events.iter().any(|e| matches!(
        e.event,
        Event::MessageFinished {
            role: Role::Assistant,
            finish: FinishReason::Error,
            ..
        }
    )));
}

async fn permission_pending_user_edit_snapshot_boundary() {
    for approve in [false, true] {
        let provider = Arc::new(ScriptProvider::default());
        let (permission, mut asks) = PermissionPlane::new(PermissionPolicy::default());
        let (engine, mut agent) = scripted_engine_with_perm(
            provider.clone(),
            Arc::new(support::stand_in_registry()),
            permission,
        )
        .await;
        let dir = support::TestDir::new("perm-edit-snap");
        agent.workdir = dir.path().into();
        tokio::fs::write(dir.path().join("partial.txt"), "before")
            .await
            .unwrap();
        let session = support::create_root_session(
            &engine,
            agent.name.as_str(),
            agent.model.as_str(),
            dir.path(),
        )
        .await;
        provider.script(session, Script::Write);
        engine
            .admit_user_prompt(session, "write".into())
            .await
            .unwrap();
        let turn = {
            let (e, a) = (engine.clone(), agent.clone());
            tokio::spawn(async move { e.run_turn(session, &a, CancellationToken::new()).await })
        };
        let ask = tokio::time::timeout(Duration::from_secs(5), asks.recv())
            .await
            .unwrap()
            .unwrap();
        let call = ask.call_id.unwrap();
        tokio::fs::write(dir.path().join("partial.txt"), "user edit")
            .await
            .unwrap();
        if approve {
            ask.reply
                .send(hya_backend::tool::Decision::AllowOnce)
                .unwrap();
        } else {
            assert!(engine.cancel_turn(session, FinishCause::UserCancel));
            drop(ask);
        }
        assert_eq!(
            turn.await.unwrap().unwrap(),
            if approve {
                FinishReason::Stop
            } else {
                FinishReason::Cancelled
            }
        );
        let events = engine.replay(session).await.unwrap();
        if approve {
            let before = events
                .iter()
                .find_map(|e| match &e.event {
                    Event::FilesChanged { files, .. } => Some(&files[0].before),
                    _ => None,
                })
                .unwrap();
            let hya_native_v3_wire::domain::FileState::Stored { hash, .. } = before else {
                panic!("{before:?}")
            };
            assert_eq!(
                engine
                    .store()
                    .file_blob(session, hash)
                    .await
                    .unwrap()
                    .unwrap(),
                b"user edit"
            );
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e.event, Event::ToolResult { call: c, .. } if c == call))
            );
        } else {
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e.event, Event::FilesChanged { .. }))
            );
            assert_eq!(
                tokio::fs::read_to_string(dir.path().join("partial.txt"))
                    .await
                    .unwrap(),
                "user edit"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Resident recovery & superseded claim fencing
// ---------------------------------------------------------------------------

async fn recovery_engine(store: SessionStore) -> SessionEngine {
    let (permission, _) = PermissionPlane::new(PermissionPolicy::default());
    SessionEngine::new(
        store,
        Arc::new(ProviderRouter::new()),
        support::builtin_test_runtime(),
        permission,
        EventBus::default(),
    )
}

/// Fence `session` for a new owner in the session-fence namespace.
async fn acquire_fence(store: &SessionStore, session: SessionId) -> ActorClaim {
    let owner = OwnerRunId::new();
    let claim = store
        .acquire_bundle_claim(
            hya_native_v3_wire::domain::SESSION_FENCE_CLAIMS,
            &session.to_string(),
            &owner.as_uuid().to_string(),
            None,
            None,
        )
        .await
        .unwrap();
    ActorClaim {
        actor_id: session,
        epoch: ActorEpoch::from_storage(claim.epoch),
        owner_run_id: owner,
    }
}

/// Take `session`'s fence over for `owner`, the runtime owner of `store`.
async fn take_over_fence(
    store: &SessionStore,
    session: SessionId,
    owner: OwnerRunId,
) -> ActorClaim {
    let (claim, _) = store
        .takeover_bundle_claim(
            hya_native_v3_wire::domain::SESSION_FENCE_CLAIMS,
            &session.to_string(),
            &owner.as_uuid().to_string(),
            owner,
            None,
            None,
        )
        .await
        .unwrap();
    ActorClaim {
        actor_id: session,
        epoch: ActorEpoch::from_storage(claim.epoch),
        owner_run_id: owner,
    }
}

/// Spawn a fenced member turn that answers a prompt admitted on a child
/// session, with `sidecar` as the engine's sidecar environment.
async fn spawn_fenced_turn(
    sidecar: Arc<dyn SidecarEnvironment>,
) -> (
    Arc<SessionEngine>,
    SessionId,
    tokio::task::JoinHandle<Result<DrivenTurnEnd, CoreError>>,
) {
    let (engine, agent, provider) = engine_with_script().await;
    let root = make_session(&engine, None, "hya-main").await;
    let child = make_session(&engine, Some(root), "hya-task").await;
    let claim = acquire_fence(engine.store(), child).await;
    let engine = Arc::new(next_engine(&engine, provider).with_sidecar_environment(sidecar));
    let binding = engine
        .bind_session_runtime(root, Path::new("/tmp"))
        .await
        .unwrap();
    let agents = engine
        .agent_roster_for_binding(&binding, "hya-task")
        .unwrap();
    let resources = engine
        .agent_resource_policy_for_binding(&binding, "hya-task")
        .unwrap();
    let prompt = engine
        .admit_user_prompt_with_binding(Some(&claim), child, "work".into(), &binding, "hya-task")
        .await
        .unwrap();
    let e = Arc::clone(&engine);
    let turn = tokio::spawn(async move {
        let turn = DrivenTurn {
            agent,
            binding,
            resolved: Some((agents, resources)),
            claim: Some(claim),
            guidance: None,
            route: None,
            lease: None,
            admitted_prompt: Some(prompt),
        };
        e.run_driven_turn(
            child,
            turn,
            &FencedSidecars::default(),
            CancellationToken::new(),
        )
        .await
    });
    (engine, child, turn)
}

/// A fenced turn whose sidecar fails to start still answers its admitted
/// prompt: the answer finishes with the error.
async fn a_fenced_turn_whose_sidecar_fails_to_start_answers_its_prompt() {
    let (engine, child, turn) = spawn_fenced_turn(Arc::new(FailingSidecar)).await;
    assert!(matches!(turn.await.unwrap(), Err(CoreError::Invalid(_))));
    let projection = engine.read_projection(child).await.unwrap();
    let roles: Vec<_> = projection.session.messages.iter().map(|m| m.role).collect();
    assert_eq!(roles, [Role::User, Role::Assistant]);
    let answer = projection.session.messages.last().unwrap();
    assert_eq!(answer.finish, Some(FinishReason::Error));
    assert!(engine.replay(child).await.unwrap().iter().any(|e| matches!(
        e.event,
        Event::Error { failed_message: Some(m), .. } if m == answer.id
    )));
}

/// A user stop while a fenced turn's sidecar is still starting aborts the
/// start and closes the prompt's answer as the user's stop.
async fn a_user_stop_aborts_a_fenced_turn_whose_sidecar_is_starting() {
    let sidecar = Arc::new(StartingSidecar::default());
    sidecar.release_cleanup.notify_one();
    let (engine, child, turn) = spawn_fenced_turn(sidecar.clone()).await;
    tokio::time::timeout(Duration::from_secs(5), sidecar.entered.notified())
        .await
        .unwrap();
    assert!(engine.cancel_user_turn(child));
    let end = tokio::time::timeout(Duration::from_secs(5), turn)
        .await
        .expect("the stop aborts the sidecar start")
        .unwrap();
    assert!(matches!(end, Err(CoreError::Cancelled)), "{end:?}");
    let answer = engine
        .read_projection(child)
        .await
        .unwrap()
        .session
        .messages
        .last()
        .cloned()
        .unwrap();
    assert_eq!(
        (answer.role, answer.finish, answer.cause),
        (
            Role::Assistant,
            Some(FinishReason::Cancelled),
            Some(FinishCause::UserCancel)
        )
    );
}

async fn stale_claim_fences_tool_and_child_mutations() {
    let store = SessionStore::connect_memory().await.unwrap();
    let owner = OwnerRunId::new();
    store.claim_runtime_owner(owner).unwrap();
    let engine = recovery_engine(store.clone()).await;
    let root = SessionId::new();
    let old_binding = engine.runtime_registry().bind_turn(Path::new(".")).unwrap();
    let old_claim = acquire_fence(&store, root).await;
    let recovered = take_over_fence(&store, root, owner).await;

    for stale_event in [
        Event::ToolResult {
            session: root,
            message: MessageId::new(),
            part: PartId::new(),
            call: ToolCallId::new(),
            output: json!({"stale": true}),
            time_ms: 1,
            authorization: None,
        },
        Event::Extension {
            session: root,
            bundle: "t/bundle".into(),
            kind: "late".into(),
            payload: json!({}),
        },
    ] {
        assert!(matches!(
            engine.emit_for_actor(Some(&old_claim), root, stale_event).await,
            Err(CoreError::Store(StoreError::StaleBundleClaim { claim_key, .. })) if claim_key == root.to_string()
        ));
    }
    assert!(
        store.replay(root).await.unwrap().is_empty() && old_binding.resolve_tool("read").is_some()
    );
    engine
        .emit_for_actor(
            Some(&recovered),
            root,
            Event::ToolResult {
                session: root,
                message: MessageId::new(),
                part: PartId::new(),
                call: ToolCallId::new(),
                output: json!({"current": true}),
                time_ms: 1,
                authorization: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(store.replay(root).await.unwrap().len(), 1);
}

async fn superseded_stream_fences_text_reasoning_usage_and_tool_boundaries() {
    #[derive(Clone, Copy)]
    enum Boundary {
        Text,
        Reasoning,
        Usage,
        Tool,
    }

    struct Controlled {
        receiver: Mutex<Option<mpsc::UnboundedReceiver<Result<Event, ProviderError>>>>,
        entered: Notify,
    }
    #[async_trait]
    impl Provider for Controlled {
        fn id(&self) -> &str {
            "hya"
        }
        fn capabilities(&self, model: &ModelRef) -> Option<Capabilities> {
            DevProvider::new().capabilities(model)
        }
        async fn stream(
            &self,
            _: CompletionRequest,
            _: SessionId,
            _: MessageId,
        ) -> Result<EventStream, ProviderError> {
            let rx = self.receiver.lock().unwrap().take().unwrap();
            self.entered.notify_one();
            Ok(Box::pin(stream::unfold(rx, |mut rx| async {
                rx.recv().await.map(|e| (e, rx))
            })))
        }
    }
    struct CountedTool(Arc<AtomicUsize>);
    impl Tool for CountedTool {
        fn name(&self) -> &str {
            "bash"
        }
        fn schema(&self) -> ToolSchema {
            ToolSchema {
                name: "bash".into(),
                description: "count".into(),
                input_schema: json!({"type":"object"}),
                output_schema: None,
            }
        }
        fn execute<'a>(
            &'a self,
            _: &'a ToolCtx,
            _: serde_json::Value,
        ) -> BoxFuture<'a, Result<serde_json::Value, ToolError>> {
            Box::pin(async move {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(json!({}))
            })
        }
    }

    for boundary in [
        Boundary::Text,
        Boundary::Reasoning,
        Boundary::Usage,
        Boundary::Tool,
    ] {
        let dispatches = Arc::new(AtomicUsize::new(0));
        let tools = support::stand_in_registry();
        tools.remove("bash");
        tools
            .register_with_permission(
                Arc::new(CountedTool(dispatches.clone())),
                hya_backend::tool::ToolPermission::ReadOnly,
            )
            .unwrap();
        let dir = support::TestDir::new("superseded-boundary");
        let path = dir.path().join("sessions.db");
        let store = SessionStore::connect(path.to_str().unwrap()).await.unwrap();
        let other = SessionStore::connect(path.to_str().unwrap()).await.unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let provider = Arc::new(Controlled {
            receiver: Mutex::new(Some(rx)),
            entered: Notify::new(),
        });
        let (perm, _) = PermissionPlane::new(crate::common::bypass());
        let engine = Arc::new(SessionEngine::new(
            store.clone(),
            Arc::new(ProviderRouter::new().with(provider.clone())),
            support::test_runtime(Arc::new(tools)),
            perm,
            EventBus::default(),
        ));
        let agent = AgentSpec {
            name: "hya-task".into(),
            model: "hya/offline".into(),
            workdir: PathBuf::from("/tmp"),
            system_prompt: "t".into(),
            reasoning: None,
        };
        let root = make_session(&engine, None, "hya-main").await;
        let child = make_session(&engine, Some(root), "hya-task").await;
        let claim = acquire_fence(&store, child).await;
        let mut live = engine.bus().subscribe_stream();
        let binding = engine
            .bind_session_runtime(root, Path::new("/tmp"))
            .await
            .unwrap();
        let agents = engine
            .agent_roster_for_binding(&binding, "hya-task")
            .unwrap();
        let resources = engine
            .agent_resource_policy_for_binding(&binding, "hya-task")
            .unwrap();
        let prompt = engine
            .admit_user_prompt_with_binding(
                Some(&claim),
                child,
                "stream".into(),
                &binding,
                "hya-task",
            )
            .await
            .unwrap();
        let turn = {
            let engine = Arc::clone(&engine);
            tokio::spawn(async move {
                engine
                    .run_driven_turn(
                        child,
                        DrivenTurn {
                            agent,
                            binding,
                            resolved: Some((agents, resources)),
                            claim: Some(claim),
                            guidance: None,
                            route: None,
                            lease: None,
                            admitted_prompt: Some(prompt),
                        },
                        &FencedSidecars::default(),
                        CancellationToken::new(),
                    )
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(5), provider.entered.notified())
            .await
            .unwrap();
        let message = engine
            .read_projection(child)
            .await
            .unwrap()
            .session
            .messages
            .last()
            .unwrap()
            .id;
        let part = PartId::new();
        let reasoning = matches!(boundary, Boundary::Reasoning);
        tx.send(Ok(if reasoning {
            Event::ReasoningStart {
                session: child,
                message,
                part,
                reason: None,
            }
        } else {
            Event::TextStart {
                session: child,
                message,
                part,
            }
        }))
        .unwrap();
        tx.send(Ok(if reasoning {
            Event::ReasoningDelta {
                session: child,
                message,
                part,
                delta: "buffered".into(),
            }
        } else {
            Event::TextDelta {
                session: child,
                message,
                part,
                delta: "buffered".into(),
            }
        }))
        .unwrap();
        let complete_before = matches!(boundary, Boundary::Usage | Boundary::Tool);
        if complete_before {
            tx.send(Ok(Event::TextEnd {
                session: child,
                message,
                part,
            }))
            .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let ev = live.recv().await.unwrap().event;
                let ready = if complete_before {
                    matches!(ev, Event::TextEnd { session, .. } if session == child)
                } else if reasoning {
                    matches!(ev, Event::ReasoningDelta { session, delta, .. } if session == child && delta == "buffered")
                } else {
                    matches!(ev, Event::TextDelta { session, delta, .. } if session == child && delta == "buffered")
                };
                if ready { break; }
            }
        }).await.unwrap();
        let owner = OwnerRunId::new();
        other.claim_runtime_owner(owner).unwrap();
        take_over_fence(&other, child, owner).await;
        let (before_child, before_root) = (
            store.replay(child).await.unwrap(),
            store.replay(root).await.unwrap(),
        );
        let _ = tx.send(Ok(match boundary {
            Boundary::Text => Event::TextEnd {
                session: child,
                message,
                part,
            },
            Boundary::Reasoning => Event::ReasoningEnd {
                session: child,
                message,
                part,
                provider_data: Some(json!({"opaque": true})),
            },
            Boundary::Usage => Event::MessageFinished {
                session: child,
                message,
                role: Role::Assistant,
                finish: FinishReason::Stop,
                cause: None,
                tokens: Some(hya_native_v3_wire::domain::TokenUsage {
                    input: 11,
                    output: 7,
                    ..Default::default()
                }),
            },
            Boundary::Tool => Event::ToolCallRequested {
                session: child,
                message,
                part,
                call: ToolCallId::new(),
                name: "bash".into(),
                input: json!({"command": "count"}),
                provider_data: None,
            },
        }));
        drop(tx);
        // The superseded writer's turn ends without another append.
        let _ = tokio::time::timeout(Duration::from_secs(5), turn)
            .await
            .unwrap();
        let (after_child, after_root) = (
            store.replay(child).await.unwrap(),
            store.replay(root).await.unwrap(),
        );
        assert_eq!(dispatches.load(Ordering::SeqCst), 0);
        assert_eq!((after_child, after_root), (before_child, before_root));
    }
}

/// Holds work of its own on every `turn.stop`, like a bundle with a member
/// that owes a turn.
struct HoldingStop;

impl hya_backend::tool::host_runtime::NativeHook for HoldingStop {
    fn id(&self) -> &str {
        "holding-stop"
    }
    fn hook_points(&self) -> &[hya_backend::tool::host_runtime::HookPoint] {
        &[hya_backend::tool::host_runtime::HookPoint::TurnStop]
    }
    fn turn_stop<'a>(
        &'a self,
        _input: hya_backend::tool::host_runtime::NativeTurnStopInput,
    ) -> BoxFuture<'a, Result<bool, hya_backend::tool::host_runtime::HostError>> {
        Box::pin(async move { Ok(true) })
    }
}

/// A stop that only held a hook's own work still took effect.
async fn a_stop_that_held_only_hook_work_reports_it_took_effect() {
    let (engine, _agent, _provider) = engine_with_script().await;
    let session = make_session(&engine, None, "hya-task").await;
    assert!(
        !engine.stop_user_turn(session).await,
        "nothing ran and nothing was held"
    );
    let engine = Arc::unwrap_or_clone(engine).with_hooks(Arc::new(HoldingStop));
    assert!(engine.stop_user_turn(session).await);
}

// Consolidated scenario suites.
#[tokio::test]
async fn turn_end_and_recovery_suite_1() {
    drain_refusal_without_admitted_prompt_and_finished_lease_skip_restore().await;
    restart_prestart_second_stop_crash_and_ordinary_discard().await;
    restart_during_sidecar_shell_binding_queued_and_user_cancel_binding().await;
    a_cancel_before_the_claim_keeps_user_cause_when_a_drain_starts_during_admission().await;
}

#[tokio::test]
async fn turn_end_and_recovery_suite_2() {
    stop_interrupts_a_running_tool_and_the_shell_skipping_after_hooks().await;
    cancel_preserves_partial_text_completed_results_and_written_file_changes().await;
    permission_pending_user_edit_snapshot_boundary().await;
    stale_claim_fences_tool_and_child_mutations().await;
}

#[tokio::test]
async fn turn_end_and_recovery_suite_3() {
    superseded_stream_fences_text_reasoning_usage_and_tool_boundaries().await;
    a_stop_that_held_only_hook_work_reports_it_took_effect().await;
}

#[tokio::test]
async fn turn_end_and_recovery_suite_4() {
    a_fenced_turn_whose_sidecar_fails_to_start_answers_its_prompt().await;
    a_user_stop_aborts_a_fenced_turn_whose_sidecar_is_starting().await;
    a_failed_capture_keeps_the_results_of_the_other_calls_in_its_batch().await;
    a_failed_only_call_flushes_its_permission_budget_and_finishes_the_turn().await;
}
