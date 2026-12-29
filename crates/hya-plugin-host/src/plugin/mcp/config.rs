//! Configuration, exposure rules and reported status are independent of the MCP client.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(super) fn valid_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
#[must_use]
pub fn valid_server_name(name: &str) -> bool {
    valid_token(name) && !name.contains("__")
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub url: Option<String>,
    /// Sent with every request to `url`. The host resolves references first.
    #[serde(default)]
    pub headers: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub transport: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub exposure: Option<McpExposure>,
    #[serde(default)]
    pub tool_exposure: Option<BTreeMap<String, McpExposure>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpExposure {
    Direct,
    #[default]
    Code,
    Hidden,
}

impl McpServerConfig {
    #[must_use]
    pub fn exposure_of(&self, tool: &str) -> McpExposure {
        let map = self.tool_exposure.as_ref();
        map.and_then(|m| m.get(tool))
            .or_else(|| {
                map.into_iter()
                    .flatten()
                    .filter(|(p, _)| p.contains('*') && matches_glob(p, tool))
                    .max_by_key(|(p, _)| p.len())
                    .map(|(_, e)| e)
            })
            .copied()
            .or(self.exposure)
            .unwrap_or_default()
    }
}

fn matches_glob(pattern: &str, name: &str) -> bool {
    let mut parts = pattern.split('*');
    let Some(mut rest) = name.strip_prefix(parts.next().unwrap_or_default()) else {
        return false;
    };
    let tail: Vec<_> = parts.collect();
    let Some((last, mid)) = tail.split_last() else {
        return rest.is_empty();
    };
    for part in mid {
        let Some(at) = rest.find(part) else {
            return false;
        };
        rest = &rest[at + part.len()..];
    }
    rest.ends_with(last)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum McpStatus {
    Connecting,
    Connected,
    Disabled,
    Failed { error: String },
    NeedsAuth,
    NeedsClientRegistration { error: String },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tool_exposure_prefers_exact_names_then_longer_patterns() -> Result<(), serde_json::Error> {
        let config: McpServerConfig = serde_json::from_value(json!({
            "exposure": "direct",
            "tool_exposure": {
                "get_*": "hidden",
                "get_issue*": "code",
                "get_issue": "direct",
                "*_pr": "hidden",
            },
        }))?;
        for (tool, exposure) in [
            ("get_issue", McpExposure::Direct),
            ("get_issues", McpExposure::Code),
            ("get_user", McpExposure::Hidden),
            ("merge_pr", McpExposure::Hidden),
            ("search", McpExposure::Direct),
        ] {
            assert_eq!(config.exposure_of(tool), exposure, "{tool}");
        }
        assert_eq!(
            McpServerConfig::default().exposure_of("search"),
            McpExposure::Code
        );
        assert!(
            matches_glob("a*b*c", "a-b-b-c")
                && !matches_glob("a*b*c", "a-c")
                && matches_glob("*", "")
        );
        Ok(())
    }
}
