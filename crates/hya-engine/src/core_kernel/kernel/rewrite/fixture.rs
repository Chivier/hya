//! Test transcripts and rewrite plans shared by the pure kernel and the session tests.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use super::*;
use crate::tool::rewrite::{ModelHost, SessionLog, Summary, Transcript};
use futures::future::BoxFuture;
use hya_domain::domain::context::ReasoningReplayPolicy;
use hya_domain::domain::{
    AgentName, EventSeq, ModelRef, PartId, TodoItem, TodoStatus, ToolCallId, ToolName,
};
use serde_json::json;
use std::path::Path;
use std::sync::Mutex;

pub(crate) fn model_window(max_context: u32, usage_reporting: bool) -> ModelWindow {
    ModelWindow {
        max_context,
        usage_reporting,
        reasoning_replay: ReasoningReplayPolicy::None,
        sends_tool_images: false,
    }
}

pub(crate) fn context<'a>(
    session: SessionId,
    message: MessageId,
    model: &'a ModelRef,
    projection: &'a Projection,
    log: &'a dyn SessionLog,
    transcript: &'a dyn Transcript,
) -> RewriteCtx<'a> {
    RewriteCtx {
        session,
        message,
        model,
        projection,
        log,
        transcript,
        token_accounting: TokenAccountingMode::Estimate,
        workdir: Path::new("/w"),
        pressure: None,
        window: None,
        overhead_tokens: 0,
        hooks: None,
        models: None,
        todo_offered: false,
    }
}

pub(crate) struct MemLog(pub(crate) Mutex<Projection>);
impl MemLog {
    pub(crate) fn push_user(&self, session: SessionId, text: String) {
        let (message, part) = (MessageId::new(), PartId::new());
        self.push(crate::events::started(session, message, Role::User));
        self.push(crate::events::text_start(session, message, part));
        self.push(crate::events::text_delta(session, message, part, text));
    }

    pub(crate) fn push(&self, event: Event) {
        let mut p = self.0.lock().unwrap();
        let seq = EventSeq(p.last_seq + 1);
        p.apply(&crate::events::envelope(seq, 1, event));
    }
    pub(crate) fn snap(&self) -> Projection {
        self.0.lock().unwrap().clone()
    }
}
impl SessionLog for MemLog {
    fn projection<'a>(&'a self, _: SessionId) -> BoxFuture<'a, Result<Arc<Projection>, ToolError>> {
        Box::pin(async move { Ok(Arc::new(self.snap())) })
    }
    fn append<'a>(
        &'a self,
        _: SessionId,
        events: Vec<Event>,
    ) -> BoxFuture<'a, Result<(), ToolError>> {
        Box::pin(async move {
            for e in events {
                self.push(e);
            }
            Ok(())
        })
    }
}
pub(crate) struct MemTranscript(pub(crate) ModelRef);
impl Transcript for MemTranscript {
    fn messages<'a>(&'a self, p: &'a Projection) -> BoxFuture<'a, Result<Vec<Message>, ToolError>> {
        Box::pin(async move {
            Ok(super::super::request::projection_to_messages(
                &AgentName::new(super::super::AGENT),
                p,
                &self.0,
                &Default::default(),
            ))
        })
    }
}
pub(crate) struct FakeSummarizer(pub(crate) Option<String>);
impl ModelHost for FakeSummarizer {
    fn compact_window<'a>(
        &'a self,
        _: &'a ModelRef,
        _: &'a [Message],
    ) -> BoxFuture<'a, Result<Option<String>, ToolError>> {
        Box::pin(async move { Ok(self.0.clone()) })
    }
    fn summarize_window<'a>(
        &'a self,
        _: &'a ModelRef,
        _: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, Result<Summary, ToolError>> {
        Box::pin(async move { Ok((self.0.clone(), None)) })
    }
}
pub(crate) fn seed_two_turns(session: SessionId, log: &MemLog) -> (MessageId, MessageId) {
    seed_two_turns_with(session, |event| log.push(event))
}

pub(crate) fn seed_two_turns_with(
    session: SessionId,
    mut push: impl FnMut(Event),
) -> (MessageId, MessageId) {
    let (u1, p1) = (MessageId::new(), PartId::new());
    push(crate::events::started(session, u1, Role::User));
    push(crate::events::text_start(session, u1, p1));
    push(crate::events::text_delta(
        session,
        u1,
        p1,
        "first request ".repeat(80),
    ));
    let (a1, rp) = (MessageId::new(), PartId::new());
    push(crate::events::started(session, a1, Role::Assistant));
    push(Event::ToolCallRequested {
        session,
        message: a1,
        part: rp,
        call: ToolCallId::new(),
        name: ToolName::new("read"),
        input: json!({"path": "src/a.rs"}),
        provider_data: None,
    });
    push(Event::ToolResult {
        session,
        message: a1,
        part: rp,
        call: ToolCallId::new(),
        output: json!("ok"),
        time_ms: 1,
        authorization: None,
    });
    let (u2, p2) = (MessageId::new(), PartId::new());
    push(crate::events::started(session, u2, Role::User));
    push(crate::events::text_start(session, u2, p2));
    push(crate::events::text_delta(
        session,
        u2,
        p2,
        "second request".into(),
    ));
    let a2 = MessageId::new();
    push(crate::events::started(session, a2, Role::Assistant));
    push(Event::TodosUpdated {
        session,
        todos: vec![TodoItem {
            id: "1".into(),
            content: "ship".into(),
            status: TodoStatus::Pending,
        }],
    });
    (u1, a2)
}

pub(crate) struct NativeRewriter;
impl Rewriter for NativeRewriter {
    fn before_round<'a>(&'a self, cx: RewriteCtx<'a>) -> BoxFuture<'a, Result<bool, ToolError>> {
        self.rewrite_now(cx)
    }

    fn rewrite_now<'a>(&'a self, cx: RewriteCtx<'a>) -> BoxFuture<'a, Result<bool, ToolError>> {
        Box::pin(async move {
            assert!(cx.hooks.is_none());
            let messages = cx.transcript.messages(cx.projection).await?;
            let summary = cx
                .models
                .unwrap()
                .compact_window(cx.model, &messages)
                .await?;
            let plan = plan_rewrite(cx.projection, cx.message, Initiator::Harness, true)
                .unwrap()
                .unwrap();
            let (mut events, _, _) = build_events(
                cx.session,
                Initiator::Harness,
                cx.pressure,
                &plan,
                summary.as_deref().map(|text| (false, text)),
                None,
            );
            for event in &mut events {
                if let Event::ContextCompacted { strategy, .. } = event {
                    *strategy = CompactionStrategy::Native;
                }
            }
            cx.log.append(cx.session, events).await?;
            Ok(true)
        })
    }
}

pub(crate) fn summary(marker: &MessageProjection) -> Option<String> {
    extract_prior_summary(marker)
}
pub(crate) async fn pressure(ctx: &RewriteCtx<'_>) -> Pressure {
    measure(ctx, ctx.projection, false, None)
        .await
        .unwrap()
        .unwrap()
}
pub(crate) fn recorded_usage(projection: &Projection) -> Option<u64> {
    recorded_pressure(projection, Some(10_000)).map(|p| p.used)
}
pub(crate) fn compact_events(
    projection: &Projection,
    session: SessionId,
    message: MessageId,
) -> Vec<Event> {
    rewrite_events(projection, session, message, Initiator::Model, None)
        .unwrap()
        .unwrap()
        .0
}
