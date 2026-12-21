//! The Grok Build CLI chat proxy protocol: the Responses wire with
//! encrypted reasoning and Grok session headers.

use hya_bus::{MessageId, SessionId};
use hya_provider_openai_core::codec::catalog_discovery::{LABEL_KEYS, RowShape, parse_rows};
use hya_provider_openai_core::codec::{
    CatalogFailure, CompactWire, CompletionRequest, Decoder, DiscoveredModel, MessageContext,
    MessageRows, Protocol, ProviderError, ReasoningEffort, RequestHeader, RequestPurpose,
    RouteCredential, bearer_header,
};
use hya_provider_openai_core::{
    OpenAiResponsesDecoder, OpenAiResponsesProtocol, RESPONSES_MIN_OUTPUT_TOKENS,
    ResponsesCompactWire, level_labels, non_empty_string,
};
use serde_json::{Map, Value, json};

/// Grok Build CLI chat proxy (`kind: grok-build`): the Responses wire with
/// encrypted reasoning and Grok session headers.
pub struct GrokBuildProtocol {
    version: String,
}

impl GrokBuildProtocol {
    /// Construct the protocol using the version advertised to Grok.
    #[must_use]
    pub fn new(version: &str) -> Self {
        Self {
            version: version.to_owned(),
        }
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
        Ok(models)
    }

    fn reasoning_replay_policy(&self) -> hya_provider_openai_core::codec::ReasoningReplayPolicy {
        OpenAiResponsesProtocol.reasoning_replay_policy()
    }

    fn reasoning_variant_labels(&self) -> &'static [&'static str] {
        &["low", "medium", "high"]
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
        let mut body = OpenAiResponsesProtocol.encode_fields(req, limit, replayed)?;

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

fn grok_reasoning(object: &Map<String, Value>) -> (Option<String>, Vec<String>) {
    (
        non_empty_string(object.get("reasoning_effort")),
        level_labels(object.get("reasoning_efforts"), ["value", "id"]),
    )
}
