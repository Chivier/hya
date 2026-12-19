//! Shared helpers for encoding stored tool parts into provider wire formats.

pub use super::media::image_url;
/// Which stored tool-result images a request may carry.
pub use hya_bus::context::ToolImageReplay as ToolImages;
use hya_bus::context::{tool_attachment_limit_notice, tool_result_text};
use hya_bus::{PartId, ToolCallId, ToolPartState};
use serde_json::Value;

/// Tool arguments in any tool state.
pub fn tool_input(state: &ToolPartState) -> &Value {
    match state {
        ToolPartState::Pending { input }
        | ToolPartState::Running { input }
        | ToolPartState::Completed { input, .. }
        | ToolPartState::Error { input, .. } => input,
    }
}

/// A tool's result as the model of one request receives it.
pub struct ToolResult<'a> {
    /// Result text, with notices for attachments that are not sent.
    pub text: String,
    /// Whether the tool failed.
    pub is_error: bool,
    /// Images to send with the result as `(media type, data)`, already
    /// accepted by [`image_url`].
    pub images: Vec<(&'a str, &'a str)>,
}

/// Render the stored tool result of tool part `part` for one request.
///
/// The stored result is model-independent: an image attachment either goes
/// with the result or the text says it is not shown, so a session replayed
/// with another model is told the truth. A pending or running state should not
/// reach the encoder, but is handled so request pairing (every call needs a
/// result) never breaks.
pub fn tool_result<'a>(
    part: &PartId,
    state: &'a ToolPartState,
    images: &ToolImages<'_>,
) -> ToolResult<'a> {
    let (text, is_error) = match state {
        ToolPartState::Completed { output, .. } => {
            let mut text = tool_result_text(output).into_owned();
            let mut sent = Vec::new();
            for (mime, data, notice) in images.attachments(part, output, |mime, data| {
                super::media::image_url(mime, data).is_ok()
            }) {
                if let Some(notice) = notice {
                    text.push_str(&notice);
                } else {
                    sent.push((mime, data));
                }
            }
            if let Some(notice) = tool_attachment_limit_notice(output) {
                text.push_str(notice);
            }
            return ToolResult {
                text,
                is_error: false,
                images: sent,
            };
        }
        ToolPartState::Error { message, value, .. } => {
            (error_value_to_text(message, value.as_ref()), true)
        }
        ToolPartState::Running { .. } | ToolPartState::Pending { .. } => {
            ("(no result)".to_string(), true)
        }
    };
    ToolResult {
        text,
        is_error,
        images: Vec::new(),
    }
}

fn error_value_to_text(message: &str, value: Option<&Value>) -> String {
    match value {
        Some(Value::Array(_) | Value::Object(_)) => value
            .and_then(|v| serde_json::to_string(v).ok())
            .unwrap_or_else(|| message.to_string()),
        Some(Value::String(s)) => s.clone(),
        Some(value) => value.to_string(),
        None => message.to_string(),
    }
}

/// Key of the input a decoder records for a tool call whose argument text is
/// not valid JSON: `{"invalid_json_arguments": {"text": <raw>, "error": <parser error>}}`.
const INVALID_ARGUMENTS: &str = "invalid_json_arguments";

/// The parser error of a tool call whose recorded input is the marker for
/// argument text that was not valid JSON; `None` for any other input. A model
/// that sends the marker shape itself as its arguments is rejected the same way.
#[must_use]
pub fn invalid_tool_arguments(input: &Value) -> Option<&str> {
    input.get(INVALID_ARGUMENTS)?.get("error")?.as_str()
}

/// One streamed tool call being assembled by a decoder.
pub struct ToolAsm {
    /// Part id of the call.
    pub part: PartId,
    /// Canonical call id.
    pub call: ToolCallId,
    /// Tool name.
    pub name: String,
    /// Argument text received so far.
    pub args: String,
    /// Whether `ToolInputStart` was emitted.
    pub started: bool,
    /// Whether `ToolCallRequested` was emitted.
    pub requested: bool,
    /// Upstream state replayed with the call.
    pub provider_data: Option<Value>,
}

impl ToolAsm {
    /// A call with fresh ids and no arguments.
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

    /// Set one field of the call's upstream state.
    pub fn set_provider_field(&mut self, key: &str, value: Value) {
        let map = self
            .provider_data
            .get_or_insert_with(|| Value::Object(serde_json::Map::new()));
        if let Some(obj) = map.as_object_mut() {
            obj.insert(key.to_string(), value);
        }
    }
    /// The call's input. Argument text that is not valid JSON becomes the
    /// [`invalid_tool_arguments`] marker, so the call is recorded and fails at
    /// dispatch instead of failing the round; empty text stays a decode error.
    ///
    /// # Errors
    /// [`super::ProviderError::Decode`] when no argument text arrived.
    pub fn input(&self) -> Result<Value, super::ProviderError> {
        match serde_json::from_str(&self.args) {
            Ok(input) => Ok(input),
            Err(error) if self.args.is_empty() => Err(super::ProviderError::Decode(format!(
                "tool {} arguments: {error}",
                self.name
            ))),
            Err(error) => Ok(serde_json::json!({
                INVALID_ARGUMENTS: {"text": self.args, "error": error.to_string()}
            })),
        }
    }

    /// Append argument text and return its `ToolInputDelta` event.
    pub fn delta(
        &mut self,
        session: hya_bus::SessionId,
        message: hya_bus::MessageId,
        delta: &str,
    ) -> hya_bus::Event {
        self.args.push_str(delta);
        hya_bus::Event::ToolInputDelta {
            session,
            message,
            part: self.part,
            call: self.call,
            name: hya_bus::ToolName::new(&self.name),
            delta: delta.to_string(),
        }
    }
}

/// The call id to send upstream: the upstream id recorded in
/// `provider_data` when replaying to the same model, else the canonical id.
#[must_use]
pub fn wire_tool_call_id<'a>(
    call_id: &ToolCallId,
    provider_data: Option<&'a Value>,
    same_model: bool,
) -> std::borrow::Cow<'a, str> {
    if same_model
        && let Some(upstream) = provider_data
            .and_then(|data| data.get("call_id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
    {
        return std::borrow::Cow::Borrowed(upstream);
    }
    std::borrow::Cow::Owned(call_id.to_string())
}

/// Walk user text and media in order; each protocol supplies its wire blocks.
/// Returns the joined text, the blocks, and whether media was present.
///
/// # Errors
/// The first error of `media_block`.
pub fn user_content(
    parts: &[hya_bus::Part],
    text_block: impl Fn(&str) -> Value,
    media_block: impl Fn(&str, &str) -> Result<Value, super::ProviderError>,
) -> Result<(String, Vec<Value>, bool), super::ProviderError> {
    let mut text = String::new();
    let mut blocks = Vec::new();
    let mut has_media = false;
    for part in parts {
        match part {
            hya_bus::Part::Text { text: value, .. } => {
                text.push_str(value);
                if !value.is_empty() {
                    blocks.push(text_block(value));
                }
            }
            hya_bus::Part::Media {
                media_type, data, ..
            } => {
                has_media = true;
                blocks.push(media_block(media_type, data)?);
            }
            _ => {}
        }
    }
    Ok((text, blocks, has_media))
}

/// Split after a run of tools when the next replayed text/reasoning part begins.
/// Protocol-specific reasoning admission determines whether it is a boundary.
#[must_use]
pub fn assistant_clusters(
    parts: &[hya_bus::Part],
    reasoning_boundary: impl Fn(&hya_bus::Part) -> bool,
) -> Vec<&[hya_bus::Part]> {
    let mut clusters = Vec::new();
    let mut start = 0;
    let mut tools = false;
    for (index, part) in parts.iter().enumerate() {
        let boundary = matches!(part, hya_bus::Part::Text { .. })
            || (matches!(part, hya_bus::Part::Reasoning { .. }) && reasoning_boundary(part));
        if tools && boundary {
            clusters.push(&parts[start..index]);
            start = index;
            tools = false;
        }
        if matches!(part, hya_bus::Part::Tool { .. }) {
            tools = true;
        }
    }
    clusters.push(&parts[start..]);
    clusters
}
