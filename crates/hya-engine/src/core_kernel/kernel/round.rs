use super::emit::Emit;
use crate::{
    core_kernel::error::CoreError,
    provider::{EventStream, ProviderError, router::BatchEventStream},
    tool::deadline::{RunDeadline, Stage},
};
use futures::{FutureExt, StreamExt, future::BoxFuture};
use hya_domain::domain::tool_error::ToolFailure;
use hya_domain::domain::{
    Event as E, FinishReason, MessageId, ModelRef, PartId, Role, SessionId, TokenUsage, ToolCallId,
    UsagePurpose,
};
use serde_json::Value;
use std::{
    collections::{HashMap, VecDeque},
    pin::Pin,
    sync::Arc,
    time::Duration,
};
use tokio::time::{Instant, Sleep};
use tokio_util::sync::CancellationToken;
const LIVE_INTERVAL: Duration = Duration::from_millis(3);
pub struct ToolCall {
    pub part: PartId,
    pub call: ToolCallId,
    pub name: String,
    pub input: Value,
    pub raw_input: Option<Arc<str>>,
}
impl ToolCall {
    #[must_use]
    pub fn result_event(
        &self,
        session: SessionId,
        message: MessageId,
        output: Value,
        time_ms: u64,
    ) -> E {
        E::ToolResult {
            session,
            message,
            part: self.part,
            call: self.call,
            output,
            time_ms,
            authorization: None,
        }
    }
    #[must_use]
    pub fn error_event(&self, session: SessionId, message: MessageId, failure: ToolFailure) -> E {
        failure.event(session, message, self.part, self.call, &self.name)
    }
    #[must_use]
    pub fn skipped_event(&self, session: SessionId, message: MessageId, reason: &str) -> E {
        self.result_event(
            session,
            message,
            serde_json::json!({ "status": "skipped", "reason": reason }),
            0,
        )
    }
}
pub(super) const PREEMPT_SKIPPED: &str = "steered";
pub struct Round {
    pub tool_calls: Vec<ToolCall>,
    pub finish: FinishReason,
    pub tokens: Option<TokenUsage>,
    pub deadline_cut: Option<DeadlineCut>,
    pub(crate) preempted: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadlineCut {
    pub stage: Stage,
    pub reasoning: String,
}
pub struct Failure {
    pub error: CoreError,
    pub step_started: bool,
    pub saw_tool_call: bool,
    pub saw_text: bool,
    /// Closes the tool parts the failed round committed if a steer supersedes it.
    pub(crate) superseded: Vec<E>,
}
pub trait CompleteText: Send + Sync {
    fn complete<'a>(
        &'a self,
        session: SessionId,
        message: MessageId,
        part: PartId,
        text: String,
    ) -> BoxFuture<'a, Option<String>>;
}
#[derive(Default)]
struct State {
    waiting: Option<(u32, std::time::Instant)>,
    calls: Vec<ToolCall>,
    text: Vec<(PartId, String)>,
    reasoning: Vec<(PartId, String)>,
    tool_in: HashMap<PartId, String>,
    reasoned: Vec<String>,
    replayable: Vec<PartId>,
    finish: Option<FinishReason>,
    tokens: Option<TokenUsage>,
    saw_text: bool,
    saw_text_part: bool,
    saw_tool: bool,
    saw_reason: bool,
    cut: Option<DeadlineCut>,
    preempted: bool,
    superseded: Vec<E>,
}
impl State {
    fn finished(&mut self, finish: FinishReason, tokens: Option<TokenUsage>) {
        self.finish = Some(finish);
        if let Some(u) = tokens {
            self.tokens.get_or_insert_with(TokenUsage::default).merge(u);
        }
    }
    /// A steer inside a batch already received: the provider has said how the
    /// message finished and what it used, so keep that (a refusal or error
    /// still ends the turn) and drop the reply parts the steer supersedes.
    fn preempt_batch(&mut self, rest: impl Iterator<Item = E>, batch: &mut Vec<E>) {
        for event in rest {
            match event {
                E::MessageFinished { finish, tokens, .. } => self.finished(finish, tokens),
                ev @ E::UsageRecorded { .. } => batch.push(ev),
                _ => {}
            }
        }
        self.preempt();
    }
    /// A steer supersedes the reply unless the provider already ended it with a
    /// refusal or error: those end the turn, and the steer falls back to a new one.
    fn preempt(&mut self) {
        if !matches!(
            self.finish,
            Some(FinishReason::Refusal | FinishReason::Error)
        ) {
            self.preempted = true;
            self.finish = Some(FinishReason::Stop);
        }
    }
    // Observe the first useful provider output, including open latency. Do not
    // cancel or replay a slow request: it may follow a successful mutation.
    fn first_output(&mut self, session: SessionId, event: &E) {
        let Some((step, started)) = self.waiting else {
            return;
        };
        let kind = match event {
            E::TextDelta { delta, .. } if !delta.is_empty() => "text",
            E::ReasoningDelta { delta, .. } if !delta.is_empty() => "reasoning",
            E::ToolInputStart { .. } | E::ToolCallRequested { .. } => "tool",
            E::ToolInputDelta { delta, .. } if !delta.is_empty() => "tool",
            _ => return,
        };
        self.waiting = None;
        let elapsed = started.elapsed();
        let first_output_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        if elapsed >= Duration::from_secs(10) {
            tracing::warn!(name: "slow_first_output", %session, step, kind, first_output_ms, "slow first model output");
        } else {
            tracing::debug!(name: "first_output", %session, step, kind, first_output_ms, "first model output");
        }
    }
    fn cut_deadline(&mut self, stage: Stage) {
        let parts = self
            .reasoned
            .iter()
            .chain(self.reasoning.iter().map(|(_, t)| t));
        let reasoning = parts
            .filter(|t| !t.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join("\n\n");
        self.cut = Some(DeadlineCut { stage, reasoning });
        self.finish = Some(FinishReason::Stop);
    }
    fn persist_open(&mut self, s: SessionId, m: MessageId, batch: &mut Vec<E>) {
        for (p, t) in std::mem::take(&mut self.text) {
            close_text(s, m, p, t, batch);
        }
        for (p, t) in std::mem::take(&mut self.reasoning) {
            close_reason(s, m, p, t, None, batch);
        }
    }
}
fn close_text(
    session: SessionId,
    message: MessageId,
    part: PartId,
    text: String,
    out: &mut Vec<E>,
) {
    out.push(E::TextReplace {
        session,
        message,
        part,
        text,
    });
    out.push(E::TextEnd {
        session,
        message,
        part,
    });
}
fn close_reason(
    session: SessionId,
    message: MessageId,
    part: PartId,
    text: String,
    provider_data: Option<Value>,
    out: &mut Vec<E>,
) {
    out.push(E::ReasoningReplace {
        session,
        message,
        part,
        text,
    });
    out.push(E::ReasoningEnd {
        session,
        message,
        part,
        provider_data,
    });
}
fn open_push(list: &mut [(PartId, String)], part: PartId, d: &str) {
    if let Some((_, b)) = list.iter_mut().find(|(id, _)| *id == part) {
        b.push_str(d);
    }
}
fn open_take(list: &mut Vec<(PartId, String)>, part: PartId) -> Option<String> {
    list.iter()
        .position(|(id, _)| *id == part)
        .map(|i| list.remove(i).1)
}
#[allow(clippy::too_many_arguments)]
pub async fn collect(
    emit: &dyn Emit,
    complete: Option<&dyn CompleteText>,
    session: SessionId,
    message: MessageId,
    step: u32,
    model: &ModelRef,
    stream: EventStream,
    cancel: &CancellationToken,
) -> Result<Round, Failure> {
    let st = Box::pin(stream.map(|i| i.map(|e| vec![e])));
    collect_batches(emit, complete, session, message, step, model, st, cancel).await
}
#[allow(clippy::too_many_arguments)]
pub async fn collect_batches(
    emit: &dyn Emit,
    complete: Option<&dyn CompleteText>,
    session: SessionId,
    message: MessageId,
    step: u32,
    model: &ModelRef,
    stream: BatchEventStream,
    cancel: &CancellationToken,
) -> Result<Round, Failure> {
    collect_priced_batches(
        emit,
        complete,
        session,
        message,
        step,
        model,
        stream,
        cancel,
        None,
        None,
        std::time::Instant::now(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn collect_priced_batches(
    emit: &dyn Emit,
    complete: Option<&dyn CompleteText>,
    session: SessionId,
    message: MessageId,
    step: u32,
    model: &ModelRef,
    stream: BatchEventStream,
    cancel: &CancellationToken,
    preempt: Option<&CancellationToken>,
    price: Option<crate::provider::ModelCost>,
    started: std::time::Instant,
) -> Result<Round, Failure> {
    let mut b = State {
        waiting: Some((step, started)),
        ..Default::default()
    };
    let mut res = drain(
        emit,
        complete,
        (session, message),
        stream,
        &mut b,
        cancel,
        preempt,
    )
    .await;
    if let Some(tokens) = b.tokens.filter(|u| !u.is_zero()) {
        let ev = E::UsageRecorded {
            session,
            message: Some(message),
            step: Some(step),
            model: model.clone(),
            purpose: UsagePurpose::Turn,
            tokens,
            cost: price.and_then(|p| p.usd_for(tokens)),
        };
        match (&res, emit.emit(session, vec![ev]).await) {
            (Ok(()), Err(e)) => res = Err(e),
            (Err(_), Err(e)) => {
                tracing::warn!(%session, "usage record for failed round not appended: {e:#}")
            }
            (_, Ok(())) => {}
        }
    }
    match res {
        Ok(()) => Ok(Round {
            tool_calls: b.calls,
            finish: b.finish.unwrap_or(FinishReason::Stop),
            tokens: b.tokens,
            deadline_cut: b.cut,
            preempted: b.preempted,
        }),
        Err(error) => Err(Failure {
            error,
            step_started: true,
            saw_tool_call: !b.calls.is_empty(),
            saw_text: b.saw_text,
            superseded: b.superseded,
        }),
    }
}
#[derive(Default)]
struct Live {
    next_at: Option<Instant>,
    pending: VecDeque<(PartId, E)>,
    sleep: Option<Pin<Box<Sleep>>>,
    sleep_armed: bool,
}
impl Live {
    fn fields(ev: &mut E) -> (PartId, &mut String) {
        match ev {
            E::TextDelta { part, delta, .. }
            | E::ReasoningDelta { part, delta, .. }
            | E::ToolInputDelta { part, delta, .. } => (*part, delta),
            _ => unreachable!("expected live delta"),
        }
    }
    fn on_part_start(&mut self) {
        if self.pending.is_empty() {
            self.next_at = None;
        }
    }
    fn push(&mut self, emit: &dyn Emit, mut ev: E) {
        let (part, delta) = Self::fields(&mut ev);
        if delta.is_empty() {
            return;
        }
        if let Some((_, buf)) = self.pending.iter_mut().find(|(id, _)| *id == part) {
            Self::fields(buf).1.push_str(delta);
            return;
        }
        self.pending.push_back((part, ev));
        if self.pending.len() == 1 {
            match self.next_at {
                Some(at) if Instant::now() < at => self.arm(at),
                _ => self.emit_next(emit),
            }
        }
    }
    fn emit_next(&mut self, emit: &dyn Emit) {
        if let Some((_, ev)) = self.pending.pop_front() {
            self.publish(emit, ev);
        } else {
            self.sleep_armed = false;
        }
    }
    fn flush_part(&mut self, emit: &dyn Emit, part: PartId) {
        let pos = self.pending.iter().position(|(id, _)| *id == part);
        match pos.and_then(|i| self.pending.remove(i)) {
            Some((_, E::ToolInputDelta { .. })) if self.pending.is_empty() => {
                self.sleep_armed = false;
            }
            Some((_, E::ToolInputDelta { .. })) | None => {}
            Some((_, ev)) => self.publish(emit, ev),
        }
    }
    fn flush_all(&mut self, emit: &dyn Emit) {
        let mut pubbed = false;
        for (_, ev) in self.pending.drain(..) {
            if !matches!(ev, E::ToolInputDelta { .. }) {
                emit.live(ev);
                pubbed = true;
            }
        }
        if pubbed {
            self.next_at = Some(Instant::now() + LIVE_INTERVAL);
        }
        self.sleep_armed = false;
    }
    fn publish(&mut self, emit: &dyn Emit, ev: E) {
        emit.live(ev);
        let at = Instant::now() + LIVE_INTERVAL;
        self.next_at = Some(at);
        if self.pending.is_empty() {
            self.sleep_armed = false;
        } else {
            self.arm(at);
        }
    }
    fn arm(&mut self, at: Instant) {
        self.sleep_armed = true;
        match &mut self.sleep {
            Some(s) => s.as_mut().reset(at),
            None => self.sleep = Some(Box::pin(tokio::time::sleep_until(at))),
        }
    }
}
/// Tool inputs the provider started but never completed into a call.
fn incomplete_inputs(calls: &[ToolCall], batch: &[E]) -> Vec<PartId> {
    batch
        .iter()
        .filter_map(|event| match event {
            E::ToolInputStart { part, .. } if !calls.iter().any(|c| c.part == *part) => Some(*part),
            _ => None,
        })
        .collect()
}
fn preempted(preempt: Option<&CancellationToken>) -> bool {
    preempt.is_some_and(CancellationToken::is_cancelled)
}
async fn wait_preempt(preempt: Option<&CancellationToken>) {
    match preempt {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}
async fn drain(
    emit: &dyn Emit,
    complete: Option<&dyn CompleteText>,
    (s, m): (SessionId, MessageId),
    mut stream: BatchEventStream,
    b: &mut State,
    cancel: &CancellationToken,
    preempt: Option<&CancellationToken>,
) -> Result<(), CoreError> {
    let mut cp: Option<(Arc<RunDeadline>, Stage, Pin<Box<Sleep>>)> = None;
    let (mut expired, mut live, mut batch) = (None, Live::default(), Vec::new());
    'reads: loop {
        if b.saw_text_part || b.saw_tool || b.finish.is_some() {
            (cp, expired) = (None, None);
        }
        let item = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                b.finish = Some(FinishReason::Cancelled);
                break;
            }
            () = wait_preempt(preempt), if preempt.is_some() => {
                b.preempt();
                break;
            }
            Some(stage) = async {
                let (dl, next, sl) = cp.as_mut()?;
                sl.await;
                Some(dl.stage().max(*next).min(Stage::Final))
            }, if cp.is_some() && expired.is_none() => {
                expired = Some((stage, 16usize));
                continue;
            }
            Some(()) = async { live.sleep.as_mut()?.await; Some(()) }, if live.sleep_armed => {
                live.emit_next(emit);
                continue;
            }
            ready = async {
                if let Some((_, left)) = &mut expired {
                    if *left == 0 { return None; }
                    *left -= 1;
                    stream.next().now_or_never()
                } else {
                    Some(stream.next().await)
                }
            } => match ready {
                Some(Some(item)) => item,
                Some(None) => break,
                None => {
                    if let Some((stage, _)) = expired { b.cut_deadline(stage); }
                    break;
                }
            }
        };
        let events = match item {
            Ok(evs) => evs,
            Err(ProviderError::StreamInterrupted(e)) if b.finish.is_some() => {
                tracing::warn!(session = %s, "stream broke after final frame: {e}");
                break;
            }
            Err(error) => {
                if !cancel.is_cancelled() && preempted(preempt) {
                    b.preempt();
                    break 'reads;
                }
                live.flush_all(emit);
                b.persist_open(s, m, &mut batch);
                // A steer can still supersede the failure, as it does a preempted round.
                let skipped = b
                    .calls
                    .iter()
                    .map(|c| c.skipped_event(s, m, PREEMPT_SKIPPED));
                let deleted =
                    incomplete_inputs(&b.calls, &batch)
                        .into_iter()
                        .map(|part| E::PartDeleted {
                            session: s,
                            message: m,
                            part,
                        });
                b.superseded = skipped.chain(deleted).collect();
                if !batch.is_empty() {
                    emit.emit(s, batch).await?;
                }
                return Err(error.into());
            }
        };
        let mut events = events.into_iter();
        while let Some(event) = events.next() {
            if cancel.is_cancelled() {
                b.finish = Some(FinishReason::Cancelled);
                break 'reads;
            }
            if preempted(preempt) {
                b.preempt_batch(std::iter::once(event).chain(events), &mut batch);
                break 'reads;
            }
            b.first_output(s, &event);
            match event {
                E::MessageFinished { finish, tokens, .. } => b.finished(finish, tokens),
                E::TextStart { part, .. } => {
                    live.on_part_start();
                    b.saw_text_part = true;
                    b.text.push((part, String::new()));
                    emit.live(event.clone());
                    batch.push(event);
                }
                E::TextDelta {
                    part, ref delta, ..
                } => {
                    b.saw_text_part = true;
                    b.saw_text |= !delta.is_empty();
                    open_push(&mut b.text, part, delta);
                    live.push(emit, event);
                }
                E::TextEnd { part, .. } => {
                    live.flush_part(emit, part);
                    let Some(mut body) = open_take(&mut b.text, part) else {
                        emit.live(event);
                        continue;
                    };
                    if let Some(c) = complete
                        && let Some(rep) = c.complete(s, m, part, body.clone()).await
                    {
                        b.saw_text |= !rep.is_empty();
                        let text = rep.clone();
                        emit.live(E::TextReplace {
                            session: s,
                            message: m,
                            part,
                            text,
                        });
                        body = rep;
                    }
                    emit.live(event);
                    close_text(s, m, part, body, &mut batch);
                    let ready = |sl: &mut Pin<Box<Sleep>>| sl.as_mut().now_or_never().is_some();
                    if complete.is_some()
                        && !cancel.is_cancelled()
                        && live.sleep_armed
                        && live.sleep.as_mut().is_some_and(ready)
                    {
                        live.emit_next(emit);
                    }
                }
                E::ToolInputStart { .. } => {
                    live.flush_all(emit);
                    live.on_part_start();
                    b.saw_tool = true;
                    emit.live(event.clone());
                    batch.push(event);
                }
                E::ToolInputDelta {
                    part, ref delta, ..
                } => {
                    b.tool_in.entry(part).or_default().push_str(delta);
                    live.push(emit, event);
                }
                E::ReasoningStart { part, .. } => {
                    live.flush_all(emit);
                    live.on_part_start();
                    b.reasoning.push((part, String::new()));
                    emit.live(event.clone());
                    batch.push(event);
                }
                E::ReasoningDelta {
                    part, ref delta, ..
                } => {
                    if !(delta.is_empty()
                        || b.finish.is_some()
                        || b.saw_reason
                        || b.saw_text_part
                        || b.saw_tool)
                    {
                        b.saw_reason = true;
                        cp = crate::tool::deadline::current().and_then(|dl| {
                            let (delay, stage) = dl.next_checkpoint(s)?;
                            let left = dl.remaining().saturating_sub(dl.final_window()) / 2;
                            let cap =
                                (stage == Stage::WrapUp).then(|| left.min(Duration::from_secs(90)));
                            let wait = delay.max(dl.reasoning_grace()).max(cap.unwrap_or_default());
                            Some((dl, stage, Box::pin(tokio::time::sleep(wait))))
                        });
                    }
                    open_push(&mut b.reasoning, part, delta);
                    live.push(emit, event);
                }
                E::ReasoningEnd {
                    part,
                    provider_data,
                    ..
                } => {
                    live.flush_part(emit, part);
                    let body = open_take(&mut b.reasoning, part).unwrap_or_default();
                    b.reasoned.push(body.clone());
                    if provider_data.is_some() {
                        b.replayable.push(part);
                    }
                    close_reason(s, m, part, body, provider_data, &mut batch);
                }
                E::ToolCallRequested {
                    part,
                    call,
                    ref name,
                    ref input,
                    ..
                } => {
                    b.saw_tool = true;
                    live.flush_part(emit, part);
                    let raw = b.tool_in.remove(&part).filter(|r| !r.trim().is_empty());
                    let (name, input) = (name.to_string(), input.clone());
                    let raw_input = raw.map(Into::into);
                    b.calls.push(ToolCall {
                        part,
                        call,
                        name,
                        input,
                        raw_input,
                    });
                    batch.push(event);
                }
                ev => {
                    live.flush_all(emit);
                    batch.push(ev);
                }
            }
        }
    }
    live.flush_all(emit);
    b.persist_open(s, m, &mut batch);
    if b.cut.is_some() && !b.replayable.is_empty() {
        batch.extend(b.replayable.iter().map(|&part| E::ReasoningEnd {
            session: s,
            message: m,
            part,
            provider_data: None,
        }));
    }
    if b.preempted {
        let open = incomplete_inputs(&b.calls, &batch);
        batch.retain(
            |event| !matches!(event, E::ToolInputStart { part, .. } if open.contains(part)),
        );
    }
    if !b.calls.is_empty() && b.finish != Some(FinishReason::Cancelled) && !b.preempted {
        emit.emit_before_tools(s, batch, cancel).await?;
    } else if !batch.is_empty() {
        emit.emit(s, batch).await?;
    }
    Ok(())
}
pub fn system_message_events(session: SessionId, message: MessageId, text: String) -> Vec<E> {
    let part = PartId::new();
    vec![
        E::MessageStarted {
            session,
            message,
            role: Role::System,
            agent: None,
            model: None,
        },
        E::TextStart {
            session,
            message,
            part,
        },
        E::TextDelta {
            session,
            message,
            part,
            delta: text,
        },
        E::TextEnd {
            session,
            message,
            part,
        },
        E::MessageFinished {
            session,
            message,
            role: Role::System,
            finish: FinishReason::Stop,
            tokens: None,
            cause: None,
        },
    ]
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::{E as Event, *};
    use std::sync::Mutex;

    #[test]
    fn output_clock_skips_empty_frames_and_only_records_once() {
        let (session, message, part) = (SessionId::new(), MessageId::new(), PartId::new());
        let mut state = State {
            waiting: Some((1, std::time::Instant::now() - Duration::from_secs(11))),
            ..Default::default()
        };
        let text = |s: &str| Event::TextDelta {
            session,
            message,
            part,
            delta: s.into(),
        };
        state.first_output(session, &crate::events::text_start(session, message, part));
        state.first_output(session, &text(""));
        assert!(state.waiting.is_some());
        state.first_output(session, &text("abc"));
        assert!(state.waiting.is_none());
        state.first_output(session, &text("def"));
        assert!(state.waiting.is_none());
        assert!(state.finish.is_none());
    }

    #[derive(Default)]
    struct Sink {
        durable: Mutex<Vec<Event>>,
        live: Mutex<Vec<Event>>,
    }
    impl Emit for Sink {
        fn emit<'a>(
            &'a self,
            _: SessionId,
            evs: Vec<Event>,
        ) -> BoxFuture<'a, Result<(), CoreError>> {
            Box::pin(async move {
                self.durable.lock().unwrap().extend(evs);
                Ok(())
            })
        }
        fn emit_before_tools<'a>(
            &'a self,
            _: SessionId,
            evs: Vec<Event>,
            _: &'a CancellationToken,
        ) -> BoxFuture<'a, Result<(), CoreError>> {
            Box::pin(async move {
                self.durable.lock().unwrap().extend(evs);
                Ok(())
            })
        }
        fn live(&self, ev: Event) {
            self.live.lock().unwrap().push(ev);
        }
    }
    struct Upper;
    impl CompleteText for Upper {
        fn complete<'a>(
            &'a self,
            _: SessionId,
            _: MessageId,
            _: PartId,
            t: String,
        ) -> BoxFuture<'a, Option<String>> {
            Box::pin(async move { Some(t.to_uppercase()) })
        }
    }

    #[tokio::test]
    async fn collect_coalesces_live_deltas_runs_complete_hook_and_records_usage() {
        let (s, m, p, tp, c) = (
            SessionId::new(),
            MessageId::new(),
            PartId::new(),
            PartId::new(),
            ToolCallId::new(),
        );
        let events = vec![Ok(vec![
            crate::events::text_start(s, m, p),
            crate::events::text_delta(s, m, p, "he".into()),
            crate::events::text_delta(s, m, p, "llo".into()),
            crate::events::text_end(s, m, p),
            crate::events::tool_input_start(s, m, tp, c, "read".into()),
            Event::ToolInputDelta {
                session: s,
                message: m,
                part: tp,
                call: c,
                name: "read".into(),
                delta: "{\"a\":1}".into(),
            },
            Event::ToolCallRequested {
                session: s,
                message: m,
                part: tp,
                call: c,
                name: "read".into(),
                input: serde_json::json!({"a":1}),
                provider_data: None,
            },
            Event::MessageFinished {
                session: s,
                message: m,
                role: Role::Assistant,
                finish: FinishReason::ToolCalls,
                tokens: Some(TokenUsage {
                    input: 10,
                    output: 4,
                    ..Default::default()
                }),
                cause: None,
            },
        ])];
        let sink = Sink::default();
        let Ok(round) = collect_batches(
            &sink,
            Some(&Upper),
            s,
            m,
            0,
            &ModelRef::new("p/m"),
            Box::pin(futures::stream::iter(events)),
            &CancellationToken::new(),
        )
        .await
        else {
            panic!("round failed");
        };
        assert_eq!(round.finish, FinishReason::ToolCalls);
        assert_eq!(round.tool_calls.len(), 1);
        assert_eq!(round.tool_calls[0].raw_input.as_deref(), Some("{\"a\":1}"));
        let dur = sink.durable.lock().unwrap();
        assert!(
            dur.iter()
                .any(|e| matches!(e, Event::TextReplace { text, .. } if text == "HELLO"))
        );
        assert!(dur.iter().any(|e| matches!(e, Event::UsageRecorded { .. })));
    }

    fn pending_after_cancel(token: CancellationToken, events: Vec<Event>) -> BatchEventStream {
        use futures::StreamExt as _;
        Box::pin(
            futures::stream::iter(vec![Ok(events)]).chain(futures::stream::once(async move {
                token.cancel();
                std::future::pending::<Result<Vec<Event>, ProviderError>>().await
            })),
        )
    }

    #[tokio::test]
    async fn preempt_before_first_token_seals_without_consuming_stream() {
        let (s, m, p) = (SessionId::new(), MessageId::new(), PartId::new());
        let token = CancellationToken::new();
        token.cancel();
        let sink = Sink::default();
        let stream: BatchEventStream = Box::pin(futures::stream::iter(vec![Ok(vec![
            crate::events::text_start(s, m, p),
            crate::events::text_delta(s, m, p, "late".into()),
            crate::events::text_end(s, m, p),
        ])]));
        let round = collect_priced_batches(
            &sink,
            None,
            s,
            m,
            0,
            &ModelRef::new("p/m"),
            stream,
            &CancellationToken::new(),
            Some(&token),
            None,
            std::time::Instant::now(),
        )
        .await
        .unwrap_or_else(|_| panic!("preempt is not a failure"));
        assert_eq!(round.finish, FinishReason::Stop);
        assert!(round.preempted);
        assert!(round.tool_calls.is_empty());
        assert!(sink.durable.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn preempt_while_waiting_for_first_token_seals_empty_round() {
        let (s, m) = (SessionId::new(), MessageId::new());
        let token = CancellationToken::new();
        let wtoken = token.clone();
        let stream: BatchEventStream = Box::pin(futures::stream::once(async move {
            wtoken.cancel();
            std::future::pending::<Result<Vec<Event>, ProviderError>>().await
        }));
        let sink = Sink::default();
        let round = collect_priced_batches(
            &sink,
            None,
            s,
            m,
            0,
            &ModelRef::new("p/m"),
            stream,
            &CancellationToken::new(),
            Some(&token),
            None,
            std::time::Instant::now(),
        )
        .await
        .unwrap_or_else(|_| panic!("preempt is not a failure"));
        assert_eq!(round.finish, FinishReason::Stop);
        assert!(round.preempted);
        assert!(round.tool_calls.is_empty());
        assert!(round.tokens.is_none());
        assert!(sink.durable.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn preempt_mid_stream_keeps_complete_items_and_drops_incomplete_tool_input() {
        let (s, m, tp, c, rp, xp) = (
            SessionId::new(),
            MessageId::new(),
            PartId::new(),
            ToolCallId::new(),
            PartId::new(),
            PartId::new(),
        );
        let token = CancellationToken::new();
        let events = vec![
            crate::events::reasoning_start(s, m, rp, None),
            crate::events::reasoning_delta(s, m, rp, "thought".into()),
            crate::events::reasoning_end(s, m, rp, None),
            crate::events::text_start(s, m, xp),
            crate::events::text_delta(s, m, xp, "partial".into()),
            crate::events::text_end(s, m, xp),
            crate::events::tool_input_start(s, m, tp, c, "read".into()),
            Event::ToolInputDelta {
                session: s,
                message: m,
                part: tp,
                call: c,
                name: "read".into(),
                delta: "{\"path\":".into(),
            },
        ];
        let sink = Sink::default();
        let round = collect_priced_batches(
            &sink,
            None,
            s,
            m,
            0,
            &ModelRef::new("p/m"),
            pending_after_cancel(token.clone(), events),
            &CancellationToken::new(),
            Some(&token),
            None,
            std::time::Instant::now(),
        )
        .await
        .unwrap_or_else(|_| panic!("preempt is not a failure"));
        assert_eq!(round.finish, FinishReason::Stop);
        assert!(round.preempted);
        assert!(round.tool_calls.is_empty());
        assert!(round.tokens.is_none());
        let dur = sink.durable.lock().unwrap();
        assert!(
            dur.iter()
                .any(|e| matches!(e, Event::TextReplace { text, .. } if text == "partial"))
        );
        assert!(dur.iter().any(|e| matches!(e, Event::ReasoningEnd { .. })));
        assert!(
            !dur.iter()
                .any(|e| matches!(e, Event::ToolInputStart { part, .. } if *part == tp))
        );
        assert!(!dur.iter().any(|e| matches!(e, Event::UsageRecorded { .. })));
    }

    #[tokio::test]
    async fn preempt_after_complete_tool_call_keeps_call_for_kernel_skip() {
        let (s, m, tp, c) = (
            SessionId::new(),
            MessageId::new(),
            PartId::new(),
            ToolCallId::new(),
        );
        let token = CancellationToken::new();
        let events = vec![
            crate::events::tool_input_start(s, m, tp, c, "read".into()),
            Event::ToolInputDelta {
                session: s,
                message: m,
                part: tp,
                call: c,
                name: "read".into(),
                delta: "{\"a\":1}".into(),
            },
            Event::ToolCallRequested {
                session: s,
                message: m,
                part: tp,
                call: c,
                name: "read".into(),
                input: serde_json::json!({"a": 1}),
                provider_data: None,
            },
        ];
        let sink = Sink::default();
        let round = collect_priced_batches(
            &sink,
            None,
            s,
            m,
            0,
            &ModelRef::new("p/m"),
            pending_after_cancel(token.clone(), events),
            &CancellationToken::new(),
            Some(&token),
            None,
            std::time::Instant::now(),
        )
        .await
        .unwrap_or_else(|_| panic!("preempt is not a failure"));
        assert_eq!(round.finish, FinishReason::Stop);
        assert!(round.preempted);
        assert_eq!(round.tool_calls.len(), 1);
        assert_eq!(round.tool_calls[0].call, c);
        assert_eq!(round.tool_calls[0].part, tp);
        let dur = sink.durable.lock().unwrap();
        assert!(
            dur.iter()
                .any(|e| matches!(e, Event::ToolInputStart { .. }))
        );
        assert!(
            dur.iter()
                .any(|e| matches!(e, Event::ToolCallRequested { call, .. } if *call == c))
        );
        assert!(!dur.iter().any(|e| matches!(e, Event::ToolResult { .. })));
    }

    /// Lands a steer while the round finishes a text part, after the provider
    /// already sent the rest of the batch.
    struct SteerOnTextEnd(CancellationToken);
    impl CompleteText for SteerOnTextEnd {
        fn complete<'a>(
            &'a self,
            _: SessionId,
            _: MessageId,
            _: PartId,
            t: String,
        ) -> BoxFuture<'a, Option<String>> {
            self.0.cancel();
            Box::pin(async move { Some(t) })
        }
    }

    /// A steer that lands inside a batch already received keeps how that batch
    /// says the message finished and what it used; the superseded reply parts
    /// after the steer are dropped.
    #[tokio::test]
    async fn a_steer_inside_a_received_batch_keeps_its_finish_and_usage() {
        let (s, m, p, later, tp, c) = (
            SessionId::new(),
            MessageId::new(),
            PartId::new(),
            PartId::new(),
            PartId::new(),
            ToolCallId::new(),
        );
        let used = TokenUsage {
            input: 10,
            output: 4,
            ..Default::default()
        };
        let finished = |finish| Event::MessageFinished {
            session: s,
            message: m,
            role: Role::Assistant,
            finish,
            tokens: Some(used),
            cause: None,
        };
        let reported = Event::UsageRecorded {
            session: s,
            message: Some(m),
            step: Some(0),
            model: ModelRef::new("p/m"),
            purpose: UsagePurpose::Turn,
            tokens: used,
            cost: None,
        };
        let superseded = vec![
            crate::events::text_start(s, m, later),
            crate::events::text_delta(s, m, later, "late".into()),
            crate::events::tool_input_start(s, m, tp, c, "read".into()),
            Event::ToolCallRequested {
                session: s,
                message: m,
                part: tp,
                call: c,
                name: "read".into(),
                input: serde_json::json!({}),
                provider_data: None,
            },
        ];
        // (row, rest of the batch after the text part, finish, preempted); every
        // row keeps the one usage report the batch carries.
        let rows = [
            (
                "refusal",
                vec![finished(FinishReason::Refusal)],
                FinishReason::Refusal,
                false,
            ),
            (
                "error",
                vec![finished(FinishReason::Error)],
                FinishReason::Error,
                false,
            ),
            (
                "usage",
                vec![finished(FinishReason::Stop)],
                FinishReason::Stop,
                true,
            ),
            (
                "superseded parts",
                [superseded, vec![finished(FinishReason::ToolCalls)]].concat(),
                FinishReason::Stop,
                true,
            ),
            ("provider usage", vec![reported], FinishReason::Stop, true),
        ];
        let mut failures = Vec::new();
        for (row, rest, finish, preempted) in rows {
            let token = CancellationToken::new();
            let batch = [
                vec![
                    crate::events::text_start(s, m, p),
                    crate::events::text_delta(s, m, p, "answer".into()),
                    crate::events::text_end(s, m, p),
                ],
                rest,
            ]
            .concat();
            let sink = Sink::default();
            let round = collect_priced_batches(
                &sink,
                Some(&SteerOnTextEnd(token.clone())),
                s,
                m,
                0,
                &ModelRef::new("p/m"),
                Box::pin(futures::stream::iter(vec![Ok(batch)])),
                &CancellationToken::new(),
                Some(&token),
                None,
                std::time::Instant::now(),
            )
            .await
            .unwrap_or_else(|_| panic!("{row}: preempt is not a failure"));
            let dur = sink.durable.lock().unwrap();
            let got = (
                round.finish,
                round.preempted,
                dur.iter()
                    .filter(|e| matches!(e, Event::UsageRecorded { tokens, .. } if *tokens == used))
                    .count(),
            );
            let kept = dur
                .iter()
                .any(|e| matches!(e, Event::TextReplace { text, .. } if text == "answer"));
            let dropped = !dur.iter().any(|e| {
                matches!(e, Event::TextStart { part, .. } | Event::ToolInputStart { part, .. } if *part != p)
                    || matches!(e, Event::ToolCallRequested { .. })
            }) && round.tool_calls.is_empty();
            if got != (finish, preempted, 1) || !kept || !dropped {
                failures.push(format!(
                    "{row}: got {got:?} kept={kept} dropped={dropped}; want {:?}",
                    (finish, preempted, 1)
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[tokio::test]
    async fn preempt_during_stream_error_returns_round_not_failure() {
        let (s, m, p) = (SessionId::new(), MessageId::new(), PartId::new());
        let token = CancellationToken::new();
        let wtoken = token.clone();
        let mut polled = 0u8;
        let stream: BatchEventStream = Box::pin(futures::stream::poll_fn(move |_| match polled {
            0 => {
                polled = 1;
                std::task::Poll::Ready(Some(Ok(vec![
                    crate::events::text_start(s, m, p),
                    crate::events::text_delta(s, m, p, "part".into()),
                ])))
            }
            1 => {
                polled = 2;
                wtoken.cancel();
                std::task::Poll::Ready(Some(Err(ProviderError::StreamInterrupted("boom".into()))))
            }
            _ => std::task::Poll::Pending,
        }));
        let sink = Sink::default();
        let round = collect_priced_batches(
            &sink,
            None,
            s,
            m,
            0,
            &ModelRef::new("p/m"),
            stream,
            &CancellationToken::new(),
            Some(&token),
            None,
            std::time::Instant::now(),
        )
        .await
        .unwrap_or_else(|_| panic!("preempt hides the concurrent stream error"));
        assert_eq!(round.finish, FinishReason::Stop);
        assert!(round.preempted);
        assert!(round.tokens.is_none());
        let dur = sink.durable.lock().unwrap();
        assert!(
            dur.iter()
                .any(|e| matches!(e, Event::TextReplace { text, .. } if text == "part"))
        );
        assert!(!dur.iter().any(|e| matches!(e, Event::UsageRecorded { .. })));
    }

    #[tokio::test]
    async fn cancel_takes_priority_over_preempt() {
        let (s, m, p) = (SessionId::new(), MessageId::new(), PartId::new());
        let cancel = CancellationToken::new();
        let preempt = CancellationToken::new();
        cancel.cancel();
        preempt.cancel();
        let sink = Sink::default();
        let stream: BatchEventStream = Box::pin(futures::stream::iter(vec![Ok(vec![
            crate::events::text_start(s, m, p),
            crate::events::text_delta(s, m, p, "late".into()),
        ])]));
        let round = collect_priced_batches(
            &sink,
            None,
            s,
            m,
            0,
            &ModelRef::new("p/m"),
            stream,
            &cancel,
            Some(&preempt),
            None,
            std::time::Instant::now(),
        )
        .await
        .unwrap_or_else(|_| panic!("cancel is a round"));
        assert_eq!(round.finish, FinishReason::Cancelled);
        assert!(!round.preempted);
    }
}
