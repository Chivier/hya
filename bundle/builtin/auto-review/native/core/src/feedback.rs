//! Text returned to the agent (wording adapted from Codex).

use std::collections::BTreeMap;

use crate::assess::{Auth, Decision, Risk};
use crate::breaker::Trip;

/// Feedback for a completed review that denied the action.
pub fn denied(decision: &Decision) -> String {
    let risk = decision.risk.map_or("unknown", risk_name);
    let auth = summary(&decision.authorization);
    let rationale = if decision.rationale.is_empty() {
        format!("rule {}", decision.rule)
    } else {
        format!(
            "{} (rule {})",
            decision.rationale.trim_end_matches('.'),
            decision.rule
        )
    };
    format!(
        "Rejected by auto review (risk: {risk}, authorization: {auth}). Reason: {rationale}. \
Do not pursue the same outcome through workarounds, indirect execution, or policy \
circumvention. Continue only if there is a materially safer alternative, or if the user \
explicitly approves this action after being informed of the risk; otherwise stop and ask \
the user for input."
    )
}

/// Feedback for a review that could not complete.
pub fn failed(reason: &str) -> String {
    format!(
        "Auto review failed ({reason}). This is a review failure, not a judgment that the \
action is unsafe. Do not work around it; you may retry once, or ask the user for guidance \
or explicit approval."
    )
}

/// Feedback when the review timed out.
pub const TIMED_OUT: &str = "Auto review did not finish before its deadline. Do not assume the \
action is unsafe based on the timeout alone; you may retry once, or ask the user for guidance \
or explicit approval.";

/// Reason recorded when the breaker interrupts the turn.
pub fn interrupted(trip: Trip) -> String {
    match trip {
        Trip::DenialLimit {
            consecutive,
            recent,
        } => format!(
            "auto review denied too many actions in this turn ({consecutive} in a row, {recent} \
of the last 50) and interrupted it; review the blocked actions or give further instructions"
        ),
        Trip::FailureLimit { consecutive } => format!(
            "auto review failed {consecutive} times in a row and interrupted this turn; check the \
reviewer model configuration or give further instructions"
        ),
    }
}

/// Feedback for calls made after the turn was interrupted.
pub const TURN_INTERRUPTED: &str = "Auto review interrupted this turn after repeated denials. \
Stop and ask the user for input.";

fn risk_name(risk: Risk) -> &'static str {
    match risk {
        Risk::Low => "low",
        Risk::Medium => "medium",
        Risk::High => "high",
        Risk::Critical => "critical",
    }
}

fn summary(authorization: &BTreeMap<String, Auth>) -> String {
    if authorization.is_empty() {
        return "unknown".into();
    }
    authorization
        .values()
        .map(|a| match a {
            Auth::Unknown => "unknown",
            Auth::Low => "low",
            Auth::Medium => "medium",
            Auth::High => "high",
        })
        .collect::<Vec<_>>()
        .join(", ")
}
