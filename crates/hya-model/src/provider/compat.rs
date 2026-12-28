use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCost {
    pub input: f64,
    pub output: f64,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

impl ModelCost {
    /// Cost of normalized token usage in USD. Output already includes reasoning.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn usd_for(self, tokens: hya_domain::domain::TokenUsage) -> Option<f64> {
        let cost = (tokens.input as f64 / 1e6) * self.input
            + (tokens.output as f64 / 1e6) * self.output
            + (tokens.cache_read as f64 / 1e6) * self.cache_read.unwrap_or(self.input)
            + (tokens.cache_write as f64 / 1e6) * self.cache_write.unwrap_or(self.input);
        (cost.is_finite() && cost >= 0.0).then_some(cost)
    }

    /// Cost from untrusted prices: only finite, non-negative prices are kept,
    /// and there is no cost without valid input and output prices.
    pub fn checked(
        input: f64,
        output: f64,
        cache_read: Option<f64>,
        cache_write: Option<f64>,
    ) -> Option<Self> {
        let ok = |v: &f64| v.is_finite() && *v >= 0.0;
        (ok(&input) && ok(&output)).then(|| Self {
            input,
            output,
            cache_read: cache_read.filter(ok),
            cache_write: cache_write.filter(ok),
        })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningField {
    ReasoningContent,
    Reasoning,
    None,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MaxTokensField {
    MaxTokens,
    MaxCompletionTokens,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelCompat {
    pub reasoning_field: Option<ReasoningField>,
    pub require_reasoning_replay: Option<bool>,
    /// Send an explicit thinking switch for Chat endpoints that default to thinking.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disable_thinking_on_off: Option<bool>,
    pub max_tokens_field: Option<MaxTokensField>,
    pub supports_stream_options: Option<bool>,
    pub supports_developer_role: Option<bool>,
    pub headers: BTreeMap<String, String>,
}

impl ModelCompat {
    pub fn overlay(&mut self, h: &Self) {
        self.reasoning_field = h.reasoning_field.or(self.reasoning_field);
        self.require_reasoning_replay =
            h.require_reasoning_replay.or(self.require_reasoning_replay);
        self.disable_thinking_on_off = h.disable_thinking_on_off.or(self.disable_thinking_on_off);
        self.max_tokens_field = h.max_tokens_field.or(self.max_tokens_field);
        self.supports_stream_options = h.supports_stream_options.or(self.supports_stream_options);
        self.supports_developer_role = h.supports_developer_role.or(self.supports_developer_role);
        self.headers.extend(h.headers.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::ModelCompat;

    #[test]
    fn thinking_switch_is_optional_and_model_overrides_provider() -> serde_json::Result<()> {
        let mut compat = ModelCompat::default();
        assert!(
            serde_json::to_value(&compat)?
                .get("disable_thinking_on_off")
                .is_none()
        );
        compat.overlay(&ModelCompat {
            disable_thinking_on_off: Some(true),
            ..Default::default()
        });
        compat.overlay(&ModelCompat::default());
        assert_eq!(compat.disable_thinking_on_off, Some(true));
        compat.overlay(&ModelCompat {
            disable_thinking_on_off: Some(false),
            ..Default::default()
        });
        assert_eq!(compat.disable_thinking_on_off, Some(false));
        Ok(())
    }
}
