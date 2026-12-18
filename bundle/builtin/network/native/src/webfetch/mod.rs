mod html;

use std::sync::Arc;
use std::time::Duration;

use crate::NetworkCall;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use hya_bundle_native_v3::permission;
use hya_bus::{Action, Resource, ToolError};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::config::NetworkPlane;
use crate::ssrf::{self, SsrfPolicy};

const MAX_RESPONSE_BYTES: usize = 5 * 1024 * 1024;
const RESPONSE_TOO_LARGE: &str = "response too large (exceeds 5MB limit)";
const DEFAULT_TIMEOUT_SECS: f64 = 30.0;
const MAX_TIMEOUT_SECS: f64 = 120.0;
const MAX_REDIRECTS: usize = 10;

/// Built-in `webfetch` tool owned by `hya/network`.
pub struct WebFetchTool {
    plane: Arc<NetworkPlane>,
    #[cfg(test)]
    policy_override: Option<SsrfPolicy>,
}

impl WebFetchTool {
    /// Construct a `webfetch` tool backed by `plane`.
    #[must_use]
    pub fn new(plane: Arc<NetworkPlane>) -> Self {
        Self {
            plane,
            #[cfg(test)]
            policy_override: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_policy(mut self, policy: SsrfPolicy) -> Self {
        self.policy_override = Some(policy);
        self
    }

    fn effective_policy(&self, allow_private_networks: bool) -> SsrfPolicy {
        #[cfg(test)]
        if let Some(policy) = &self.policy_override {
            return policy.clone();
        }
        if allow_private_networks {
            SsrfPolicy::AllowPrivate
        } else {
            SsrfPolicy::FailClosed
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum WebFetchFormat {
    Text,
    #[default]
    Markdown,
    Html,
}

#[derive(Deserialize)]
struct WebFetchInput {
    url: String,
    #[serde(default)]
    format: WebFetchFormat,
    timeout: Option<f64>,
}

impl WebFetchTool {
    pub(crate) async fn execute(
        &self,
        ctx: &NetworkCall<'_, '_>,
        input: Value,
    ) -> Result<Value, ToolError> {
        if ctx.host.cancellation().is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let cfg = self.plane.config();
        if !cfg.webfetch.enabled {
            return Err(ToolError::Other(
                "webfetch is disabled by hya/network configuration".to_string(),
            ));
        }
        let input: WebFetchInput =
            serde_json::from_value(input).map_err(|e| ToolError::Input(e.to_string()))?;
        let mut current_url = parse_url(&input.url)?;
        permission(
            ctx.host,
            Action::WebFetch,
            Resource::Url(current_url.as_str().to_string()),
        )
        .await?;

        let timeout_secs = input
            .timeout
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(0.0, MAX_TIMEOUT_SECS);
        let timeout = Duration::from_secs_f64(timeout_secs);
        let policy = self.effective_policy(cfg.webfetch.allow_private_networks);

        let mut response = {
            let mut hop = 0usize;
            loop {
                if ctx.host.cancellation().is_cancelled() {
                    return Err(ToolError::Cancelled);
                }
                let pinned = ssrf::resolve_and_validate(
                    &current_url,
                    &policy,
                    ctx.host.cancellation(),
                    timeout,
                )
                .await?;
                let client = build_hop_client(pinned.as_ref())?;
                let send_fut = client
                    .get(current_url.clone())
                    .timeout(timeout)
                    .header(reqwest::header::ACCEPT, accept_header(input.format))
                    .send();
                let resp = tokio::select! {
                    biased;
                    () = ctx.host.cancellation().cancelled() => return Err(ToolError::Cancelled),
                    res = send_fut => res.map_err(|e| ssrf::sanitize_transport_error("webfetch", e, &[]))?,
                };
                if resp.status().is_redirection() {
                    if hop >= MAX_REDIRECTS {
                        return Err(ToolError::Other(
                            "webfetch exceeded maximum redirects".to_string(),
                        ));
                    }
                    let Some(location) = resp
                        .headers()
                        .get(reqwest::header::LOCATION)
                        .and_then(|value| value.to_str().ok())
                    else {
                        return Err(ToolError::Other(format!(
                            "webfetch redirect HTTP {} missing Location header",
                            resp.status()
                        )));
                    };
                    let next_url = current_url
                        .join(location)
                        .map_err(|e| ToolError::Other(format!("invalid redirect url: {e}")))?;
                    let next_url = parse_url(next_url.as_str())?;
                    // Re-check SSRF before checking or following the redirect target.
                    ssrf::resolve_and_validate(
                        &next_url,
                        &policy,
                        ctx.host.cancellation(),
                        timeout,
                    )
                    .await?;
                    // Re-check Action::WebFetch permission on cross-origin redirects.
                    if ssrf::origin_key(&next_url) != ssrf::origin_key(&current_url) {
                        permission(
                            ctx.host,
                            Action::WebFetch,
                            Resource::Url(next_url.as_str().to_string()),
                        )
                        .await?;
                    }
                    current_url = next_url;
                    hop += 1;
                    continue;
                }
                break resp;
            }
        };

        let status = response.status();
        if !status.is_success() {
            return Err(ToolError::Other(format!(
                "webfetch request failed with HTTP {status}"
            )));
        }
        if let Some(length) = response.content_length()
            && length > u64::try_from(MAX_RESPONSE_BYTES).unwrap_or(u64::MAX)
        {
            return Err(ToolError::Other(RESPONSE_TOO_LARGE.to_string()));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        let mut bytes = Vec::new();
        loop {
            let chunk = tokio::select! {
                biased;
                () = ctx.host.cancellation().cancelled() => return Err(ToolError::Cancelled),
                next = response.chunk() => next.map_err(|e| ssrf::sanitize_transport_error("webfetch", e, &[]))?,
            };
            let Some(chunk) = chunk else {
                break;
            };
            if chunk.len() > MAX_RESPONSE_BYTES - bytes.len() {
                return Err(ToolError::Other(RESPONSE_TOO_LARGE.to_string()));
            }
            bytes.extend_from_slice(&chunk);
        }
        if let Some(mime) = image_attachment_mime(&content_type) {
            return Ok(json!({
                "title": format!("{} ({content_type})", current_url.as_str()),
                "output": "Image fetched successfully",
                "metadata": {},
                "attachments": [{
                    "type": "file",
                    "mime": mime,
                    "url": format!("data:{mime};base64,{}", STANDARD.encode(&bytes)),
                }],
            }));
        }
        let content = String::from_utf8_lossy(&bytes);
        let output = match input.format {
            WebFetchFormat::Html => content.into_owned(),
            WebFetchFormat::Text => {
                if is_html(&content_type) {
                    html::to_text(&content)
                } else {
                    content.into_owned()
                }
            }
            WebFetchFormat::Markdown => {
                if is_html(&content_type) {
                    html::to_markdown(&content)
                } else {
                    content.into_owned()
                }
            }
        };

        Ok(json!({
            "url": current_url.as_str(),
            "status": status.as_u16(),
            "content_type": content_type,
            "output": output,
        }))
    }
}

fn build_hop_client(
    pinned: Option<&(String, Vec<std::net::SocketAddr>)>,
) -> Result<reqwest::Client, ToolError> {
    if let Some((domain, addrs)) = pinned {
        reqwest::Client::builder()
            .user_agent("hya")
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(domain, addrs)
            .build()
            .map_err(|error| ssrf::sanitize_transport_error("webfetch", error, &[]))
    } else {
        Ok(crate::http_client()?.clone())
    }
}

fn parse_url(raw: &str) -> Result<reqwest::Url, ToolError> {
    let url = reqwest::Url::parse(raw).map_err(|e| ToolError::Input(e.to_string()))?;
    match url.scheme() {
        "http" | "https" => Ok(url),
        _ => Err(ToolError::Input(
            "url must start with http:// or https://".to_string(),
        )),
    }
}

const fn accept_header(format: WebFetchFormat) -> &'static str {
    match format {
        WebFetchFormat::Markdown => "text/markdown, text/plain;q=0.9, text/html;q=0.8, */*;q=0.1",
        WebFetchFormat::Text => "text/plain, text/markdown;q=0.9, text/html;q=0.8, */*;q=0.1",
        WebFetchFormat::Html => "text/html, application/xhtml+xml;q=0.9, */*;q=0.1",
    }
}

fn is_html(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/html"))
}

fn image_attachment_mime(content_type: &str) -> Option<String> {
    let mime = content_type
        .split(';')
        .next()
        .map(str::trim)?
        .to_ascii_lowercase();
    matches!(
        mime.as_str(),
        "image/jpeg" | "image/png" | "image/gif" | "image/webp"
    )
    .then_some(mime)
}
