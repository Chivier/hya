use crate::provider::ProviderError;
pub use crate::provider::media::image_url;
pub use hya_native_v3_wire::domain::context::ToolImageReplay as ToolImages;
use hya_native_v3_wire::domain::{
    Event, MessageId, Part, PartId, SessionId, ToolCallId, ToolName, ToolPartState,
    context::{tool_attachment_limit_notice, tool_result_text},
};
use serde_json::{Map, Value, json};
use std::borrow::Cow;

const INVALID_ARGUMENTS: &str = "invalid_json_arguments";

pub struct ToolResult<'a> {
    pub text: String,
    pub is_error: bool,
    pub images: Vec<(&'a str, &'a str)>,
}

pub struct ToolAsm {
    pub part: PartId,
    pub call: ToolCallId,
    pub name: String,
    pub args: String,
    pub started: bool,
    pub requested: bool,
    pub provider_data: Option<Value>,
}

pub(crate) fn push_coalesced(out: &mut Vec<Event>, ev: Event) {
    match (out.last_mut(), &ev) {
        (
            Some(Event::TextDelta {
                part: a, delta: d, ..
            }),
            Event::TextDelta {
                part: b, delta: s, ..
            },
        )
        | (
            Some(Event::ReasoningDelta {
                part: a, delta: d, ..
            }),
            Event::ReasoningDelta {
                part: b, delta: s, ..
            },
        )
        | (
            Some(Event::ToolInputDelta {
                part: a, delta: d, ..
            }),
            Event::ToolInputDelta {
                part: b, delta: s, ..
            },
        ) if a == b => {
            d.push_str(s);
            return;
        }
        _ => {}
    }
    out.push(ev);
}

pub fn tool_input(state: &ToolPartState) -> &Value {
    match state {
        ToolPartState::Pending { input }
        | ToolPartState::Running { input }
        | ToolPartState::Completed { input, .. }
        | ToolPartState::Error { input, .. } => input,
    }
}

#[must_use]
pub fn invalid_tool_arguments(input: &Value) -> Option<&str> {
    input.get(INVALID_ARGUMENTS)?.get("error")?.as_str()
}

#[must_use]
pub fn wire_tool_call_id<'a>(
    call_id: &ToolCallId,
    pd: Option<&'a Value>,
    same: bool,
) -> Cow<'a, str> {
    if same
        && let Some(id) = pd
            .and_then(|d| d.get("call_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    {
        return Cow::Borrowed(id);
    }
    Cow::Owned(call_id.to_string())
}

pub fn tool_result<'a>(
    part: &PartId,
    state: &'a ToolPartState,
    images: &ToolImages<'_>,
) -> ToolResult<'a> {
    let result = tool_result_view(part, state, images);
    ToolResult {
        text: result.text.into_owned(),
        is_error: result.is_error,
        images: result.images,
    }
}

pub(super) struct ToolResultView<'a> {
    pub text: Cow<'a, str>,
    pub is_error: bool,
    pub images: Vec<(&'a str, &'a str)>,
}

pub(super) fn tool_result_view<'a>(
    part: &PartId,
    state: &'a ToolPartState,
    images: &ToolImages<'_>,
) -> ToolResultView<'a> {
    match state {
        ToolPartState::Completed { output, .. } => {
            let (mut text, mut sent) = (tool_result_text(output), Vec::new());
            for (m, d, n) in images.attachments(part, output, |m, d| image_url(m, d).is_ok()) {
                if let Some(n) = n {
                    text.to_mut().push_str(&n);
                } else {
                    sent.push((m, d));
                }
            }
            if let Some(n) = tool_attachment_limit_notice(output) {
                text.to_mut().push_str(n);
            }
            ToolResultView {
                text,
                is_error: false,
                images: sent,
            }
        }
        ToolPartState::Error { message, value, .. } => ToolResultView {
            text: match value.as_ref() {
                Some(Value::Array(_) | Value::Object(_)) => value
                    .as_ref()
                    .and_then(|v| serde_json::to_string(v).ok())
                    .map_or_else(|| Cow::Borrowed(message.as_str()), Cow::Owned),
                Some(Value::String(s)) => Cow::Borrowed(s),
                Some(v) => Cow::Owned(v.to_string()),
                None => Cow::Borrowed(message),
            },
            is_error: true,
            images: Vec::new(),
        },
        ToolPartState::Running { .. } | ToolPartState::Pending { .. } => ToolResultView {
            text: "(no result)".into(),
            is_error: true,
            images: Vec::new(),
        },
    }
}

pub fn user_content(
    parts: &[Part],
    tb: impl Fn(&str) -> Value,
    mb: impl Fn(&str, &str) -> Result<Value, ProviderError>,
) -> Result<(String, Vec<Value>, bool), ProviderError> {
    let (text, blocks, media) = user_parts(parts, tb, mb)?;
    Ok((text.into_owned(), blocks, media))
}

pub(super) fn user_parts<'a, B>(
    parts: &'a [Part],
    tb: impl Fn(&'a str) -> B,
    mb: impl Fn(&'a str, &'a str) -> Result<B, ProviderError>,
) -> Result<(Cow<'a, str>, Vec<B>, bool), ProviderError> {
    let (mut text, mut blocks, mut has_media) = (Cow::Borrowed(""), Vec::new(), false);
    for p in parts {
        match p {
            Part::Text { text: v, .. } => {
                if !v.is_empty() {
                    if text.is_empty() {
                        text = Cow::Borrowed(v);
                    } else {
                        text.to_mut().push_str(v);
                    }
                    blocks.push(tb(v));
                }
            }
            Part::Media {
                media_type, data, ..
            } => {
                has_media = true;
                blocks.push(mb(media_type, data)?);
            }
            _ => {}
        }
    }
    Ok((text, blocks, has_media))
}

#[must_use]
pub fn assistant_clusters(parts: &[Part], rb: impl Fn(&Part) -> bool) -> Vec<&[Part]> {
    let (mut out, mut start, mut tools) = (Vec::new(), 0, false);
    for (i, p) in parts.iter().enumerate() {
        if tools
            && (matches!(p, Part::Text { .. }) || (matches!(p, Part::Reasoning { .. }) && rb(p)))
        {
            out.push(&parts[start..i]);
            (start, tools) = (i, false);
        } else if matches!(p, Part::Tool { .. }) {
            tools = true;
        }
    }
    out.push(&parts[start..]);
    out
}

impl ToolAsm {
    #[must_use]
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self {
            part: PartId::new(),
            call: ToolCallId::new(),
            name: String::new(),
            args: String::new(),
            started: false,
            requested: false,
            provider_data: None,
        }
    }

    pub fn set_provider_field(&mut self, key: &str, value: Value) {
        if let Some(o) = self
            .provider_data
            .get_or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
        {
            o.insert(key.into(), value);
        }
    }

    /// Empty arguments mean a parameterless call, unless the output was cut off.
    #[must_use]
    pub fn input(&self, truncated: bool) -> Value {
        match serde_json::from_slice(self.args.as_bytes()) {
            Ok(v) => v,
            Err(_) if self.args.is_empty() && !truncated => json!({}),
            Err(e) => json!({ INVALID_ARGUMENTS: {"text": self.args, "error": e.to_string()} }),
        }
    }

    pub fn delta(&mut self, session: SessionId, message: MessageId, delta: &str) -> Event {
        self.args.push_str(delta);
        Event::ToolInputDelta {
            session,
            message,
            part: self.part,
            call: self.call,
            name: ToolName::new(&self.name),
            delta: delta.into(),
        }
    }
}
