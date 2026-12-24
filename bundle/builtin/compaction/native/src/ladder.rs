//! Measure the scoped transcript and read only messages needed for eviction or usage.

use hya_bundle_native_v3::{bundle_config, error};
use hya_bus::context::tool_result_text;
use hya_bus::context_tokens::{CalibratedTokenizer, Tokenizer};
use hya_bus::conversion::{decode_body, decode_usage, encode_event};
use hya_bus::dispatch::host::{rewrite_host, session_store};
use hya_bus::status::{STATUS_INTERNAL, STATUS_INVALID_ARGUMENT};
use hya_bus::tokens::{TokenAccountingMode, TokenSource};
use hya_bus::wire::{self as w, bundle as b, host as h};
use hya_bus::{
    AttachmentData, CallContext, CallError, CompactionStrategy, Event, FinishReason, MessageId,
    Packet, PartId, Role, SessionId,
};

use crate::CompactionReducerState;
use crate::config::{Config, KEEP_RECENT_ENV};
use crate::events::{
    BUNDLE_COMPACTION, CompactionEvent, ContextEvicted, ContextStatusProjection, EvictedPart,
};

const MIN_SPILL_BYTES: usize = 512;
const EVICTED_OUTPUT_NOTICE: &str =
    "[tool output evicted to fit the context window; re-run the tool if you still need it]";
const SPILLED_OUTPUT_PREFIX: &str = "[tool output moved to ";

/// Reports a log change only when it evicted or compacted. Under the
/// threshold it neither measures the transcript nor appends a status.
pub(crate) async fn walk(host: &CallContext<'_>, cx: b::RewriteContext) -> Result<bool, CallError> {
    let (Some(used), Some(threshold)) = (cx.pressure_used, cx.pressure_threshold) else {
        return Ok(false);
    };
    if used <= threshold {
        return Ok(false);
    }
    let config = Config::from_value(&bundle_config(host, BUNDLE_COMPACTION).await?)?
        .apply_env(std::env::var(KEEP_RECENT_ENV).ok().as_deref());
    let events = plan(host, &cx, config, used, threshold).await?;
    if events.is_empty() {
        return Ok(false);
    }
    append(host, cx.rewrite_token, events).await?;
    Ok(true)
}

/// Plans one over-threshold pass. The status rides along only with an
/// eviction or a compaction, so an unchanged window appends nothing.
async fn plan(
    host: &CallContext<'_>,
    cx: &b::RewriteContext,
    config: Config,
    used: u64,
    threshold: u64,
) -> Result<Vec<Event>, CallError> {
    let session = cx
        .session
        .parse::<SessionId>()
        .map_err(|err| error(STATUS_INVALID_ARGUMENT, err.to_string()))?;
    let token = cx.rewrite_token;
    let mut events = Vec::new();
    let messages = measure(host, token).await?;
    let mut tokens = used;
    let mode = match cx.token_accounting() {
        b::TokenAccounting::Provider => TokenAccountingMode::Provider,
        b::TokenAccounting::Estimate => TokenAccountingMode::Estimate,
        _ => TokenAccountingMode::Auto,
    };
    let mut source = TokenSource::Estimate;
    let mut usage_message = None;
    if (mode == TokenAccountingMode::Provider
        || (mode == TokenAccountingMode::Auto && cx.usage_reporting))
        && let Some(index) = messages
            .iter()
            .rposition(|row| row.role() == w::MessageRole::Assistant)
    {
        let reply = read_message(host, cx, &messages, index).await?;
        let row = &reply.message.messages[0];
        if row
            .last_round
            .or(row.tokens)
            .is_some_and(|usage| !decode_usage(usage).is_zero())
        {
            source = TokenSource::Provider;
        }
        usage_message = Some((index, reply));
    }

    let previous = host
        .host()
        .call(
            session_store::READ_EXTENSION_STATE,
            Packet::new(h::ReadExtensionStateRequest {
                session: cx.session.clone(),
                bundle: BUNDLE_COMPACTION.into(),
                field_mask: Some(w::FieldMask {
                    paths: vec!["evicted_parts".into()],
                }),
            }),
        )
        .await?;
    let previous: CompactionReducerState =
        decode_body(&previous, &previous.message.value)?.unwrap_or_default();
    let mut evicted = Vec::new();
    let mut candidate = None;
    // Each pass changes an old part of the prompt, which drops the provider's
    // cache from there on. Free half the threshold so the next pass is far away.
    let target = threshold / 2;
    for (index, part) in stale_outputs(&messages, config.keep_recent, &previous) {
        if tokens <= target {
            break;
        }
        let reply = match &usage_message {
            Some((last, reply)) if *last == index => reply,
            _ => {
                if candidate.as_ref().is_none_or(|(last, _)| *last != index) {
                    candidate = Some((index, read_message(host, cx, &messages, index).await?));
                }
                &candidate.as_ref().ok_or(STATUS_INTERNAL)?.1
            }
        };
        let output = reply.message.messages[0]
            .parts
            .iter()
            .find_map(|candidate| match &candidate.content {
                Some(w::message_part::Content::Tool(tool)) if candidate.part_id == part.part_id => {
                    tool.state.as_ref().and_then(|state| state.output)
                }
                _ => None,
            })
            .ok_or_else(|| {
                error(
                    STATUS_INTERNAL,
                    format!(
                        "tool output {} missing from rewrite transcript",
                        part.part_id
                    ),
                )
            })?;
        let value: serde_json::Value = decode_body(reply, &Some(output))?.ok_or(STATUS_INTERNAL)?;
        let body = tool_result_text(&value);
        if body.starts_with(EVICTED_OUTPUT_NOTICE) || body.starts_with(SPILLED_OUTPUT_PREFIX) {
            continue;
        }
        let mut notice = EVICTED_OUTPUT_NOTICE.to_owned();
        let bytes = value.as_str().map_or(part.bytes, |text| text.len() as u64);
        if bytes >= MIN_SPILL_BYTES as u64 {
            match host
                .host()
                .call(
                    rewrite_host::SPILL,
                    Packet::new(h::SpillRequest {
                        rewrite_token: token,
                        message_id: messages[index].message_id.clone(),
                        part_id: part.part_id.clone(),
                    }),
                )
                .await
            {
                Ok(spill) => {
                    notice = format!(
                        "{SPILLED_OUTPUT_PREFIX}{} to fit the context window; read that handle to retrieve it]",
                        spill.message.uri
                    )
                }
                // A failed artifact write still allows the window to shrink.
                Err(err) if err.code == STATUS_INTERNAL => {}
                Err(err) => return Err(err),
            }
        }
        let footer_body = value
            .get("steer")
            .and_then(serde_json::Value::as_str)
            .filter(|text| text.contains("--- [NEW MAIL"))
            .unwrap_or(&body);
        if let Some(footer) = footer_body.find("--- [NEW MAIL") {
            notice.push('\n');
            notice.push_str(&footer_body[footer..]);
        }
        tokens = tokens
            .saturating_sub(CalibratedTokenizer.count_text(&body) as u64)
            .saturating_add(CalibratedTokenizer.count_text(&notice) as u64);
        evicted.push(EvictedPart {
            part: part
                .part_id
                .parse::<PartId>()
                .map_err(|err| error(STATUS_INTERNAL, err.to_string()))?,
            notice,
        });
    }
    if !evicted.is_empty() {
        events.push(
            CompactionEvent::ContextEvicted(ContextEvicted {
                evicted_parts: evicted.len() as u32,
                parts: evicted,
                tokens_before: used,
                tokens_after: tokens,
                threshold,
            })
            .into_event(session),
        );
    }
    if tokens > threshold
        && let Some((marker, marker_tokens)) = compact(host, cx, session, &messages, tokens).await?
    {
        events.extend(marker);
        tokens = marker_tokens.saturating_add(cx.overhead_tokens);
        source = TokenSource::Estimate;
    }

    if !events.is_empty() {
        events.push(
            CompactionEvent::ContextStatus(ContextStatusProjection {
                tokens,
                source,
                mode,
                threshold,
            })
            .into_event(session),
        );
    }
    Ok(events)
}

async fn read_message(
    host: &CallContext<'_>,
    cx: &b::RewriteContext,
    summaries: &[h::RewriteMessageSize],
    index: usize,
) -> Result<Packet<h::ReadTranscriptResponse, AttachmentData>, CallError> {
    // RewriteHost's lower bound is exclusive. The preceding summary lets us
    // fetch exactly one message without transferring unrelated tool bodies.
    let reply = host
        .host()
        .call(
            rewrite_host::READ_TRANSCRIPT,
            Packet::new(h::ReadTranscriptRequest {
                session: cx.session.clone(),
                range: Some(w::MessageRange {
                    after_message_id: index
                        .checked_sub(1)
                        .map(|previous| summaries[previous].message_id.clone()),
                    limit: 1,
                    ..Default::default()
                }),
                ..Default::default()
            }),
        )
        .await?;
    if !matches!(reply.message.messages.as_slice(), [row] if row.message_id == summaries[index].message_id)
    {
        return Err(error(
            STATUS_INTERNAL,
            "rewrite transcript did not return the requested message",
        ));
    }
    Ok(reply)
}

fn stale_outputs<'a>(
    messages: &'a [h::RewriteMessageSize],
    keep_recent: usize,
    previous: &CompactionReducerState,
) -> Vec<(usize, &'a h::RewritePartSize)> {
    let keep_messages = keep_recent.saturating_add(usize::from(
        messages
            .last()
            .is_some_and(|message| message.role() == w::MessageRole::Assistant),
    ));
    let mut latest_todo = None;
    let mut candidates = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        for part in &message.parts {
            if part.kind == "tool"
                && part.bytes > 0
                && !previous.evicted_parts.contains_key(&part.part_id)
            {
                if part.tool.as_deref() == Some(hya_bus::context::TODO_TOOL) {
                    latest_todo = Some(&part.part_id);
                }
                candidates.push((index, part));
            }
        }
    }
    let step_cut = candidates.len().saturating_sub(keep_recent);
    let message_cut = messages.len().saturating_sub(keep_messages);
    candidates
        .into_iter()
        .enumerate()
        .filter(|(rank, (index, part))| {
            (*rank < step_cut || *index < message_cut) && Some(&part.part_id) != latest_todo
        })
        .map(|(_, candidate)| candidate)
        .collect()
}

pub(crate) async fn compact_now(
    host: &CallContext<'_>,
    cx: b::RewriteContext,
) -> Result<bool, CallError> {
    let session = cx
        .session
        .parse::<SessionId>()
        .map_err(|err| error(STATUS_INVALID_ARGUMENT, err.to_string()))?;
    let messages = measure(host, cx.rewrite_token).await?;
    let Some((events, _)) = compact(
        host,
        &cx,
        session,
        &messages,
        cx.pressure_used.unwrap_or_default(),
    )
    .await?
    else {
        return Ok(false);
    };
    append(host, cx.rewrite_token, events).await?;
    Ok(true)
}

async fn measure(
    host: &CallContext<'_>,
    rewrite_token: u64,
) -> Result<Vec<h::RewriteMessageSize>, CallError> {
    Ok(host
        .host()
        .call(
            rewrite_host::MEASURE,
            Packet::new(h::MeasureRequest { rewrite_token }),
        )
        .await?
        .message
        .messages)
}

async fn append(
    host: &CallContext<'_>,
    rewrite_token: u64,
    events: Vec<Event>,
) -> Result<(), CallError> {
    let mut packet = Packet::<_, AttachmentData>::new(h::AppendRewriteRequest {
        rewrite_token,
        events: Vec::with_capacity(events.len()),
    });
    for event in events {
        let encoded = encode_event(&mut packet, &event)?;
        packet.message.events.push(encoded);
    }
    host.host().call(rewrite_host::APPEND, packet).await?;
    host.host()
        .call(
            rewrite_host::COMPLETE,
            Packet::new(h::CompleteRewriteRequest { rewrite_token }),
        )
        .await?;
    Ok(())
}

async fn compact(
    host: &CallContext<'_>,
    cx: &b::RewriteContext,
    session: SessionId,
    messages: &[h::RewriteMessageSize],
    input_tokens_est: u64,
) -> Result<Option<(Vec<Event>, u64)>, CallError> {
    let (Some(first), Some(last)) = (messages.first(), messages.last()) else {
        return Ok(None);
    };
    let reply = match host
        .host()
        .call(
            rewrite_host::COMPACT_WINDOW,
            Packet::new(h::CompactRewriteRequest {
                rewrite_token: cx.rewrite_token,
            }),
        )
        .await
    {
        // A failed provider compaction leaves the remaining reduction to the kernel.
        Err(err) if err.code == STATUS_INTERNAL => return Ok(None),
        result => result?,
    };
    let Some(body) = reply.message.marker_body else {
        return Ok(None);
    };
    let body = String::from_utf8(reply.attachment(&body)?.bytes.clone())
        .map_err(|err| error(STATUS_INTERNAL, err.to_string()))?;
    let message = MessageId::new();
    let tokens =
        hya_bus::context_tokens::TokenAccounting::default().estimate(&[hya_bus::Message::System {
            id: message,
            content: body.clone(),
        }]) as u64;
    let mut events = marker_events(session, message, body);
    events.push(Event::ContextCompacted {
        session,
        message,
        strategy: CompactionStrategy::Native,
        from_message: first
            .message_id
            .parse::<MessageId>()
            .map_err(|err| error(STATUS_INTERNAL, err.to_string()))?,
        to_message: last
            .message_id
            .parse::<MessageId>()
            .map_err(|err| error(STATUS_INTERNAL, err.to_string()))?,
        folded_count: messages.len() as u32,
        input_tokens_est,
        threshold: cx.pressure_threshold.unwrap_or_default(),
        step_cut: None,
    });
    Ok(Some((events, tokens)))
}
fn marker_events(session: SessionId, message: MessageId, text: String) -> Vec<Event> {
    let part = PartId::new();
    vec![
        Event::MessageStarted {
            session,
            message,
            role: Role::System,
            agent: None,
            model: None,
        },
        Event::TextStart {
            session,
            message,
            part,
        },
        Event::TextDelta {
            session,
            message,
            part,
            delta: text,
        },
        Event::TextEnd {
            session,
            message,
            part,
        },
        Event::MessageFinished {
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
mod tests {
    use super::*;
    use hya_bus::test_host::TestHost;

    #[test]
    fn selects_stale_steps_inside_the_current_message_and_keeps_latest_todo() {
        let part = |id: &str, tool: &str, bytes| h::RewritePartSize {
            part_id: id.into(),
            bytes,
            kind: "tool".into(),
            tool: Some(tool.into()),
        };
        let messages = [h::RewriteMessageSize {
            message_id: "current".into(),
            role: w::MessageRole::Assistant as i32,
            tokens: 4000,
            parts: vec![
                part("old", "read", 4000),
                part("previously spilled", "read", 4000),
                part("active todo", "todo", 4000),
                part("recent", "read", 4000),
            ],
        }];
        let mut previous = CompactionReducerState::default();
        std::sync::Arc::make_mut(&mut previous.evicted_parts)
            .insert("previously spilled".into(), "notice".into());
        let ids = stale_outputs(&messages, 1, &previous)
            .into_iter()
            .map(|(_, part)| part.part_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["old"]);
    }

    #[tokio::test]
    async fn rewrite_now_calls_route_native_compaction_and_completes_staged_events()
    -> Result<(), CallError> {
        let host = TestHost::new(BUNDLE_COMPACTION);
        let session = SessionId::new();
        host.script(
            rewrite_host::MEASURE,
            Ok(Packet::new(h::MeasureResponse {
                messages: vec![h::RewriteMessageSize {
                    message_id: MessageId::new().to_string(),
                    role: w::MessageRole::User as i32,
                    tokens: 4000,
                    parts: Vec::new(),
                }],
                projection_revision: 1,
            })),
        )?;
        let mut reply = Packet::new(h::CompactWindowResponse::default());
        reply.message.marker_body = Some(reply.attach(AttachmentData {
            media: 2,
            bytes: b"native marker".to_vec(),
        })?);
        host.script(rewrite_host::COMPACT_WINDOW, Ok(reply))?;
        host.script(rewrite_host::APPEND, Ok(Packet::default()))?;
        host.script(rewrite_host::COMPLETE, Ok(Packet::default()))?;
        assert!(
            compact_now(
                &host.context(),
                b::RewriteContext {
                    session: session.to_string(),
                    rewrite_token: 3,
                    ..Default::default()
                }
            )
            .await?
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "ladder/regressions.rs"]
mod regressions;
