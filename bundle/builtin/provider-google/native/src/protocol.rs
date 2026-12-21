use hya_bus::context::{GOOGLE_TEXT_SIGNATURE_TYPE, GOOGLE_THOUGHT_TYPE, same_model_id};
use hya_bus::{
    Event, FinishReason, Message, MessageId, ModelRef, Part, PartId, Role, SessionId, TokenUsage,
    ToolCallId, ToolName,
};
use serde_json::{Map, Value, json};

use hya_provider_openai_core::codec::catalog_discovery::{LABEL_KEYS, append_query, row_metadata};
use hya_provider_openai_core::codec::wire::{ToolImages, tool_input, tool_result};
use hya_provider_openai_core::codec::{
    CatalogFailure, CompletionRequest, Decoder, DiscoveredModel, MessageContext, MessageRows,
    Protocol, ProviderError, ReasoningEffort, RequestHeader, RequestPurpose, RouteCredential,
};

const GOOGLE_AUDIO_VIDEO_MIMES: &[&str] = &[
    "video/mp4",
    "video/webm",
    "video/quicktime",
    "audio/wav",
    "audio/mp3",
    "audio/aiff",
    "audio/aac",
    "audio/ogg",
    "audio/flac",
];
const MAX_GOOGLE_MEDIA_ENCODED_BYTES: usize = 28 * 1024 * 1024;
const MAX_GOOGLE_MEDIA_DECODED_BYTES: usize = 20 * 1024 * 1024;

/// `thinkingBudget` of `effort` when it is high enough; `Max` scales by model id.
#[must_use]
pub fn google_budget(effort: ReasoningEffort, model_id: &str) -> Option<u32> {
    match effort {
        ReasoningEffort::Off
        | ReasoningEffort::Minimal
        | ReasoningEffort::Low
        | ReasoningEffort::Medium
        | ReasoningEffort::Ultra
        | ReasoningEffort::Persistent => None,
        ReasoningEffort::High => Some(16000),
        ReasoningEffort::XHigh => Some(20000),
        ReasoningEffort::Max => {
            let id = model_id.to_ascii_lowercase();
            if id.contains("2.5") && id.contains("pro") {
                Some(32768)
            } else {
                Some(24576)
            }
        }
    }
}

/// Gemini `thinkingLevel` label of `effort`, sent verbatim; `Off` omits.
#[must_use]
pub fn google_thinking_level(effort: ReasoningEffort) -> Option<&'static str> {
    match effort {
        ReasoningEffort::Off | ReasoningEffort::Ultra | ReasoningEffort::Persistent => None,
        other => Some(other.as_str()),
    }
}

/// Thinking levels Google documents per model, by id prefix (first match wins):
/// <https://ai.google.dev/gemini-api/docs/thinking>.
const DOCUMENTED_LEVELS: &[(&str, &[&str])] = &[
    ("gemini-4-carbon", &["low", "medium", "high"]),
    ("gemini-4-argon", &["low", "medium", "high"]),
    ("gemini-4-neon", &["low", "medium", "high", "xhigh"]),
    ("gemini-4-hydrogen", &["low", "medium", "high", "xhigh"]),
    (
        "gemini-helium",
        &["minimal", "low", "medium", "high", "xhigh"],
    ),
    ("gemini-3.8-flash", &["low", "medium", "high"]),
    ("gemini-3.7-flash", &["low", "medium", "high"]),
    ("gemini-3.6-flash", &["minimal", "low", "medium", "high"]),
    ("gemini-3.5-flash", &["minimal", "low", "medium", "high"]),
    ("gemini-3.1-pro", &["low", "medium", "high"]),
    ("gemini-3.1-flash-lite-image", &["minimal", "high"]),
    ("gemini-3.1-flash-image", &["minimal", "high"]),
    (
        "gemini-3.1-flash-lite",
        &["minimal", "low", "medium", "high"],
    ),
    ("gemini-3-flash", &["minimal", "low", "medium", "high"]),
    ("gemini-3-pro-image", &["high"]),
    ("gemini-3-pro", &["low", "high"]),
    ("gemini-nano-banana", &["minimal", "medium", "high"]),
    (
        "gemini-robotics-er-2",
        &["minimal", "low", "medium", "high"],
    ),
];

/// Every `thinkingLevel` value the API defines.
const THINKING_LEVELS: &[&str] = &["minimal", "low", "medium", "high", "xhigh"];

fn bare_gemini_id(model_id: &str) -> String {
    hya_bus::context::bare_model_id(&ModelRef::new(model_id)).to_ascii_lowercase()
}

fn documented_levels(bare: &str) -> Option<&'static [&'static str]> {
    DOCUMENTED_LEVELS
        .iter()
        .find(|(prefix, _)| bare.starts_with(prefix))
        .map(|(_, levels)| *levels)
}

fn google_inline_data(media_type: &str, data: &str) -> Result<Value, ProviderError> {
    let mime = hya_provider_openai_core::codec::media::IMAGE_MIMES
        .iter()
        .chain(GOOGLE_AUDIO_VIDEO_MIMES)
        .copied()
        .find(|known| known.eq_ignore_ascii_case(media_type))
        .ok_or_else(|| {
            ProviderError::Incompatible(format!("Google does not support media type {media_type}"))
        })?;
    let payload = if let Some(url) = data.strip_prefix("data:") {
        let (header, payload) = url.split_once(',').ok_or_else(|| {
            ProviderError::Incompatible(
                "Google media data URL must contain valid base64".to_string(),
            )
        })?;
        if !header.split_once(';').is_some_and(|(declared, encoding)| {
            declared.eq_ignore_ascii_case(mime) && encoding.eq_ignore_ascii_case("base64")
        }) {
            return Err(ProviderError::Incompatible(format!(
                "Google media type {media_type} does not match data URL type {header}"
            )));
        }
        payload
    } else {
        data
    };
    if payload.len() > MAX_GOOGLE_MEDIA_ENCODED_BYTES {
        return Err(ProviderError::Incompatible(format!(
            "Google media exceeds the {MAX_GOOGLE_MEDIA_ENCODED_BYTES} byte encoded limit"
        )));
    }
    let decoded =
        hya_provider_openai_core::codec::media::base64_decoded_size(payload).ok_or_else(|| {
            ProviderError::Incompatible("Google media must contain valid base64".to_string())
        })?;
    if decoded > MAX_GOOGLE_MEDIA_DECODED_BYTES {
        return Err(ProviderError::Incompatible(format!(
            "Google media exceeds the {MAX_GOOGLE_MEDIA_DECODED_BYTES} byte decoded limit"
        )));
    }
    Ok(json!({"inlineData":{"mimeType":mime,"data":payload}}))
}

/// Gemini generateContent request encoder + stream decoder factory.
pub struct GoogleProtocol;

/// Gemini 3 and later take `thinkingLevel`; older models take `thinkingBudget`.
fn uses_google_thinking_level(model_id: &str) -> bool {
    let bare = bare_gemini_id(model_id);
    documented_levels(&bare).is_some()
        || bare
            .strip_prefix("gemini-")
            .and_then(|rest| rest.split(['.', '-']).next())
            .and_then(|major| major.parse::<u32>().ok())
            .is_some_and(|major| major >= 3)
}

fn is_google_reasoning_data(data: &Value) -> bool {
    matches!(
        data.get("type").and_then(Value::as_str),
        Some(t) if t == GOOGLE_THOUGHT_TYPE || t == GOOGLE_TEXT_SIGNATURE_TYPE
    )
}

fn tool_thought_signature(provider_data: Option<&Value>) -> Option<&str> {
    provider_data
        .and_then(|d| {
            d.get("thought_signature")
                .or_else(|| d.get("thoughtSignature"))
        })
        .and_then(Value::as_str)
        .filter(|sig| !sig.is_empty())
}

fn push_coalesced(out: &mut Vec<Value>, role: &str, parts: Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.get("role").and_then(Value::as_str) == Some(role)
        && let Some(existing) = last.get_mut("parts").and_then(Value::as_array_mut)
    {
        existing.extend(parts);
        return;
    }
    out.push(json!({ "role": role, "parts": parts }));
}

fn google_assistant_clusters(parts: &[Part], same_model: bool) -> Vec<&[Part]> {
    let mut clusters = Vec::new();
    let mut start = 0;
    let mut tools = false;
    for (index, part) in parts.iter().enumerate() {
        let boundary = match part {
            Part::Text { .. } => true,
            Part::Reasoning { provider_data, .. } => {
                same_model && provider_data.as_ref().is_some_and(is_google_reasoning_data)
            }
            Part::Tool { provider_data, .. } => {
                same_model && tool_thought_signature(provider_data.as_ref()).is_some()
            }
            Part::Media { .. } => false,
        };
        if tools && boundary {
            clusters.push(&parts[start..index]);
            start = index;
            tools = false;
        }
        if matches!(part, Part::Tool { .. }) {
            tools = true;
        }
    }
    clusters.push(&parts[start..]);
    clusters
}

fn attach_text_signature(model_parts: &mut Vec<Value>, sig: &str) {
    if let Some(last_text) = model_parts.iter_mut().rev().find(|part| {
        part.get("text").is_some()
            && part.get("thought").and_then(Value::as_bool) != Some(true)
            && part.get("thoughtSignature").is_none()
    }) {
        last_text["thoughtSignature"] = json!(sig);
    } else {
        model_parts.push(json!({ "text": "", "thoughtSignature": sig }));
    }
}

fn emit_assistant(
    out: &mut Vec<Value>,
    parts: &[Part],
    same_model: bool,
) -> Result<(), ProviderError> {
    for cluster in google_assistant_clusters(parts, same_model) {
        let mut model_parts: Vec<Value> = Vec::new();
        let mut responses: Vec<Value> = Vec::new();
        for part in cluster {
            match part {
                Part::Text { text, .. } => {
                    if !text.is_empty() {
                        model_parts.push(json!({ "text": text }));
                    }
                }
                Part::Tool {
                    id,
                    name,
                    state,
                    provider_data,
                    ..
                } => {
                    let input = tool_input(state);
                    let args = if input.is_null() {
                        json!({})
                    } else {
                        input.clone()
                    };
                    let mut fc = json!({ "name": name.as_str(), "args": args });
                    let upstream_id = if same_model {
                        provider_data
                            .as_ref()
                            .and_then(|d| d.get("call_id"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                    } else {
                        None
                    };
                    if let Some(uid) = upstream_id {
                        fc["id"] = json!(uid);
                    }
                    let mut call_part = json!({ "functionCall": fc });
                    if same_model && let Some(sig) = tool_thought_signature(provider_data.as_ref())
                    {
                        call_part["thoughtSignature"] = json!(sig);
                    }
                    model_parts.push(call_part);

                    // This route sends no tool-result image; the text says so.
                    let result = tool_result(id, state, &ToolImages::new(&[], false)).text;
                    let mut fr = json!({ "name": name.as_str(), "response": { "result": result } });
                    if let Some(uid) = upstream_id {
                        fr["id"] = json!(uid);
                    }
                    responses.push(json!({ "functionResponse": fr }));
                }
                Part::Reasoning {
                    text,
                    provider_data,
                    ..
                } => {
                    if !same_model {
                        continue;
                    }
                    let Some(data) = provider_data else {
                        continue;
                    };
                    let sig = data
                        .get("thought_signature")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    match data.get("type").and_then(Value::as_str) {
                        Some(t) if t == GOOGLE_THOUGHT_TYPE => {
                            if !text.is_empty() || sig.is_some() {
                                let mut entry = json!({ "thought": true, "text": text });
                                if let Some(sig) = sig {
                                    entry["thoughtSignature"] = json!(sig);
                                }
                                model_parts.push(entry);
                            }
                        }
                        Some(t) if t == GOOGLE_TEXT_SIGNATURE_TYPE => {
                            if let Some(sig) = sig {
                                attach_text_signature(&mut model_parts, sig);
                            }
                        }
                        _ => {}
                    }
                }
                Part::Media { media_type, .. } => {
                    return Err(ProviderError::Incompatible(format!(
                        "Google does not support assistant media type {media_type}"
                    )));
                }
            }
        }
        push_coalesced(out, "model", model_parts);
        push_coalesced(out, "user", responses);
    }
    Ok(())
}

fn user_parts(parts: &[Part]) -> Result<Vec<Value>, ProviderError> {
    let (_, blocks, _) = hya_provider_openai_core::codec::wire::user_content(
        parts,
        |text| json!({"text":text}),
        google_inline_data,
    )?;
    Ok(blocks)
}

impl Protocol for GoogleProtocol {
    fn kind(&self) -> &str {
        "google"
    }

    fn description(&self) -> &str {
        "Google Gemini generateContent (<base>/v1beta/models)"
    }

    fn endpoint_url(&self, base: &str, model: &str) -> String {
        format!("{base}/v1beta/models/{model}:streamGenerateContent?alt=sse")
    }

    fn auth_headers(
        &self,
        credential: Option<&RouteCredential>,
        _purpose: RequestPurpose,
        _model: Option<&str>,
    ) -> Vec<RequestHeader> {
        credential
            .map(|credential| RequestHeader::Binding("x-goog-api-key".into(), credential.token, ""))
            .into_iter()
            .collect()
    }

    fn models_page_url(
        &self,
        endpoint: &str,
        cursor: Option<&str>,
    ) -> Result<String, CatalogFailure> {
        match cursor {
            Some(cursor) => append_query(endpoint, "pageToken", cursor),
            None => Ok(endpoint.to_owned()),
        }
    }

    fn models_next_cursor(&self, payload: &Value) -> Result<Option<String>, CatalogFailure> {
        payload
            .get("nextPageToken")
            .map(|token| {
                token
                    .as_str()
                    .filter(|cursor| !cursor.is_empty())
                    .map(str::to_owned)
                    .ok_or(CatalogFailure::PaginationLimit)
            })
            .transpose()
    }

    fn parse_models(&self, payload: &Value) -> Result<Vec<DiscoveredModel>, CatalogFailure> {
        let array = payload
            .get("models")
            .and_then(Value::as_array)
            .ok_or(CatalogFailure::Schema)?;
        let mut models = Vec::new();
        for row in array {
            let object = row.as_object().ok_or(CatalogFailure::Schema)?;
            let name = object
                .get("name")
                .and_then(Value::as_str)
                .ok_or(CatalogFailure::Schema)?;
            let Some(id) = name.strip_prefix("models/") else {
                return Err(CatalogFailure::Schema);
            };
            let methods = object
                .get("supportedGenerationMethods")
                .and_then(Value::as_array)
                .ok_or(CatalogFailure::Schema)?;
            if methods
                .iter()
                .any(|method| method.as_str() == Some("generateContent"))
            {
                // `name` is the `models/<id>` resource name, not a label.
                let (display_name, context_limit, output_limit) = row_metadata(object, LABEL_KEYS);
                let variants: &[&str] = match object.get("thinking").and_then(Value::as_bool) {
                    // The host reads an empty list as unknown and offers every label.
                    Some(false) => &["none"],
                    thinking => documented_levels(&bare_gemini_id(id)).unwrap_or(match thinking {
                        Some(_) if uses_google_thinking_level(id) => THINKING_LEVELS,
                        Some(_) => self.reasoning_variant_labels(),
                        None => &[],
                    }),
                };
                models.push(DiscoveredModel {
                    id: id.to_string(),
                    display_name: display_name.filter(|name| name != id),
                    context_limit,
                    output_limit,
                    reasoning_variants: variants.iter().map(|v| (*v).to_owned()).collect(),
                    ..DiscoveredModel::default()
                });
            }
        }
        Ok(models)
    }

    fn reasoning_replay_policy(&self) -> hya_provider_openai_core::codec::ReasoningReplayPolicy {
        hya_provider_openai_core::codec::ReasoningReplayPolicy::GoogleThought
    }

    fn reasoning_variant_labels(&self) -> &'static [&'static str] {
        &["minimal", "low", "medium", "high", "xhigh", "max"]
    }

    fn supports_tool_images(&self) -> bool {
        false
    }
    fn history_field(&self) -> &'static str {
        "contents"
    }

    fn encode_message(
        &self,
        message: &Message,
        context: &MessageContext<'_>,
    ) -> Result<MessageRows, ProviderError> {
        let mut encoded = MessageRows::default();
        match message {
            Message::System { content, .. } if !content.is_empty() => {
                push_coalesced(&mut encoded.rows, "user", vec![json!({ "text": content })]);
            }
            Message::System { .. } => {}
            Message::User { parts, .. } => {
                push_coalesced(&mut encoded.rows, "user", user_parts(parts)?)
            }
            Message::Assistant { model, parts, .. } => {
                emit_assistant(
                    &mut encoded.rows,
                    parts,
                    same_model_id(model, context.model),
                )?;
            }
        }
        Ok(encoded)
    }

    fn coalesces_rows(&self) -> bool {
        true
    }

    fn push_row(&self, rows: &mut Vec<Value>, mut row: Value) {
        if let Value::Array(parts) = row["parts"].take()
            && let Some(role) = row["role"].as_str()
        {
            push_coalesced(rows, role, parts);
        }
    }

    fn encode_fields(
        &self,
        req: &CompletionRequest,
        _: Option<u32>,
        _: bool,
    ) -> Result<Value, ProviderError> {
        let mut body = json!({ "contents": [] });
        if let Some(system) = req.system.as_deref().filter(|s| !s.is_empty()) {
            body["systemInstruction"] = json!({"parts":[{"text": system}]});
        }
        let decls: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name.as_str(),
                    "description": t.description,
                    "parameters": gemini_parameters(&t.input_schema),
                })
            })
            .collect();
        if !decls.is_empty() {
            body["tools"] = json!([{ "functionDeclarations": decls }]);
        }
        let mut gen_config = Map::new();
        if let Some(t) = req.temperature {
            gen_config.insert("temperature".to_string(), json!(t));
        }
        if let Some(m) = req.max_output_tokens {
            gen_config.insert("maxOutputTokens".to_string(), json!(m));
        }
        if let Some(effort @ (ReasoningEffort::Ultra | ReasoningEffort::Persistent)) = req.reasoning
        {
            return Err(ProviderError::Incompatible(format!(
                "Google Gemini does not support `{}` reasoning effort",
                effort.as_str()
            )));
        }
        if uses_google_thinking_level(req.model.as_str()) {
            if let Some(level) = req.reasoning.and_then(google_thinking_level) {
                gen_config.insert(
                    "thinkingConfig".to_string(),
                    json!({ "thinkingLevel": level, "includeThoughts": true }),
                );
            }
        } else if let Some(budget) = req
            .reasoning
            .and_then(|e| google_budget(e, req.model.as_str()))
        {
            gen_config.insert(
                "thinkingConfig".to_string(),
                json!({ "thinkingBudget": budget, "includeThoughts": true }),
            );
        }
        if !gen_config.is_empty() {
            body["generationConfig"] = Value::Object(gen_config);
        }
        Ok(body)
    }

    fn decoder(
        &self,
        session: SessionId,
        message: MessageId,
        reasoning: Option<ReasoningEffort>,
    ) -> Box<dyn Decoder> {
        Box::new(GoogleDecoder::new(session, message).with_reasoning(reasoning))
    }
}

/// Stateful decoder for Gemini stream generateContent JSON fragments.
pub struct GoogleDecoder {
    session: SessionId,
    message: MessageId,
    reasoning_effort: Option<ReasoningEffort>,
    reasoning_part: Option<PartId>,
    reasoning_signature: Option<String>,
    text_part: Option<PartId>,
    saw_tool: bool,
    usage: TokenUsage,
    finished: bool,
}

impl GoogleDecoder {
    /// Bind a new decoder to the turn's session and assistant message ids.
    #[must_use]
    pub fn new(session: SessionId, message: MessageId) -> Self {
        Self {
            session,
            message,
            reasoning_effort: None,
            reasoning_part: None,
            reasoning_signature: None,
            text_part: None,
            saw_tool: false,
            usage: TokenUsage::default(),
            finished: false,
        }
    }

    /// Attach the request's reasoning effort so decoded thought parts record `reason`.
    #[must_use]
    pub fn with_reasoning(mut self, reasoning: Option<ReasoningEffort>) -> Self {
        self.reasoning_effort = reasoning;
        self
    }

    fn end_reasoning(&mut self, out: &mut Vec<Event>) {
        if let Some(part) = self.reasoning_part.take() {
            let mut data = json!({ "type": GOOGLE_THOUGHT_TYPE });
            if let Some(sig) = self.reasoning_signature.take() {
                data["thought_signature"] = Value::String(sig);
            }
            out.push(Event::ReasoningEnd {
                session: self.session,
                message: self.message,
                part,
                provider_data: Some(data),
            });
        } else {
            self.reasoning_signature = None;
        }
    }

    fn end_text(&mut self, out: &mut Vec<Event>) {
        if let Some(part) = self.text_part.take() {
            out.push(Event::TextEnd {
                session: self.session,
                message: self.message,
                part,
            });
        }
    }

    fn close(&mut self, finish: FinishReason) -> Vec<Event> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        let (session, message) = (self.session, self.message);
        let mut out = Vec::new();
        self.end_reasoning(&mut out);
        self.end_text(&mut out);
        let finish = if self.saw_tool {
            FinishReason::ToolCalls
        } else {
            finish
        };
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

/// Map a Gemini candidate `finishReason` to a canonical [`FinishReason`].
fn candidate_finish(reason: &str) -> FinishReason {
    match reason {
        "MAX_TOKENS" => FinishReason::Length,
        // Policy blocks: the model declined to produce (or keep producing)
        // the content, so the turn ends normally as a refusal.
        "SAFETY"
        | "PROHIBITED_CONTENT"
        | "BLOCKLIST"
        | "SPII"
        | "IMAGE_SAFETY"
        | "IMAGE_PROHIBITED_CONTENT" => FinishReason::Refusal,
        // RECITATION stops output that reproduces training data too closely.
        // It is a content-reproduction filter, not a policy refusal, and the
        // answer it cut off is incomplete, so it stays a failed turn.
        "RECITATION" => FinishReason::Error,
        _ => FinishReason::Stop,
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct StreamChunk<'a> {
    #[serde(default, borrow)]
    candidates: Vec<Candidate<'a>>,
    #[serde(borrow)]
    prompt_feedback: Option<PromptFeedback<'a>>,
    usage_metadata: Option<UsageMetadata>,
    #[serde(borrow)]
    error: Option<&'a serde_json::value::RawValue>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromptFeedback<'a> {
    #[serde(borrow)]
    block_reason: Option<std::borrow::Cow<'a, str>>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Candidate<'a> {
    #[serde(borrow)]
    content: Option<ChunkContent<'a>>,
    #[serde(borrow)]
    finish_reason: Option<std::borrow::Cow<'a, str>>,
}

#[derive(serde::Deserialize)]
struct ChunkContent<'a> {
    #[serde(default, borrow)]
    parts: Vec<ChunkPart<'a>>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChunkPart<'a> {
    thought: Option<bool>,
    #[serde(borrow)]
    text: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow, alias = "thought_signature")]
    thought_signature: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    function_call: Option<ChunkFunction<'a>>,
}

#[derive(serde::Deserialize)]
struct ChunkFunction<'a> {
    #[serde(borrow)]
    name: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    id: Option<std::borrow::Cow<'a, str>>,
    args: Option<Value>,
}

#[derive(serde::Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct UsageMetadata {
    cached_content_token_count: u64,
    thoughts_token_count: u64,
    prompt_token_count: u64,
    candidates_token_count: u64,
}

impl Decoder for GoogleDecoder {
    fn push(&mut self, data: &str) -> Result<Vec<Event>, ProviderError> {
        let data = data.trim();
        if data.is_empty() {
            return Ok(Vec::new());
        }
        let chunk: StreamChunk<'_> = serde_json::from_str(data)?;
        if let Some(error) = chunk.error {
            let error: Value = serde_json::from_str(error.get())?;
            return Err(
                hya_provider_openai_core::codec::stream_error::classify_error_frame(
                    &error,
                    &Value::Null,
                    "provider returned an error",
                ),
            );
        }
        if let Some(usage) = chunk.usage_metadata {
            self.usage.merge(google_usage(usage));
        }
        // A blocked prompt returns no candidates, only `promptFeedback.blockReason`
        // (SAFETY, BLOCKLIST, PROHIBITED_CONTENT, IMAGE_SAFETY, or OTHER). Every
        // set reason means Gemini declined the prompt, so the turn is a refusal.
        if chunk
            .prompt_feedback
            .and_then(|feedback| feedback.block_reason)
            .is_some_and(|reason| !reason.is_empty() && reason != "BLOCK_REASON_UNSPECIFIED")
        {
            return Ok(self.close(FinishReason::Refusal));
        }
        let (session, message) = (self.session, self.message);
        let mut out = Vec::new();
        let Some(cand) = chunk.candidates.into_iter().next() else {
            return Ok(out);
        };
        if let Some(content) = cand.content {
            for part in content.parts {
                let thought = part.thought == Some(true);
                let sig = part
                    .thought_signature
                    .as_deref()
                    .filter(|value| !value.is_empty());
                if thought {
                    self.end_text(&mut out);
                    let text = part.text.as_deref().unwrap_or_default();
                    if !text.is_empty() || sig.is_some() {
                        let reason = self
                            .reasoning_effort
                            .map(|effort| effort.as_str().to_string());
                        let p = match self.reasoning_part {
                            Some(p) => p,
                            None => {
                                let p = PartId::new();
                                self.reasoning_part = Some(p);
                                out.push(Event::ReasoningStart {
                                    session,
                                    message,
                                    part: p,
                                    reason,
                                });
                                p
                            }
                        };
                        if !text.is_empty() {
                            out.push(Event::ReasoningDelta {
                                session,
                                message,
                                part: p,
                                delta: text.to_string(),
                            });
                        }
                        if let Some(sig) = sig {
                            self.reasoning_signature = Some(sig.to_string());
                        }
                    }
                } else if let Some(fc) = part.function_call {
                    self.end_reasoning(&mut out);
                    self.end_text(&mut out);
                    self.saw_tool = true;
                    let name = fc.name.as_deref().unwrap_or_default();
                    let args = fc.args.unwrap_or(Value::Null);
                    let upstream_id = fc.id.as_deref().filter(|id| !id.is_empty());
                    let mut meta = Map::new();
                    if let Some(id) = upstream_id {
                        meta.insert("call_id".to_string(), Value::String(id.to_string()));
                    }
                    if let Some(sig) = sig {
                        meta.insert(
                            "thought_signature".to_string(),
                            Value::String(sig.to_string()),
                        );
                    }
                    let provider_data = (!meta.is_empty()).then_some(Value::Object(meta));
                    let part_id = PartId::new();
                    let call = ToolCallId::new();
                    out.push(Event::ToolInputStart {
                        session,
                        message,
                        part: part_id,
                        call,
                        name: ToolName::new(name),
                    });
                    out.push(Event::ToolCallRequested {
                        session,
                        message,
                        part: part_id,
                        call,
                        name: ToolName::new(name),
                        input: args,
                        provider_data,
                    });
                } else if part.text.is_some() || sig.is_some() {
                    self.end_reasoning(&mut out);
                    if let Some(text) = part.text.as_deref()
                        && !text.is_empty()
                    {
                        let p = match self.text_part {
                            Some(p) => p,
                            None => {
                                let p = PartId::new();
                                self.text_part = Some(p);
                                out.push(Event::TextStart {
                                    session,
                                    message,
                                    part: p,
                                });
                                p
                            }
                        };
                        out.push(Event::TextDelta {
                            session,
                            message,
                            part: p,
                            delta: text.to_string(),
                        });
                    }
                    if let Some(sig) = sig {
                        self.end_text(&mut out);
                        let p = PartId::new();
                        let reason = self
                            .reasoning_effort
                            .map(|effort| effort.as_str().to_string());
                        out.push(Event::ReasoningStart {
                            session,
                            message,
                            part: p,
                            reason,
                        });
                        out.push(Event::ReasoningEnd {
                            session,
                            message,
                            part: p,
                            provider_data: Some(json!({
                                "type": GOOGLE_TEXT_SIGNATURE_TYPE,
                                "thought_signature": sig,
                            })),
                        });
                    }
                }
            }
        }
        if let Some(reason) = cand.finish_reason.as_deref() {
            out.extend(self.close(candidate_finish(reason)));
        }
        Ok(out)
    }

    fn finish(&mut self) -> Result<Vec<Event>, ProviderError> {
        Ok(self.close(FinishReason::Stop))
    }
}

/// Normalize Gemini usage metadata to the [`TokenUsage`] invariant.
///
/// `promptTokenCount` includes cached content, which is subtracted
/// (saturating). `candidatesTokenCount` excludes thoughts, so thinking
/// (`thoughtsTokenCount`, 0 when absent) is added back into `output`. Gemini
/// reports the split exactly, so it is never unknown.
/// Gemini rejects a whole request when an array schema lacks `items`, so
/// give such arrays an unconstrained item schema.
fn gemini_parameters(schema: &Value) -> Value {
    let mut schema = schema.clone();
    fill_array_items(&mut schema);
    schema
}

fn fill_array_items(schema: &mut Value) {
    match schema {
        Value::Object(map) => {
            let array = match map.get("type") {
                Some(Value::String(t)) => t == "array",
                Some(Value::Array(ts)) => ts.iter().any(|t| t == "array"),
                _ => false,
            };
            if array && !map.contains_key("items") {
                map.insert("items".to_owned(), json!({}));
            }
            map.values_mut().for_each(fill_array_items);
        }
        Value::Array(values) => values.iter_mut().for_each(fill_array_items),
        _ => {}
    }
}

fn google_usage(usage: UsageMetadata) -> TokenUsage {
    TokenUsage {
        input: usage
            .prompt_token_count
            .saturating_sub(usage.cached_content_token_count),
        output: usage
            .candidates_token_count
            .saturating_add(usage.thoughts_token_count),
        reasoning: usage.thoughts_token_count,
        cache_read: usage.cached_content_token_count,
        cache_write: 0,
        reasoning_unknown: false,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use ReasoningEffort as R;

    #[test]
    fn google_media_preserves_canonical_payload_and_enforces_limits() {
        let payload = format!("{}Zg==", "A".repeat(1_024));
        let data_url = format!("data:Audio/WAV;BASE64,{payload}");
        assert_eq!(
            google_inline_data("audio/wav", &data_url).unwrap(),
            json!({"inlineData":{"mimeType":"audio/wav","data":payload}})
        );
        assert!(google_inline_data("audio/wav", "data:audio/wav;foo;base64,Zg==").is_err());
        assert!(google_inline_data("audio/wav", "Zg").is_err());
        assert!(google_inline_data("audio/wav", "Zh==").is_err());
        assert!(google_inline_data("audio/wav", "Zg==AAAA").is_err());

        let size = MAX_GOOGLE_MEDIA_DECODED_BYTES.div_ceil(3) * 4;
        let mut boundary = "A".repeat(size);
        assert!(
            google_inline_data("image/png", &boundary)
                .unwrap_err()
                .to_string()
                .contains("decoded limit")
        );
        boundary.pop();
        boundary.push('=');
        assert!(google_inline_data("image/png", &boundary).is_ok());
        let oversized = "A".repeat(MAX_GOOGLE_MEDIA_ENCODED_BYTES + 1);
        assert!(
            google_inline_data("image/png", &oversized)
                .unwrap_err()
                .to_string()
                .contains("encoded limit")
        );
    }

    #[test]
    fn gemini_parameters_fill_missing_array_items() {
        let schema = json!({
            "type": "object",
            "properties": {
                "tags": { "type": "array", "items": { "type": "string" } },
                "questions": { "type": "array" },
                "nested": { "type": "object", "properties": { "xs": { "type": ["array", "null"] } } },
                "any": { "anyOf": [{ "type": "array" }, { "type": "string" }] }
            }
        });
        let out = gemini_parameters(&schema);
        assert_eq!(
            out["properties"]["tags"]["items"],
            json!({ "type": "string" })
        );
        assert_eq!(out["properties"]["questions"]["items"], json!({}));
        assert_eq!(
            out["properties"]["nested"]["properties"]["xs"]["items"],
            json!({})
        );
        assert_eq!(out["properties"]["any"]["anyOf"][0]["items"], json!({}));
        assert_eq!(
            out["properties"]["any"]["anyOf"][1],
            json!({ "type": "string" })
        );
    }

    #[test]
    fn google_budgets_by_model() {
        assert_eq!(google_budget(R::Max, "gemini-2.5-pro"), Some(32768));
        assert_eq!(google_budget(R::Max, "gemini-2.5-flash"), Some(24576));
        assert_eq!(google_budget(R::High, "gemini-2.5-flash"), Some(16000));
        assert_eq!(google_budget(R::Low, "gemini-2.5-flash"), None);
    }

    #[test]
    fn google_thinking_levels_are_sent_verbatim() {
        assert_eq!(google_thinking_level(R::Off), None);
        assert_eq!(google_thinking_level(R::Ultra), None);
        assert_eq!(google_thinking_level(R::Persistent), None);
        for effort in [R::Minimal, R::Low, R::Medium, R::High, R::XHigh, R::Max] {
            assert_eq!(google_thinking_level(effort), Some(effort.as_str()));
        }
    }
}
