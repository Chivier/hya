use crate::provider::{
    CompletionRequest, Decoder, MaxTokensField, ModelCompat, Protocol, ProviderError,
    ReasoningEffort, ReasoningField, ReasoningReplayPolicy,
    media::image_url,
    wire::{
        ToolAsm, ToolImages, assistant_clusters, tool_input, tool_result_view, user_parts,
        wire_tool_call_id,
    },
};
use hya_domain::domain::{
    Event, FinishReason, Message, MessageId, Part, PartId, Role, SessionId, TokenUsage, ToolName,
    context::REASONING_CONTENT_TYPE,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::BTreeMap;

pub struct OpenAiChatProtocol;

impl Protocol for OpenAiChatProtocol {
    fn kind(&self) -> &str {
        "openai"
    }
    fn aliases(&self) -> &[&str] {
        &["openai-compatible", "openai-completion"]
    }
    fn description(&self) -> &str {
        "OpenAI Chat Completions (<base>/chat/completions)"
    }
    fn endpoint_url(&self, base: &str, _: &str) -> String {
        format!("{base}/chat/completions")
    }
    fn reasoning_replay_policy(&self) -> ReasoningReplayPolicy {
        ReasoningReplayPolicy::ReasoningContent
    }
    fn reasoning_variant_labels(&self) -> &'static [&'static str] {
        &["minimal", "low", "medium", "high", "xhigh", "max"]
    }
    fn encode(&self, req: &CompletionRequest) -> Result<Value, ProviderError> {
        self.encode_for_model(req, None, false)
    }
    fn decoder(&self, s: SessionId, m: MessageId, _: Option<ReasoningEffort>) -> Box<dyn Decoder> {
        Box::new(OpenAiChatDecoder::new(s, m))
    }
    fn encode_for_model(
        &self,
        req: &CompletionRequest,
        limit: Option<u32>,
        images: bool,
    ) -> Result<Value, ProviderError> {
        self.encode_with_compat(req, limit, images, default_compat(req))
    }
    fn encode_with_compat(
        &self,
        req: &CompletionRequest,
        _: Option<u32>,
        images: bool,
        compat: &ModelCompat,
    ) -> Result<Value, ProviderError> {
        serde_json::to_value(chat_body(req, images, compat)?)
            .map_err(|e| ProviderError::Http(e.to_string()))
    }
}

// Keep the field order shared by the Value API and the HTTP byte encoder.
// A long chat may have thousands of messages. A small typed record per
// message avoids allocating a JSON map and owned keys for each of them.
#[derive(Serialize)]
struct ChatBody<'a> {
    model: &'a str,
    messages: Vec<ChatMessage<'a>>,
    stream: bool,
    #[serde(flatten)]
    options: Value,
}

#[derive(Serialize)]
#[serde(tag = "role", rename_all = "lowercase")]
enum ChatMessage<'a> {
    System {
        content: &'a str,
    },
    Developer {
        content: &'a str,
    },
    User {
        content: UserContent<'a>,
    },
    Assistant {
        content: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning_content: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<Call<'a>>,
    },
    Tool {
        tool_call_id: Cow<'a, str>,
        content: Cow<'a, str>,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
enum UserContent<'a> {
    Text(Cow<'a, str>),
    Blocks(Vec<Block<'a>>),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Block<'a> {
    Text { text: Cow<'a, str> },
    ImageUrl { image_url: ImageUrl<'a> },
}

#[derive(Serialize)]
struct ImageUrl<'a> {
    url: Cow<'a, str>,
}

fn image_block<'a>(mime: &str, data: &'a str) -> Result<Block<'a>, ProviderError> {
    Ok(Block::ImageUrl {
        image_url: ImageUrl {
            url: image_url(mime, data)?,
        },
    })
}

#[derive(Serialize)]
struct Call<'a> {
    id: Cow<'a, str>,
    r#type: &'static str,
    function: Function<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    extra_content: Option<Value>,
}

#[derive(Serialize)]
struct Function<'a> {
    name: &'a str,
    arguments: String,
}

pub(super) fn is_openai_proprietary_chat_model(model: &str) -> bool {
    let bare =
        hya_domain::domain::context::bare_model_id(&hya_domain::domain::ModelRef::new(model))
            .to_ascii_lowercase();
    if (bare.starts_with("gpt-") && !bare.starts_with("gpt-oss")) || bare.starts_with("chatgpt-") {
        return true;
    }
    ["o1", "o3", "o4"].iter().any(|p| {
        bare.strip_prefix(p)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('-') || rest.starts_with('_'))
    })
}

fn is_known_chat_reasoning_model(model: &str) -> bool {
    let bare =
        hya_domain::domain::context::bare_model_id(&hya_domain::domain::ModelRef::new(model))
            .to_ascii_lowercase();
    [
        "deepseek-",
        "glm-5",
        "glm-4.7",
        "glm-z1",
        "kimi-k2.5",
        "kimi-k3",
        "kimi-thinking",
        "qwq",
        "minimax-m2",
        "muse",
    ]
    .iter()
    .any(|p| bare.starts_with(p))
}

fn default_compat(req: &CompletionRequest) -> &'static ModelCompat {
    static DEFAULT: std::sync::OnceLock<ModelCompat> = std::sync::OnceLock::new();
    crate::provider::registry::embedded_registry()
        .get_by_model_id(req.model.as_str())
        .map_or_else(|| DEFAULT.get_or_init(ModelCompat::default), |m| &m.compat)
}

pub(super) fn chat_bytes(
    req: &CompletionRequest,
    images: bool,
    compat: Option<&ModelCompat>,
) -> Result<Vec<u8>, ProviderError> {
    let compat = compat.unwrap_or_else(|| default_compat(req));
    serde_json::to_vec(&chat_body(req, images, compat)?)
        .map_err(|e| ProviderError::Http(e.to_string()))
}

fn chat_body<'a>(
    req: &'a CompletionRequest,
    images: bool,
    compat: &ModelCompat,
) -> Result<ChatBody<'a>, ProviderError> {
    let images = ToolImages::new(&req.messages, images);
    let replays = |p: &Part| ReasoningReplayPolicy::ReasoningContent.replays(None, 0, p);
    let replay_disabled = compat.require_reasoning_replay == Some(false)
        || compat.reasoning_field == Some(ReasoningField::None);
    let active_non_openai_reasoning = !is_openai_proprietary_chat_model(req.model.as_str())
        && (req.reasoning.is_some_and(|e| e != ReasoningEffort::Off)
            || (req.reasoning != Some(ReasoningEffort::Off)
                && is_known_chat_reasoning_model(req.model.as_str())));
    let thinking = !replay_disabled
        && (compat.require_reasoning_replay.unwrap_or(false)
            || active_non_openai_reasoning
            || req.messages.iter().any(
                |m| matches!(m, Message::Assistant { parts, .. } if parts.iter().any(replays)),
            ));
    let r_field = if thinking {
        compat
            .reasoning_field
            .unwrap_or(ReasoningField::ReasoningContent)
    } else {
        ReasoningField::None
    };
    let system = |content| {
        if compat.supports_developer_role == Some(true) {
            ChatMessage::Developer { content }
        } else {
            ChatMessage::System { content }
        }
    };
    let mut messages = Vec::with_capacity(req.messages.len() + 1);
    if let Some(s) = &req.system {
        messages.push(system(s));
    }
    for msg in &req.messages {
        match msg {
            Message::System { content, .. } => messages.push(system(content)),
            Message::User { parts, .. } => {
                let content = if let [Part::Text { text, .. }] = parts.as_slice() {
                    UserContent::Text(Cow::Borrowed(text))
                } else {
                    let (t, b, media) = user_parts(
                        parts,
                        |text| Block::Text {
                            text: Cow::Borrowed(text),
                        },
                        image_block,
                    )?;
                    if media {
                        UserContent::Blocks(b)
                    } else {
                        UserContent::Text(t)
                    }
                };
                messages.push(ChatMessage::User { content });
            }
            Message::Assistant { model, parts, .. } => emit_assistant(
                &mut messages,
                parts,
                r_field,
                hya_domain::domain::context::same_model_id(model, &req.model),
                &images,
                replays,
            )?,
        }
    }
    let mut body = json!({});
    if compat.supports_stream_options != Some(false) {
        body["stream_options"] = json!({"include_usage": true});
    }
    if !req.tools.is_empty() {
        body["tools"] = Value::Array(
                    req.tools
                        .iter()
                        .map(|t| json!({"type": "function", "function": {"name": t.name.as_str(), "description": t.description, "parameters": t.input_schema}}))
                        .collect(),
                );
    }
    if let Some(t) = req.temperature {
        body["temperature"] = json!(t);
    }
    if let Some(m) = req.max_output_tokens {
        let k = match compat.max_tokens_field.unwrap_or(MaxTokensField::MaxTokens) {
            MaxTokensField::MaxTokens => "max_tokens",
            MaxTokensField::MaxCompletionTokens => "max_completion_tokens",
        };
        body[k] = json!(m);
    }
    if let Some(effort @ (ReasoningEffort::Ultra | ReasoningEffort::Persistent)) = req.reasoning {
        return Err(ProviderError::Incompatible(format!(
            "OpenAI Chat Completions does not support `{}` reasoning effort; use Sign in with ChatGPT (`openai-chatgpt`) with a compatible model",
            effort.as_str()
        )));
    }
    if let Some(l) = req
        .reasoning
        .and_then(|e| e.openai_label(req.model.as_str()))
    {
        body["reasoning_effort"] = json!(l);
    }
    Ok(ChatBody {
        model: req.model.as_str(),
        messages,
        stream: true,
        options: body,
    })
}

fn emit_assistant<'a>(
    out: &mut Vec<ChatMessage<'a>>,
    parts: &'a [Part],
    r_field: ReasoningField,
    same: bool,
    images: &ToolImages<'_>,
    replays: impl Fn(&Part) -> bool,
) -> Result<(), ProviderError> {
    for cluster in assistant_clusters(parts, &replays) {
        let (mut reasoning, mut text, mut tools) = (String::new(), String::new(), Vec::new());
        for p in cluster {
            match p {
                Part::Text { text: t, .. } => text.push_str(t),
                Part::Tool { .. } => tools.push(p),
                Part::Reasoning { text: t, .. }
                    if r_field != ReasoningField::None && replays(p) =>
                {
                    if !reasoning.is_empty() && !t.is_empty() {
                        reasoning.push_str("\n\n");
                    }
                    reasoning.push_str(t);
                }
                Part::Reasoning { .. } => {}
                Part::Media { media_type, .. } => {
                    return Err(ProviderError::Incompatible(format!(
                        "OpenAI chat does not support assistant media type {media_type}"
                    )));
                }
            }
        }
        if tools.is_empty() && text.is_empty() && reasoning.is_empty() {
            continue;
        }
        let content = (!text.is_empty() || r_field != ReasoningField::None).then_some(text);
        let (reasoning_content, reasoning) = match r_field {
            ReasoningField::ReasoningContent => (Some(reasoning), None),
            ReasoningField::Reasoning => (None, Some(reasoning)),
            ReasoningField::None => (None, None),
        };
        let (mut calls, mut tool_msgs, mut shown) = (
            Vec::with_capacity(tools.len()),
            Vec::with_capacity(tools.len()),
            Vec::new(),
        );
        for &p in &tools {
            let Part::Tool {
                id,
                call_id,
                name,
                state,
                provider_data,
                ..
            } = p
            else {
                continue;
            };
            let (input, wire_id) = (
                tool_input(state),
                wire_tool_call_id(call_id, provider_data.as_ref(), same),
            );
            let args = if input.is_null() {
                "{}".into()
            } else {
                serde_json::to_string(input).unwrap_or_else(|_| "{}".into())
            };
            let mut tc = Call {
                id: wire_id.clone(),
                r#type: "function",
                function: Function {
                    name: name.as_str(),
                    arguments: args,
                },
                extra_content: None,
            };
            if same
                && let Some(sig) = provider_data
                    .as_ref()
                    .and_then(|d| d.get("google_thought_signature"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            {
                tc.extra_content = Some(json!({"google": {"thought_signature": sig}}));
            }
            calls.push(tc);
            let res = tool_result_view(id, state, images);
            if !res.images.is_empty() {
                shown.push(Block::Text {
                    text: Cow::Owned(format!("Image from the result of tool call {wire_id}:")),
                });
            }
            for (m, d) in res.images {
                shown.push(image_block(m, d)?);
            }
            tool_msgs.push(ChatMessage::Tool {
                tool_call_id: wire_id,
                content: res.text,
            });
        }
        out.push(ChatMessage::Assistant {
            content,
            reasoning_content,
            reasoning,
            tool_calls: calls,
        });
        out.extend(tool_msgs);
        if !shown.is_empty() {
            out.push(ChatMessage::User {
                content: UserContent::Blocks(shown),
            });
        }
    }
    Ok(())
}

pub struct OpenAiChatDecoder {
    session: SessionId,
    message: MessageId,
    reasoning_part: Option<PartId>,
    text_part: Option<PartId>,
    /// Calls in arrival order, paired with their original wire index.
    tools: Vec<(usize, ToolAsm)>,
    /// Wire `index` to the position of the call it currently names.
    tool_slots: BTreeMap<usize, usize>,
    tool_ids: BTreeMap<String, usize>,
    finish: Option<FinishReason>,
    usage: TokenUsage,
    finished: bool,
}

impl OpenAiChatDecoder {
    #[must_use]
    pub fn new(session: SessionId, message: MessageId) -> Self {
        Self {
            session,
            message,
            reasoning_part: None,
            text_part: None,
            tools: Vec::new(),
            tool_slots: BTreeMap::new(),
            tool_ids: BTreeMap::new(),
            finish: None,
            usage: TokenUsage::default(),
            finished: false,
        }
    }

    fn end_r(&mut self, out: &mut Vec<Event>) {
        if let Some(part) = self.reasoning_part.take() {
            out.push(Event::ReasoningEnd {
                session: self.session,
                message: self.message,
                part,
                provider_data: Some(json!({"type": REASONING_CONTENT_TYPE})),
            });
        }
    }

    fn end_t(&mut self, out: &mut Vec<Event>) {
        if let Some(part) = self.text_part.take() {
            out.push(Event::TextEnd {
                session: self.session,
                message: self.message,
                part,
            });
        }
    }

    /// Explicit IDs survive index collisions. An index-only fragment follows
    /// the most recently seen call at that index.
    fn slot(&mut self, index: usize, id: Option<&str>) -> &mut ToolAsm {
        let known = id.and_then(|id| self.tool_ids.get(id).copied());
        let key = known
            .or_else(|| {
                self.tool_slots.get(&index).copied().filter(|key| {
                    // A new ID can still name a call that began without one.
                    id.is_none()
                        || self.tools[*key]
                            .1
                            .provider_data
                            .as_ref()
                            .and_then(|data| data.get("call_id"))
                            .is_none()
                })
            })
            .unwrap_or_else(|| {
                let key = self.tools.len();
                self.tools.push((index, ToolAsm::new()));
                key
            });
        self.tool_slots.insert(index, key);
        let entry = &mut self.tools[key].1;
        if let Some(id) = id
            && known.is_none()
        {
            self.tool_ids.insert(id.into(), key);
            entry.set_provider_field("call_id", Value::String(id.into()));
        }
        entry
    }

    fn close(&mut self) -> Vec<Event> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        let (session, message, mut out) = (self.session, self.message, Vec::new());
        self.end_r(&mut out);
        self.end_t(&mut out);
        self.tool_slots.clear();
        self.tool_ids.clear();
        let finish = self.finish.unwrap_or(FinishReason::Stop);
        let truncated = matches!(
            finish,
            FinishReason::Length | FinishReason::Error | FinishReason::Refusal
        );
        let mut tools = std::mem::take(&mut self.tools);
        // Preserve arrival order for calls that share a wire index.
        tools.sort_by_key(|(index, _)| *index);
        for (_, e) in tools {
            let input = e.input(truncated);
            out.push(Event::ToolCallRequested {
                session,
                message,
                part: e.part,
                call: e.call,
                name: ToolName::new(e.name),
                input,
                provider_data: e.provider_data,
            });
        }
        out.push(Event::MessageFinished {
            session,
            message,
            role: Role::Assistant,
            finish,
            tokens: (!self.usage.is_zero()).then_some(self.usage),
            cause: None,
        });
        out
    }
}

// Serde's borrow support for Cow<str> applies to a field directly, not
// through Option. Keep unescaped JSON strings borrowed for this frame.
#[derive(serde::Deserialize)]
#[serde(transparent)]
struct StreamString<'a>(#[serde(borrow)] Cow<'a, str>);

#[derive(Default)]
enum PresentOptStr<'a> {
    #[default]
    Absent,
    Present(Option<Cow<'a, str>>),
}

impl<'de: 'a, 'a> serde::Deserialize<'de> for PresentOptStr<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        <Option<StreamString<'a>> as serde::Deserialize>::deserialize(d)
            .map(|value| Self::Present(value.map(|s| s.0)))
    }
}

struct MapOnly<T>(T);

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for MapOnly<T> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visitor<T>(std::marker::PhantomData<T>);
        impl<'de, T: serde::Deserialize<'de>> serde::de::Visitor<'de> for Visitor<T> {
            type Value = MapOnly<T>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(MapOnly)
            }
        }
        d.deserialize_map(Visitor(std::marker::PhantomData))
    }
}

// Provider metadata still has to match the fast path's wire shape.
// Discard the checked value immediately instead of carrying it in every frame.
struct Checked<T>(std::marker::PhantomData<T>);

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for Checked<T> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        T::deserialize(d).map(|_| Self(std::marker::PhantomData))
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatStreamFrame<'a> {
    #[serde(rename = "id", borrow)]
    _id: Option<Checked<StreamString<'a>>>,
    #[serde(rename = "object", borrow)]
    _object: Option<Checked<StreamString<'a>>>,
    #[serde(rename = "created")]
    _created: Option<Checked<u64>>,
    #[serde(rename = "model", borrow)]
    _model: Option<Checked<StreamString<'a>>>,
    #[serde(rename = "system_fingerprint", borrow)]
    _system_fingerprint: Option<Checked<StreamString<'a>>>,
    #[serde(rename = "service_tier", borrow)]
    _service_tier: Option<Checked<StreamString<'a>>>,
    #[serde(rename = "obfuscation", borrow)]
    _obfuscation: Option<Checked<StreamString<'a>>>,
    usage: Option<MapOnly<ChatUsage>>,
    #[serde(default, borrow)]
    choices: FirstChoice<'a>,
}

#[derive(Default)]
struct FirstChoice<'a>(Option<ChatChoice<'a>>);

impl<'de: 'a, 'a> serde::Deserialize<'de> for FirstChoice<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visitor<'a>(std::marker::PhantomData<&'a ()>);
        impl<'de: 'a, 'a> serde::de::Visitor<'de> for Visitor<'a> {
            type Value = FirstChoice<'a>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("choices array or null")
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(FirstChoice(None))
            }
            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(FirstChoice(None))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let first = seq.next_element::<MapOnly<ChatChoice<'a>>>()?.map(|m| m.0);
                if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                    return Err(serde::de::Error::custom("multiple choices"));
                }
                Ok(FirstChoice(first))
            }
        }
        d.deserialize_any(Visitor(std::marker::PhantomData))
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatUsage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    #[serde(rename = "total_tokens")]
    _total_tokens: Option<Checked<u64>>,
    prompt_tokens_details: Option<MapOnly<ChatPromptTokensDetails>>,
    completion_tokens_details: Option<MapOnly<ChatCompletionTokensDetails>>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatPromptTokensDetails {
    cached_tokens: Option<u64>,
    cache_creation_tokens: Option<u64>,
    #[serde(rename = "audio_tokens")]
    _audio_tokens: Option<Checked<u64>>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatCompletionTokensDetails {
    reasoning_tokens: Option<u64>,
    #[serde(rename = "audio_tokens")]
    _audio_tokens: Option<Checked<u64>>,
    #[serde(rename = "accepted_prediction_tokens")]
    _accepted_prediction_tokens: Option<Checked<u64>>,
    #[serde(rename = "rejected_prediction_tokens")]
    _rejected_prediction_tokens: Option<Checked<u64>>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatChoice<'a> {
    #[serde(rename = "index")]
    _index: Option<Checked<u64>>,
    #[serde(rename = "logprobs")]
    _logprobs: Option<()>,
    #[serde(borrow)]
    delta: Option<MapOnly<ChatDelta<'a>>>,
    #[serde(borrow)]
    finish_reason: Option<Cow<'a, str>>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatDelta<'a> {
    #[serde(rename = "role", borrow)]
    _role: Option<Checked<StreamString<'a>>>,
    #[serde(borrow)]
    refusal: Option<StreamString<'a>>,
    #[serde(default, borrow)]
    reasoning_content: PresentOptStr<'a>,
    #[serde(borrow)]
    reasoning: Option<StreamString<'a>>,
    #[serde(borrow)]
    content: Option<StreamString<'a>>,
    #[serde(borrow)]
    tool_calls: Option<Vec<MapOnly<ChatToolCall<'a>>>>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatToolCall<'a> {
    index: Option<u64>,
    #[serde(rename = "type", borrow)]
    _kind: Option<Checked<Cow<'a, str>>>,
    #[serde(borrow)]
    id: Option<Cow<'a, str>>,
    #[serde(borrow)]
    extra_content: Option<MapOnly<ChatToolExtra<'a>>>,
    #[serde(borrow)]
    function: Option<MapOnly<ChatToolFunction<'a>>>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatToolExtra<'a> {
    #[serde(borrow)]
    google: Option<MapOnly<ChatToolGoogle<'a>>>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatToolGoogle<'a> {
    #[serde(borrow)]
    thought_signature: Option<Cow<'a, str>>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatToolFunction<'a> {
    #[serde(borrow)]
    name: Option<Cow<'a, str>>,
    #[serde(borrow)]
    arguments: Option<Cow<'a, str>>,
}

impl OpenAiChatDecoder {
    fn record_usage(
        &mut self,
        prompt: Option<u64>,
        completion: Option<u64>,
        cache_read: u64,
        cache_write: u64,
        reasoning: Option<u64>,
    ) {
        // Chat streams report an inclusive prompt count. Cache details can
        // arrive later, so only the total is cumulative. Uncached input
        // can shrink even when every wire counter grows.
        let total = self.usage.prompt().max(prompt.unwrap_or(0));
        self.usage.merge(TokenUsage {
            input: 0,
            output: completion.unwrap_or(0),
            cache_read,
            cache_write,
            reasoning: reasoning.unwrap_or(0),
            reasoning_unknown: reasoning.is_none(),
        });
        self.usage.input = total
            .saturating_sub(self.usage.cache_read)
            .saturating_sub(self.usage.cache_write);
    }

    fn fragments(
        &mut self,
        reasoning: Option<Cow<'_, str>>,
        text: [Option<StreamString<'_>>; 2],
        mut tail: Option<&mut Event>,
        out: &mut Vec<Event>,
    ) {
        let (session, message) = (self.session, self.message);
        if let Some(r) = reasoning.filter(|s| !s.is_empty()) {
            self.end_t(out);
            let part = *self.reasoning_part.get_or_insert_with(|| {
                let p = PartId::new();
                out.push(Event::ReasoningStart {
                    session,
                    message,
                    part: p,
                    reason: None,
                });
                p
            });
            if out.is_empty()
                && let Some(Event::ReasoningDelta {
                    part: previous,
                    delta,
                    ..
                }) = tail.as_deref_mut()
                && *previous == part
            {
                delta.push_str(&r);
            } else {
                out.push(Event::ReasoningDelta {
                    session,
                    message,
                    part,
                    delta: r.into_owned(),
                });
            }
        }
        for c in text
            .into_iter()
            .flatten()
            .map(|s| s.0)
            .filter(|s| !s.is_empty())
        {
            self.end_r(out);
            let part = *self.text_part.get_or_insert_with(|| {
                let p = PartId::new();
                out.push(Event::TextStart {
                    session,
                    message,
                    part: p,
                });
                p
            });
            if out.is_empty()
                && let Some(Event::TextDelta {
                    part: previous,
                    delta,
                    ..
                }) = tail.as_deref_mut()
                && *previous == part
            {
                delta.push_str(&c);
            } else {
                out.push(Event::TextDelta {
                    session,
                    message,
                    part,
                    delta: c.into_owned(),
                });
            }
        }
    }

    fn tool_fragment(
        &mut self,
        out: &mut Vec<Event>,
        index: Option<u64>,
        id: Option<&str>,
        signature: Option<Cow<'_, str>>,
        function: Option<ChatToolFunction<'_>>,
    ) {
        let (session, message) = (self.session, self.message);
        let idx = index.and_then(|i| usize::try_from(i).ok()).unwrap_or(0);
        let entry = self.slot(idx, id.filter(|s| !s.is_empty()));
        if let Some(sig) = signature.filter(|s| !s.is_empty()) {
            entry.set_provider_field("google_thought_signature", Value::String(sig.into_owned()));
        }
        let Some(ChatToolFunction { name, arguments }) = function else {
            return;
        };
        let start = name.filter(|_| !entry.started).map(|n| {
            entry.started = true;
            let n = n.into_owned();
            entry.name.clone_from(&n);
            Event::ToolInputStart {
                session,
                message,
                part: entry.part,
                call: entry.call,
                name: ToolName::new(n),
            }
        });
        let arg_delta = arguments
            .filter(|s| !s.is_empty())
            .map(|a| entry.delta(session, message, &a));
        if let Some(ev) = start {
            self.end_r(out);
            self.end_t(out);
            out.push(ev);
        }
        if let Some(ev) = arg_delta {
            out.push(ev);
        }
    }

    fn record_finish(&mut self, reason: Option<&str>) {
        if let Some(f) = reason {
            self.finish = Some(match f {
                "tool_calls" => FinishReason::ToolCalls,
                "length" => FinishReason::Length,
                "content_filter" => FinishReason::Refusal,
                "error" => FinishReason::Error,
                _ => FinishReason::Stop,
            });
        }
    }

    // Extra fields and nonstandard shapes use the permissive JSON reader.
    // This path always emits separate deltas, even when the caller supplied a tail.
    fn push_value(&mut self, data: &str) -> Result<Vec<Event>, ProviderError> {
        fn borrowed(value: &Value) -> Option<Cow<'_, str>> {
            value.as_str().map(Cow::Borrowed)
        }

        let v: Value = serde_json::from_slice(data.as_bytes())?;
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            let prompt = &u["prompt_tokens_details"];
            self.record_usage(
                u["prompt_tokens"].as_u64(),
                u["completion_tokens"].as_u64(),
                prompt["cached_tokens"].as_u64().unwrap_or(0),
                prompt["cache_creation_tokens"].as_u64().unwrap_or(0),
                u["completion_tokens_details"]["reasoning_tokens"].as_u64(),
            );
        }
        let Some(choice) = v["choices"].get(0) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        if let Some(delta) = choice.get("delta") {
            let reasoning = delta
                .get("reasoning_content")
                .unwrap_or_else(|| &delta["reasoning"]);
            let text = ["content", "refusal"].map(|key| borrowed(&delta[key]).map(StreamString));
            self.fragments(borrowed(reasoning), text, None, &mut out);
            if let Some(calls) = delta["tool_calls"].as_array() {
                for t in calls {
                    self.tool_fragment(
                        &mut out,
                        t["index"].as_u64(),
                        t["id"].as_str(),
                        borrowed(&t["extra_content"]["google"]["thought_signature"]),
                        t.get("function").map(|f| ChatToolFunction {
                            name: borrowed(&f["name"]),
                            arguments: borrowed(&f["arguments"]),
                        }),
                    );
                }
            }
        }
        self.record_finish(choice["finish_reason"].as_str());
        Ok(out)
    }
}

impl Decoder for OpenAiChatDecoder {
    fn finish(&mut self) -> Result<Vec<Event>, ProviderError> {
        if !self.finished && self.finish.is_none() {
            return Err(ProviderError::StreamInterrupted(
                "stream ended without finish_reason or [DONE]".into(),
            ));
        }
        Ok(self.close())
    }

    fn push(&mut self, data: &str) -> Result<Vec<Event>, ProviderError> {
        self.push_with_tail(data, None)
    }

    fn push_with_tail(
        &mut self,
        data: &str,
        tail: Option<&mut Event>,
    ) -> Result<Vec<Event>, ProviderError> {
        let data = data.trim();
        if data.is_empty() {
            return Ok(Vec::new());
        }
        if data == "[DONE]" {
            return Ok(self.close());
        }
        let Ok(MapOnly(frame)) = serde_json::from_str::<MapOnly<ChatStreamFrame<'_>>>(data) else {
            return self.push_value(data);
        };
        if let Some(MapOnly(u)) = frame.usage {
            let prompt = u.prompt_tokens_details.as_ref();
            self.record_usage(
                u.prompt_tokens,
                u.completion_tokens,
                prompt.and_then(|p| p.0.cached_tokens).unwrap_or(0),
                prompt.and_then(|p| p.0.cache_creation_tokens).unwrap_or(0),
                u.completion_tokens_details
                    .and_then(|d| d.0.reasoning_tokens),
            );
        }
        let Some(choice) = frame.choices.0 else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        if let Some(MapOnly(delta)) = choice.delta {
            let reasoning = match delta.reasoning_content {
                PresentOptStr::Present(r) => r,
                PresentOptStr::Absent => delta.reasoning.map(|s| s.0),
            };
            let text = [delta.content, delta.refusal];
            self.fragments(reasoning, text, tail, &mut out);
            if let Some(calls) = delta.tool_calls {
                for MapOnly(t) in calls {
                    self.tool_fragment(
                        &mut out,
                        t.index,
                        t.id.as_deref(),
                        t.extra_content
                            .and_then(|e| e.0.google)
                            .and_then(|g| g.0.thought_signature),
                        t.function.map(|f| f.0),
                    );
                }
            }
        }
        self.record_finish(choice.finish_reason.as_deref());
        Ok(out)
    }
}

#[test]
#[allow(clippy::unwrap_used)]
fn chat_stream_borrows_and_coalesces_only_adjacent_deltas() {
    let text = r#"{"id":"a","model":"x","choices":[{"delta":{"content":"error"}}]}"#;
    let parsed = serde_json::from_str::<MapOnly<ChatStreamFrame<'_>>>(text)
        .unwrap()
        .0;
    let delta = parsed.choices.0.unwrap().delta.unwrap().0;
    assert!(matches!(
        delta.content.unwrap().0,
        std::borrow::Cow::Borrowed("error")
    ));
    let mut decoder = OpenAiChatDecoder::new(SessionId::new(), MessageId::new());
    let mut batch = decoder.push(text).unwrap();
    let mut add = |input: &str, batch: &mut Vec<Event>| {
        for ev in decoder.push_with_tail(input, batch.last_mut())? {
            super::wire::push_coalesced(batch, ev);
        }
        Ok::<_, ProviderError>(())
    };
    add(text, &mut batch).unwrap();
    add(
        r#"{"choices":[{"delta":{"content":"\n\u4e2d","refusal":"!"}}]}"#,
        &mut batch,
    )
    .unwrap();
    assert!(add("{", &mut batch).is_err());
    assert_eq!(batch.len(), 2);
    assert!(
        matches!(batch.last(), Some(Event::TextDelta {delta,..}) if delta == "errorerror\n中!")
    );
    add(
        r#"{"choices":[{"delta":{"reasoning_content":"x"}}]}"#,
        &mut batch,
    )
    .unwrap();
    add(
        r#"{"choices":[{"delta":{"reasoning":"y","content":"z"}}]}"#,
        &mut batch,
    )
    .unwrap();
    assert!(matches!(&batch[2..], [
            Event::TextEnd {..}, Event::ReasoningStart {..}, Event::ReasoningDelta {delta: r,..},
            Event::ReasoningEnd {..}, Event::TextStart {..}, Event::TextDelta {delta: t,..}
        ] if r == "xy" && t == "z"));
    assert!(
        matches!(decoder.push(text).unwrap().as_slice(), [Event::TextDelta {delta,..}] if delta == "error")
    );
}

#[test]
#[allow(clippy::unwrap_used)]
fn chat_fallback_deltas_stay_separate_from_the_previous_frame() {
    let mut decoder = OpenAiChatDecoder::new(SessionId::new(), MessageId::new());
    let mut events = decoder
        .push(r#"{"choices":[{"delta":{"content":"a"}}]}"#)
        .unwrap();
    for frame in [
        r#"{"id":false,"choices":[{"delta":{"content":"b"}}]}"#,
        r#"{"extra":1,"choices":[{"delta":{"reasoning_content":null,"reasoning":"ignored","content":"b"}}]}"#,
    ] {
        let next = decoder.push_with_tail(frame, events.last_mut()).unwrap();
        assert!(matches!(next.as_slice(), [Event::TextDelta { delta, .. }] if delta == "b"));
    }
    assert!(matches!(events.last(), Some(Event::TextDelta { delta, .. }) if delta == "a"));
}
