//! Web search tool implementation backed by `hya/network`'s [`NetworkPlane`].

use std::sync::Arc;
use std::time::Duration;

use crate::NetworkCall;
use hya_bundle_native_v3::permission;
use hya_bus::{Action, Resource, ToolError};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::config::{NetworkPlane, WebSearchConfig, WebSearchProvider};
use crate::ssrf;

mod response;

const DEFAULT_TIMEOUT_SECS: u64 = 25;
const MAX_RESPONSE_BYTES: usize = 5 * 1024 * 1024;
const RESPONSE_TOO_LARGE: &str = "websearch response too large (exceeds 5MB limit)";
const EXA_URL: &str = "https://mcp.exa.ai/mcp";
const PARALLEL_URL: &str = "https://search.parallel.ai/mcp";

/// Built-in `websearch` tool owned by `hya/network`.
pub struct WebSearchTool {
    plane: Arc<NetworkPlane>,
}

impl WebSearchTool {
    /// Construct a `websearch` tool backed by `plane`.
    #[must_use]
    pub fn new(plane: Arc<NetworkPlane>) -> Self {
        Self { plane }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WebSearchInput {
    query: String,
    num_results: Option<u64>,
    livecrawl: Option<LiveCrawlMode>,
    #[serde(rename = "type")]
    search_type: Option<SearchType>,
    context_max_characters: Option<u64>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum LiveCrawlMode {
    Fallback,
    Preferred,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum SearchType {
    Auto,
    Fast,
    Deep,
}

impl WebSearchTool {
    pub(crate) async fn execute(
        &self,
        ctx: &NetworkCall<'_, '_>,
        input: Value,
    ) -> Result<Value, ToolError> {
        if ctx.host.cancellation().is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let cfg = self.plane.config();
        if !cfg.websearch.enabled {
            return Err(ToolError::Other(
                "websearch is disabled by hya/network configuration".to_string(),
            ));
        }
        let input: WebSearchInput =
            serde_json::from_value(input).map_err(|e| ToolError::Input(e.to_string()))?;
        permission(
            ctx.host,
            Action::WebSearch,
            Resource::WebSearch(input.query.clone()),
        )
        .await?;
        let provider = cfg.websearch.provider;
        let result = call_provider(
            &cfg.websearch,
            provider,
            &input,
            ctx.session,
            ctx.host.cancellation(),
        )
        .await?;
        Ok(json!({
            "title": format!("{}: {}", provider.label(), input.query),
            "output": result.unwrap_or_else(|| "No search results found. Please try a different query.".to_string()),
            "metadata": { "provider": provider.id() },
        }))
    }
}

async fn call_provider(
    config: &WebSearchConfig,
    provider: WebSearchProvider,
    input: &WebSearchInput,
    session: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Option<String>, ToolError> {
    if cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    let (default_url, tool, arguments) = match provider {
        WebSearchProvider::Exa => (EXA_URL, "web_search_exa", exa_arguments(input)),
        WebSearchProvider::Parallel => (
            PARALLEL_URL,
            "web_search",
            parallel_arguments(input, session),
        ),
    };
    let raw_url = config.endpoint.as_deref().unwrap_or(default_url);
    let url = Url::parse(raw_url).map_err(|e| ToolError::Input(e.to_string()))?;
    let api_key = config.key.as_deref().filter(|key| !key.is_empty());
    let secrets: Vec<&str> = api_key.into_iter().collect();

    let mut request = crate::http_client()?
        .post(url)
        .timeout(Duration::from_secs(DEFAULT_TIMEOUT_SECS))
        .header(
            reqwest::header::ACCEPT,
            "application/json, text/event-stream",
        )
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": tool,
                "arguments": arguments,
            },
        }));
    if let Some(key) = api_key {
        request = match provider {
            WebSearchProvider::Exa => request.header("x-api-key", key),
            WebSearchProvider::Parallel => request.bearer_auth(key),
        };
    }

    let mut response = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(ToolError::Cancelled),
        res = request.send() => res.map_err(|e| ssrf::sanitize_transport_error("websearch", e, &secrets))?,
    };
    if !response.status().is_success() {
        return Err(ToolError::Other(format!(
            "websearch request failed with HTTP {}",
            response.status()
        )));
    }
    if let Some(length) = response.content_length()
        && length > u64::try_from(MAX_RESPONSE_BYTES).unwrap_or(u64::MAX)
    {
        return Err(ToolError::Other(RESPONSE_TOO_LARGE.to_string()));
    }
    let mut bytes = Vec::new();
    loop {
        let chunk = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ToolError::Cancelled),
            next = response.chunk() => next.map_err(|e| ssrf::sanitize_transport_error("websearch", e, &secrets))?,
        };
        let Some(chunk) = chunk else {
            break;
        };
        if chunk.len() > MAX_RESPONSE_BYTES - bytes.len() {
            return Err(ToolError::Other(RESPONSE_TOO_LARGE.to_string()));
        }
        bytes.extend_from_slice(&chunk);
    }
    let body = String::from_utf8_lossy(&bytes);
    response::parse_response(&body)
}

fn exa_arguments(input: &WebSearchInput) -> Value {
    let mut value = json!({
        "query": input.query,
        "type": input.search_type.unwrap_or(SearchType::Auto),
        "numResults": input.num_results.unwrap_or(8),
        "livecrawl": input.livecrawl.unwrap_or(LiveCrawlMode::Fallback),
    });
    if let Some(limit) = input.context_max_characters {
        value["contextMaxCharacters"] = json!(limit);
    }
    value
}

fn parallel_arguments(input: &WebSearchInput, session: Option<&str>) -> Value {
    let mut value = json!({
        "objective": input.query,
        "search_queries": [input.query],
    });
    if let Some(session) = session {
        value["session_id"] = json!(session.to_string());
    }
    value
}
