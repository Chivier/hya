//! Transcript replay policies: reasoning replay, tool results, and compaction markers.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write;

use serde_json::Value;

use crate::domain::{Message, ModelRef, Part, PartId, TodoItem, ToolPartState};

/// Kernel todo tool name.
pub const TODO_TOOL: &str = "todo";
/// Prefix of the rendered todo list.
pub const TODO_LIST_HEADER: &str = "Current todos:";
/// System-message prefix of compacted context.
pub const COMPACT_CONTEXT_MARKER: &str = "HYA_COMPACTED_CONTEXT";
/// System-message prefix written after `POST /responses/compact`.
pub const RESPONSES_COMPACT_ITEMS_MARKER: &str = "<<<RESPONSES_COMPACT_ITEMS>>>";
/// `provider_data` type for chat `delta.reasoning_content`.
pub const REASONING_CONTENT_TYPE: &str = "reasoning_content";
/// `provider_data` type for Google Gemini `thought: true`.
pub const GOOGLE_THOUGHT_TYPE: &str = "google_thought";
/// `provider_data` type for Google Gemini trailing `thoughtSignature`.
pub const GOOGLE_TEXT_SIGNATURE_TYPE: &str = "google_text_signature";
/// Opening of the notice sent after a reasoning-only step hit a deadline stage.
pub const REASONING_DEADLINE_NOTICE_PREFIX: &str =
    "[hya] Reasoning interrupted at budget checkpoint:";

const NO_CRITERIA: &str = "No todo list is recorded. Use the todo tool now to record this task's completion criteria, each a checkable end state, with its current status; the list is kept verbatim through later rewrites.";
const KEPT_RESULTS: &str = "Completed items below stand: do not redo them unless a tool result contradicts one. Record further results in the list as you obtain them.";
const MAX_ROUND_IMAGE_BYTES: usize = 2 * 1024 * 1024;

/// Render the full list for a tool result or a compaction marker.
#[must_use]
pub fn render_todos(items: &[TodoItem]) -> String {
    if items.is_empty() {
        return format!("{TODO_LIST_HEADER} (empty)");
    }
    let mut out = TODO_LIST_HEADER.to_string();
    for i in items {
        let _ = write!(out, "\n- #{} [{}] {}", i.id, i.status.as_str(), i.content);
    }
    out
}
/// The goal section of a rewrite or compaction marker.
#[must_use]
pub fn marker_criteria(items: &[TodoItem]) -> String {
    if items.is_empty() {
        NO_CRITERIA.into()
    } else {
        format!("{KEPT_RESULTS}\n\n{}", render_todos(items))
    }
}
/// A marker body without its trailing goal section.
#[must_use]
pub fn without_marker_criteria(body: &str) -> &str {
    [
        format!("\n\n{TODO_LIST_HEADER}"),
        format!("\n\n{NO_CRITERIA}"),
    ]
    .iter()
    .filter_map(|s| body.rfind(s.as_str()))
    .max()
    .map_or(body, |at| {
        body[..at]
            .strip_suffix(KEPT_RESULTS)
            .and_then(|r| r.strip_suffix("\n\n"))
            .unwrap_or(&body[..at])
    })
}
/// Split off the `#variant` and find where a pinned `@version` or `@preset/...`
/// starts, or the end of the reference without one.
fn split_reference(model: &ModelRef) -> (&str, usize) {
    let s = model.as_str();
    let head = s
        .rsplit_once('#')
        .filter(|(_, v)| !v.is_empty())
        .map_or(s, |(h, _)| h);
    // An `@` that starts a path segment belongs to the id, as in `@cf/qwen/qwq-32b`.
    let at = head
        .match_indices('@')
        .map(|(at, _)| at)
        .find(|&at| at > 0 && !head[..at].ends_with('/'))
        .unwrap_or(head.len());
    (head, at)
}
/// The id a provider receives for a model reference: no provider path and no
/// `#variant`, but still the pinned `@version` or `@preset/...`.
#[must_use]
pub fn wire_model_id(model: &ModelRef) -> &str {
    let (head, at) = split_reference(model);
    &head[head[..at].rfind('/').map_or(0, |i| i + 1)..]
}
/// Normalize a model reference to its bare upstream model id, for comparison and
/// capability lookup. Send [`wire_model_id`] to a provider instead.
#[must_use]
pub fn bare_model_id(model: &ModelRef) -> &str {
    let (head, at) = split_reference(model);
    head[..at]
        .rsplit_once('/')
        .map_or(&head[..at], |(_, tail)| tail)
}
/// Whether two model references identify the same upstream model.
#[must_use]
pub fn same_model_id(a: &ModelRef, b: &ModelRef) -> bool {
    bare_model_id(a) == bare_model_id(b)
}

/// Which reasoning parts a route replays into its next request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReasoningReplayPolicy {
    /// Omit reasoning parts.
    None,
    /// Send only provider-native reasoning payloads.
    ProviderData,
    /// Send signed current-turn reasoning text and metadata. Models that also
    /// keep earlier turns report it in their usage, which raises the estimate.
    SignedCurrentTurn,
    /// Send `reasoning_content` text on every turn.
    ReasoningContent,
    /// Replay Google Gemini thought parts and thought signatures.
    GoogleThought,
}

/// Prefix for a transient prompt following an observed tool outcome.
pub const TOOL_RECOVERY_NOTICE_PREFIX: &str = "[hya] Tool feedback:";

/// Whether `text` is an ephemeral harness notice rendered as a trailing `Message::User`.
#[must_use]
pub fn is_harness_transient_notice_text(text: &str) -> bool {
    const PFX: [&str; 7] = [
        "[Execution updates]\n",
        TOOL_RECOVERY_NOTICE_PREFIX,
        "[hya] Reasoning replay notice:",
        REASONING_DEADLINE_NOTICE_PREFIX,
        "[hya] Goal checkpoint:",
        "[hya] Completion check, sent once before this run ends.",
        "[hya] Your last turn ended with thinking only:",
    ];
    PFX.iter().any(|p| text.starts_with(p))
        || text.strip_prefix("HEADLESS RUN — ").is_some_and(|r| {
            ["TIME: ", "FINAL ", "clock: "]
                .iter()
                .any(|k| r.starts_with(k))
        })
}

/// Index of the latest non-transient user message carrying text.
#[must_use]
pub fn current_turn_start(messages: &[Message]) -> Option<usize> {
    messages.iter().rposition(|m| {
        let Message::User { parts, .. } = m else {
            return false;
        };
        let mut texts = parts.iter().filter_map(|p| match p {
            Part::Text { text, .. } if !text.is_empty() => Some(text.as_str()),
            _ => None,
        });
        let Some(first) = texts.next() else {
            return false;
        };
        // A prefix may straddle text parts. Only join them in that case.
        let Some(second) = texts.next() else {
            return !is_harness_transient_notice_text(first);
        };
        let mut joined = String::from(first);
        joined.push_str(second);
        joined.extend(texts);
        !is_harness_transient_notice_text(&joined)
    })
}

fn non_empty_str(v: &Value, k: &str) -> bool {
    v.get(k)
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
}
fn pdata_ty(d: &Value) -> Option<&str> {
    d.get("type").and_then(Value::as_str)
}

impl ReasoningReplayPolicy {
    /// Whether the route's encoder sends `part` at `idx`.
    #[must_use]
    pub fn replays(self, turn_start: Option<usize>, idx: usize, part: &Part) -> bool {
        let Part::Reasoning {
            provider_data: Some(d),
            ..
        } = part
        else {
            return false;
        };
        match self {
            Self::None => false,
            Self::ProviderData => true,
            Self::SignedCurrentTurn => {
                turn_start.is_some_and(|s| idx > s)
                    && match pdata_ty(d) {
                        Some("thinking") => non_empty_str(d, "signature"),
                        Some("redacted_thinking") => non_empty_str(d, "data"),
                        _ => false,
                    }
            }
            Self::ReasoningContent => pdata_ty(d) == Some(REASONING_CONTENT_TYPE),
            Self::GoogleThought => match pdata_ty(d) {
                Some(t) if t == GOOGLE_THOUGHT_TYPE => true,
                Some(t) if t == GOOGLE_TEXT_SIGNATURE_TYPE => non_empty_str(d, "thought_signature"),
                _ => false,
            },
        }
    }
    /// Whether replaying prior reasoning expands the next request's reported prompt tokens.
    #[must_use]
    pub fn expands_next_prompt(self) -> bool {
        matches!(self, Self::ProviderData | Self::ReasoningContent)
    }
}

/// Text of a completed tool result before attachment notices.
#[must_use]
pub fn tool_result_text(v: &Value) -> Cow<'_, str> {
    v.as_str()
        .or_else(|| v.get("output").and_then(Value::as_str))
        .map_or_else(|| Cow::Owned(v.to_string()), Cow::Borrowed)
}
/// Notice appended when the tool-result size cap dropped an attachment.
#[must_use]
pub fn tool_attachment_limit_notice(output: &Value) -> Option<&'static str> {
    (output.get("metadata").and_then(|m| m.get("attachmentsTruncated")) == Some(&Value::Bool(true))).then_some(
        "\n\n[An attachment of this result was dropped by the size limit and is not shown to you. Inspect the file with a program instead.]",
    )
}

/// Which tool-result images one request sends.
pub struct ToolImageReplay<'a> {
    send: bool,
    round: HashSet<&'a PartId>,
    attached: HashSet<(&'a PartId, usize)>,
}
impl<'a> ToolImageReplay<'a> {
    /// Compute the images to attach from the last step of the last assistant message.
    #[must_use]
    pub fn new(messages: &'a [Message], send: bool) -> Self {
        let (mut round, mut attached) = (HashSet::new(), HashSet::new());
        let last = messages.iter().rev().find_map(|m| match m {
            Message::Assistant {
                parts,
                last_step_start,
                ..
            } => Some((parts, *last_step_start)),
            _ => None,
        });
        if send && let Some((parts, Some(start))) = last {
            let mut used = 0usize;
            for part in parts.iter().skip(start) {
                if let Part::Tool {
                    id,
                    state: ToolPartState::Completed { output, .. },
                    ..
                } = part
                {
                    round.insert(id);
                    for (idx, _, data) in attached_images(output) {
                        used = used.saturating_add(data.len());
                        if attached.is_empty() || used <= MAX_ROUND_IMAGE_BYTES {
                            attached.insert((id, idx));
                        }
                    }
                }
            }
        }
        Self {
            send,
            round,
            attached,
        }
    }
    /// Whether this request carries at least one tool-result image attachment.
    #[must_use]
    pub fn has_attached(&self) -> bool {
        !self.attached.is_empty()
    }
    /// Image candidates for a completed result as `(mime, data, omission_notice)`.
    pub fn attachments<'o>(
        &self,
        part: &PartId,
        output: &'o Value,
        accepts: impl Fn(&str, &str) -> bool,
    ) -> impl Iterator<Item = (&'o str, &'o str, Option<String>)> {
        attached_images(output).map(move |(i, mime, data)| {
            let not_shown = || format!("\n\n[The image attached to this result ({mime}) is not shown to you. Inspect it with a program instead (an image library, OCR, a conversion to text).]");
            let notice = if self.send && self.attached.contains(&(part, i)) {
                (!accepts(mime, data)).then(not_shown)
            } else if self.send && self.round.contains(part) {
                Some(format!("\n\n[The image attached to this result ({mime}) was not shown: this step's images exceed what one request can carry. Read it again in a later step, fewer images at a time.]"))
            } else if self.send {
                Some(format!("\n\n[An image is sent to you only in the request right after the call that produced it; later requests, like this one, carry this note instead. This is the normal course, not a failure. To look at the image of this result ({mime}), make the call again (for a file: read it again).]"))
            } else {
                Some(not_shown())
            };
            (mime, data, notice)
        })
    }
}

fn attached_images(output: &Value) -> impl Iterator<Item = (usize, &str, &str)> {
    output
        .get("attachments")
        .and_then(Value::as_array)
        .into_iter()
        .flat_map(|a| a.iter().enumerate())
        .filter_map(|(i, a)| {
            let (mime, data) = (a.get("mime")?.as_str()?, a.get("url")?.as_str()?);
            mime.starts_with("image/").then_some((i, mime, data))
        })
}
