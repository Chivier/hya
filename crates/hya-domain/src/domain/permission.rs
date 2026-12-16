//! Durable permission audit payloads for the native event log.

use serde::{Deserialize, Serialize};

use crate::domain::{ProjectId, SessionId, ToolCallId};

/// Source of permission authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionSource {
    /// User approval.
    User,
    /// Active permission mode.
    Mode,
    /// Configured permission rule.
    Rule,
}

/// Grant lifetime.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionGrantScope {
    /// One invocation.
    Call,
    /// One tool step.
    Step,
    /// One assistant turn.
    Turn,
    /// Issuing session.
    Session,
    /// Remembered rule.
    Always,
}

/// Permission decision recorded for an invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOutcome {
    /// Permitted.
    Allowed,
    /// Refused.
    Denied,
    /// Waiting on approval.
    Pending,
}

/// Why a grant left the active projection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionRevocation {
    /// Explicitly revoked.
    Revoked,
    /// Budget exhausted.
    Exhausted,
    /// Temporary grant expired.
    Expired,
}

pub_struct! {
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    PermissionGroup { key: String, pattern: String };

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    PermissionGrant {
        id: String, source: PermissionSource, scope: PermissionGrantScope,
        pattern: String, snapshot_generation: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")] budget: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")] binding: Option<PermissionGrantBinding>,
    };

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    PermissionGrantBinding {
        selector: serde_json::Value, roots: Vec<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")] project: Option<ProjectId>,
    };

    #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
    PermissionGrantRef { session: SessionId, id: String };

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    PermissionAttribution {
        start: usize, count: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")] stride: Option<usize>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] additional_runs: Vec<PermissionOrdinalRun>,
        #[serde(default, skip_serializing_if = "Option::is_none")] bitset_b64: Option<String>,
        outcome: PermissionOutcome,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] groups: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] rule_ids: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] grants: Vec<PermissionGrantRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")] source: Option<PermissionSource>,
        #[serde(default, skip_serializing_if = "Option::is_none")] generation: Option<u64>,
    };

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    PermissionOrdinalRun { start: usize, count: usize, stride: usize };

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    ToolAuthorization {
        snapshot_generation: u64, outcome: PermissionOutcome, source: PermissionSource,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] rule_ids: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] grants: Vec<PermissionGrantRef>,
    };

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    PermissionBatch {
        snapshot_generation: u64, step: u32, first_call: ToolCallId,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")] settled: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")] closes_step: bool,
        allowed_count: usize, denied_count: usize, pending_count: usize,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] denied_calls: Vec<ToolCallId>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] attribution: Vec<PermissionAttribution>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] groups: Vec<PermissionGroup>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] closed_groups: Vec<String>,
    };
}

impl PermissionAttribution {
    /// Whether this decision applies at a request ordinal.
    pub fn covers(&self, ordinal: usize) -> bool {
        if let Some(bitmap) = &self.bitset_b64 {
            use base64::Engine as _;
            return ordinal.checked_sub(self.start).is_some_and(|off| {
                base64::engine::general_purpose::STANDARD_NO_PAD
                    .decode(bitmap)
                    .ok()
                    .and_then(|b| b.get(off / 8).copied())
                    .is_some_and(|byte| byte & (1 << (off % 8)) != 0)
            });
        }
        let hit = |s: usize, c, k: usize| {
            ordinal
                .checked_sub(s)
                .is_some_and(|o| k != 0 && o % k == 0 && o / k < c)
        };
        hit(self.start, self.count, self.stride.unwrap_or(1))
            || self
                .additional_runs
                .iter()
                .any(|r| hit(r.start, r.count, r.stride))
    }
}
