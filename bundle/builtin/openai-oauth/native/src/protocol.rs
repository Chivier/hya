use hya_bus::{Event, Message, MessageId, SessionId};
use hya_provider_openai_core::{
    OpenAiResponsesProtocol,
    codec::{
        CatalogFailure, CompletionRequest, Decoder, DiscoveredModel, MessageContext, MessageRows,
        Protocol, ProviderError, ReasoningEffort, ReasoningReplayPolicy,
    },
};
use serde_json::{Value, json};

const TOOL_NAMESPACE: &str = "hya";
const UNSUPPORTED_FIELDS: &[&str] = &[
    "temperature",
    "max_output_tokens",
    "top_p",
    "metadata",
    "user",
    "truncation",
    "previous_response_id",
    "background",
    "conversation",
    "max_tool_calls",
    "multi_agent",
    "prompt",
    "prompt_cache_retention",
    "safety_identifier",
    "top_logprobs",
    "moderation",
];

/// Responses protocol for ChatGPT plan usage (`kind: openai-chatgpt`).
pub struct ChatGptProtocol;

impl Protocol for ChatGptProtocol {
    fn kind(&self) -> &str {
        "openai-chatgpt"
    }

    fn description(&self) -> &str {
        "ChatGPT plan usage (<base>/responses)"
    }

    fn endpoint_url(&self, base: &str, model: &str) -> String {
        OpenAiResponsesProtocol.endpoint_url(base, model)
    }

    fn parse_models(&self, payload: &Value) -> Result<Vec<DiscoveredModel>, CatalogFailure> {
        let rows = payload["models"].as_array().ok_or(CatalogFailure::Schema)?;
        rows.iter()
            .filter(|row| row["visibility"].as_str() == Some("list"))
            .map(|row| {
                let id = row["slug"].as_str().ok_or(CatalogFailure::Schema)?;
                Ok(DiscoveredModel {
                    id: id.into(),
                    display_name: row["display_name"].as_str().map(str::to_owned),
                    ..DiscoveredModel::default()
                })
            })
            .collect()
    }

    fn reasoning_replay_policy(&self) -> ReasoningReplayPolicy {
        OpenAiResponsesProtocol.reasoning_replay_policy()
    }

    fn reasoning_variant_labels(&self) -> &'static [&'static str] {
        OpenAiResponsesProtocol.reasoning_variant_labels()
    }

    fn history_field(&self) -> &'static str {
        OpenAiResponsesProtocol.history_field()
    }

    fn encode_message(
        &self,
        message: &Message,
        context: &MessageContext<'_>,
    ) -> Result<MessageRows, ProviderError> {
        let mut encoded = OpenAiResponsesProtocol.encode_message(message, context)?;
        for row in &mut encoded.rows {
            if row["role"].as_str() == Some("system") {
                row["role"] = json!("developer");
            }
            if row["type"].as_str() == Some("function_call") {
                row["namespace"] = json!(TOOL_NAMESPACE);
            }
        }
        Ok(encoded)
    }

    fn encode_fields(
        &self,
        request: &CompletionRequest,
        limit: Option<u32>,
        replayed: bool,
    ) -> Result<Value, ProviderError> {
        let mut body = OpenAiResponsesProtocol.encode_fields(request, limit, replayed)?;
        if let Some(fields) = body.as_object_mut() {
            for field in UNSUPPORTED_FIELDS {
                fields.remove(*field);
            }
        }
        namespace_tools(&mut body["tools"]);
        Ok(body)
    }

    fn decoder(
        &self,
        session: SessionId,
        message: MessageId,
        reasoning: Option<ReasoningEffort>,
    ) -> Box<dyn Decoder> {
        Box::new(ChatGptDecoder(
            OpenAiResponsesProtocol.decoder(session, message, reasoning),
        ))
    }
}

fn namespace_tools(tools: &mut Value) {
    if tools.as_array().is_some_and(|tools| !tools.is_empty()) {
        *tools = json!([{
            "type": "namespace",
            "name": TOOL_NAMESPACE,
            "description": "Hya tools",
            "tools": tools.take(),
        }]);
    }
}

struct ChatGptDecoder(Box<dyn Decoder>);

impl Decoder for ChatGptDecoder {
    fn push(&mut self, data: &str) -> Result<Vec<Event>, ProviderError> {
        self.0.push(data).map_err(|source| {
            let Ok(frame) = serde_json::from_str::<Value>(data) else {
                return source;
            };
            let error = match frame["type"].as_str() {
                Some("response.failed") => &frame["response"]["error"],
                Some("error") => frame.get("error").unwrap_or(&frame),
                _ => return source,
            };
            let detail = frame["detail"]
                .as_str()
                .or_else(|| error["detail"].as_str())
                .or_else(|| error["message"].as_str());
            let code = error["code"].as_str();
            if code.is_none() && detail.is_none() {
                return source;
            }
            let mut message = [code, detail]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(": ");
            if code == Some("subscription_sharing_usage_limit_exceeded") {
                message
                    .push_str(". Manage ChatGPT plan usage at https://chatgpt.com/settings/usage");
            }
            match source {
                ProviderError::HttpStatus { status, .. } => ProviderError::HttpStatus {
                    status,
                    message,
                    retry_after: None,
                },
                _ => ProviderError::Http(message),
            }
        })
    }

    fn finish(&mut self) -> Result<Vec<Event>, ProviderError> {
        self.0.finish()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
