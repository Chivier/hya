//! Reasoning deadline guard at the round collector boundary.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Mutex;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::{StreamExt, stream};
use hya_backend::core_kernel::CoreError;
use hya_backend::core_kernel::kernel::{DeadlineCut, Emit, round};
use hya_backend::provider::{EventStream, ProviderError};
use hya_backend::tool::deadline::{self, Stage};
use hya_native_v3_wire::domain::{
    Event, FinishReason, ModelRef, PartId, Role, SessionId, TokenUsage,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::deadline_stream::{BUDGET, FINAL, Turn, WRAP_UP, secs};

/// Deliver events at their scheduled time on the paused clock.
fn paced(events: impl Iterator<Item = (Duration, Event)> + Send + 'static) -> EventStream {
    let start = Instant::now() - deadline::current().unwrap().elapsed();
    stream::iter(events)
        .then(move |(at, event)| async move {
            tokio::time::sleep_until(start + at).await;
            Ok(event)
        })
        .boxed()
}

#[derive(Default)]
struct Log(Mutex<Vec<Event>>);

impl Emit for Log {
    fn emit<'a>(
        &'a self,
        _session: SessionId,
        events: Vec<Event>,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            self.0.lock().unwrap().extend(events);
            Ok(())
        })
    }

    fn emit_before_tools<'a>(
        &'a self,
        session: SessionId,
        events: Vec<Event>,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move { self.emit(session, events).await })
    }

    fn live(&self, event: Event) {
        self.0.lock().unwrap().push(event);
    }
}

async fn collect(
    turn: Turn,
    events: impl Iterator<Item = (Duration, Event)> + Send + 'static,
) -> (round::Round, Vec<Event>) {
    let (result, log) = collect_stream(turn, paced(events)).await;
    let round = result.unwrap_or_else(|failure| panic!("round failed: {}", failure.error));
    (round, log)
}

async fn collect_stream(
    turn: Turn,
    stream: EventStream,
) -> (Result<round::Round, round::Failure>, Vec<Event>) {
    let log = Log::default();
    let round = round::collect(
        &log,
        None,
        turn.session,
        turn.message,
        0,
        &ModelRef::new("paced/model"),
        stream,
        &CancellationToken::new(),
    )
    .await;
    (round, log.0.into_inner().unwrap())
}

async fn reasoning_deadline_drains_at_most_sixteen_ready_frames() {
    for finish_frame in [16, 17] {
        let from = secs(600);
        let at = from + secs(90);
        let _d = deadline::install_scoped_with_elapsed(BUDGET, from);
        let turn = Turn::new();
        let part = PartId::new();
        let mut events = turn.reasoning(from, part, "draft", false);
        events.extend((1..finish_frame).map(|_| {
            (
                at,
                Event::ReasoningDelta {
                    session: turn.session,
                    message: turn.message,
                    part,
                    delta: "x".into(),
                },
            )
        }));
        let tokens = TokenUsage {
            output: 42,
            ..TokenUsage::default()
        };
        events.push((
            at,
            Event::MessageFinished {
                session: turn.session,
                message: turn.message,
                role: Role::Assistant,
                finish: FinishReason::Length,
                tokens: Some(tokens),
                cause: None,
            },
        ));
        let (round, log) = collect(turn, events.into_iter()).await;
        if finish_frame == 16 {
            assert_eq!(round.deadline_cut, None);
            assert_eq!(round.finish, FinishReason::Length);
            assert_eq!(round.tokens, Some(tokens));
            assert!(log.iter().any(|event| matches!(
                event, Event::UsageRecorded { tokens: recorded, .. } if *recorded == tokens
            )));
        } else {
            let cut = round
                .deadline_cut
                .expect("frame 17 exceeds the drain limit");
            assert_eq!(cut.stage, Stage::WrapUp);
            assert_eq!(cut.reasoning, format!("draft{}", "x".repeat(16)));
            assert_eq!(round.tokens, None);
            let mut streamed = String::new();
            let mut replaced = false;
            for event in log {
                match event {
                    Event::ReasoningDelta { delta, .. } => {
                        assert!(!replaced);
                        streamed.push_str(&delta);
                    }
                    Event::ReasoningReplace { text, .. } => {
                        assert_eq!(streamed, text);
                        assert_eq!(streamed, cut.reasoning);
                        replaced = true;
                    }
                    _ => {}
                }
            }
            assert!(replaced);
        }
    }
}

async fn reasoning_deadline_preserves_ready_eof_and_error() {
    for error in [false, true] {
        let from = secs(600);
        let _d = deadline::install_scoped_with_elapsed(BUDGET, from);
        let turn = Turn::new();
        let part = PartId::new();
        let at = Instant::now() + secs(90);
        let tail = stream::once(async move {
            tokio::time::sleep_until(at).await;
            stream::iter(error.then(|| Err(ProviderError::Decode("bad frame".into()))))
        })
        .flatten();
        let stream = paced(turn.reasoning(from, part, "draft", false).into_iter())
            .chain(tail)
            .boxed();
        let (result, log) = collect_stream(turn, stream).await;
        if error {
            let Err(failure) = result else {
                panic!("ready provider error was lost");
            };
            assert!(matches!(failure.error, CoreError::Provider(error)
                if matches!(error.as_ref(), ProviderError::Decode(message) if message == "bad frame")));
        } else {
            let round = result.unwrap_or_else(|failure| panic!("round failed: {}", failure.error));
            assert_eq!(round.deadline_cut, None);
            assert_eq!(round.finish, FinishReason::Stop);
        }
        assert!(log.iter().any(|event| matches!(
            event, Event::ReasoningReplace { text, .. } if text == "draft"
        )));
    }
}

/// Round-level reasoning guard: untold-stage cut,
/// disarming on text/tool/first-byte/finish, and reasoning grace windows.
async fn round_reasoning_guard_cuts_and_disarms() {
    // 1. Reasoning-only stream runs until WrapUp and persists open thought.
    {
        let _d = deadline::install_scoped(BUDGET);
        let turn = Turn::new();
        let (closed, open) = (PartId::new(), PartId::new());
        let mut events = turn.reasoning(secs(0), closed, "plan the parser", true);
        events.extend(turn.reasoning(secs(0), open, "", false));
        let (round, log) = collect(
            turn,
            events.into_iter().chain(turn.think_on(secs(0), open, "x")),
        )
        .await;
        let elapsed = deadline::current().unwrap().elapsed();
        assert!(
            (WRAP_UP..WRAP_UP + secs(1)).contains(&elapsed),
            "{elapsed:?}"
        );
        assert!(round.tool_calls.is_empty());
        assert_eq!(round.finish, FinishReason::Stop);
        let Some(DeadlineCut { stage, reasoning }) = round.deadline_cut else {
            panic!("reasoning-only stream passed WrapUp");
        };
        assert_eq!(stage, Stage::WrapUp);
        assert_eq!(
            deadline::current()
                .unwrap()
                .next_checkpoint(turn.session)
                .unwrap(),
            (Duration::ZERO, Stage::WrapUp)
        );
        let thought = reasoning
            .strip_prefix("plan the parser\n\n")
            .unwrap_or_else(|| panic!("{reasoning}"));
        assert!(
            (116..=117).contains(&thought.len()) && thought.chars().all(|c| c == 'x'),
            "{thought}"
        );
        assert!(log.iter().any(|event| matches!(
            event,
            Event::ReasoningReplace { part, text, .. } if *part == open && text == thought
        )));
    }

    // 2. Text before WrapUp disarms the guard.
    {
        let _d = deadline::install_scoped(BUDGET);
        let turn = Turn::new();
        let mut events = turn.reasoning(secs(0), PartId::new(), "draft", true);
        let part = PartId::new();
        let Turn { session, message } = turn;
        events.push((
            secs(10),
            Event::TextStart {
                session,
                message,
                part,
            },
        ));
        events.extend((2..140).map(|n| {
            (
                secs(5 * n),
                Event::TextDelta {
                    session,
                    message,
                    part,
                    delta: "word ".to_string(),
                },
            )
        }));
        events.push((
            secs(700),
            Event::TextEnd {
                session,
                message,
                part,
            },
        ));
        events.push(turn.finished(secs(700), FinishReason::Stop));
        let (round, _) = collect(turn, events.into_iter()).await;
        assert!(deadline::current().unwrap().elapsed() >= secs(700));
        assert_eq!(round.deadline_cut, None);
        assert_eq!(round.finish, FinishReason::Stop);
    }

    // 3. Reasoning can continue until tool input starts before WrapUp, even if
    // the call is requested after WrapUp.
    {
        let _d = deadline::install_scoped(BUDGET);
        let turn = Turn::new();
        let mut events = turn.reasoning(secs(0), PartId::new(), "need a file", true);
        events.extend(turn.tool_call(secs(500), secs(700)));
        let (round, _) = collect(turn, events.into_iter()).await;
        assert!(deadline::current().unwrap().elapsed() >= secs(700));
        assert_eq!(round.deadline_cut, None);
        assert_eq!(round.tool_calls.len(), 1);
    }

    // 4. Waiting for first byte (no reasoning before text) is never cut.
    {
        let _d = deadline::install_scoped(BUDGET);
        let turn = Turn::new();
        let mut events = turn.text(secs(600), "answer");
        events.push(turn.finished(secs(600), FinishReason::Stop));
        let (round, _) = collect(turn, events.into_iter()).await;
        assert!(deadline::current().unwrap().elapsed() >= secs(600));
        assert_eq!(round.deadline_cut, None);
    }

    // 5. A finished step on an open stream can continue past WrapUp.
    {
        let _d = deadline::install_scoped(BUDGET);
        let turn = Turn::new();
        let part = PartId::new();
        let Turn { session, message } = turn;
        let mut events = turn.reasoning(secs(0), part, "out of room", false);
        events.push(turn.finished(secs(100), FinishReason::Length));
        events.push((
            secs(700),
            Event::ReasoningDelta {
                session,
                message,
                part,
                delta: String::new(),
            },
        ));
        let (round, _) = collect(turn, events.into_iter()).await;
        assert!(deadline::current().unwrap().elapsed() >= secs(700));
        assert_eq!(round.finish, FinishReason::Length);
        assert_eq!(round.deadline_cut, None);
    }
}

async fn wrap_up_allows_45_seconds_of_reasoning_before_tool_call() {
    for from in [WRAP_UP - secs(5), secs(600)] {
        let _d = deadline::install_scoped(BUDGET);
        let turn = Turn::new();
        let part = PartId::new();
        let mut events = turn.reasoning(from, part, "look up the format", false);
        events.extend(turn.think_on(from, part, " then").take(9));
        events.extend(turn.tool_call(from + secs(45), from + secs(45)));
        let (round, _) = collect(turn, events.into_iter()).await;
        assert_eq!(round.deadline_cut, None, "from={from:?}");
        assert_eq!(round.finish, FinishReason::ToolCalls);
        assert_eq!(round.tool_calls.len(), 1);
    }
}

async fn reasoning_only_steps_cut_at_wrap_up_and_final() {
    for (from, wait, stage) in [
        (secs(600), secs(90), Stage::WrapUp),
        (FINAL, secs(27), Stage::Final),
    ] {
        let _d = deadline::install_scoped(BUDGET);
        let turn = Turn::new();
        let part = PartId::new();
        let events = turn
            .reasoning(from, part, "compare the options", false)
            .into_iter()
            .chain(turn.think_on(from, part, " again").take(4))
            .chain(turn.tool_call(from + secs(95), from + secs(95)));
        let (round, log) = collect(turn, events).await;
        let elapsed = deadline::current().unwrap().elapsed();
        assert!(
            (from + wait..from + wait + secs(1)).contains(&elapsed),
            "{stage:?}: {elapsed:?}"
        );
        assert!(round.tool_calls.is_empty());
        assert_eq!(round.finish, FinishReason::Stop);
        let cut = round.deadline_cut.expect("reasoning-only step was cut");
        assert_eq!(cut.stage, stage);
        assert_eq!(
            cut.reasoning,
            format!("compare the options{}", " again".repeat(4))
        );
        assert!(log.iter().any(|event| matches!(
            event, Event::ReasoningReplace { text, .. } if text == &cut.reasoning
        )));
    }
}

async fn ready_output_at_reasoning_deadline_preserves_round() {
    for tool in [false, true] {
        let from = secs(600);
        let at = from + secs(90);
        let _d = deadline::install_scoped_with_elapsed(BUDGET, from);
        let turn = Turn::new();
        let Turn { session, message } = turn;
        let part = PartId::new();
        let provider_data = Some(serde_json::json!({"encrypted_content": "replay"}));
        let tokens = TokenUsage {
            input: 100,
            output: 40,
            ..TokenUsage::default()
        };
        let mut events = turn.reasoning(from, part, "look up the format", false);
        events.push((
            at,
            Event::ReasoningEnd {
                session,
                message,
                part,
                provider_data: provider_data.clone(),
            },
        ));
        let finish = if tool {
            events.extend(turn.tool_call(at, at));
            events.pop();
            FinishReason::ToolCalls
        } else {
            events.extend(turn.text(at, "answer"));
            FinishReason::Stop
        };
        events.push((
            at,
            Event::MessageFinished {
                session,
                message,
                role: Role::Assistant,
                finish,
                tokens: Some(tokens),
                cause: None,
            },
        ));
        let (round, log) = collect(turn, events.into_iter()).await;
        assert_eq!(round.deadline_cut, None);
        assert_eq!(round.finish, finish);
        assert_eq!(round.tokens, Some(tokens));
        assert_eq!(round.tool_calls.len(), usize::from(tool));
        assert!(log.iter().any(|event| matches!(
            event,
            Event::ReasoningEnd { provider_data: data, .. } if data == &provider_data
        )));
        assert!(log.iter().any(|event| matches!(
            event, Event::UsageRecorded { tokens: recorded, .. } if *recorded == tokens
        )));
        if !tool {
            assert!(log.iter().any(|event| matches!(
                event, Event::TextReplace { text, .. } if text == "answer"
            )));
        }
    }
}

// Consolidated scenario suites.
#[tokio::test(start_paused = true)]
async fn reasoning_deadline_guard_suite_1() {
    reasoning_deadline_drains_at_most_sixteen_ready_frames().await;
    reasoning_deadline_preserves_ready_eof_and_error().await;
    round_reasoning_guard_cuts_and_disarms().await;
}

#[tokio::test(start_paused = true)]
async fn reasoning_deadline_guard_suite_2() {
    wrap_up_allows_45_seconds_of_reasoning_before_tool_call().await;
    reasoning_only_steps_cut_at_wrap_up_and_final().await;
    ready_output_at_reasoning_deadline_preserves_round().await;
}
