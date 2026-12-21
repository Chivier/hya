use hya_bus::{Message, MessageId, ModelRef, Part, SessionId};
use serde_json::{Value, json};

use crate::codec::catalog_discovery::models_resource_url;
use crate::codec::compact::parse_responses_compact_items;
use crate::codec::media::image_url;
use crate::codec::wire::{ToolImages, tool_input, tool_result};
use crate::codec::{
    CatalogFailure, CompactWire, CompletionRequest, Decoder, MessageContext, MessageRows, Protocol,
    ProviderError, ReasoningEffort,
};

use crate::OpenAiResponsesDecoder;

/// Responses upstreams (OpenAI) reject `max_output_tokens` below 16.
pub const RESPONSES_MIN_OUTPUT_TOKENS: u32 = 16;

/// OpenAI Responses API request encoder + stream decoder factory (`kind: openai-response`).
pub struct OpenAiResponsesProtocol;

/// `/responses/compact` over the Responses input items.
pub struct ResponsesCompactWire;

impl CompactWire for ResponsesCompactWire {
    fn endpoint(&self, base: &str) -> String {
        format!("{base}/responses/compact")
    }

    fn encode(
        &self,
        messages: &[Message],
        system: Option<&str>,
        model_id: &str,
        images: bool,
    ) -> Result<Value, ProviderError> {
        // Encode the same input window the create path would send.
        let target = ModelRef::new(model_id);
        let mut input = encode_input_items_for_model(messages, images, Some(&target))?;
        if let Some(system) = system.filter(|s| !s.is_empty()) {
            // Prefer instructions-equivalent as a system item at the front when
            // the compact endpoint is given an explicit system prompt.
            input.insert(0, json!({"role": "system", "content": system}));
        }
        Ok(json!({
            "model": model_id,
            "input": input,
        }))
    }

    fn parse(&self, payload: &Value) -> Result<Vec<Value>, ProviderError> {
        payload
            .get("output")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| {
                ProviderError::Decode("responses compact reply missing output array".to_string())
            })
    }
}

/// Reasoning labels of one row: the first non-empty string under one of
/// `keys` of each object in `levels`.
#[must_use]
pub fn level_labels(levels: Option<&Value>, keys: [&str; 2]) -> Vec<String> {
    levels
        .and_then(Value::as_array)
        .map(|levels| {
            levels
                .iter()
                .filter_map(|level| {
                    let level = level.as_object()?;
                    level
                        .get(keys[0])
                        .or_else(|| level.get(keys[1]))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .filter(|value| !value.is_empty())
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The string at `value` unless it is missing or empty.
#[must_use]
pub fn non_empty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|value| !value.is_empty())
}

impl Protocol for OpenAiResponsesProtocol {
    fn kind(&self) -> &str {
        "openai-response"
    }

    fn description(&self) -> &str {
        "OpenAI Responses (<base>/responses)"
    }

    fn endpoint_url(&self, base: &str, _model: &str) -> String {
        format!("{base}/responses")
    }

    fn compaction(&self) -> Option<&dyn CompactWire> {
        Some(&ResponsesCompactWire)
    }

    fn min_output_tokens(&self) -> u32 {
        RESPONSES_MIN_OUTPUT_TOKENS
    }

    fn models_url(&self, base: &str) -> Result<String, CatalogFailure> {
        models_resource_url(base, Some("/responses")).map(String::from)
    }
    fn reasoning_replay_policy(&self) -> crate::codec::ReasoningReplayPolicy {
        crate::codec::ReasoningReplayPolicy::ProviderData
    }

    fn reasoning_variant_labels(&self) -> &'static [&'static str] {
        &["none", "minimal", "low", "medium", "high", "xhigh", "max"]
    }
    fn history_field(&self) -> &'static str {
        "input"
    }

    fn encode_message(
        &self,
        message: &Message,
        context: &MessageContext<'_>,
    ) -> Result<MessageRows, ProviderError> {
        let mut encoded = MessageRows::default();
        encode_message(
            &mut encoded.rows,
            message,
            context.images,
            Some(context.model),
        )?;
        Ok(encoded)
    }

    fn encode_fields(
        &self,
        req: &CompletionRequest,
        _: Option<u32>,
        _: bool,
    ) -> Result<Value, ProviderError> {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "name": tool.name.as_str(),
                    "description": tool.description,
                    "parameters": tool.input_schema,
                    "strict": false,
                })
            })
            .collect();
        let mut body = json!({
            "model": req.model.as_str(),
            "input": [],
            "tools": tools,
            "stream": true,
            "store": false,
        });
        if let Some(instructions) = &req.system {
            body["instructions"] = json!(instructions);
        }
        if let Some(reasoning) = req.reasoning {
            if matches!(
                reasoning,
                ReasoningEffort::Ultra | ReasoningEffort::Persistent
            ) {
                return Err(ProviderError::Incompatible(format!(
                    "OpenAI Responses (`openai-response`) does not support `{}` reasoning effort; use Sign in with ChatGPT (`openai-chatgpt`) with a compatible model",
                    reasoning.as_str()
                )));
            }
            body["reasoning"] = json!({
                "effort": reasoning.as_str(),
                "summary": "auto",
            });
            // Stateless (`store: false`) replay needs the encrypted item;
            // non-reasoning models reject the include, so `Off` omits it.
            if reasoning != ReasoningEffort::Off {
                body["include"] = json!(["reasoning.encrypted_content"]);
            }
        }
        if let Some(temperature) = req.temperature {
            body["temperature"] = json!(temperature);
        }
        if let Some(max_output_tokens) = req.max_output_tokens {
            body["max_output_tokens"] = json!(max_output_tokens);
        }
        Ok(body)
    }

    fn decoder(
        &self,
        session: SessionId,
        message: MessageId,
        reasoning: Option<ReasoningEffort>,
    ) -> Box<dyn Decoder> {
        Box::new(OpenAiResponsesDecoder::new(session, message, reasoning))
    }
}

/// Build the Responses API `input` item array from hya messages. `images`:
/// the model accepts image input, so tool-result images are sent (see
/// [`Protocol::encode_for_model`]).
///
/// Used by both `/responses` create and `/responses/compact`.
pub fn encode_input_items(messages: &[Message], images: bool) -> Result<Vec<Value>, ProviderError> {
    encode_input_items_for_model(messages, images, None)
}

/// [`encode_input_items`] for a request to `target_model`: reasoning and
/// upstream call ids are replayed only to the model that produced them.
///
/// # Errors
/// A part that cannot be encoded (unsupported media, invalid compact items).
pub fn encode_input_items_for_model(
    messages: &[Message],
    images: bool,
    target_model: Option<&hya_bus::ModelRef>,
) -> Result<Vec<Value>, ProviderError> {
    let images = ToolImages::new(messages, images);
    let mut input = Vec::new();
    for message in messages {
        encode_message(&mut input, message, &images, target_model)?;
    }
    Ok(input)
}

fn encode_message(
    input: &mut Vec<Value>,
    message: &Message,
    images: &ToolImages<'_>,
    target_model: Option<&ModelRef>,
) -> Result<(), ProviderError> {
    match message {
        Message::System { content, .. } => {
            if let Some(items) = parse_responses_compact_items(content)? {
                input.extend(items);
            } else {
                input.push(json!({"role": "system", "content": content}));
            }
        }
        Message::User { parts, .. } => {
            if let Some(content) = user_content(parts)? {
                input.push(json!({"role": "user", "content": content}));
            }
        }
        Message::Assistant { model, parts, .. } => {
            let same_model =
                target_model.is_none_or(|target| hya_bus::context::same_model_id(model, target));
            emit_assistant(input, parts, same_model, images)?;
        }
    }
    Ok(())
}

fn emit_assistant(
    out: &mut Vec<Value>,
    parts: &[Part],
    same_model: bool,
    images: &ToolImages<'_>,
) -> Result<(), ProviderError> {
    let mut text = String::new();
    // The API rejects a reasoning item without the answer or call that
    // followed it, as after a step stopped while thinking: such an item is
    // left out (a later one replaces it), and the transcript keeps it.
    let mut reasoning = None;
    for part in parts {
        match part {
            Part::Text { text: part, .. } => text.push_str(part),
            Part::Reasoning { provider_data, .. } => {
                flush_text(out, &mut reasoning, &mut text);
                reasoning = provider_data
                    .as_ref()
                    .filter(|data| {
                        same_model && data.get("type").and_then(Value::as_str) == Some("reasoning")
                    })
                    .cloned();
            }
            Part::Tool {
                id,
                call_id,
                name,
                state,
                provider_data,
            } => {
                flush_text(out, &mut reasoning, &mut text);
                out.extend(reasoning.take());
                let input = tool_input(state);
                let arguments = if input.is_null() {
                    "{}".to_string()
                } else {
                    serde_json::to_string(input)?
                };
                let wire_id = crate::codec::wire::wire_tool_call_id(
                    call_id,
                    provider_data.as_ref(),
                    same_model,
                );
                out.push(json!({
                    "type": "function_call",
                    "call_id": wire_id.as_ref(),
                    "name": name.as_str(),
                    "arguments": arguments,
                }));
                out.push(json!({
                    "type": "function_call_output",
                    "call_id": wire_id.as_ref(),
                    "output": function_call_output(tool_result(id, state, images))?,
                }));
            }
            Part::Media { media_type, .. } => {
                return Err(ProviderError::Incompatible(format!(
                    "OpenAI Responses does not support media type {media_type}"
                )));
            }
        }
    }
    flush_text(out, &mut reasoning, &mut text);
    Ok(())
}

/// A result without images stays a string; with images `output` is a
/// content list of `input_text` and `input_image` items.
fn function_call_output(
    result: crate::codec::wire::ToolResult<'_>,
) -> Result<Value, ProviderError> {
    if result.images.is_empty() {
        return Ok(Value::String(result.text));
    }
    let mut content = Vec::new();
    if !result.text.is_empty() {
        content.push(json!({"type": "input_text", "text": result.text}));
    }
    for (mime, data) in result.images {
        content.push(json!({"type": "input_image", "image_url": image_url(mime, data)?}));
    }
    Ok(Value::Array(content))
}

/// Push the pending text, after the reasoning item it answers.
fn flush_text(out: &mut Vec<Value>, reasoning: &mut Option<Value>, text: &mut String) {
    if !text.is_empty() {
        out.extend(reasoning.take());
        out.push(json!({"role": "assistant", "content": text}));
        text.clear();
    }
}

fn user_content(parts: &[Part]) -> Result<Option<Value>, ProviderError> {
    let mut text = String::new();
    let mut content = Vec::new();
    let mut has_media = false;
    for part in parts {
        match part {
            Part::Text { text: part, .. } => {
                text.push_str(part);
                if !part.is_empty() {
                    content.push(json!({"type": "input_text", "text": part}));
                }
            }
            Part::Media {
                media_type, data, ..
            } => {
                has_media = true;
                content.push(json!({
                    "type": "input_image",
                    "image_url": image_url(media_type, data)?,
                }));
            }
            Part::Reasoning { .. } | Part::Tool { .. } => {}
        }
    }
    if has_media {
        Ok(Some(Value::Array(content)))
    } else if text.is_empty() {
        Ok(None)
    } else {
        Ok(Some(Value::String(text)))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::codec::compact::format_responses_compact_system;
    use hya_bus::{MessageId, PartId};

    #[test]
    fn native_compaction_preserves_the_response_items_and_carried_todo_text() {
        let item = json!({"type": "compaction", "encrypted_content": "opaque"});
        let list = "Current todos:\n- #1 [pending] quote \"this\"\n\nsecond line";
        let content = format!(
            "{}\n\n{list}",
            format_responses_compact_system(std::slice::from_ref(&item))
        );
        let messages = [Message::System {
            id: MessageId::new(),
            content,
        }];
        assert_eq!(
            encode_input_items(&messages, false).unwrap(),
            [item, json!({"role": "system", "content": list})]
        );
    }

    #[test]
    fn encode_expands_compact_items_marker_verbatim() {
        let items = vec![
            json!({"type": "compaction", "encrypted_content": "abc"}),
            json!({"role": "user", "content": "continue"}),
        ];
        let system = format_responses_compact_system(&items);
        let messages = vec![
            Message::System {
                id: MessageId::new(),
                content: system,
            },
            Message::User {
                id: MessageId::new(),
                parts: vec![Part::Text {
                    id: PartId::new(),
                    text: "next turn".into(),
                }],
            },
        ];
        let input = encode_input_items(&messages, false).unwrap();
        assert_eq!(input.len(), 3);
        assert_eq!(input[0], items[0]);
        assert_eq!(input[1], items[1]);
        assert_eq!(input[2]["role"], "user");
        assert_eq!(input[2]["content"], "next turn");
    }

    /// A reasoning item goes out only paired with the answer or call that
    /// followed it; one left alone by a stopped step stays out.
    #[test]
    fn reasoning_items_are_sent_only_with_what_followed_them() {
        let rs = |id: &str| json!({"id": id, "type": "reasoning", "encrypted_content": "opaque"});
        let reasoning = |id: &str| Part::Reasoning {
            id: PartId::new(),
            text: "thought".into(),
            provider_data: Some(rs(id)),
        };
        let text = |body: &str| Part::Text {
            id: PartId::new(),
            text: body.into(),
        };
        let call = Part::Tool {
            id: PartId::new(),
            call_id: hya_bus::ToolCallId::new(),
            name: hya_bus::ToolName::new("read"),
            state: hya_bus::ToolPartState::Completed {
                input: json!({"path": "a.txt"}),
                output: json!("contents"),
                time_ms: 1,
            },
            provider_data: None,
        };
        let assistant = |parts| Message::Assistant {
            id: MessageId::new(),
            agent: hya_bus::AgentName::new("build"),
            model: hya_bus::ModelRef::new("model"),
            parts,
            finish: None,
            tokens: None,
            last_round: None,
            last_step_start: None,
        };
        let user = Message::User {
            id: MessageId::new(),
            parts: vec![text("notice")],
        };
        let kinds = |input: &[Value]| -> Vec<String> {
            input
                .iter()
                .map(|item| {
                    item.get("id")
                        .or_else(|| item.get("type"))
                        .or_else(|| item.get("role"))
                        .and_then(Value::as_str)
                        .unwrap()
                        .to_string()
                })
                .collect()
        };

        let alone =
            encode_input_items(&[assistant(vec![reasoning("rs_cut")]), user], false).unwrap();
        assert_eq!(alone, [json!({"role": "user", "content": "notice"})]);

        let replaced = encode_input_items(
            &[assistant(vec![
                reasoning("rs_cut"),
                reasoning("rs_next"),
                call.clone(),
            ])],
            false,
        )
        .unwrap();
        assert_eq!(
            kinds(&replaced),
            ["rs_next", "function_call", "function_call_output"]
        );

        let paired = encode_input_items(
            &[assistant(vec![
                reasoning("rs_1"),
                text("answer"),
                reasoning("rs_2"),
                call,
            ])],
            false,
        )
        .unwrap();
        assert_eq!(
            kinds(&paired),
            [
                "rs_1",
                "assistant",
                "rs_2",
                "function_call",
                "function_call_output"
            ]
        );
        assert_eq!(paired[0], rs("rs_1"));
        assert_eq!(paired[2], rs("rs_2"));
    }

    #[test]
    fn plain_system_message_still_encoded_as_system() {
        let messages = vec![Message::System {
            id: MessageId::new(),
            content: "HYA_COMPACTED_CONTEXT\nsummary only".into(),
        }];
        let input = encode_input_items(&messages, false).unwrap();
        assert_eq!(input.len(), 1);
        assert_eq!(input[0]["role"], "system");
    }
}
