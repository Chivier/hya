//! Team budgets and the host-native depth-tiered stream policy.

use crate::runtime_types::HostError;
use hya_bus::wire::host::{ConfigureRequest, StreamTier};
use hya_bus::{CallContext, CallError};

/// Hardcoded subagent recursion depth limit (ADR-0015): root -> child -> grandchild.
pub const MAX_SUBAGENT_DEPTH: u32 = 2;

/// Default concurrent provider stream cap for depth-0 (foreground root)
/// sessions when the host has no explicit `[admission].streams` override.
/// Aligned with `hya-backend`'s `StreamGovernorPolicy::default()`.
pub const DEFAULT_DEPTH0_STREAMS: u32 = 64;

/// CPU-scaled stream capacities for depth tiers `0`, `1`, and `2+`.
///
/// Depth 0 (foreground root sessions) defaults to [`DEFAULT_DEPTH0_STREAMS`]
/// (`64`), while depth-1 (`(cpus * 8).clamp(16, 256)`) and depth-2+
/// (`(cpus * 6).clamp(12, 128)`) subagent tiers match physical CPU capacity
/// so 200+ concurrent subagents queue cleanly without saturating low-core hosts.
/// Any explicit host `[admission].streams` override takes precedence.
#[must_use]
pub fn stream_tier_capacities() -> [u32; 3] {
    let cpus = std::thread::available_parallelism()
        .map(|count| count.get() as u32)
        .unwrap_or(2);
    [
        DEFAULT_DEPTH0_STREAMS,
        cpus.saturating_mul(8).clamp(16, 256),
        cpus.saturating_mul(6).clamp(12, 128),
    ]
}

/// Configure isolated host pools so recursive depth-1 and depth-2 turns
/// cannot exhaust each other's stream capacity. The host applies its own
/// configured capacities when an override is present.
pub async fn configure_streams(host: &CallContext<'_>) -> Result<(), CallError> {
    let capacities = stream_tier_capacities();
    let tiers = capacities
        .into_iter()
        .enumerate()
        .map(|(depth, capacity)| StreamTier {
            min_depth: depth as u32,
            max_depth: (depth < 2).then_some(depth as u32),
            capacity,
            reserved: capacity,
        })
        .collect();
    host.host()
        .configure_stream_governor(ConfigureRequest {
            tiers,
            total_capacity: capacities.into_iter().sum(),
        })
        .await
}

/// Configurable caps for nested/parallel subagent execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubagentLimits {
    /// Maximum live members per team root (including parked workflow actors).
    pub per_run_budget: u64,
    /// Maximum resident turns per team root.
    pub per_team_turn_budget: u64,
    /// Maximum `MailSent` events per team root.
    pub per_team_message_budget: u64,
}

impl Default for SubagentLimits {
    fn default() -> Self {
        Self {
            per_run_budget: 1024,
            per_team_turn_budget: 1024,
            per_team_message_budget: 1024,
        }
    }
}

/// File shape of the `subagents` block; an omitted field keeps the default.
#[derive(Debug, Default, serde::Deserialize)]
struct LimitsFile {
    per_run_budget: Option<u64>,
    per_team_turn_budget: Option<u64>,
    per_team_message_budget: Option<u64>,
}

/// Limits from the bundle config (`subagents` section or top level), then
/// the `HYA_SUBAGENT_*` overrides read through `env` (env wins; an
/// unparseable value keeps the configured one).
///
/// # Errors
/// [`HostError::InvalidInput`] when a configured limit is not a
/// non-negative integer.
pub fn limits_from(
    config: &serde_json::Value,
    env: impl Fn(&str) -> Option<String>,
) -> Result<SubagentLimits, HostError> {
    let section = config.get("subagents").unwrap_or(config);
    let file: LimitsFile = if section.is_null() {
        LimitsFile::default()
    } else {
        serde_json::from_value(section.clone()).map_err(|error| {
            HostError::InvalidInput(format!("hya/multi-agent `subagents` config: {error}"))
        })?
    };
    let override_with = |name: &str| env(name).and_then(|value| value.trim().parse::<u64>().ok());
    let defaults = SubagentLimits::default();
    let mut limits = SubagentLimits {
        per_run_budget: file.per_run_budget.unwrap_or(defaults.per_run_budget),
        per_team_turn_budget: file
            .per_team_turn_budget
            .unwrap_or(defaults.per_team_turn_budget),
        per_team_message_budget: file
            .per_team_message_budget
            .unwrap_or(defaults.per_team_message_budget),
    };
    if let Some(value) = override_with("HYA_SUBAGENT_BUDGET") {
        limits.per_run_budget = value;
    }
    if let Some(value) = override_with("HYA_SUBAGENT_TURN_BUDGET") {
        limits.per_team_turn_budget = value;
    }
    if let Some(value) = override_with("HYA_SUBAGENT_MESSAGE_BUDGET") {
        limits.per_team_message_budget = value;
    }
    Ok(limits)
}

#[cfg(test)]
mod limit_tests {
    #![allow(clippy::unwrap_used)]

    #[test]
    fn config_sets_limits_and_env_overrides_win() {
        let config =
            serde_json::json!({ "subagents": { "per_run_budget": 7, "per_team_turn_budget": 9 } });
        let env = |name: &str| match name {
            "HYA_SUBAGENT_TURN_BUDGET" => Some("3".to_owned()),
            "HYA_SUBAGENT_MESSAGE_BUDGET" => Some("not a number".to_owned()),
            _ => None,
        };
        let limits = super::limits_from(&config, env).unwrap();
        assert_eq!(limits.per_run_budget, 7);
        assert_eq!(limits.per_team_turn_budget, 3);
        assert_eq!(
            limits.per_team_message_budget,
            super::SubagentLimits::default().per_team_message_budget
        );
    }

    #[test]
    fn a_malformed_limit_is_refused() {
        for config in [
            serde_json::json!({ "subagents": { "per_run_budget": -1 } }),
            serde_json::json!({ "subagents": { "per_team_turn_budget": "many" } }),
        ] {
            let error = super::limits_from(&config, |_| None).unwrap_err();
            assert!(
                matches!(&error, super::HostError::InvalidInput(message) if message.contains("subagents")),
                "{error:?}"
            );
        }
        assert_eq!(
            super::limits_from(&serde_json::Value::Null, |_| None).unwrap(),
            super::SubagentLimits::default()
        );
    }
}
