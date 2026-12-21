//! A reasoning effort downgrade recorded when the requested effort is not
//! supported by the model or rejected by the remote provider API.
use crate::provider::{ProviderError, ReasoningEffort};
use hya_domain::domain::{Event, SessionId};
use serde_json::{Value, json};

/// `Event::Extension` bundle of events the engine emits itself.
pub const BUNDLE: &str = "hya/engine";
/// `Event::Extension` kind of a reasoning effort fallback notice.
pub const KIND: &str = "effort_fallback";
const MAX_REASON_CHARS: usize = 300;

/// Payload of a `hya/engine` `effort_fallback` extension event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffortFallback {
    /// Model reference (without `#effort` suffix) that rejected or lacked the effort.
    pub model: String,
    /// Canonical effort requested by the user or session configuration.
    pub requested_effort: String,
    /// Downgraded effort selected from `max -> xhigh -> high -> medium -> low`
    /// (`"none"` when no effort in the fallback chain is supported).
    pub effective_effort: String,
    /// Diagnostic reason from capabilities or the remote provider response.
    pub reason: String,
}

impl EffortFallback {
    /// Record an effort fallback from `requested_effort` to `effective_effort` on `model`.
    #[must_use]
    pub fn new(
        model: impl Into<String>,
        requested_effort: impl Into<String>,
        effective_effort: impl Into<String>,
        reason: &str,
    ) -> Self {
        let trimmed = reason.split_whitespace().collect::<Vec<_>>().join(" ");
        let reason = match trimmed.char_indices().nth(MAX_REASON_CHARS) {
            Some((end, _)) => format!("{}…", &trimmed[..end]),
            None => trimmed,
        };
        Self {
            model: model.into(),
            requested_effort: requested_effort.into(),
            effective_effort: effective_effort.into(),
            reason,
        }
    }

    /// The extension event that records this effort fallback.
    #[must_use]
    pub fn event(&self, session: SessionId) -> Event {
        Event::Extension {
            session,
            bundle: BUNDLE.into(),
            kind: KIND.into(),
            payload: json!({
                "model": self.model,
                "requested_effort": self.requested_effort,
                "effective_effort": self.effective_effort,
                "reason": self.reason,
            }),
        }
    }

    /// Parse an effort fallback from an extension event.
    #[must_use]
    pub fn parse(bundle: &str, kind: &str, payload: &Value) -> Option<Self> {
        if bundle != BUNDLE || kind != KIND {
            return None;
        }
        let text = |k: &str| payload.get(k).and_then(Value::as_str).map(str::to_owned);
        Some(Self {
            model: text("model")?,
            requested_effort: text("requested_effort")?,
            effective_effort: text("effective_effort")?,
            reason: text("reason").unwrap_or_default(),
        })
    }

    /// One concise user-facing warning line.
    #[must_use]
    pub fn summary(&self) -> String {
        if self.effective_effort.is_empty() || self.effective_effort == "none" {
            format!(
                "Thinking effort \"{}\" is not supported by {}; omitted thinking effort",
                self.requested_effort, self.model
            )
        } else {
            format!(
                "Thinking effort \"{}\" is not supported by {}; downgraded to \"{}\"",
                self.requested_effort, self.model, self.effective_effort
            )
        }
    }
}

/// Returns `true` when `err` is an upstream validation/rejection error caused
/// by `effort` not being supported by the remote model API.
#[must_use]
pub fn is_unsupported_effort_error(err: &ProviderError, effort: ReasoningEffort) -> bool {
    if effort == ReasoningEffort::Off {
        return false;
    }
    let message = match err {
        ProviderError::HttpStatus {
            status: 400 | 422,
            message,
            ..
        } => message.as_str(),
        ProviderError::Http(message) => {
            let lower = message.to_ascii_lowercase();
            if [
                "rate limit",
                "rate_limit",
                "too many requests",
                "overloaded",
                "unauthorized",
                "authentication",
                "invalid api key",
                "connection",
                "timed out",
                "timeout",
                "internal server error",
                "service unavailable",
            ]
            .iter()
            .any(|s| lower.contains(s))
            {
                return false;
            }
            message.as_str()
        }
        _ => return false,
    };

    let m = message.to_ascii_lowercase();
    if m.is_empty() {
        return false;
    }

    let explicit_field = [
        "reasoning_effort",
        "reasoning.effort",
        "reasoning effort",
        "output_config.effort",
        "thinking_level",
        "thinkinglevel",
        "thinking_config",
        "thinkingconfig",
        "thinking_budget",
        "thinkingbudget",
    ]
    .iter()
    .any(|k| m.contains(k));
    if explicit_field {
        return true;
    }

    // Exclude token / context-window validation failures that might contain words
    // like "max" or "thinking" in unrelated contexts.
    if [
        "context length",
        "context_length",
        "context window",
        "prompt is too long",
        "too many tokens",
        "maximum context",
        "max_tokens",
        "max_output_tokens",
        "max_completion_tokens",
    ]
    .iter()
    .any(|k| m.contains(k))
    {
        return false;
    }

    let label = effort.as_str();
    let mentions_label_quoted = [
        format!("'{label}'"),
        format!("\"{label}\""),
        format!("`{label}`"),
    ]
    .iter()
    .any(|q| m.contains(q));

    let rejection_signal = [
        "unsupported",
        "not supported",
        "does not support",
        "doesn't support",
        "invalid",
        "unknown",
        "unrecognized",
        "not permitted",
        "not allowed",
        "valid values",
        "supported values",
        "allowed values",
        "input should be",
        "must be one of",
        "expected one of",
        "should be one of",
        "literal_error",
    ]
    .iter()
    .any(|k| m.contains(k));

    if (contains_word(&m, "effort")
        || m.contains("output_config")
        || m.contains("thinking level")
        || m.contains("thinking mode"))
        && (rejection_signal || mentions_label_quoted)
    {
        return true;
    }

    // Some OpenAI / Responses in-stream errors omit `param` and only emit:
    // "Invalid value: 'max'. Supported values are: 'low', 'medium', and 'high'."
    if mentions_label_quoted && rejection_signal {
        let tier_hits = ["minimal", "low", "medium", "high", "xhigh", "max"]
            .iter()
            .filter(|&&tier| tier != label && contains_word(&m, tier))
            .count();
        if tier_hits >= 2 {
            return true;
        }
    }

    false
}

fn contains_word(haystack: &str, needle: &str) -> bool {
    let bytes = haystack.as_bytes();
    let n = needle.len();
    for (idx, _) in haystack.match_indices(needle) {
        let before_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let after_ok = idx + n == bytes.len() || !bytes[idx + n].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_formats_summary() {
        let session = SessionId::new();
        let fb = EffortFallback::new(
            "openai/deepseek-reasoner",
            "max",
            "high",
            "http status 400: Invalid\n  reasoning_effort 'max'",
        );
        let Event::Extension {
            bundle,
            kind,
            payload,
            ..
        } = fb.event(session)
        else {
            unreachable!()
        };
        let parsed = EffortFallback::parse(&bundle, &kind, &payload).unwrap();
        assert_eq!(parsed, fb);
        assert_eq!(
            parsed.summary(),
            "Thinking effort \"max\" is not supported by openai/deepseek-reasoner; downgraded to \"high\""
        );

        let omitted = EffortFallback::new("openai/custom", "low", "none", "unsupported");
        assert_eq!(
            omitted.summary(),
            "Thinking effort \"low\" is not supported by openai/custom; omitted thinking effort"
        );
        assert_eq!(EffortFallback::parse("other", &kind, &payload), None);
    }

    #[test]
    fn classifies_unsupported_effort_errors_across_all_providers() {
        let http400 = |msg: &str| ProviderError::HttpStatus {
            status: 400,
            message: msg.to_owned(),
            retry_after: None,
        };
        let http422 = |msg: &str| ProviderError::HttpStatus {
            status: 422,
            message: msg.to_owned(),
            retry_after: None,
        };

        // OpenAI Chat / Responses / Codex OAuth
        assert!(is_unsupported_effort_error(
            &http400(
                r#"{"error":{"message":"Invalid value: 'max'. Supported values are: 'low', 'medium', and 'high'.","param":"reasoning_effort","code":"invalid_value"}}"#
            ),
            ReasoningEffort::Max
        ));
        assert!(is_unsupported_effort_error(
            &ProviderError::Http(
                "invalid_value: Invalid value: 'max'. Supported values are: 'low', 'medium', and 'high'.".into()
            ),
            ReasoningEffort::Max
        ));
        assert!(is_unsupported_effort_error(
            &http400(
                "Unsupported value: 'reasoning.effort' does not support 'xhigh' with this model."
            ),
            ReasoningEffort::XHigh
        ));

        // DeepSeek / GLM / vLLM / FastAPI 422
        assert!(is_unsupported_effort_error(
            &http422(
                r#"{"detail":[{"type":"literal_error","loc":["body","reasoning_effort"],"msg":"Input should be 'low', 'medium' or 'high'"}]}"#
            ),
            ReasoningEffort::Max
        ));

        // Anthropic Messages & Claude Agent SDK
        assert!(is_unsupported_effort_error(
            &http400(
                "invalid_request_error: output_config.effort: Input should be 'low', 'medium' or 'high'"
            ),
            ReasoningEffort::Max
        ));
        assert!(is_unsupported_effort_error(
            &ProviderError::Http("Effort 'xhigh' is not supported for claude-sonnet-4-6".into()),
            ReasoningEffort::XHigh
        ));

        // Google Gemini 3+
        assert!(is_unsupported_effort_error(
            &http400(
                "Invalid value at 'generation_config.thinking_config.thinking_level', \"max\""
            ),
            ReasoningEffort::Max
        ));
        assert!(is_unsupported_effort_error(
            &http400("Thinking level MEDIUM is not supported for this model."),
            ReasoningEffort::Medium
        ));

        // Must NOT match unrelated 400s, auth, rate-limits, or context length errors
        assert!(!is_unsupported_effort_error(
            &http400("This model's maximum context length is 128000 tokens."),
            ReasoningEffort::Max
        ));
        assert!(!is_unsupported_effort_error(
            &http400("max_output_tokens must be <= 16384"),
            ReasoningEffort::Max
        ));
        assert!(!is_unsupported_effort_error(
            &http400("Invalid schema for function 'bash': unknown type"),
            ReasoningEffort::High
        ));
        assert!(!is_unsupported_effort_error(
            &ProviderError::HttpStatus {
                status: 429,
                message: "Rate limit reached for reasoning_effort".into(),
                retry_after: None,
            },
            ReasoningEffort::Max
        ));
        assert!(!is_unsupported_effort_error(
            &ProviderError::Transport("reasoning_effort connection reset".into()),
            ReasoningEffort::Max
        ));
    }
}
