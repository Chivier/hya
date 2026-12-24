use super::*;
use hya_bus::conversion::{encode_message, json};
use hya_bus::test_host::TestHost;
use hya_bus::{AgentName, Message, ModelRef, Part, ToolCallId, ToolName, ToolPartState};
use serde_json::{Value, json as value};

struct Round {
    host: TestHost,
    context: b::RewriteContext,
    messages: Vec<Message>,
}

impl Round {
    fn new(messages: Vec<Message>) -> Self {
        let session = SessionId::new();
        let host = TestHost::new(BUNDLE_COMPACTION);
        host.seed(session, Vec::new());
        Self {
            host,
            context: b::RewriteContext {
                session: session.to_string(),
                rewrite_token: 3,
                pressure_used: Some(4_000),
                pressure_threshold: Some(1_000),
                ..Default::default()
            },
            messages,
        }
    }

    fn measure(&self) -> Result<(), CallError> {
        self.host.script(
            rewrite_host::MEASURE,
            Ok(Packet::new(h::MeasureResponse {
                projection_revision: 1,
                messages: self
                    .messages
                    .iter()
                    .map(|message| {
                        let (role, parts) = match message {
                            Message::Assistant { parts, .. } => {
                                (w::MessageRole::Assistant, parts.as_slice())
                            }
                            Message::User { parts, .. } => (w::MessageRole::User, parts.as_slice()),
                            _ => (w::MessageRole::System, &[][..]),
                        };
                        h::RewriteMessageSize {
                            message_id: message.id().to_string(),
                            role: role as i32,
                            tokens: 400,
                            parts: parts
                                .iter()
                                .filter_map(|part| match part {
                                    Part::Tool {
                                        id, name, state, ..
                                    } => Some(h::RewritePartSize {
                                        part_id: id.to_string(),
                                        tool: Some(name.to_string()),
                                        kind: "tool".into(),
                                        bytes: match state {
                                            ToolPartState::Completed { output, .. } => {
                                                output.to_string().len() as u64
                                            }
                                            _ => 0,
                                        },
                                    }),
                                    _ => None,
                                })
                                .collect(),
                        }
                    })
                    .collect(),
            })),
        )
    }

    fn read(&self, index: usize) -> Result<(), CallError> {
        let mut response = Packet::new(h::ReadTranscriptResponse {
            projection_revision: 1,
            ..Default::default()
        });
        let message = encode_message(&mut response, &self.messages[index])?;
        response.message.messages.push(message);
        self.host
            .script(rewrite_host::READ_TRANSCRIPT, Ok(response))
    }

    fn spill(&self, artifact: &str) -> Result<(), CallError> {
        self.host.script(
            rewrite_host::SPILL,
            Ok(Packet::new(h::SpillResponse {
                uri: format!("artifact://{artifact}"),
                bytes: 512,
            })),
        )
    }

    fn compact_reply(&self, marker: Option<&str>) -> Result<(), CallError> {
        let mut response = Packet::new(h::CompactWindowResponse::default());
        response.message.marker_body = marker
            .map(|body| {
                response.attach(AttachmentData {
                    media: 2,
                    bytes: body.as_bytes().to_vec(),
                })
            })
            .transpose()?;
        self.host.script(rewrite_host::COMPACT_WINDOW, Ok(response))
    }

    async fn plan(&self, keep_recent: usize) -> Result<Vec<Event>, CallError> {
        self.measure()?;
        let (Some(used), Some(threshold)) =
            (self.context.pressure_used, self.context.pressure_threshold)
        else {
            unreachable!()
        };
        plan(
            &self.host.context(),
            &self.context,
            Config { keep_recent },
            used,
            threshold,
        )
        .await
    }
}

fn assistant(parts: Vec<Part>) -> Message {
    Message::Assistant {
        id: MessageId::new(),
        agent: AgentName::new("test"),
        model: ModelRef::new("test/model"),
        parts,
        last_round: None,
        tokens: None,
        finish: None,
        last_step_start: None,
    }
}

fn tool(name: &str, body: impl Into<String>) -> Part {
    Part::Tool {
        id: PartId::new(),
        call_id: ToolCallId::new(),
        name: ToolName::new(name),
        state: ToolPartState::Completed {
            input: value!({"path":"file.txt"}),
            output: Value::String(body.into()),
            time_ms: 1,
        },
        provider_data: None,
    }
}

fn eviction(events: &[Event]) -> Option<ContextEvicted> {
    events.iter().find_map(|event| match event {
        Event::Extension {
            kind,
            bundle,
            payload,
            ..
        } => match CompactionEvent::from_parts(bundle, kind, payload) {
            Some(CompactionEvent::ContextEvicted(evicted)) => Some(evicted),
            _ => None,
        },
        _ => None,
    })
}

#[track_caller]
fn required_eviction(events: &[Event]) -> ContextEvicted {
    let Some(evicted) = eviction(events) else {
        panic!(
            "missing context eviction in {} planned events",
            events.len()
        );
    };
    evicted
}

fn status(events: &[Event]) -> ContextStatusProjection {
    let Some(Event::Extension { payload, .. }) = events.last() else {
        panic!("missing context status");
    };
    serde_json::from_value(payload.clone())
        .unwrap_or_else(|err| panic!("invalid context status: {err}"))
}

#[tokio::test]
async fn eviction_preserves_mail_notice_and_skips_it_on_a_later_pass() -> Result<(), CallError> {
    let footer =
        "--- [NEW MAIL · answer or acknowledge via dm] ---\n[mail from scout] child failed";
    let mut round = Round::new(vec![assistant(vec![tool(
        "read",
        format!("{}\n\n{footer}", "big ".repeat(300)),
    )])]);
    round.read(0)?;
    round.spill("scout-report")?;
    round.compact_reply(None)?;
    let first = required_eviction(&round.plan(0).await?);
    let notice = &first.parts[0].notice;
    assert!(notice.starts_with("[tool output moved to artifact://scout-report"));
    assert_eq!(notice.split_once('\n').map(|(_, body)| body), Some(footer));

    let Message::Assistant { parts, .. } = &mut round.messages[0] else {
        unreachable!()
    };
    let Part::Tool {
        state: ToolPartState::Completed { output, .. },
        ..
    } = &mut parts[0]
    else {
        unreachable!()
    };
    *output = value!(notice);
    round.read(0)?;
    round.compact_reply(None)?;
    assert!(eviction(&round.plan(0).await?).is_none());
    Ok(())
}

#[tokio::test]
async fn eviction_keeps_only_the_newest_todo_result_when_both_are_stale() -> Result<(), CallError> {
    let older = tool("todo", "first pending");
    let Part::Tool { id, .. } = older else {
        unreachable!()
    };
    let round = Round::new(vec![
        assistant(vec![older]),
        assistant(vec![tool("todo", "first completed")]),
        assistant(vec![tool("read", "recent")]),
    ]);
    round.read(0)?;
    round.compact_reply(None)?;
    let evicted = required_eviction(&round.plan(1).await?);
    assert_eq!(
        evicted.parts,
        [EvictedPart {
            part: id,
            notice: EVICTED_OUTPUT_NOTICE.into()
        }]
    );
    Ok(())
}

#[tokio::test]
async fn eviction_spills_old_tool_steps_inside_active_assistant() -> Result<(), CallError> {
    let parts = (0..4)
        .map(|index| tool("read", format!("{} {index}", "line ".repeat(120))))
        .collect();
    let round = Round::new(vec![assistant(parts)]);
    round.read(0)?;
    round.spill("one")?;
    round.spill("two")?;
    round.compact_reply(None)?;
    let evicted = required_eviction(&round.plan(2).await?);
    assert_eq!(evicted.evicted_parts, 2);
    let Message::Assistant { parts, .. } = &round.messages[0] else {
        unreachable!()
    };
    for (part, (expected, artifact)) in evicted.parts.iter().zip(parts.iter().zip(["one", "two"])) {
        let Part::Tool {
            id,
            state: ToolPartState::Completed { input, .. },
            ..
        } = expected
        else {
            unreachable!()
        };
        assert_eq!(part.part, *id);
        assert!(part.notice.contains(&format!("artifact://{artifact}")));
        assert_eq!(input["path"], "file.txt");
    }
    assert!(evicted.tokens_after < evicted.tokens_before);
    Ok(())
}

#[tokio::test]
async fn small_bodies_use_the_lossy_notice_without_creating_an_artifact() -> Result<(), CallError> {
    let round = Round::new(vec![assistant(vec![tool("read", "small")])]);
    round.read(0)?;
    round.compact_reply(None)?;
    let evicted = required_eviction(&round.plan(0).await?);
    assert_eq!(evicted.parts[0].notice, EVICTED_OUTPUT_NOTICE);
    assert!(evicted.tokens_after >= evicted.tokens_before);
    Ok(())
}

#[tokio::test]
async fn eviction_falls_back_to_the_lossy_notice_when_a_spill_fails() -> Result<(), CallError> {
    let round = Round::new(vec![assistant(vec![tool("read", "old ".repeat(200))])]);
    round.read(0)?;
    round
        .host
        .script(rewrite_host::SPILL, Err(STATUS_INTERNAL.into()))?;
    round.compact_reply(None)?;
    let evicted = required_eviction(&round.plan(0).await?);
    assert_eq!(evicted.parts[0].notice, EVICTED_OUTPUT_NOTICE);
    Ok(())
}

#[tokio::test]
async fn eviction_skips_parts_already_in_the_reducer_snapshot() -> Result<(), CallError> {
    let part = tool("read", "stored".repeat(120));
    let Part::Tool { id, .. } = part else {
        unreachable!()
    };
    let round = Round::new(vec![assistant(vec![part])]);
    let mut response = Packet::new(h::ReadExtensionStateResponse::default());
    response.message.value = Some(json(
        &mut response,
        &value!({"evicted_parts":{ (id.to_string()): EVICTED_OUTPUT_NOTICE }}),
    )?);
    round
        .host
        .script(session_store::READ_EXTENSION_STATE, Ok(response))?;
    round.compact_reply(None)?;
    assert!(eviction(&round.plan(0).await?).is_none());
    Ok(())
}

#[tokio::test]
async fn eviction_that_fits_the_budget_avoids_native_compaction() -> Result<(), CallError> {
    let mut round = Round::new(vec![assistant(vec![tool(
        "read",
        "old output ".repeat(550),
    )])]);
    round.context.pressure_used = Some(1_800);
    round.read(0)?;
    round.spill("fits")?;
    let events = round.plan(0).await?;
    assert!(required_eviction(&events).tokens_after <= 1_000);
    assert_eq!(events.len(), 2);
    Ok(())
}

#[tokio::test]
async fn native_compaction_follows_eviction_if_the_window_still_overflows() -> Result<(), CallError>
{
    let round = Round::new(vec![assistant(vec![tool("read", "old ".repeat(200))])]);
    round.read(0)?;
    round.spill("old-output")?;
    round.compact_reply(Some("native compressed window"))?;
    let events = round.plan(0).await?;
    let evicted = required_eviction(&events);
    assert!(matches!(events[events.len() - 2], Event::ContextCompacted {
        strategy: CompactionStrategy::Native, input_tokens_est, folded_count: 1, ..
    } if input_tokens_est == evicted.tokens_after));
    assert!(status(&events).tokens < 1_000);
    Ok(())
}

/// One eviction that fits the budget, so the status keeps its usage source.
async fn pass(round: &Round) -> Result<ContextStatusProjection, CallError> {
    round.read(0)?;
    round.spill("fits")?;
    let events = round.plan(0).await?;
    assert_eq!(events.len(), 2);
    Ok(status(&events))
}

#[tokio::test]
async fn context_status_reports_estimates_until_a_provider_reports_usage() -> Result<(), CallError>
{
    let mut round = Round::new(vec![assistant(vec![tool(
        "read",
        "old output ".repeat(550),
    )])]);
    round.context.pressure_used = Some(1_800);
    round.context.usage_reporting = true;
    let first = pass(&round).await?;
    assert_eq!(
        (first.source, first.mode, first.threshold),
        (TokenSource::Estimate, TokenAccountingMode::Auto, 1_000)
    );
    let Message::Assistant { last_round, .. } = &mut round.messages[0] else {
        unreachable!()
    };
    *last_round = Some(hya_bus::TokenUsage {
        input: 400,
        ..Default::default()
    });
    assert_eq!(pass(&round).await?.source, TokenSource::Provider);
    round.context.token_accounting = b::TokenAccounting::Estimate as i32;
    assert_eq!(pass(&round).await?.source, TokenSource::Estimate);
    Ok(())
}

#[tokio::test]
async fn native_compaction_failure_leaves_the_remaining_rewrite_to_the_kernel()
-> Result<(), CallError> {
    let round = Round::new(vec![assistant(vec![])]);
    round
        .host
        .script(rewrite_host::COMPACT_WINDOW, Err(STATUS_INTERNAL.into()))?;
    assert!(round.plan(0).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn eviction_copies_structured_output_footer_without_metadata() -> Result<(), CallError> {
    let mut part = tool("read", "");
    let Part::Tool {
        state: ToolPartState::Completed { output, .. },
        ..
    } = &mut part
    else {
        unreachable!()
    };
    let footer =
        "--- [NEW MAIL · answer or acknowledge via dm] ---\n[mail from scout] fix is ready";
    *output = value!({
        "output":format!("{}\n\n{footer}", "details ".repeat(100)),
        "metadata":{"content":"large unrelated duplicate".repeat(50)}
    });
    let round = Round::new(vec![assistant(vec![part])]);
    round.read(0)?;
    round.spill("structured")?;
    round.compact_reply(None)?;
    let evicted = required_eviction(&round.plan(0).await?);
    assert_eq!(
        evicted.parts[0]
            .notice
            .split_once('\n')
            .map(|(_, body)| body),
        Some(footer)
    );
    Ok(())
}

#[tokio::test]
async fn eviction_preserves_steer_field_on_a_tool_result_without_text() -> Result<(), CallError> {
    let mut part = tool("read", "");
    let Part::Tool {
        state: ToolPartState::Completed { output, .. },
        ..
    } = &mut part
    else {
        unreachable!()
    };
    let footer = "--- [NEW MAIL]\n[mail from worker] ready";
    *output = value!({"result":3,"steer":footer,"other":"unrelated"});
    let round = Round::new(vec![assistant(vec![part])]);
    round.read(0)?;
    round.compact_reply(None)?;
    let evicted = required_eviction(&round.plan(0).await?);
    assert_eq!(
        evicted.parts[0].notice,
        format!("{EVICTED_OUTPUT_NOTICE}\n{footer}")
    );
    Ok(())
}

#[tokio::test]
async fn an_under_budget_window_neither_measures_nor_appends() -> Result<(), CallError> {
    // Nothing is scripted: a measure, read or append would fail the call.
    let mut round = Round::new(vec![assistant(vec![tool(
        "read",
        "old output ".repeat(450),
    )])]);
    round.context.pressure_used = Some(1_000);
    assert!(!walk(&round.host.context(), round.context.clone()).await?);
    round.context.pressure_used = None;
    assert!(!walk(&round.host.context(), round.context).await?);
    Ok(())
}

#[tokio::test]
async fn lossy_notices_from_an_existing_transcript_are_idempotent() -> Result<(), CallError> {
    let round = Round::new(vec![assistant(vec![tool("read", EVICTED_OUTPUT_NOTICE)])]);
    round.read(0)?;
    round.compact_reply(None)?;
    assert!(eviction(&round.plan(0).await?).is_none());
    Ok(())
}

#[tokio::test]
async fn eviction_stops_at_half_the_threshold() -> Result<(), CallError> {
    let parts = (0..4)
        .map(|index| tool("read", format!("{} {index}", "old output ".repeat(220))))
        .collect();
    let mut round = Round::new(vec![assistant(parts)]);
    round.context.pressure_used = Some(1_300);
    round.context.pressure_threshold = Some(1_000);
    round.read(0)?;
    round.spill("first")?;
    round.spill("second")?;
    let events = round.plan(1).await?;
    let evicted = required_eviction(&events);
    assert_eq!(evicted.evicted_parts, 2, "the third stale output stays");
    assert!(evicted.tokens_after <= 500);
    assert_eq!(events.len(), 2);
    Ok(())
}

#[tokio::test]
async fn one_eviction_leaves_room_for_many_rounds() -> Result<(), CallError> {
    let output = |index: usize| tool("read", format!("{} {index}", "old output ".repeat(220)));
    let count = |message: &Message| -> u64 {
        let Message::Assistant { parts, .. } = message else {
            unreachable!()
        };
        parts
            .iter()
            .map(|part| match part {
                Part::Tool {
                    state: ToolPartState::Completed { output, .. },
                    ..
                } => CalibratedTokenizer.count_text(&tool_result_text(output)) as u64,
                _ => 0,
            })
            .sum()
    };
    let mut message = assistant((0..40).map(output).collect());
    let threshold = count(&message) * 98 / 100;
    let mut rewrites = 0;
    for index in 0..12 {
        let used = count(&message);
        if used > threshold {
            let mut round = Round::new(vec![message.clone()]);
            round.context.pressure_used = Some(used);
            round.context.pressure_threshold = Some(threshold);
            round.read(0)?;
            for spill in 0..40 {
                round.spill(&format!("{index}-{spill}"))?;
            }
            let evicted = required_eviction(&round.plan(6).await?);
            let Message::Assistant { parts, .. } = &mut message else {
                unreachable!()
            };
            for part in parts {
                if let Part::Tool {
                    id,
                    state: ToolPartState::Completed { output, .. },
                    ..
                } = part
                    && let Some(done) = evicted.parts.iter().find(|done| done.part == *id)
                {
                    *output = Value::String(done.notice.clone());
                }
            }
            rewrites += 1;
        }
        let Message::Assistant { parts, .. } = &mut message else {
            unreachable!()
        };
        parts.push(output(40 + index));
    }
    assert_eq!(rewrites, 1);
    Ok(())
}
