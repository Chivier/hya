use super::ModelCost;
use futures::stream::BoxStream;
use hya_domain::domain::{Event, Message, ModelRef, ToolSchema};
use std::{collections::BTreeMap, time::Duration};
use thiserror::Error;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModelCatalogSource {
    Configured,
    Discovered,
    Overridden,
    Offline,
}

impl ModelCatalogSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Configured => "config",
            Self::Discovered => "remote",
            Self::Overridden => "override",
            Self::Offline => "offline",
        }
    }
}

pub type EventStream = BoxStream<'static, Result<Event, ProviderError>>;

#[derive(Error, Debug)]
pub enum ProviderError {
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("http: {0}")]
    Http(String),
    #[error("http: {0}")]
    StreamInterrupted(String),
    #[error("transport: {0}")]
    Transport(String),
    #[error("http status {status}: {message}")]
    HttpStatus {
        status: u16,
        message: String,
        retry_after: Option<Duration>,
    },
    #[error("unknown provider for model: {0}")]
    UnknownModel(String),
    #[error("incompatible route: {0}")]
    Incompatible(String),
    #[error("encode: {0}")]
    Encode(String),
    #[error("decode: {0}")]
    Decode(String),
    #[error("auth expired for provider '{provider}': {hint}")]
    AuthExpired { provider: String, hint: String },
}

pub use crate::reasoning::ReasoningEffort;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderRetryClass {
    Transient,
    InterruptedBody,
    TruncatedBody,
    Terminal,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestPurpose {
    Completion,
    Catalog,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Capabilities {
    pub streaming_tool_calls: bool,
    pub usage_reporting: bool,
    pub reasoning_request: bool,
    pub max_context: u32,
    pub max_output: u32,
    pub image_input: Option<bool>,
    pub prompt_caching: bool,
    pub cost: Option<ModelCost>,
    pub modalities_input: Option<Vec<String>>,
    pub modalities_output: Option<Vec<String>>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderModel {
    pub provider_id: String,
    pub model_id: String,
    pub capabilities: Capabilities,
    pub reasoning_variants: Vec<String>,
    pub reasoning_default: Option<ReasoningEffort>,
    pub reasoning: Option<bool>,
    pub display_name: Option<String>,
    pub source: ModelCatalogSource,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProviderAccountCandidate {
    pub account_id: String,
    pub label: Option<String>,
    pub auth_kind: String,
    pub email: Option<String>,
    pub base_url_host: Option<String>,
    pub active: bool,
    pub signed_in: bool,
    pub expired: bool,
}
#[derive(Clone, Debug)]
pub struct CompletionRequest {
    pub model: ModelRef,
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSchema>,
    pub temperature: Option<f32>,
    pub max_output_tokens: Option<u32>,
    pub reasoning: Option<ReasoningEffort>,
    pub headers: BTreeMap<String, String>,
    pub account_selector: Option<String>,
    pub skip_transient_retry: bool,
}
#[derive(Clone, Debug)]
pub struct CompactedWindow {
    pub items: Vec<serde_json::Value>,
}
#[must_use]
pub fn valid_provider_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn preflight(caps: &Capabilities, req: &CompletionRequest) -> Result<(), ProviderError> {
    if !req.tools.is_empty() && !caps.streaming_tool_calls {
        return Err(ProviderError::Incompatible(
            "route does not support streaming tool calls".into(),
        ));
    }
    Ok(())
}

impl ProviderError {
    #[must_use]
    pub fn is_retryable_before_stream(&self) -> bool {
        self.retry_class() == ProviderRetryClass::Transient
    }

    #[must_use]
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::HttpStatus { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    #[must_use]
    pub fn retry_class(&self) -> ProviderRetryClass {
        match self {
            Self::Transport(_) => ProviderRetryClass::Transient,
            Self::HttpStatus { status, .. } if *status == 429 || (500..=599).contains(status) => {
                ProviderRetryClass::Transient
            }
            Self::StreamInterrupted(_) => ProviderRetryClass::InterruptedBody,
            Self::Decode(m)
                if {
                    let l = m.to_ascii_lowercase();
                    l == "error decoding response body"
                        || l.contains("unexpected eof")
                        || l.contains("unexpected end of file")
                } =>
            {
                ProviderRetryClass::TruncatedBody
            }
            _ => ProviderRetryClass::Terminal,
        }
    }
}

impl ProviderModel {
    #[must_use]
    pub fn model_ref(&self) -> ModelRef {
        ModelRef::new(format!("{}/{}", self.provider_id, self.model_id))
    }
}

pub const INVALID_ARGUMENTS: &str = "invalid_json_arguments";

#[must_use]
pub fn invalid_tool_arguments(input: &serde_json::Value) -> Option<&str> {
    input.get(INVALID_ARGUMENTS)?.get("error")?.as_str()
}
