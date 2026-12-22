//! The Grok Build CLI chat proxy protocol: the Responses wire with
//! encrypted reasoning and Grok session headers.

use std::collections::HashMap;
use std::sync::{PoisonError, RwLock};

use hya_bus::{MessageId, SessionId};
use hya_provider_openai_core::codec::catalog_discovery::{LABEL_KEYS, RowShape, parse_rows};
use hya_provider_openai_core::codec::{
    CatalogFailure, CompactWire, CompletionRequest, Decoder, DiscoveredModel, MessageContext,
    MessageRows, Protocol, ProviderError, ReasoningEffort, RequestHeader, RequestPurpose,
    RouteCredential, bearer_header,
};
use hya_provider_openai_core::{
    OpenAiResponsesDecoder, OpenAiResponsesProtocol, RESPONSES_MIN_OUTPUT_TOKENS,
    ResponsesCompactWire, non_empty_string,
};
use serde_json::{Map, Value, json};

/// Grok Build CLI chat proxy (`kind: grok-build`): the Responses wire with
/// encrypted reasoning and Grok session headers.
pub struct GrokBuildProtocol {
    version: String,
    model_efforts: RwLock<HashMap<String, Vec<ReasoningEffort>>>,
}

impl GrokBuildProtocol {
    /// Construct the protocol using the version advertised to Grok.
    #[must_use]
    pub fn new(version: &str) -> Self {
        Self {
            version: version.to_owned(),
            model_efforts: RwLock::new(HashMap::new()),
        }
    }

    /// Levels the catalog published for `model_id`; the built-in table never
    /// refuses an effort.
    fn discovered_efforts(&self, model_id: &str) -> Option<Vec<ReasoningEffort>> {
        self.model_efforts
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&model_key(model_id))
            .cloned()
    }
}

impl Protocol for GrokBuildProtocol {
    fn kind(&self) -> &str {
        "grok-build"
    }

    fn description(&self) -> &str {
        "Grok Build CLI chat proxy (<base>/responses)"
    }

    fn endpoint_url(&self, base: &str, model: &str) -> String {
        OpenAiResponsesProtocol.endpoint_url(base, model)
    }

    fn auth_headers(
        &self,
        credential: Option<&RouteCredential>,
        _purpose: RequestPurpose,
        model: Option<&str>,
    ) -> Vec<RequestHeader> {
        let mut headers: Vec<_> = bearer_header(credential).into_iter().collect();
        if credential.is_some() {
            headers.push(RequestHeader::new("x-xai-token-auth", "xai-grok-cli"));
        }
        headers.push(RequestHeader::new(
            "x-grok-client-version",
            self.version.as_str(),
        ));
        headers.push(RequestHeader::new("x-grok-client-identifier", "grok-cli"));
        if let Some(model) = model {
            headers.push(RequestHeader::new("x-grok-model-override", model));
        }
        headers
    }

    fn gateway_auth_headers(
        &self,
        credential: Option<&RouteCredential>,
        _purpose: RequestPurpose,
        _model: Option<&str>,
    ) -> Vec<RequestHeader> {
        // Scope `x-xai-*` / `x-grok-*` session headers strictly to Grok
        // partitions; foreign gateways receive only the standard bearer token.
        bearer_header(credential).into_iter().collect()
    }

    fn compaction(&self) -> Option<&dyn CompactWire> {
        Some(&ResponsesCompactWire)
    }

    fn min_output_tokens(&self) -> u32 {
        RESPONSES_MIN_OUTPUT_TOKENS
    }

    fn parse_models(&self, payload: &Value) -> Result<Vec<DiscoveredModel>, CatalogFailure> {
        const GROK_ROWS: RowShape = RowShape {
            arrays: &["data", "models"],
            ids: &["id", "model", "name"],
            names: LABEL_KEYS,
            string_rows: true,
            reasoning: grok_reasoning,
        };
        let mut models = parse_rows(payload, &GROK_ROWS)?;
        models.retain(|model| is_grok_executable_model_id(&model.id));
        let mut cache = self
            .model_efforts
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        // Each payload replaces what an earlier one said about its models.
        for model in &models {
            cache.remove(&model_key(&model.id));
        }
        for model in &mut models {
            let key = model_key(&model.id);
            // `grok_reasoning` keeps only labels that parse.
            let published: Vec<ReasoningEffort> = model
                .reasoning_variants
                .iter()
                .filter_map(|label| ReasoningEffort::parse(label))
                .collect();
            if !published.is_empty() {
                cache.entry(key).or_insert(published);
            } else if let Some(builtin) = builtin_grok_supported_efforts(&key) {
                model.reasoning_variants = builtin.iter().map(|e| e.as_str().to_owned()).collect();
            }
        }
        Ok(models)
    }

    fn reasoning_replay_policy(&self) -> hya_provider_openai_core::codec::ReasoningReplayPolicy {
        OpenAiResponsesProtocol.reasoning_replay_policy()
    }

    fn reasoning_variant_labels(&self) -> &'static [&'static str] {
        &["none", "low", "medium", "high", "xhigh"]
    }

    fn history_field(&self) -> &'static str {
        OpenAiResponsesProtocol.history_field()
    }

    fn encode_message(
        &self,
        message: &hya_bus::Message,
        context: &MessageContext<'_>,
    ) -> Result<MessageRows, ProviderError> {
        OpenAiResponsesProtocol.encode_message(message, context)
    }

    fn encode_fields(
        &self,
        req: &CompletionRequest,
        limit: Option<u32>,
        replayed: bool,
    ) -> Result<Value, ProviderError> {
        if let Some(effort @ (ReasoningEffort::Ultra | ReasoningEffort::Persistent)) = req.reasoning
        {
            return Err(ProviderError::Incompatible(format!(
                "Grok does not support `{}` reasoning effort",
                effort.as_str()
            )));
        }
        if let Some(effort) = req.reasoning {
            let bare = hya_bus::context::bare_model_id(&req.model);
            if let Some(supported) = self.discovered_efforts(bare)
                && !supported.contains(&effort)
            {
                let labels: Vec<&str> = supported.iter().map(|e| e.as_str()).collect();
                return Err(ProviderError::Incompatible(format!(
                    "Grok model `{bare}` does not support `{}` reasoning effort (supported: {})",
                    effort.as_str(),
                    labels.join(", ")
                )));
            }
        }
        let mut body = OpenAiResponsesProtocol.encode_fields(req, limit, replayed)?;
        if req.reasoning == Some(ReasoningEffort::Off)
            && is_non_reasoning_grok(&model_key(hya_bus::context::bare_model_id(&req.model)))
            && let Some(fields) = body.as_object_mut()
        {
            fields.shift_remove("reasoning");
        }

        // Keep the Grok Build function tool payload free of OpenAI's strict field.
        if let Some(tools) = body["tools"].as_array_mut() {
            for tool in tools.iter_mut().filter_map(Value::as_object_mut) {
                tool.shift_remove("strict");
            }
        }

        body["include"] = json!(["reasoning.encrypted_content"]);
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

/// Whether a Grok Build catalog row names an executable text model: the
/// media-only rows cannot run on the completion protocol.
fn is_grok_executable_model_id(id: &str) -> bool {
    !id.contains("imagine") && !id.contains("image") && !id.contains("video")
}

fn grok_level_labels(levels: Option<&Value>) -> Vec<String> {
    let Some(array) = levels.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in array {
        let raw = if let Some(s) = entry.as_str() {
            Some(s)
        } else if let Some(obj) = entry.as_object() {
            ["value", "id", "effort"]
                .iter()
                .find_map(|key| obj.get(*key).and_then(Value::as_str))
        } else {
            None
        };
        if let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty())
            && let Some(parsed) = ReasoningEffort::parse(trimmed)
        {
            let canonical = parsed.as_str().to_owned();
            if !out.contains(&canonical) {
                out.push(canonical);
            }
        }
    }
    out
}

fn grok_reasoning(object: &Map<String, Value>) -> (Option<String>, Vec<String>) {
    let default = non_empty_string(
        object
            .get("reasoning_effort")
            .or_else(|| object.get("default_reasoning_level")),
    )
    .map(|raw| {
        ReasoningEffort::parse(&raw)
            .map(|e| e.as_str().to_owned())
            .unwrap_or(raw)
    });
    let variants = grok_level_labels(
        object
            .get("reasoning_efforts")
            .or_else(|| object.get("supported_reasoning_levels")),
    );
    (default, variants)
}

fn model_key(model_id: &str) -> String {
    model_id.trim().to_ascii_lowercase()
}

/// Models without a `reasoning_effort` parameter.
fn is_non_reasoning_grok(model_id: &str) -> bool {
    model_id == "grok-2"
        || model_id.starts_with("grok-2-")
        || model_id.starts_with("grok-2.")
        || model_id == "grok-3"
        || (model_id.starts_with("grok-3-") && !model_id.starts_with("grok-3-mini"))
}

/// Levels documented at <https://docs.x.ai/docs/guides/reasoning>, advertised
/// for a catalog row that publishes none. `None` when the guide does not list
/// the model.
fn builtin_grok_supported_efforts(model_id: &str) -> Option<&'static [ReasoningEffort]> {
    use ReasoningEffort::{High, Low, Medium, Off, XHigh};

    if is_non_reasoning_grok(model_id) {
        return Some(&[Off]);
    }
    if model_id.starts_with("grok-3-mini") {
        return Some(&[Low, High]);
    }
    // Some catalogs spell the minor version with a dash.
    let id = model_id.replacen("grok-4-", "grok-4.", 1);
    let is = |prefixes: &[&str]| prefixes.iter().any(|prefix| id.starts_with(prefix));
    if is(&["grok-4.3"]) {
        return Some(&[Off, Low, Medium]);
    }
    if is(&["grok-4.5"]) {
        return Some(&[Low, Medium, High]);
    }
    if is(&[
        "grok-4.6",
        "grok-4.7",
        "grok-4.8",
        "grok-5",
        "grok-4.20-multi-agent",
    ]) {
        return Some(&[Low, Medium, High, XHigh]);
    }
    None
}
