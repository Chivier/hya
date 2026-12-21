use std::{
    collections::HashMap,
    sync::{PoisonError, RwLock},
};

use hya_bus::{Event, Message, MessageId, ModelRef, SessionId};
use hya_provider_openai_core::{
    OpenAiResponsesProtocol,
    codec::{
        CatalogFailure, CompletionRequest, Decoder, DiscoveredModel, MessageContext, MessageRows,
        Protocol, ProviderError, ReasoningEffort, ReasoningReplayPolicy,
    },
    level_labels, non_empty_string,
};
use serde_json::{Value, json};

const TOOL_NAMESPACE: &str = "hya";
const CHATGPT_REASONING_LABELS: &[&str] = &[
    "none",
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    "persistent",
];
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

#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelReasoningProfile {
    default: Option<ReasoningEffort>,
    supported: Vec<ReasoningEffort>,
    multi_agent_effort: Option<ReasoningEffort>,
}

/// Responses protocol for ChatGPT plan usage (`kind: openai-chatgpt`).
#[derive(Default)]
pub struct ChatGptProtocol {
    models: RwLock<HashMap<String, ModelReasoningProfile>>,
}

impl ChatGptProtocol {
    /// Construct a ChatGPT plan protocol codec.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn resolve_wire_reasoning(
        &self,
        model: &ModelRef,
        requested: Option<ReasoningEffort>,
    ) -> Result<Option<&'static str>, ProviderError> {
        let Some(effort) = requested else {
            return Ok(None);
        };
        let display = hya_bus::context::bare_model_id(model).trim();
        let slug = canonical_model_slug(display);
        let discovered = self
            .models
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&slug)
            .cloned();
        let profile = match discovered.or_else(|| fallback_model_profile(&slug)) {
            Some(profile) => profile,
            None => {
                if matches!(effort, ReasoningEffort::Ultra | ReasoningEffort::Persistent) {
                    return Err(ProviderError::Incompatible(format!(
                        "ChatGPT model `{display}` does not support `{}` reasoning effort",
                        effort.as_str()
                    )));
                }
                return Ok(Some(effort.as_str()));
            }
        };
        if !profile.supported.contains(&effort) {
            if profile.supported.is_empty() {
                return Err(ProviderError::Incompatible(format!(
                    "ChatGPT model `{display}` does not support reasoning effort `{}`",
                    effort.as_str()
                )));
            }
            let supported = profile
                .supported
                .iter()
                .map(|item| item.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(ProviderError::Incompatible(format!(
                "ChatGPT model `{display}` does not support `{}` reasoning effort (supported: {supported})",
                effort.as_str()
            )));
        }
        let wire = match effort {
            // Keep "persistent" in local settings; the Responses API calls it "disabled".
            ReasoningEffort::Persistent => "disabled",
            ReasoningEffort::Ultra => profile
                .multi_agent_effort
                .filter(|candidate| {
                    !matches!(
                        candidate,
                        ReasoningEffort::Ultra | ReasoningEffort::Persistent
                    ) && profile.supported.contains(candidate)
                })
                .or_else(|| {
                    profile
                        .supported
                        .contains(&ReasoningEffort::Max)
                        .then_some(ReasoningEffort::Max)
                })
                .or_else(|| {
                    profile.supported.iter().rev().copied().find(|candidate| {
                        !matches!(
                            candidate,
                            ReasoningEffort::Ultra
                                | ReasoningEffort::Persistent
                                | ReasoningEffort::Off
                        )
                    })
                })
                .unwrap_or(ReasoningEffort::Medium)
                .as_str(),
            other => other.as_str(),
        };
        Ok(Some(wire))
    }
}

fn canonical_model_slug(raw: &str) -> String {
    let bare = hya_bus::context::bare_model_id(&ModelRef::new(raw))
        .trim()
        .to_ascii_lowercase();
    match bare.strip_prefix("openai.") {
        Some(rest) if rest.starts_with("gpt-") => rest.to_owned(),
        _ => bare,
    }
}

fn parse_supported_efforts(levels: Option<&Value>) -> Option<Vec<ReasoningEffort>> {
    let items = levels?.as_array()?;
    let mut out = Vec::new();
    for label in level_labels(levels, ["effort", "id"])
        .into_iter()
        .chain(items.iter().filter_map(|v| v.as_str().map(str::to_owned)))
    {
        if let Some(parsed) = ReasoningEffort::parse(&label)
            && !out.contains(&parsed)
        {
            out.push(parsed);
        }
    }
    Some(out)
}

fn parse_gpt_minor(rest: &str) -> (u32, &str) {
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        let minor = after_dot[..digits_len].parse::<u32>().unwrap_or(0);
        let tail = after_dot[digits_len..]
            .strip_prefix('-')
            .unwrap_or(&after_dot[digits_len..]);
        (minor, tail)
    } else {
        (0, rest.strip_prefix('-').unwrap_or(rest))
    }
}

fn fallback_model_profile(slug: &str) -> Option<ModelReasoningProfile> {
    use ReasoningEffort::{High, Low, Max, Medium, Minimal, Off, Persistent, Ultra, XHigh};
    if let Some(rest) = slug.strip_prefix("gpt-6") {
        let (minor, variant) = parse_gpt_minor(rest);
        if minor >= 3 && variant.starts_with("astra") {
            return Some(ModelReasoningProfile {
                default: Some(Low),
                supported: vec![Low, Medium, High, XHigh, Max, Ultra, Persistent],
                multi_agent_effort: Some(XHigh),
            });
        }
        if minor >= 3
            || (minor == 2 && (variant.starts_with("sol") || variant.starts_with("astra")))
            || (minor == 1 && variant.starts_with("terra"))
        {
            return Some(ModelReasoningProfile {
                default: Some(Low),
                supported: vec![Low, Medium, High, XHigh, Max, Ultra],
                multi_agent_effort: Some(XHigh),
            });
        }
        return Some(ModelReasoningProfile {
            default: Some(Medium),
            supported: vec![Low, Medium, High, XHigh, Max],
            multi_agent_effort: None,
        });
    }
    if let Some(rest) = slug.strip_prefix("gpt-5") {
        let (minor, variant) = parse_gpt_minor(rest);
        if minor >= 6 && (variant.starts_with("sol") || variant.starts_with("terra")) {
            return Some(ModelReasoningProfile {
                default: Some(Low),
                supported: vec![Low, Medium, High, XHigh, Max, Ultra],
                multi_agent_effort: Some(XHigh),
            });
        }
        if matches!(minor, 1 | 2) {
            return Some(ModelReasoningProfile {
                default: Some(Medium),
                supported: vec![Off, Low, Medium, High, XHigh],
                multi_agent_effort: None,
            });
        }
        return Some(ModelReasoningProfile {
            default: Some(Medium),
            supported: vec![Off, Minimal, Low, Medium, High, XHigh],
            multi_agent_effort: None,
        });
    }
    if slug.starts_with("gpt-4") || slug.starts_with("gpt-3.5") {
        return Some(ModelReasoningProfile {
            default: None,
            supported: Vec::new(),
            multi_agent_effort: None,
        });
    }
    if slug.starts_with("o1") || slug.starts_with("o3") || slug.starts_with("o4") {
        return Some(ModelReasoningProfile {
            default: Some(Medium),
            supported: vec![Low, Medium, High],
            multi_agent_effort: None,
        });
    }
    None
}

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
        let mut discovered_profiles = HashMap::new();
        let mut models = Vec::new();
        for row in rows
            .iter()
            .filter(|row| row["visibility"].as_str() == Some("list"))
        {
            let id = row["slug"].as_str().ok_or(CatalogFailure::Schema)?;
            let slug = canonical_model_slug(id);
            let default_str = non_empty_string(row.get("default_reasoning_level"))
                .map(|raw| ReasoningEffort::parse(&raw).map_or(raw, |e| e.as_str().to_owned()));
            let default_effort = default_str.as_deref().and_then(ReasoningEffort::parse);
            let multi_agent_effort = row
                .get("multi_agent_reasoning_effort")
                .and_then(Value::as_str)
                .and_then(ReasoningEffort::parse)
                .filter(|effort| {
                    !matches!(effort, ReasoningEffort::Ultra | ReasoningEffort::Persistent)
                });
            let (reasoning_default, reasoning_variants) = if let Some(supported) =
                parse_supported_efforts(row.get("supported_reasoning_levels"))
            {
                let variants = supported
                    .iter()
                    .map(|effort| effort.as_str().to_owned())
                    .collect();
                discovered_profiles.insert(
                    slug,
                    ModelReasoningProfile {
                        default: default_effort,
                        supported,
                        multi_agent_effort,
                    },
                );
                (default_str, variants)
            } else if let Some(fallback) = fallback_model_profile(&slug) {
                let variants = fallback
                    .supported
                    .iter()
                    .map(|effort| effort.as_str().to_owned())
                    .collect();
                let resolved_default = default_str
                    .or_else(|| fallback.default.map(|effort| effort.as_str().to_owned()));
                (resolved_default, variants)
            } else {
                (default_str, Vec::new())
            };
            models.push(DiscoveredModel {
                id: id.into(),
                display_name: row["display_name"].as_str().map(str::to_owned),
                reasoning_default,
                reasoning_variants,
                ..DiscoveredModel::default()
            });
        }
        let mut guard = self.models.write().unwrap_or_else(PoisonError::into_inner);
        for (slug, profile) in discovered_profiles {
            guard.insert(slug, profile);
        }
        Ok(models)
    }

    fn reasoning_replay_policy(&self) -> ReasoningReplayPolicy {
        OpenAiResponsesProtocol.reasoning_replay_policy()
    }

    fn reasoning_variant_labels(&self) -> &'static [&'static str] {
        CHATGPT_REASONING_LABELS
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
        let wire_reasoning = self.resolve_wire_reasoning(&request.model, request.reasoning)?;
        let mut base_request = request.clone();
        base_request.reasoning = None;
        let mut body = OpenAiResponsesProtocol.encode_fields(&base_request, limit, replayed)?;
        if let Some(fields) = body.as_object_mut() {
            for field in UNSUPPORTED_FIELDS {
                fields.remove(*field);
            }
        }
        if let Some(effort) = wire_reasoning {
            body["reasoning"] = json!({
                "effort": effort,
                "summary": "auto",
            });
            if effort != "none" {
                body["include"] = json!(["reasoning.encrypted_content"]);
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
