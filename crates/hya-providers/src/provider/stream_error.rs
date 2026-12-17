use crate::provider::ProviderError;
use serde_json::Value;
use std::time::Duration;

#[must_use]
pub fn classify_error_frame(error: &Value, frame: &Value, fallback: &str) -> ProviderError {
    let msg = error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| error.as_str())
        .or_else(|| frame.get("message").and_then(Value::as_str))
        .unwrap_or(fallback);
    let status_of = |l: &str| {
        Some(match l.to_ascii_lowercase().as_str() {
            "rate_limit_error"
            | "rate_limit_exceeded"
            | "rate_limited"
            | "too_many_requests"
            | "resource_exhausted" => 429,
            "overloaded_error" | "overloaded" => 529,
            "service_unavailable" | "unavailable" => 503,
            "api_error"
            | "server_error"
            | "internal_error"
            | "internal_server_error"
            | "internal" => 500,
            "timeout_error" | "timeout" | "deadline_exceeded" | "gateway_timeout" => 504,
            "invalid_request_error"
            | "invalid_request"
            | "invalid_argument"
            | "bad_request"
            | "failed_precondition" => 400,
            "authentication_error" | "unauthenticated" | "invalid_api_key" => 401,
            "permission_error" | "permission_denied" => 403,
            "not_found_error" | "not_found" | "model_not_found" => 404,
            "request_too_large" => 413,
            _ => return None,
        })
    };
    let found = ["type", "code", "status"]
        .into_iter()
        .filter_map(|k| error.get(k).and_then(Value::as_str))
        .find_map(|l| status_of(l).map(|s| (Some(l), s)))
        .or_else(|| {
            ["code", "status"]
                .into_iter()
                .filter_map(|k| {
                    error
                        .get(k)
                        .and_then(Value::as_u64)
                        .and_then(|c| u16::try_from(c).ok())
                })
                .find(|c| (400..=599).contains(c))
                .map(|s| (None, s))
        });
    let Some((label, status)) = found else {
        return ProviderError::Http(msg.into());
    };
    let ra = |v: &Value| {
        let h = v.get("retry_after")?;
        let s = h.as_f64().or_else(|| h.as_str()?.trim().parse().ok())?;
        (s.is_finite() && s >= 0.0).then(|| Duration::from_secs_f64(s.min(30.0)))
    };
    let full = match label {
        Some(l) => format!("in-stream error ({l}): {msg}"),
        None => format!("in-stream error: {msg}"),
    };
    ProviderError::HttpStatus {
        status,
        message: full.chars().take(500).collect(),
        retry_after: ra(error).or_else(|| ra(frame)),
    }
}
