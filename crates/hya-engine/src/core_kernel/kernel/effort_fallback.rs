//! A reasoning effort downgrade recorded when the requested effort is not
//! supported by the model or rejected by the provider, and the rules every
//! caller shares: which effort to send, when a rejection steps down, and what
//! a session has already learned about a model.
use crate::provider::{
    ModelCatalogSource, ModelRouting, ProviderError, ProviderModel, ReasoningEffort,
};
use hya_domain::domain::{Event, ModelRef, Projection, SessionId};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// `Event::Extension` bundle of events the engine emits itself.
pub const BUNDLE: &str = "hya/engine";
/// `Event::Extension` kind of a reasoning effort fallback notice.
pub const KIND: &str = "effort_fallback";
/// Reason recorded when the model's advertised efforts exclude the request.
pub const NOT_ADVERTISED: &str = "unsupported by model capabilities";
/// Reason recorded when the model's catalog row says it does not reason.
const NO_REASONING: &str = "model does not support thinking effort";
const MAX_REASON_CHARS: usize = 300;

/// Split a model reference into its base and the effort its `#suffix` names.
#[must_use]
pub fn split_effort(model: &ModelRef) -> (&str, Option<ReasoningEffort>) {
    match model.as_str().rsplit_once('#') {
        Some((base, suffix)) => (base, ReasoningEffort::parse(suffix)),
        None => (model.as_str(), None),
    }
}

/// `base` with `effort` as its `#suffix`.
#[must_use]
pub fn with_effort(base: &str, effort: ReasoningEffort) -> ModelRef {
    ModelRef::new(format!("{base}#{}", effort.as_str()))
}

/// Payload of a `hya/engine` `effort_fallback` extension event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffortFallback {
    /// Model reference (without `#effort` suffix) that rejected or lacked the effort.
    pub model: String,
    /// Canonical effort requested by the user or session configuration.
    pub requested_effort: String,
    /// Downgraded effort along [`ReasoningEffort::fallback_next`]
    /// (`"none"` when no effort in the fallback chain is supported, so none is
    /// sent and the provider's default applies).
    pub effective_effort: String,
    /// Diagnostic reason from capabilities or the remote provider response.
    pub reason: String,
}

impl EffortFallback {
    /// Record an effort fallback from `requested` to `effective` on `model`.
    #[must_use]
    pub fn new(
        model: impl Into<String>,
        requested: ReasoningEffort,
        effective: Option<ReasoningEffort>,
        reason: &str,
    ) -> Self {
        let trimmed = reason.split_whitespace().collect::<Vec<_>>().join(" ");
        let reason = match trimmed.char_indices().nth(MAX_REASON_CHARS) {
            Some((end, _)) => format!("{}…", &trimmed[..end]),
            None => trimmed,
        };
        Self {
            model: model.into(),
            requested_effort: requested.as_str().into(),
            effective_effort: effective.map_or("none", ReasoningEffort::as_str).into(),
            reason,
        }
    }

    /// The downgrade a catalog row calls for when `requested` is selected for
    /// `model`, or `None` when the row accepts it or does not say.
    #[must_use]
    pub fn for_row(row: &ProviderModel, model: &str, requested: ReasoningEffort) -> Option<Self> {
        if requested == ReasoningEffort::Off || row.source == ModelCatalogSource::Offline {
            return None;
        }
        if row.reasoning == Some(false) {
            return Some(Self::new(model, requested, None, NO_REASONING));
        }
        if row.reasoning_variants.is_empty() {
            return None;
        }
        let effective = requested.fallback_for(|e| {
            row.reasoning_variants
                .iter()
                .any(|v| ReasoningEffort::parse(v) == Some(e))
        });
        (effective != Some(requested))
            .then(|| Self::new(model, requested, effective, NOT_ADVERTISED))
    }

    /// The effort that is sent, or `None` when it is omitted.
    #[must_use]
    pub fn effective(&self) -> Option<ReasoningEffort> {
        ReasoningEffort::parse(&self.effective_effort).filter(|e| *e != ReasoningEffort::Off)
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
        let outcome = match self.effective() {
            Some(e) => format!("downgraded to \"{}\"", e.as_str()),
            None => "omitted thinking effort".into(),
        };
        format!(
            "Thinking effort \"{}\" is not supported by {}; {outcome}",
            self.requested_effort, self.model
        )
    }
}

/// Efforts of each model with the effort sent instead, one chain step or more
/// down.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Steps(BTreeMap<String, BTreeMap<ReasoningEffort, Option<ReasoningEffort>>>);

impl Steps {
    fn record(
        &mut self,
        model: &str,
        requested: ReasoningEffort,
        effective: Option<ReasoningEffort>,
    ) {
        // Only steps along the chain may be stored, or `resolve` could cycle.
        if effective.is_some_and(|to| !requested.fallback_chain().any(|e| e == to)) {
            return;
        }
        let steps = self.0.entry(model.to_owned()).or_default();
        for e in requested.fallback_chain() {
            if Some(e) == effective {
                // The newest evidence is that this one works.
                steps.remove(&e);
                break;
            }
            steps.insert(e, effective);
        }
    }

    fn resolve(&self, model: &str, requested: ReasoningEffort) -> Option<ReasoningEffort> {
        let mut effort = requested;
        while let Some(next) = self.0.get(model).and_then(|steps| steps.get(&effort)) {
            effort = (*next)?;
        }
        Some(effort)
    }

    fn forget(&mut self, model: &str, effort: ReasoningEffort) {
        if let Some(steps) = self.0.get_mut(model) {
            steps.remove(&effort);
        }
    }
}

/// What a session has learned about the efforts of its models, folded from its
/// own `effort_fallback` events.
///
/// An effort that no selector can be rewritten for (a configured agent model, a
/// preference, a fallback model) is rejected and announced only once.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EffortLimits {
    /// Efforts a provider or codec refused. Only these limit what is sent: the
    /// catalog can change, so its current efforts are read for every request.
    refused: Steps,
    /// Every downgrade the session was warned about, whatever its reason.
    announced: Steps,
}

impl EffortLimits {
    /// The limits recorded in a session's log.
    #[must_use]
    pub fn of(projection: &Projection) -> Self {
        let mut limits = Self::default();
        let entries = projection.extensions.get(BUNDLE).and_then(Value::as_array);
        for entry in entries.into_iter().flatten() {
            let kind = entry["kind"].as_str().unwrap_or_default();
            if let Some(fb) = EffortFallback::parse(BUNDLE, kind, &entry["payload"]) {
                limits.announce(&fb);
            }
        }
        limits
    }

    /// Note that the session was warned about `fallback`.
    pub fn announce(&mut self, fallback: &EffortFallback) {
        let Some(requested) = ReasoningEffort::parse(&fallback.requested_effort) else {
            return;
        };
        let (model, effective) = (&fallback.model, fallback.effective());
        self.announced.record(model, requested, effective);
        if ![NOT_ADVERTISED, NO_REASONING].contains(&fallback.reason.as_str()) {
            self.refused.record(model, requested, effective);
        }
    }

    fn allows(&self, router: &dyn ModelRouting, model: &ModelRef, effort: ReasoningEffort) -> bool {
        router.supports_reasoning_effort(model, effort) != Some(false)
            && self.refused.resolve(split_effort(model).0, effort) == Some(effort)
    }

    /// The effort to send to `model`: the one its rejections and its advertised
    /// efforts allow for `requested`, or `None` to omit it.
    #[must_use]
    pub fn to_send(
        &self,
        router: &dyn ModelRouting,
        model: &ModelRef,
        requested: Option<ReasoningEffort>,
    ) -> Option<ReasoningEffort> {
        self.refused
            .resolve(split_effort(model).0, requested?)?
            .fallback_for(|e| self.allows(router, model, e))
    }

    /// Learn from `err` that `model` rejected `sent`. Returns whether
    /// [`Self::to_send`] now gives a lower effort worth a new request: false
    /// when `err` is not about the level or the chain is exhausted. Each
    /// rejection moves strictly along the finite chain, so retries are bounded.
    /// A refused `none` is omitted: it never becomes an active effort. So is an
    /// effort whose whole chain the codec refuses to encode: the model takes no
    /// level, as when its catalog row lists none.
    pub fn rejected(
        &mut self,
        router: &dyn ModelRouting,
        model: &ModelRef,
        sent: Option<ReasoningEffort>,
        err: &ProviderError,
    ) -> bool {
        let Some(sent) = sent.filter(|e| is_unsupported_effort_error(err, *e)) else {
            return false;
        };
        let next = sent
            .fallback_next()
            .and_then(|e| e.fallback_for(|e| self.allows(router, model, e)));
        let retry = next.is_some()
            || sent == ReasoningEffort::Off
            || matches!(err, ProviderError::Incompatible(_));
        if retry {
            self.refused.record(split_effort(model).0, sent, next);
        }
        retry
    }

    /// The warning due when `model` got `sent` in place of `requested`, or
    /// `None` when there is nothing new to tell. `rejection` is the error that
    /// refused a higher effort for this request, if any.
    #[must_use]
    pub fn downgrade(
        &self,
        model: &ModelRef,
        requested: ReasoningEffort,
        sent: Option<ReasoningEffort>,
        rejection: Option<&str>,
    ) -> Option<EffortFallback> {
        let base = split_effort(model).0;
        // A rejection is always news: a known one would not have been sent.
        let known = rejection.is_none() && self.announced.resolve(base, requested) == sent;
        (sent != Some(requested) && !known).then(|| {
            EffortFallback::new(base, requested, sent, rejection.unwrap_or(NOT_ADVERTISED))
        })
    }

    /// The user picked `effort` for `model`: try it again, and warn again if it
    /// still steps down. A pick with no lower level stays in the selector, so
    /// it is met on every request: its refusal and one warning are kept.
    pub fn pick(&mut self, model: &str, effort: ReasoningEffort) {
        if self.announced.resolve(model, effort).is_some() {
            self.refused.forget(model, effort);
            self.announced.forget(model, effort);
        }
    }

    /// Whether the session was told that `requested` ends up as `effective`.
    #[must_use]
    pub fn replaces(
        &self,
        model: &str,
        requested: ReasoningEffort,
        effective: ReasoningEffort,
    ) -> bool {
        self.announced.resolve(model, requested) == Some(effective)
    }

    /// Efforts announced to end up as `effective` on `model`, highest first.
    pub fn replaced_by(
        &self,
        model: &str,
        effective: Option<ReasoningEffort>,
    ) -> impl Iterator<Item = ReasoningEffort> {
        self.announced
            .0
            .get(model)
            .into_iter()
            .flat_map(|steps| steps.keys().rev().copied())
            .filter(move |e| self.announced.resolve(model, *e) == effective)
    }
}

/// Whether `err` says the model does not accept the level `effort`. A refusal
/// of the effort parameter itself is not one: no other level would pass.
#[must_use]
pub fn is_unsupported_effort_error(err: &ProviderError, effort: ReasoningEffort) -> bool {
    let message = match err {
        ProviderError::HttpStatus {
            status: 400 | 422,
            message,
            ..
        }
        // A codec that cannot encode the level refuses it before sending.
        | ProviderError::Incompatible(message) => message.to_ascii_lowercase(),
        ProviderError::Http(message) => {
            let m = message.to_ascii_lowercase();
            if contains_any(
                &m,
                &[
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
                ],
            ) {
                return false;
            }
            m
        }
        _ => return false,
    };
    let m = message.as_str();
    let label = effort.as_str();
    let levels = [
        "minimal",
        "low",
        "medium",
        "high",
        "xhigh",
        "max",
        "ultra",
        "persistent",
    ];
    let lists_levels = levels
        .iter()
        .filter(|&&tier| tier != label && contains_word(m, tier))
        .count()
        >= 2;
    if !lists_levels
        && contains_any(
            m,
            &[
                "unsupported parameter",
                "unsupported_parameter",
                "unknown parameter",
                "unknown_parameter",
                "unrecognized request argument",
                "unknown field",
                "unknown name",
                "extra inputs are not permitted",
                "extra_forbidden",
            ],
        )
    {
        return false;
    }

    // Effort levels map to token budgets on older models. A lower level sends
    // a smaller budget, so only a refused amount counts.
    if contains_any(m, &["thinking_budget", "thinkingbudget", "thinking budget"])
        && contains_any(
            m,
            &[
                "out of range",
                "between",
                "integers from",
                "supported values",
            ],
        )
    {
        return true;
    }

    let rejects = contains_any(
        m,
        &[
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
        ],
    );
    if !rejects {
        return false;
    }
    let about_effort = contains_word(m, "effort")
        || contains_any(
            m,
            &[
                "reasoning_effort",
                "output_config",
                "thinking_level",
                "thinkinglevel",
                "thinking_config",
                "thinkingconfig",
                "thinking level",
                "thinking mode",
            ],
        );
    if about_effort {
        return lists_levels
            || contains_word(m, label)
            // The name Google gives the level in its API enum.
            || contains_word(m, &format!("thinking_level_{label}"))
            || contains_any(
                m,
                &[
                    "invalid value",
                    "invalid_value",
                    "unsupported value",
                    "unsupported_value",
                ],
            );
    }
    // Some OpenAI Responses in-stream errors omit the parameter and only say
    // "Invalid value: 'max'. Supported values are: 'low', 'medium', and 'high'."
    let quoted = ['\'', '"', '`']
        .iter()
        .any(|q| m.contains(&format!("{q}{label}{q}")));
    quoted && lists_levels
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

/// Match a whole word. `-` and `_` join words, so neither the parameter
/// `max_tokens` nor a model named `codex-max` mentions the level `max`.
fn contains_word(haystack: &str, needle: &str) -> bool {
    let joins = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_');
    let bytes = haystack.as_bytes();
    haystack.match_indices(needle).any(|(start, _)| {
        let end = start + needle.len();
        (start == 0 || !joins(bytes[start - 1])) && (end == bytes.len() || !joins(bytes[end]))
    })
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
            ReasoningEffort::Max,
            Some(ReasoningEffort::High),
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

        let omitted =
            EffortFallback::new("openai/custom", ReasoningEffort::Low, None, "unsupported");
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
        for (name, effort) in [
            ("XHIGH", ReasoningEffort::XHigh),
            ("MINIMAL", ReasoningEffort::Minimal),
            ("MAX", ReasoningEffort::Max),
        ] {
            let refusal = http400(&format!(
                "Thinking level is unsupported: THINKING_LEVEL_{name}"
            ));
            assert!(is_unsupported_effort_error(&refusal, effort), "{name}");
            assert!(!is_unsupported_effort_error(
                &refusal,
                ReasoningEffort::High
            ));
        }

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

    #[test]
    fn a_refused_parameter_is_not_an_unsupported_level() {
        use ReasoningEffort::{Max, XHigh};
        let http400 = |msg: &str| ProviderError::HttpStatus {
            status: 400,
            message: msg.to_owned(),
            retry_after: None,
        };
        for refusal in [
            "Unsupported parameter: 'reasoning_effort' is not supported with this model.",
            r#"{"error":{"message":"Unknown parameter: 'reasoning.effort'.","code":"unknown_parameter"}}"#,
            "reasoning_effort is not supported for gpt-5.1-codex-max",
            "Function tools with reasoning_effort are not supported in /v1/chat/completions",
            "output_config.effort: Extra inputs are not permitted",
            "thinking_budget and thinking_level are not supported together",
            "reasoning_effort is not supported together with max_tokens",
        ] {
            assert!(
                !is_unsupported_effort_error(&http400(refusal), Max),
                "{refusal}"
            );
        }
        assert!(is_unsupported_effort_error(
            &http400(
                "thinking_budget is out of range; supported values are integers from 1 to 24576"
            ),
            Max
        ));
        // A codec's local refusal counts, but not its other incompatibilities.
        for (effort, refusal) in [
            (
                ReasoningEffort::Ultra,
                "OpenAI Chat Completions does not support `ultra` reasoning effort; use Sign in with ChatGPT (`openai-chatgpt`) with a compatible model",
            ),
            (
                ReasoningEffort::Persistent,
                "Grok model `grok-4.5` does not support `persistent` reasoning effort (supported: low, medium, high)",
            ),
            (
                ReasoningEffort::Off,
                "ChatGPT model `gpt-6.3-astra` does not support `none` reasoning effort (supported: low, medium, high)",
            ),
            (
                Max,
                "Anthropic model `claude-3-5-haiku` does not support `max` reasoning effort",
            ),
        ] {
            let refusal = ProviderError::Incompatible(refusal.into());
            assert!(is_unsupported_effort_error(&refusal, effort), "{refusal}");
        }
        assert!(is_unsupported_effort_error(
            &ProviderError::Incompatible(
                "OpenAI model `o3` does not support `xhigh` reasoning effort (supported: low, medium, high)".into()
            ),
            XHigh
        ));
        assert!(!is_unsupported_effort_error(
            &ProviderError::Incompatible(
                "final request for pa/a#max exceeds context window: estimated 9 input tokens + 1 output tokens > 5 tokens after context reduction".into()
            ),
            Max
        ));
    }

    #[test]
    fn limits_resolve_per_model_and_always_descend() {
        use ReasoningEffort::{High, Low, Max, Medium, Minimal, Off, XHigh};
        let mut limits = Steps::default();
        limits.record("a", Max, Some(XHigh));
        limits.record("a", XHigh, Some(High));
        assert_eq!(limits.resolve("a", Max), Some(High));
        assert_eq!(limits.resolve("a", Medium), Some(Medium));
        assert_eq!(limits.resolve("a", Off), Some(Off));
        assert_eq!(limits.resolve("b", Max), Some(Max));
        let session = EffortLimits {
            announced: limits.clone(),
            ..EffortLimits::default()
        };
        assert_eq!(
            session.replaced_by("a", Some(High)).collect::<Vec<_>>(),
            [Max, XHigh]
        );

        // A user picked `max` again: only that one is tried again.
        limits.forget("a", Max);
        assert_eq!(limits.resolve("a", Max), Some(Max));
        assert_eq!(limits.resolve("a", XHigh), Some(High));

        limits.record("a", Minimal, Some(Low));
        limits.record("a", Low, None);
        assert_eq!(limits.resolve("a", Minimal), None);
        // An event that climbs is ignored, so resolving cannot loop.
        limits.record("a", Low, Some(High));
        assert_eq!(limits.resolve("a", Low), None);
    }
}
