mod emit;
pub mod file_snapshot;
mod file_stamp;
pub mod prompt;
mod recovery;
pub mod request;
#[cfg(test)]
pub(crate) use rewrite::fixture as rewrite_fixture;
mod rewrite;
pub mod round;
pub mod round_retry;
pub mod tools;
mod transcript;
mod workspace;

use crate::{
    core_kernel::error::CoreError,
    provider::{CompletionRequest, ModelRouting, invalid_tool_arguments, router::BatchEventStream},
    storage::WorkspaceStorage,
    tool::{ToolError, rewrite::SessionLog},
};
use futures::future::BoxFuture;
use hya_domain::domain::tool_error::{FailureKind, ToolFailure};
use hya_domain::domain::{
    Event as E, FinishReason as FR, Message, MessageId, ModelRef, PartProjection, Projection,
    SessionId, TokenUsage, ToolCallId,
    context::{
        REASONING_DEADLINE_NOTICE_PREFIX, ReasoningReplayPolicy, ToolImageReplay,
        current_turn_start, render_todos,
    },
    event::ViewRef,
};
use rewrite::Initiator;
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
pub use transcript::{
    AGENT, COMPLETION_CHECK, EMPTY_TURN_NOTICES, View, is_completion_check, is_empty_turn_notice,
};
pub(crate) use transcript::{empty_turn_notice, format_reasoning_excerpt};
pub use {
    rewrite::{before_round, before_round_cached, rewrite_now},
    round::{CompleteText, DeadlineCut, Failure, Round, ToolCall},
    workspace::{ToolFileCheckpoint, WorkspaceWatches},
};
const REASONING_DROPPED_NOTICE: &str = "[hya] Reasoning replay notice: earlier private reasoning may not be carried into later steps. Keep key conclusions, decisions, and evidence needed to resume in brief visible text alongside your tool calls or in the todo list.";
const fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}
const MIN: Duration = secs(60);
pub const ROUND_RETRY_WAITS: [Duration; 8] =
    [secs(5), secs(10), secs(20), secs(40), MIN, MIN, MIN, MIN];
type Res<'a, T = ()> = BoxFuture<'a, Result<T, CoreError>>;
pub fn empty_turn_events(
    session: SessionId,
    parts: &[PartProjection],
    tokens: Option<u64>,
) -> Vec<E> {
    let thoughts: Vec<_> = parts
        .iter()
        .filter_map(|p| match p {
            PartProjection::Reasoning { text, .. } if !text.trim().is_empty() => Some(text.trim()),
            _ => None,
        })
        .collect();
    let mut notice = empty_turn_notice(tokens);
    if !thoughts.is_empty() {
        notice.push_str("\n\nWhere your previous thinking left off:\n");
        notice.push_str(&format_reasoning_excerpt(&thoughts.join("\n\n")));
    }
    round::system_message_events(session, MessageId::new(), notice)
}
fn deadline_cut_notice(cut: &DeadlineCut, stage: Option<String>) -> String {
    let mut n = format!(
        "{REASONING_DEADLINE_NOTICE_PREFIX} the run reached a deadline stage while your last step was still thinking, before any answer or tool call, so that step was stopped. Continue from the available evidence within the remaining time, with the next tool call or your final answer."
    );
    if let Some(s) = stage {
        n.push_str("\n\n");
        n.push_str(&s);
    }
    if !cut.reasoning.trim().is_empty() {
        n.push_str("\n\nWhere your thinking stopped:\n");
        n.push_str(&format_reasoning_excerpt(cut.reasoning.trim()));
    }
    n
}
struct PrevRound {
    model: ModelRef,
    marker: Option<MessageId>,
    evicted: usize,
    img: bool,
    transient: bool,
    usage: Option<TokenUsage>,
}
impl PrevRound {
    fn dropped(&self, next: &Self, replayed: bool) -> Option<(TokenUsage, TokenUsage)> {
        let (p, c) = (self.usage?, next.usage?);
        (replayed
            && self.model == next.model
            && self.marker == next.marker
            && self.evicted == next.evicted
            && !(self.img || next.img || self.transient || next.transient)
            && !p.reasoning_unknown
            && p.prompt() > 0
            && p.reasoning >= 1_000
            && c.prompt() > 0
            && c.prompt() < p.prompt().saturating_add(p.reasoning / 2))
        .then_some((p, c))
    }
}
pub use emit::Emit;
pub trait ToolGate: Send {
    fn begin_step(&mut self, _step: u32, _mixed_order: Option<Vec<ToolCallId>>) {}
    fn halt_step(&self) -> bool {
        false
    }
    fn end_step<'a>(&'a mut self) -> Res<'a> {
        Box::pin(async { Ok(()) })
    }
    fn execute_step<'a>(
        &'a mut self,
        calls: Vec<ToolCall>,
        before: Vec<E>,
        last_batch: bool,
    ) -> Res<'a>;
}
pub trait Harness: ToolGate {
    fn offered_tools(&self) -> &[hya_domain::domain::ToolSchema] {
        &[]
    }
    fn before_round<'a>(&'a mut self, projection: &'a Projection) -> Res<'a, bool>;
    fn request<'a, 'b>(&'a mut self, view: &'a View<'b>) -> Res<'a, CompletionRequest>;
    fn open<'a>(
        &'a mut self,
        request: &'a mut CompletionRequest,
    ) -> Res<'a, Option<(BatchEventStream, ModelRef)>>;
    fn request_sha256(&mut self, request: &CompletionRequest) -> Result<String, CoreError>;
    fn reclaim_request(&mut self, request: CompletionRequest);
    fn failed<'a>(&'a mut self, failure: &'a Failure) -> Res<'a, bool>;
    fn collected<'a>(&'a mut self, round: &'a Round) -> Res<'a>;
    fn before_end<'a>(&'a mut self) -> Res<'a, bool>;
    fn done(&self) -> bool;
    fn served_price(&mut self, _model: &ModelRef) -> Option<crate::provider::ModelCost> {
        None
    }
    fn served_route(&self, model: &ModelRef) -> Option<(ReasoningReplayPolicy, bool)>;
    fn deadline_delivery_tool(&self) -> Result<Option<&str>, CoreError>;
    fn compact_max_context(&self) -> u32;
    /// Token cancelled when a new user input arrives while this segment is
    /// still sampling. Distinct from the turn cancel token.
    fn sampling_preempt(&self) -> Option<CancellationToken> {
        None
    }
    /// Whether a background execution notice is ready to be delivered at the
    /// next natural boundary.
    fn observation_ready(&self) -> bool {
        false
    }
}
pub struct Scope<'a> {
    pub watches: &'a WorkspaceWatches,
    pub store: &'a dyn WorkspaceStorage,
    pub emit: &'a dyn Emit,
    pub complete: Option<&'a dyn CompleteText>,
    pub provider: &'a dyn ModelRouting,
    pub session: SessionId,
    pub message: MessageId,
}
fn tool_err(e: impl std::fmt::Display) -> ToolError {
    ToolError::Other(e.to_string())
}
impl SessionLog for Scope<'_> {
    fn projection<'a>(
        &'a self,
        session: SessionId,
    ) -> BoxFuture<'a, Result<Arc<Projection>, ToolError>> {
        Box::pin(async move {
            self.store
                .read_projection_shared(session)
                .await
                .map_err(tool_err)
        })
    }
    fn append<'a>(
        &'a self,
        session: SessionId,
        events: Vec<E>,
    ) -> BoxFuture<'a, Result<(), ToolError>> {
        Box::pin(async move { self.emit.emit(session, events).await.map_err(tool_err) })
    }
}
fn step_finished(s: SessionId, m: MessageId, step: u32, finish: FR, err: Option<String>) -> E {
    E::StepFinished {
        session: s,
        message: m,
        step,
        finish,
        error: err,
    }
}
const PREEMPT_SKIPPED: &str = "steered";

fn preempted(pre: Option<&CancellationToken>) -> bool {
    pre.is_some_and(CancellationToken::is_cancelled)
}
fn interrupt(cancel: &CancellationToken, pre: Option<&CancellationToken>) -> Option<FR> {
    if cancel.is_cancelled() {
        Some(FR::Cancelled)
    } else if preempted(pre) {
        Some(FR::Stop)
    } else {
        None
    }
}
async fn wait_preempt(pre: Option<&CancellationToken>) {
    match pre {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}
async fn seal_preempt(
    emit: &dyn Emit,
    harness: &mut dyn Harness,
    session: SessionId,
    message: MessageId,
    step: u32,
    calls: &[ToolCall],
    cut: Option<&DeadlineCut>,
) -> Result<(), CoreError> {
    let mut events = vec![step_finished(session, message, step, FR::Stop, None)];
    events.extend(
        calls
            .iter()
            .map(|call| call.skipped_event(session, message, PREEMPT_SKIPPED)),
    );
    emit.emit(session, events).await?;
    if let Some(cut) = cut {
        if let Some(dl) = crate::tool::deadline::current() {
            dl.mark_notified(session, cut.stage);
        }
        let tool = harness.deadline_delivery_tool()?;
        let stage = crate::tool::deadline::current().map(|d| d.notice(cut.stage, tool));
        emit_sys(emit, session, deadline_cut_notice(cut, stage)).await?;
    }
    Ok(())
}
/// Close a failed round a steer supersedes, as `seal_preempt` does a preempted one.
async fn seal_failed(
    emit: &dyn Emit,
    session: SessionId,
    message: MessageId,
    unfinished_step: Option<u32>,
    failure: &Failure,
) -> Result<(), CoreError> {
    let events: Vec<E> = unfinished_step
        .map(|step| step_finished(session, message, step, FR::Stop, None))
        .into_iter()
        .chain(failure.superseded.iter().cloned())
        .collect();
    if !events.is_empty() {
        emit.emit(session, events).await?;
    }
    Ok(())
}
async fn execute_calls(
    scope: &Scope<'_>,
    model: &ModelRef,
    gate: &mut dyn Harness,
    calls: Vec<ToolCall>,
    cancel: &CancellationToken,
    preempt: Option<&CancellationToken>,
    finish: E,
) -> Result<(), CoreError> {
    let (emit, session, compact_max) = (scope.emit, scope.session, gate.compact_max_context());
    let mut before = vec![finish];
    let del = |c: &ToolCall| {
        !matches!(c.name.as_str(), tools::REWRITE | tools::TODO)
            && invalid_tool_arguments(&c.input).is_none()
    };
    let mut rem = calls.iter().filter(|c| del(c)).count();
    let mixed = (rem != 0 && rem < calls.len()).then(|| calls.iter().map(|c| c.call).collect());
    if let Some(E::StepFinished { step, .. }) = before.first() {
        gate.begin_step(*step, mixed);
    }
    let mut pending_skip = None;
    let mut it = calls.into_iter();
    while !cancel.is_cancelled() {
        if preempted(preempt) {
            break;
        }
        let Some(mut call) = it.next() else { break };
        if del(&call) {
            let extra = it.as_slice().iter().take_while(|c| del(c)).count();
            rem -= extra + 1;
            let chunk = std::iter::once(call)
                .chain(it.by_ref().take(extra))
                .collect();
            gate.execute_step(chunk, std::mem::take(&mut before), rem == 0)
                .await?;
            if cancel.is_cancelled() {
                break;
            }
            if preempted(preempt) {
                break;
            }
            if gate.halt_step() {
                break;
            }
            continue;
        }
        if !before.is_empty() {
            emit.emit(session, std::mem::take(&mut before)).await?;
        }
        if !cancel.is_cancelled() && preempted(preempt) {
            pending_skip = Some(call);
            break;
        }
        let (started, mut events) = (Instant::now(), Vec::with_capacity(2));
        let outcome = if let Some(err) = invalid_tool_arguments(&call.input) {
            Err(ToolFailure::new(
                FailureKind::Input,
                "INVALID_JSON",
                format!("arguments are not valid JSON: {err}. Nothing was run."),
            )
            .hint("Call the tool again with its arguments as one valid JSON object.")
            .retryable(false))
        } else if call.name == tools::REWRITE {
            model_rewrite(scope, model, compact_max, &call).await?
        } else {
            let proj = scope.store.read_projection_shared(session).await?;
            let cur = proj.session.todos.as_deref().unwrap_or_default();
            let input = std::mem::take(&mut call.input);
            match tools::apply_todo(input, cur, proj.session.todo_last_id) {
                Ok(todos) => {
                    let out = Value::String(render_todos(&todos));
                    if todos != cur {
                        events.push(E::TodosUpdated { session, todos });
                    }
                    Ok(out)
                }
                Err(e) => Err(e.failure()),
            }
        };
        let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let ev = match outcome {
            Ok(v) => call.result_event(session, scope.message, v, ms),
            Err(e) => call.error_event(session, scope.message, e),
        };
        events.insert(0, ev);
        emit.emit(session, events).await?;
        if cancel.is_cancelled() {
            break;
        }
        if preempted(preempt) {
            break;
        }
        if gate.halt_step() {
            break;
        }
    }
    let mut remaining: Vec<ToolCall> = it.collect();
    if let Some(call) = pending_skip {
        remaining.insert(0, call);
    }
    if preempted(preempt) && !cancel.is_cancelled() && !remaining.is_empty() {
        let mut events = std::mem::take(&mut before);
        events.extend(
            remaining
                .iter()
                .map(|call| call.skipped_event(session, scope.message, PREEMPT_SKIPPED)),
        );
        emit.emit(session, events).await?;
    } else if !before.is_empty() {
        emit.emit(session, before).await?;
    }
    Ok(())
}
async fn emit_sys(
    emit: &dyn Emit,
    session: SessionId,
    text: String,
) -> Result<MessageId, CoreError> {
    let id = MessageId::new();
    emit.emit(session, round::system_message_events(session, id, text))
        .await?;
    Ok(id)
}
pub async fn drive(
    scope: &Scope<'_>,
    harness: &mut dyn Harness,
    cancel: &CancellationToken,
) -> Result<FR, CoreError> {
    let preempt = harness.sampling_preempt();
    let pre = preempt.as_ref();
    let &Scope {
        store,
        emit,
        complete,
        session,
        message,
        ..
    } = scope;
    let (mut step, mut prev, mut notice_sent) = (0u32, None::<PrevRound>, false);
    let (mut pending_notice, mut pending_cut) = (None::<MessageId>, None::<DeadlineCut>);
    loop {
        if cancel.is_cancelled() {
            return Ok(FR::Cancelled);
        }
        if preempted(pre) {
            if let Some(cut) = pending_cut.take() {
                if let Some(dl) = crate::tool::deadline::current() {
                    dl.mark_notified(session, cut.stage);
                }
                let tool = harness.deadline_delivery_tool()?;
                let stage = crate::tool::deadline::current().map(|d| d.notice(cut.stage, tool));
                emit_sys(emit, session, deadline_cut_notice(&cut, stage)).await?;
                if cancel.is_cancelled() {
                    return Ok(FR::Cancelled);
                }
            }
            return Ok(FR::Stop);
        }
        // Release each stale view before appending or rereading, so the store
        // folds the new events in place instead of copying a shared projection.
        let mut proj = store.read_projection_shared(session).await?;
        if let Some(finish) = interrupt(cancel, pre) {
            return Ok(finish);
        }
        let folded = match harness.before_round(&proj).await {
            Ok(folded) => folded,
            Err(error) => {
                if let Some(finish) = interrupt(cancel, pre) {
                    return Ok(finish);
                }
                return Err(error);
            }
        };
        if let Some(finish) = interrupt(cancel, pre) {
            return Ok(finish);
        }
        if folded {
            drop(proj);
            proj = store.read_projection_shared(session).await?;
        }
        if let Some(cut) = pending_cut.take() {
            let tool = harness.deadline_delivery_tool()?;
            let stage = crate::tool::deadline::current().map(|d| d.notice(cut.stage, tool));
            drop(proj);
            emit_sys(emit, session, deadline_cut_notice(&cut, stage)).await?;
            proj = store.read_projection_shared(session).await?;
        } else if prev.is_some()
            && !cancel.is_cancelled()
            && let Some(text) = recovery::notice(&proj, message, harness.offered_tools())
        {
            // The previous execution and its end_step checkpoint have finished.
            // StepFinished alone can precede all of the tool results.
            drop(proj);
            emit_sys(emit, session, text).await?;
            proj = store.read_projection_shared(session).await?;
        }
        if let Some(finish) = interrupt(cancel, pre) {
            return Ok(finish);
        }
        let mut batch = scope
            .watches
            .changes(store, session, proj.clone(), Default::default(), true)
            .await;
        let files = std::mem::take(&mut batch.files);
        if let Some(ev) = file_stamp::observation(session, true, files) {
            drop(proj);
            emit.emit(session, vec![ev]).await?;
            proj = store.read_projection_shared(session).await?;
        }
        batch.committed();
        if let Some(finish) = interrupt(cancel, pre) {
            return Ok(finish);
        }
        let view = View { projection: &proj };
        let mut req = match harness.request(&view).await {
            Ok(req) => req,
            Err(error) => {
                if let Some(finish) = interrupt(cancel, pre) {
                    return Ok(finish);
                }
                return Err(error);
            }
        };
        if let Some(finish) = interrupt(cancel, pre) {
            harness.reclaim_request(req);
            return Ok(finish);
        }
        let view_ref = ViewRef {
            cut: view.cut(),
            request_sha256: harness.request_sha256(&req)?,
        };
        let vis = request::compacted_messages(&proj);
        let marker = request::head_marker(vis).map(|r| r.id);
        let evicted = vis
            .iter()
            .flat_map(request::sent_parts)
            .filter(|p| {
                matches!(
                    p,
                    PartProjection::Tool {
                        eviction_notice: Some(_),
                        ..
                    }
                )
            })
            .count();
        let transient = request::ends_with_transient_notice(&req.messages);
        let carries_notice =
            pending_notice.is_some_and(|id| req.messages.iter().any(|m| m.id() == id));
        drop(proj);
        let (round, served) = loop {
            let started = std::time::Instant::now();
            let opened = tokio::select! {
                biased;
                r = harness.open(&mut req) => Some(r),
                () = wait_preempt(pre), if pre.is_some() => None,
            };
            let Some(opened) = opened else {
                harness.reclaim_request(req);
                if cancel.is_cancelled() {
                    return Ok(FR::Cancelled);
                }
                return Ok(FR::Stop);
            };
            let failure = match opened {
                Ok(None) => {
                    harness.reclaim_request(req);
                    if preempted(pre) && !cancel.is_cancelled() {
                        return Ok(FR::Stop);
                    }
                    return Ok(FR::Cancelled);
                }
                Err(error) => {
                    if !cancel.is_cancelled() && preempted(pre) {
                        harness.reclaim_request(req);
                        return Ok(FR::Stop);
                    }
                    Failure {
                        error,
                        step_started: false,
                        saw_tool_call: false,
                        saw_text: false,
                        superseded: Vec::new(),
                    }
                }
                Ok(Some((stream, served))) => {
                    if !cancel.is_cancelled() && preempted(pre) {
                        harness.reclaim_request(req);
                        return Ok(FR::Stop);
                    }
                    let ev = E::StepStarted {
                        session,
                        message,
                        step,
                        view: Some(view_ref.clone()),
                    };
                    emit.emit(session, vec![ev]).await?;
                    let price = harness.served_price(&served);
                    match round::collect_priced_batches(
                        emit, complete, session, message, step, &served, stream, cancel, pre,
                        price, started,
                    )
                    .await
                    {
                        Ok(r) => break (r, served),
                        Err(f) => {
                            if !cancel.is_cancelled() && preempted(pre) {
                                seal_failed(emit, session, message, Some(step), &f).await?;
                                harness.reclaim_request(req);
                                return Ok(FR::Stop);
                            }
                            f
                        }
                    }
                }
            };
            if !cancel.is_cancelled() && preempted(pre) {
                let started = failure.step_started.then_some(step);
                seal_failed(emit, session, message, started, &failure).await?;
                harness.reclaim_request(req);
                return Ok(FR::Stop);
            }
            if failure.step_started {
                let err = Some(step_error_summary(&failure.error));
                let ev = step_finished(session, message, step, FR::Error, err);
                emit.emit(session, vec![ev]).await?;
            }
            if !harness.failed(&failure).await? {
                if !cancel.is_cancelled() && preempted(pre) {
                    seal_failed(emit, session, message, None, &failure).await?;
                    harness.reclaim_request(req);
                    return Ok(FR::Stop);
                }
                return Err(failure.error);
            }
            if !cancel.is_cancelled() && preempted(pre) {
                harness.reclaim_request(req);
                return Ok(FR::Stop);
            }
            if failure.step_started {
                step += 1;
            }
        };
        harness.collected(&round).await?;
        // A refusal or error the provider already sent ends the turn; a steer never masks it.
        let ended = matches!(round.finish, FR::Refusal | FR::Error);
        if !cancel.is_cancelled() && !ended && (preempted(pre) || round.preempted) {
            harness.reclaim_request(req);
            seal_preempt(
                emit,
                harness,
                session,
                message,
                step,
                &round.tool_calls,
                round.deadline_cut.as_ref(),
            )
            .await?;
            if cancel.is_cancelled() {
                return Ok(FR::Cancelled);
            }
            return Ok(FR::Stop);
        }
        notice_sent |= carries_notice;
        pending_notice = None;
        let (policy, sends_img) = harness.served_route(&served).unwrap_or_else(|| {
            (
                scope.provider.reasoning_replay_policy(&served),
                scope.provider.sends_tool_images(&served),
            )
        });
        let ts = current_turn_start(&req.messages);
        let replayed = policy.expands_next_prompt()
            && req.messages.iter().enumerate().any(|(i, row)| match row {
                Message::Assistant {
                    id,
                    parts,
                    last_step_start: Some(st),
                    ..
                } if *id == message => parts
                    .get(*st..)
                    .unwrap_or_default()
                    .iter()
                    .any(|p| policy.replays(ts, i, p)),
                _ => false,
            });
        let img = ToolImageReplay::new(&req.messages, sends_img).has_attached();
        let (model, usage) = (req.model.clone(), round.tokens);
        let this = PrevRound {
            img,
            model: served,
            marker,
            evicted,
            transient,
            usage,
        };
        harness.reclaim_request(req);
        if !cancel.is_cancelled() && !ended && (preempted(pre) || round.preempted) {
            seal_preempt(
                emit,
                harness,
                session,
                message,
                step,
                &round.tool_calls,
                round.deadline_cut.as_ref(),
            )
            .await?;
            if cancel.is_cancelled() {
                return Ok(FR::Cancelled);
            }
            return Ok(FR::Stop);
        }
        let dropped = prev.as_ref().and_then(|p| p.dropped(&this, replayed));
        if let Some((pu, cu)) = dropped {
            tracing::warn!(name: "reasoning_replay_dropped", %session, step, prev_prompt = pu.prompt(), curr_prompt = cu.prompt(), prev_reasoning = pu.reasoning, "endpoint did not carry prior step's reasoning");
        }
        let had_calls = !round.tool_calls.is_empty();
        let finish_step = step_finished(session, message, step, round.finish, None);
        let notify = dropped.is_some() && !notice_sent && had_calls;
        let terminal = matches!(round.finish, FR::Cancelled | FR::Refusal | FR::Error);
        if !had_calls || terminal || round.deadline_cut.is_some() {
            emit.emit(session, vec![finish_step.clone()]).await?;
        }
        if terminal {
            return Ok(round.finish);
        }
        if let Some(cut) = round.deadline_cut {
            if let Some(dl) = crate::tool::deadline::current() {
                dl.mark_notified(session, cut.stage);
            }
            (pending_cut, prev) = (Some(cut), None);
            step += 1;
            continue;
        }
        // A completed reply wins a cancellation raised by its StepFinished
        // observer. Do not run completion checks on a superseded segment.
        if !had_calls
            && !(matches!(round.finish, FR::Stop | FR::Length)
                && !cancel.is_cancelled()
                && !preempted(pre)
                && harness.before_end().await?)
        {
            return Ok(round.finish);
        }
        if had_calls {
            let fut = execute_calls(
                scope,
                &model,
                harness,
                round.tool_calls,
                cancel,
                pre,
                finish_step,
            );
            let exec = fut.await;
            let cp = harness.end_step().await;
            exec?;
            cp?;
            if cancel.is_cancelled() {
                return Ok(FR::Cancelled);
            }
            if preempted(pre) {
                return Ok(FR::Stop);
            }
            if harness.observation_ready() {
                return Ok(FR::Stop);
            }
        }
        if cancel.is_cancelled() {
            return Ok(FR::Cancelled);
        }
        if preempted(pre) {
            return Ok(FR::Stop);
        }
        if harness.done() {
            return Ok(FR::Stop);
        }
        if notify {
            pending_notice = Some(emit_sys(emit, session, REASONING_DROPPED_NOTICE.into()).await?);
        }
        prev = had_calls.then_some(this);
        step += 1;
    }
}
async fn model_rewrite(
    scope: &Scope<'_>,
    model: &ModelRef,
    compact_max: u32,
    call: &ToolCall,
) -> Result<Result<Value, ToolFailure>, CoreError> {
    if let Err(e) = tools::check_rewrite_input(&call.input) {
        return Ok(Err(e.failure()));
    }
    let proj = scope.store.read_projection_shared(scope.session).await?;
    let cap = scope
        .provider
        .capabilities(model)
        .map(|c| crate::tool::rewrite::effective_compact_window(c.max_context, compact_max));
    let (pressure, s) = (rewrite::recorded_pressure(&proj, cap), scope.session);
    let evs = rewrite::rewrite_events(&proj, s, scope.message, Initiator::Model, pressure)?;
    let Some((events, removed)) = evs else {
        return Ok(Err(ToolFailure::new(
            FailureKind::Conflict,
            "NOTHING_TO_REMOVE",
            "nothing to remove",
        )
        .retryable(false)));
    };
    scope.emit.emit(s, events).await?;
    let note = "The summary in this call is your own text, not an observation.";
    Ok(Ok(json!({ "removed_messages": removed, "note": note })))
}
fn step_error_summary(error: &CoreError) -> String {
    let s = error
        .to_string()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if s.chars().count() <= 512 {
        s
    } else {
        format!("{}…", s.chars().take(511).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ProviderError;

    #[test]
    fn notices_and_step_error_summary_preserve_contracts() {
        let short = CoreError::Provider(Arc::new(ProviderError::StreamInterrupted(
            "a\n  b\tc".into(),
        )));
        assert_eq!(step_error_summary(&short), "http: a b c");
        let mb = CoreError::Provider(Arc::new(ProviderError::StreamInterrupted("中".repeat(600))));
        let s = step_error_summary(&mb);
        assert!(s.ends_with('…') && s.chars().count() == 512);
        assert!(is_completion_check(COMPLETION_CHECK));
        assert!(is_empty_turn_notice(&empty_turn_notice(Some(42))));
        assert!(!empty_turn_notice(None).contains("output tokens"));
        let cut = DeadlineCut {
            stage: crate::tool::deadline::Stage::WrapUp,
            reasoning: "thought".into(),
        };
        assert!(
            deadline_cut_notice(&cut, None)
                .starts_with(hya_domain::domain::context::REASONING_DEADLINE_NOTICE_PREFIX)
        );
    }

    mod steering {
        use super::*;
        use crate::provider::ProviderError;
        use crate::provider::router::ResolvedRoute;
        use crate::storage::WorkspaceStorage;
        use async_trait::async_trait;
        use futures::StreamExt as _;
        use futures::future::BoxFuture;
        use hya_domain::domain::context::ReasoningReplayPolicy;
        use hya_domain::domain::{EventSeq, PartId, Role, ToolName, ToolPartState};
        use hya_session::store::StoreError;
        use hya_session::store::ports::{ProjectionRead, WorkspaceExclusions};
        use std::collections::VecDeque;
        use std::path::PathBuf;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::sync::Notify;

        struct Journal {
            inner: Mutex<JournalInner>,
        }
        struct JournalInner {
            proj: Projection,
            seq: u64,
            durable: Vec<E>,
            live: Vec<E>,
        }
        impl Journal {
            fn new(session: SessionId, message: MessageId) -> Self {
                let mut proj = Projection::default();
                proj.apply(&crate::events::envelope(
                    EventSeq(0),
                    1,
                    crate::events::started(session, message, Role::Assistant),
                ));
                Self {
                    inner: Mutex::new(JournalInner {
                        proj,
                        seq: 0,
                        durable: Vec::new(),
                        live: Vec::new(),
                    }),
                }
            }
            fn append(&self, events: Vec<E>) {
                let mut g = self
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for event in events {
                    let seq = g.seq + 1;
                    g.seq = seq;
                    let env = crate::events::envelope(EventSeq(seq), 1, event.clone());
                    g.proj.apply(&env);
                    g.durable.push(event);
                }
            }
            fn events(&self) -> Vec<E> {
                self.inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .durable
                    .clone()
            }
        }
        #[async_trait]
        impl ProjectionRead for Journal {
            async fn session_exists(&self, _: SessionId) -> Result<bool, StoreError> {
                Ok(true)
            }
            async fn read_projection_shared(
                &self,
                _: SessionId,
            ) -> Result<Arc<Projection>, StoreError> {
                Ok(Arc::new(
                    self.inner
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .proj
                        .clone(),
                ))
            }
        }
        impl WorkspaceExclusions for Journal {
            fn workspace_exclusions(&self) -> Vec<PathBuf> {
                Vec::new()
            }
        }
        impl Emit for Journal {
            fn emit<'a>(
                &'a self,
                _: SessionId,
                events: Vec<E>,
            ) -> BoxFuture<'a, Result<(), CoreError>> {
                Box::pin(async move {
                    self.append(events);
                    Ok(())
                })
            }
            fn emit_before_tools<'a>(
                &'a self,
                _: SessionId,
                events: Vec<E>,
                _: &'a CancellationToken,
            ) -> BoxFuture<'a, Result<(), CoreError>> {
                Box::pin(async move {
                    self.append(events);
                    Ok(())
                })
            }
            fn live(&self, event: E) {
                self.inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .live
                    .push(event);
            }
        }
        struct FakeRouting;
        impl ModelRouting for FakeRouting {
            fn route(&self, _: &ModelRef) -> Option<Arc<ResolvedRoute>> {
                None
            }
        }

        enum OpenPlan {
            Hold {
                cancel: bool,
            },
            Stream {
                events: Vec<Result<Vec<E>, ProviderError>>,
                cancel_at_end: bool,
            },
        }

        struct FakeHarness {
            preempt: CancellationToken,
            opens: VecDeque<OpenPlan>,
            before_rounds: VecDeque<(bool, bool)>,
            requests: usize,
            opens_called: usize,
            reclaims: usize,
            failed_calls: usize,
            failed_cancels: bool,
            failed_gives_up: bool,
            end_step_calls: usize,
            observations: bool,
            observation_after_end: bool,
            chunks: Vec<Vec<ToolCallId>>,
            execute_cancel_preempt: bool,
            execute_block: bool,
            ex_started: Arc<Notify>,
            ex_release: Arc<Notify>,
            ex_completed: Arc<AtomicBool>,
            ex_dropped: Arc<AtomicBool>,
        }
        impl FakeHarness {
            fn new(preempt: CancellationToken) -> Self {
                Self {
                    preempt,
                    opens: VecDeque::new(),
                    before_rounds: VecDeque::new(),
                    requests: 0,
                    opens_called: 0,
                    reclaims: 0,
                    failed_calls: 0,
                    failed_cancels: false,
                    failed_gives_up: false,
                    end_step_calls: 0,
                    observations: false,
                    observation_after_end: false,
                    chunks: Vec::new(),
                    execute_cancel_preempt: false,
                    execute_block: false,
                    ex_started: Arc::new(Notify::new()),
                    ex_release: Arc::new(Notify::new()),
                    ex_completed: Arc::new(AtomicBool::new(false)),
                    ex_dropped: Arc::new(AtomicBool::new(false)),
                }
            }
        }
        impl ToolGate for FakeHarness {
            fn halt_step(&self) -> bool {
                false
            }
            fn end_step<'a>(&'a mut self) -> BoxFuture<'a, Result<(), CoreError>> {
                self.end_step_calls += 1;
                if self.observation_after_end {
                    self.observations = true;
                }
                Box::pin(async { Ok(()) })
            }
            fn execute_step<'a>(
                &'a mut self,
                calls: Vec<ToolCall>,
                _before: Vec<E>,
                _last_batch: bool,
            ) -> BoxFuture<'a, Result<(), CoreError>> {
                self.chunks
                    .push(calls.iter().map(|call| call.call).collect());
                if self.execute_cancel_preempt {
                    self.preempt.cancel();
                    return Box::pin(async { Ok(()) });
                }
                if self.execute_block {
                    let (started, release, completed, dropped) = (
                        Arc::clone(&self.ex_started),
                        Arc::clone(&self.ex_release),
                        Arc::clone(&self.ex_completed),
                        Arc::clone(&self.ex_dropped),
                    );
                    return Box::pin(async move {
                        struct Guard {
                            dropped: Arc<AtomicBool>,
                            done: bool,
                        }
                        impl Drop for Guard {
                            fn drop(&mut self) {
                                if !self.done {
                                    self.dropped.store(true, Ordering::SeqCst);
                                }
                            }
                        }
                        let mut guard = Guard {
                            dropped,
                            done: false,
                        };
                        started.notify_one();
                        release.notified().await;
                        guard.done = true;
                        completed.store(true, Ordering::SeqCst);
                        Ok(())
                    });
                }
                Box::pin(async { Ok(()) })
            }
        }
        impl Harness for FakeHarness {
            fn sampling_preempt(&self) -> Option<CancellationToken> {
                Some(self.preempt.clone())
            }
            fn observation_ready(&self) -> bool {
                self.observations
            }
            fn before_round<'a>(
                &'a mut self,
                _: &'a Projection,
            ) -> BoxFuture<'a, Result<bool, CoreError>> {
                let (cancel, folded) = self.before_rounds.pop_front().unwrap_or((false, false));
                if cancel {
                    self.preempt.cancel();
                }
                Box::pin(async move { Ok(folded) })
            }
            fn request<'a, 'b>(
                &'a mut self,
                _: &'a View<'b>,
            ) -> BoxFuture<'a, Result<CompletionRequest, CoreError>> {
                self.requests += 1;
                let req = request::request_with_messages(
                    "sys",
                    Vec::new(),
                    &ModelRef::new("fake/model"),
                    Vec::new(),
                    None,
                );
                Box::pin(async move { Ok(req) })
            }
            fn open<'a>(
                &'a mut self,
                _: &'a mut CompletionRequest,
            ) -> BoxFuture<'a, Result<Option<(BatchEventStream, ModelRef)>, CoreError>>
            {
                self.opens_called += 1;
                let plan = self.opens.pop_front().unwrap_or(OpenPlan::Stream {
                    events: Vec::new(),
                    cancel_at_end: false,
                });
                match plan {
                    OpenPlan::Hold { cancel } => {
                        if cancel {
                            self.preempt.cancel();
                        }
                        Box::pin(async {
                            std::future::pending::<()>().await;
                            unreachable!()
                        })
                    }
                    OpenPlan::Stream {
                        events,
                        cancel_at_end,
                    } => {
                        let mut stream: BatchEventStream = Box::pin(futures::stream::iter(events));
                        if cancel_at_end {
                            let token = self.preempt.clone();
                            stream = Box::pin(stream.chain(futures::stream::once(async move {
                                token.cancel();
                                std::future::pending::<Result<Vec<E>, ProviderError>>().await
                            })));
                        }
                        let model = ModelRef::new("fake/model");
                        Box::pin(async move { Ok(Some((stream, model))) })
                    }
                }
            }
            fn request_sha256(&mut self, _: &CompletionRequest) -> Result<String, CoreError> {
                Ok("sha".into())
            }
            fn reclaim_request(&mut self, _: CompletionRequest) {
                self.reclaims += 1;
            }
            fn failed<'a>(&'a mut self, _: &'a Failure) -> BoxFuture<'a, Result<bool, CoreError>> {
                self.failed_calls += 1;
                if self.failed_cancels {
                    self.preempt.cancel();
                }
                let retry = !self.failed_gives_up;
                Box::pin(async move { Ok(retry) })
            }
            fn collected<'a>(&'a mut self, _: &'a Round) -> BoxFuture<'a, Result<(), CoreError>> {
                Box::pin(async { Ok(()) })
            }
            fn before_end<'a>(&'a mut self) -> BoxFuture<'a, Result<bool, CoreError>> {
                Box::pin(async { Ok(false) })
            }
            fn done(&self) -> bool {
                false
            }
            fn served_route(&self, _: &ModelRef) -> Option<(ReasoningReplayPolicy, bool)> {
                None
            }
            fn deadline_delivery_tool(&self) -> Result<Option<&str>, CoreError> {
                Ok(None)
            }
            fn compact_max_context(&self) -> u32 {
                0
            }
        }

        fn call(call: ToolCallId, part: PartId, name: &str, input: Value) -> ToolCall {
            ToolCall {
                part,
                call,
                name: name.to_owned(),
                input,
                raw_input: None,
            }
        }
        fn requested(session: SessionId, message: MessageId, calls: &[ToolCall]) -> Vec<E> {
            let mut events = Vec::new();
            for call in calls {
                events.push(crate::events::tool_input_start(
                    session,
                    message,
                    call.part,
                    call.call,
                    ToolName::new(call.name.as_str()),
                ));
                events.push(E::ToolCallRequested {
                    session,
                    message,
                    part: call.part,
                    call: call.call,
                    name: ToolName::new(call.name.as_str()),
                    input: call.input.clone(),
                    provider_data: None,
                });
            }
            events.push(E::MessageFinished {
                session,
                message,
                role: Role::Assistant,
                finish: FR::ToolCalls,
                tokens: None,
                cause: None,
            });
            events
        }
        fn drive_ok(out: Result<FR, CoreError>) -> FR {
            out.unwrap_or_else(|error| panic!("drive failed: {error}"))
        }
        fn skipped_calls(events: &[E]) -> Vec<ToolCallId> {
            events
                .iter()
                .filter_map(|event| match event {
                    E::ToolResult { call, output, .. }
                        if output.get("status").and_then(Value::as_str) == Some("skipped") =>
                    {
                        Some(*call)
                    }
                    _ => None,
                })
                .collect()
        }

        async fn fixture(
            name: &str,
        ) -> (
            SessionId,
            MessageId,
            Journal,
            WorkspaceWatches,
            FakeRouting,
            CancellationToken,
        ) {
            let _ = name;
            let session = SessionId::new();
            let message = MessageId::new();
            let journal = Journal::new(session, message);
            (
                session,
                message,
                journal,
                WorkspaceWatches::default(),
                FakeRouting,
                CancellationToken::new(),
            )
        }

        #[tokio::test]
        async fn preempt_during_open_reclaims_request_without_starting_a_step() {
            let (session, message, journal, watches, routing, cancel) = fixture("open").await;
            let token = CancellationToken::new();
            let mut h = FakeHarness::new(token.clone());
            h.opens.push_back(OpenPlan::Hold { cancel: true });
            let scope = Scope {
                watches: &watches,
                store: &journal as &dyn WorkspaceStorage,
                emit: &journal,
                complete: None,
                provider: &routing,
                session,
                message,
            };
            assert_eq!(drive_ok(drive(&scope, &mut h, &cancel).await), FR::Stop);
            assert_eq!((h.requests, h.opens_called, h.reclaims), (1, 1, 1));
            let events = journal.events();
            assert!(!events.iter().any(|e| matches!(e, E::StepStarted { .. })));
            assert!(!events.iter().any(|e| matches!(e, E::StepFinished { .. })));
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, E::MessageFinished { .. }))
            );
        }

        #[tokio::test]
        async fn preempt_mid_stream_seals_step_and_skips_complete_call() {
            let (session, message, journal, watches, routing, cancel) = fixture("stream").await;
            let token = CancellationToken::new();
            let mut h = FakeHarness::new(token.clone());
            let (call_id, part) = (ToolCallId::new(), PartId::new());
            let calls = vec![call(call_id, part, "alpha", json!({"a": 1}))];
            h.opens.push_back(OpenPlan::Stream {
                events: vec![Ok(requested(session, message, &calls))],
                cancel_at_end: true,
            });
            let scope = Scope {
                watches: &watches,
                store: &journal as &dyn WorkspaceStorage,
                emit: &journal,
                complete: None,
                provider: &routing,
                session,
                message,
            };
            assert_eq!(drive_ok(drive(&scope, &mut h, &cancel).await), FR::Stop);
            assert_eq!((h.requests, h.opens_called, h.reclaims), (1, 1, 1));
            assert!(h.chunks.is_empty());
            let events = journal.events();
            assert!(events.iter().any(|e| matches!(e, E::StepStarted { .. })));
            assert!(events.iter().any(|e| matches!(
                e,
                E::StepFinished {
                    finish: FR::Stop,
                    error: None,
                    ..
                }
            )));
            assert_eq!(skipped_calls(&events), vec![call_id]);
            assert!(!events.iter().any(|e| matches!(e, E::ToolError { .. })));
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, E::MessageFinished { .. }))
            );
            assert!(!events.iter().any(|e| matches!(e, E::UsageRecorded { .. })));
        }

        #[tokio::test]
        async fn preempt_after_refusal_frame_keeps_the_refusal() {
            let (session, message, journal, watches, routing, cancel) = fixture("refusal").await;
            let mut h = FakeHarness::new(CancellationToken::new());
            h.opens.push_back(OpenPlan::Stream {
                events: vec![Ok(vec![E::MessageFinished {
                    session,
                    message,
                    role: Role::Assistant,
                    finish: FR::Refusal,
                    tokens: None,
                    cause: None,
                }])],
                cancel_at_end: true,
            });
            let scope = Scope {
                watches: &watches,
                store: &journal as &dyn WorkspaceStorage,
                emit: &journal,
                complete: None,
                provider: &routing,
                session,
                message,
            };
            assert_eq!(drive_ok(drive(&scope, &mut h, &cancel).await), FR::Refusal);
            let finishes: Vec<_> = journal
                .events()
                .into_iter()
                .filter_map(|e| match e {
                    E::StepFinished { finish, .. } => Some(finish),
                    _ => None,
                })
                .collect();
            assert_eq!(finishes, vec![FR::Refusal]);
        }

        #[tokio::test]
        async fn preempt_during_mixed_batch_skips_unstarted_calls() {
            let (session, message, journal, watches, routing, cancel) = fixture("mixed").await;
            let token = CancellationToken::new();
            let mut h = FakeHarness::new(token.clone());
            h.execute_cancel_preempt = true;
            let (a, t, b) = (ToolCallId::new(), ToolCallId::new(), ToolCallId::new());
            let calls = vec![
                call(a, PartId::new(), "alpha", json!({"a": 1})),
                call(
                    t,
                    PartId::new(),
                    tools::TODO,
                    json!({"ops": [{"op": "add", "content": "x"}]}),
                ),
                call(b, PartId::new(), "beta", json!({"b": 2})),
            ];
            h.opens.push_back(OpenPlan::Stream {
                events: vec![Ok(requested(session, message, &calls))],
                cancel_at_end: false,
            });
            let scope = Scope {
                watches: &watches,
                store: &journal as &dyn WorkspaceStorage,
                emit: &journal,
                complete: None,
                provider: &routing,
                session,
                message,
            };
            assert_eq!(drive_ok(drive(&scope, &mut h, &cancel).await), FR::Stop);
            assert_eq!(h.chunks, vec![vec![a]]);
            assert_eq!(h.reclaims, 1);
            let events = journal.events();
            assert_eq!(skipped_calls(&events), vec![t, b]);
            assert!(!events.iter().any(|e| matches!(e, E::TodosUpdated { .. })));
        }

        #[tokio::test]
        async fn preempt_does_not_drop_dispatched_execute_step() {
            let (session, message, journal, watches, routing, cancel) = fixture("inflight").await;
            let token = CancellationToken::new();
            let mut h = FakeHarness::new(token.clone());
            h.execute_block = true;
            let (a, part) = (ToolCallId::new(), PartId::new());
            let calls = vec![call(a, part, "alpha", json!({"a": 1}))];
            h.opens.push_back(OpenPlan::Stream {
                events: vec![Ok(requested(session, message, &calls))],
                cancel_at_end: false,
            });
            let (started, release, completed, dropped) = (
                Arc::clone(&h.ex_started),
                Arc::clone(&h.ex_release),
                Arc::clone(&h.ex_completed),
                Arc::clone(&h.ex_dropped),
            );
            let token = token.clone();
            let scope = Scope {
                watches: &watches,
                store: &journal as &dyn WorkspaceStorage,
                emit: &journal,
                complete: None,
                provider: &routing,
                session,
                message,
            };
            let driver = drive(&scope, &mut h, &cancel);
            let controller = async move {
                started.notified().await;
                token.cancel();
                tokio::task::yield_now().await;
                release.notify_one();
            };
            let (out, ()) = tokio::join!(driver, controller);
            assert_eq!(drive_ok(out), FR::Stop);
            assert!(completed.load(Ordering::SeqCst));
            assert!(!dropped.load(Ordering::SeqCst));
            assert_eq!(h.chunks.len(), 1);
            assert_eq!(h.end_step_calls, 1);
        }

        #[tokio::test]
        async fn preempt_during_retry_wait_returns_stop_without_retrying() {
            let (session, message, journal, watches, routing, cancel) = fixture("retry").await;
            let token = CancellationToken::new();
            let mut h = FakeHarness::new(token.clone());
            h.failed_cancels = true;
            h.opens.push_back(OpenPlan::Stream {
                events: vec![Err(ProviderError::StreamInterrupted("boom".into()))],
                cancel_at_end: false,
            });
            let scope = Scope {
                watches: &watches,
                store: &journal as &dyn WorkspaceStorage,
                emit: &journal,
                complete: None,
                provider: &routing,
                session,
                message,
            };
            assert_eq!(drive_ok(drive(&scope, &mut h, &cancel).await), FR::Stop);
            assert_eq!((h.requests, h.opens_called, h.failed_calls), (1, 1, 1));
            assert_eq!(h.reclaims, 1);
            let events = journal.events();
            assert_eq!(
                events
                    .iter()
                    .filter(|e| matches!(e, E::StepStarted { .. }))
                    .count(),
                1
            );
        }

        #[tokio::test]
        async fn preempt_after_a_failed_round_closes_its_tool_parts() {
            let (session, message, journal, watches, routing, cancel) = fixture("failed").await;
            let token = CancellationToken::new();
            let mut h = FakeHarness::new(token.clone());
            // The steer lands while the harness handles a failure it does not retry.
            (h.failed_cancels, h.failed_gives_up) = (true, true);
            let (text, open, done) = (PartId::new(), PartId::new(), PartId::new());
            let calls = [call(ToolCallId::new(), done, "alpha", json!({"a": 1}))];
            let mut events = vec![
                crate::events::text_start(session, message, text),
                crate::events::text_delta(session, message, text, "checking".into()),
                crate::events::text_end(session, message, text),
            ];
            events.extend(requested(session, message, &calls));
            events.pop(); // The stream breaks before its final frame.
            events.push(crate::events::tool_input_start(
                session,
                message,
                open,
                ToolCallId::new(),
                ToolName::new("bash"),
            ));
            h.opens.push_back(OpenPlan::Stream {
                events: vec![
                    Ok(events),
                    Err(ProviderError::StreamInterrupted("reset".into())),
                ],
                cancel_at_end: false,
            });
            let scope = Scope {
                watches: &watches,
                store: &journal as &dyn WorkspaceStorage,
                emit: &journal,
                complete: None,
                provider: &routing,
                session,
                message,
            };
            assert_eq!(drive_ok(drive(&scope, &mut h, &cancel).await), FR::Stop);
            assert_eq!(h.failed_calls, 1);
            let events = journal.events();
            assert_eq!(skipped_calls(&events), vec![calls[0].call]);
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, E::PartDeleted { part, .. } if *part == open))
            );
            let proj = journal
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .proj
                .clone();
            let Some(row) = proj.session.messages.iter().find(|r| r.id == message) else {
                panic!("the segment row exists");
            };
            assert!(
                row.parts.iter().all(|p| !matches!(
                    p,
                    PartProjection::Tool {
                        state: ToolPartState::Pending { .. } | ToolPartState::Running { .. },
                        ..
                    }
                )),
                "{:?}",
                row.parts
            );
        }

        #[tokio::test]
        async fn preempt_during_before_round_stops_before_request() {
            let (session, message, journal, watches, routing, cancel) = fixture("compact").await;
            let token = CancellationToken::new();
            let mut h = FakeHarness::new(token.clone());
            h.before_rounds.push_back((true, true));
            let scope = Scope {
                watches: &watches,
                store: &journal as &dyn WorkspaceStorage,
                emit: &journal,
                complete: None,
                provider: &routing,
                session,
                message,
            };
            assert_eq!(drive_ok(drive(&scope, &mut h, &cancel).await), FR::Stop);
            assert_eq!((h.requests, h.opens_called, h.reclaims), (0, 0, 0));
            assert!(journal.events().is_empty());
        }

        #[tokio::test]
        async fn observation_ready_waits_for_end_step_and_lets_mixed_batch_finish() {
            let (session, message, journal, watches, routing, cancel) = fixture("obs").await;
            let token = CancellationToken::new();
            let mut h = FakeHarness::new(token);
            h.observation_after_end = true;
            let (a, t, b) = (ToolCallId::new(), ToolCallId::new(), ToolCallId::new());
            let calls = vec![
                call(a, PartId::new(), "alpha", json!({"a": 1})),
                call(
                    t,
                    PartId::new(),
                    tools::TODO,
                    json!({"ops": [{"op": "add", "content": "x"}]}),
                ),
                call(b, PartId::new(), "beta", json!({"b": 2})),
            ];
            h.opens.push_back(OpenPlan::Stream {
                events: vec![Ok(requested(session, message, &calls))],
                cancel_at_end: false,
            });
            let scope = Scope {
                watches: &watches,
                store: &journal as &dyn WorkspaceStorage,
                emit: &journal,
                complete: None,
                provider: &routing,
                session,
                message,
            };
            assert_eq!(drive_ok(drive(&scope, &mut h, &cancel).await), FR::Stop);
            assert_eq!(h.chunks, vec![vec![a], vec![b]]);
            assert_eq!(h.end_step_calls, 1);
            assert!(h.observations);
            let events = journal.events();
            assert!(events.iter().any(|e| matches!(e, E::TodosUpdated { .. })));
            assert!(skipped_calls(&events).is_empty());
        }

        #[tokio::test]
        async fn cancel_takes_priority_over_preempt_at_drive_boundaries() {
            let (session, message, journal, watches, routing, cancel) = fixture("cancel").await;
            let token = CancellationToken::new();
            cancel.cancel();
            token.cancel();
            let mut h = FakeHarness::new(token);
            let scope = Scope {
                watches: &watches,
                store: &journal as &dyn WorkspaceStorage,
                emit: &journal,
                complete: None,
                provider: &routing,
                session,
                message,
            };
            assert_eq!(
                drive_ok(drive(&scope, &mut h, &cancel).await),
                FR::Cancelled
            );
            assert_eq!((h.requests, h.opens_called), (0, 0));
        }
    }
}
