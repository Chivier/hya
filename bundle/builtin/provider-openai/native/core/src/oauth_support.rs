//! Shared helpers for provider OAuth flows.

const MAX_OAUTH_ERROR_CODE_CHARS: usize = 64;
const MAX_OAUTH_ERROR_DETAIL_CHARS: usize = 160;
/// Sanitize a structured OAuth error code (`invalid_grant`, `access_denied`, …).
///
/// Non-code strings (whitespace, control chars, markup, overlong text) collapse
/// to `"unknown_error"` so arbitrary upstream payloads cannot masquerade as
/// structured codes.
#[must_use]
pub fn sanitize_error_code(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_OAUTH_ERROR_CODE_CHARS
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return "unknown_error".to_string();
    }
    trimmed.to_string()
}

/// Normalize and bound an upstream OAuth error description: strips control
/// characters, collapses whitespace, and caps length at
/// [`MAX_OAUTH_ERROR_DETAIL_CHARS`].
#[must_use]
pub fn sanitize_error_detail(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_space = true;
    let mut count = 0usize;
    let mut truncated = false;
    for ch in raw.chars() {
        let mapped = if ch.is_control() || ch.is_whitespace() {
            ' '
        } else {
            ch
        };
        if mapped == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if count >= MAX_OAUTH_ERROR_DETAIL_CHARS {
            truncated = true;
            break;
        }
        out.push(mapped);
        count += 1;
    }
    let trimmed = out.trim_end();
    if truncated {
        format!("{trimmed}...")
    } else {
        trimmed.to_string()
    }
}

/// Format a bounded, sanitized upstream OAuth HTTP error without reflecting raw
/// non-JSON response bodies verbatim.
#[must_use]
pub fn format_upstream_error(status: u16, body: &str) -> String {
    let Ok(json) = serde_json::from_str::<serde_json::Value>(body) else {
        return format!("HTTP {status}: non_json_response");
    };
    let code = json
        .pointer("/error/code")
        .and_then(|v| v.as_str())
        .or_else(|| json_str(&json, "error"))
        .map(sanitize_error_code)
        .unwrap_or_else(|| "unknown_error".to_string());
    let detail = json
        .pointer("/error/message")
        .and_then(|v| v.as_str())
        .or_else(|| json_str(&json, "error_description"))
        .map(sanitize_error_detail)
        .filter(|s| !s.is_empty());
    match detail {
        Some(detail) => format!("HTTP {status}: {code}: {detail}"),
        None => format!("HTTP {status}: {code}"),
    }
}

/// Borrow a nonempty string field from an upstream reply.
pub fn json_str<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(|v| v.as_str())
}

use hya_bus::{
    CallContext, CallError, Packet, conversion,
    dispatch::provider::oauth_host,
    status::{STATUS_DATA_LOSS, STATUS_INVALID_ARGUMENT, STATUS_PERMISSION_DENIED},
    wire::provider::{self as p, form_field, o_auth_step_response::Outcome},
};
use serde_json::Value;

/// A literal OAuth form field.
pub fn text(name: &str, value: &str) -> p::FormField {
    p::FormField {
        name: name.into(),
        value: Some(form_field::Value::Text(value.into())),
    }
}

/// A credential or authorization code the host resolves when sending a form.
pub fn secret(name: &str, token: u64) -> p::FormField {
    p::FormField {
        name: name.into(),
        value: Some(form_field::Value::SecretToken(token)),
    }
}

/// Public result of a host-owned OAuth HTTP call.
pub struct Post {
    /// Upstream status.
    pub status: u32,
    /// Metadata with secrets removed.
    pub body: Value,
    /// Host-scoped secret references.
    pub tokens: std::collections::BTreeMap<String, u64>,
}

impl Post {
    /// Require an HTTP success status.
    pub fn success(self) -> Result<Self, CallError> {
        if (200..300).contains(&self.status) {
            Ok(self)
        } else {
            Err(self.error())
        }
    }

    /// Render a bounded, structured upstream failure.
    pub fn error(&self) -> CallError {
        let code = if matches!(self.status, 400 | 401 | 403) {
            STATUS_PERMISSION_DENIED
        } else {
            STATUS_DATA_LOSS
        };
        CallError {
            code,
            message: format_upstream_error(self.status as u16, &self.body.to_string()),
            detail: Vec::new(),
        }
    }
}

/// Post one JSON body or form through the host's scoped OAuth transport.
pub async fn post(
    context: &CallContext<'_>,
    flow: u64,
    url: &str,
    form: Vec<p::FormField>,
    json: Option<Value>,
    secret_fields: &[&str],
) -> Result<Post, CallError> {
    let mut request = Packet::new(p::PostRequest {
        flow,
        url: url.into(),
        form,
        json: None,
        secret_response_fields: secret_fields.iter().map(|field| (*field).into()).collect(),
    });
    if let Some(body) = json {
        request.message.json = Some(conversion::json(&mut request, &body)?);
    }
    let reply = context.host().call(oauth_host::POST, request).await?;
    let body =
        conversion::decode_body(&reply, &reply.message.public_body)?.ok_or(STATUS_DATA_LOSS)?;
    Ok(Post {
        status: reply.message.status,
        body,
        tokens: reply.message.secret_tokens,
    })
}

/// Save token handles in host-owned storage and return the receipt.
pub async fn save(
    context: &CallContext<'_>,
    flow: u64,
    response: Post,
    fallback_refresh: Option<u64>,
    client_id: Option<String>,
) -> Result<Outcome, CallError> {
    let response = response.success()?;
    let access_token = response
        .tokens
        .get("access_token")
        .copied()
        .ok_or_else(|| missing("access_token"))?;
    let refresh_token = response
        .tokens
        .get("refresh_token")
        .copied()
        .or(fallback_refresh)
        .ok_or_else(|| missing("refresh_token"))?;
    let expires_in = response
        .body
        .get("expires_in")
        .and_then(Value::as_i64)
        .filter(|secs| *secs > 0)
        .ok_or_else(|| missing("expires_in"))?;
    let expires_at_millis = expires_in
        .checked_mul(1000)
        .and_then(|delta| hya_bus::now_millis().checked_add(delta))
        .ok_or(STATUS_INVALID_ARGUMENT)?;
    let account_id = json_str(&response.body, "account_id")
        .or_else(|| json_str(&response.body, "chatgpt_account_id"))
        .map(str::to_owned);
    let receipt = context
        .host()
        .call(
            oauth_host::SAVE_CREDENTIAL,
            Packet::new(p::SaveCredentialRequest {
                flow,
                access_token,
                refresh_token: Some(refresh_token),
                id_token: response.tokens.get("id_token").copied(),
                expires_at_millis: Some(expires_at_millis),
                account_id,
                client_id,
            }),
        )
        .await?;
    Ok(Outcome::Credential(receipt.message))
}

/// Malformed successful OAuth reply.
pub fn missing(field: &str) -> CallError {
    CallError {
        code: STATUS_DATA_LOSS,
        message: format!("OAuth response missing valid {field}"),
        detail: Vec::new(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn upstream_error_never_reflects_raw_non_json_and_bounds_descriptions() {
        assert_eq!(
            format_upstream_error(500, "<html>secret-body</html>"),
            "HTTP 500: non_json_response"
        );
        let body = serde_json::json!({"error": "forbidden", "error_description": "x".repeat(400)});
        let message = format_upstream_error(403, &body.to_string());
        assert!(message.starts_with("HTTP 403: forbidden: "));
        assert!(message.ends_with("..."));
        assert!(message.len() < 200);
    }

    #[tokio::test]
    async fn opaque_credential_requires_expiry_metadata() {
        let host = hya_bus::test_host::TestHost::new("provider");
        let result = save(
            &host.context(),
            22,
            Post {
                status: 200,
                body: serde_json::json!({}),
                tokens: [("access_token".into(), 29)].into(),
            },
            Some(27),
            None,
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("expires_in"));
    }
}
