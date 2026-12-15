pub mod catalog;
pub mod catalog_discovery;
pub mod compact;
pub mod compat;
pub mod dev;
pub mod http;
pub mod kinds;
pub mod login;
pub mod media;
pub mod oauth;
pub mod openai;
pub mod process;
pub mod proxy;
pub mod registry;
mod route;
pub mod router;
pub mod stream_error;
pub mod wire;

use std::{collections::BTreeMap, time::Duration};

use async_trait::async_trait;
use futures::stream::BoxStream;
use hya_native_v3_wire::domain::{Event, Message, MessageId, ModelRef, SessionId, ToolSchema};
use thiserror::Error;

pub use {
    catalog::{
        CatalogNotice, ModelCatalogSource, ProviderAuthState, ProviderCatalogResult,
        ProviderCatalogSnapshot, ProviderCatalogSource, ProviderCatalogState,
    },
    catalog_discovery::{
        AuthPresence, CatalogDiscoveryRequest, CatalogFailure, DiscoveredModel,
        ProviderDiscoveryOutcome, discover_models, parse_catalog_payload,
    },
    compact::{
        COMPACT_CONTEXT_MARKER, RESPONSES_COMPACT_ITEMS_MARKER, format_responses_compact_system,
        parse_responses_compact_items,
    },
    compat::{MaxTokensField, ModelCompat, ModelCost, ReasoningField},
    dev::DevProvider,
    http::HttpProvider,
    hya_native_v3_wire::domain::context::{ReasoningReplayPolicy, current_turn_start},
    kinds::{KindConflict, OAuthKind, ProviderKindEntry, ProviderKinds},
    oauth::{
        OAuthCredential, OAuthError, OAuthHttpClient, OAuthHttpResponse, OAuthLoginRequest,
        ProviderAuthFlow, ReqwestOAuthHttpClient,
    },
    openai::{OpenAiChatDecoder, OpenAiChatProtocol},
    process::{ProcessProvider, ProcessProviderKind},
    proxy::{apply_proxy, redact_proxy_url, validate_proxy_url},
    route::{
        AccountLister, AccountRefresher, AccountResolver, AuthRefresher, BearerResolver,
        CredentialResolver, ModelLimitOverride, ModelMetadata, ResolvedAccount, RetryConfig,
        RouteModel, merge_account_headers,
    },
    router::ProviderRouter,
    secrecy::{ExposeSecret, SecretString},
    wire::invalid_tool_arguments,
};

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReasoningEffort {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}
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
#[derive(Clone)]
pub struct RouteCredential {
    pub token: SecretString,
    pub account_id: Option<String>,
    pub oauth_type: Option<String>,
}
#[derive(Clone, PartialEq, Eq)]
pub struct RequestHeader {
    pub name: String,
    pub value: String,
    pub sensitive: bool,
}

pub trait CompactWire: Send + Sync {
    fn endpoint(&self, base: &str) -> String;
    fn encode(
        &self,
        messages: &[Message],
        system: Option<&str>,
        model_id: &str,
        images: bool,
    ) -> Result<serde_json::Value, ProviderError>;
    fn parse(&self, payload: &serde_json::Value) -> Result<Vec<serde_json::Value>, ProviderError>;
}

pub trait Decoder: Send {
    fn push(&mut self, data: &str) -> Result<Vec<Event>, ProviderError>;

    /// Decode one complete frame within an HTTP read. A decoder may append
    /// a contiguous delta to the last event instead of allocating an event
    /// for the caller to merge. An error must leave the prior event intact.
    fn push_with_tail(
        &mut self,
        data: &str,
        _tail: Option<&mut Event>,
    ) -> Result<Vec<Event>, ProviderError> {
        self.push(data)
    }

    fn finish(&mut self) -> Result<Vec<Event>, ProviderError>;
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

#[must_use]
pub fn bearer_header(c: Option<&RouteCredential>) -> Option<RequestHeader> {
    c.map(|c| RequestHeader::new("authorization", format!("Bearer {}", c.token()), true))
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

impl RouteCredential {
    #[must_use]
    pub fn new(token: impl Into<String>, account_id: Option<String>) -> Self {
        Self {
            token: SecretString::new(token.into()),
            account_id,
            oauth_type: None,
        }
    }

    #[must_use]
    pub fn with_oauth_type(mut self, oauth_type: Option<String>) -> Self {
        self.oauth_type = oauth_type;
        self
    }

    #[must_use]
    pub fn token(&self) -> &str {
        self.token.expose_secret()
    }
}

impl RequestHeader {
    pub fn new(name: impl Into<String>, value: impl Into<String>, sensitive: bool) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
            sensitive,
        }
    }
}

impl ReasoningEffort {
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" => Self::Off,
            "minimal" => Self::Minimal,
            "low" => Self::Low,
            "medium" | "med" => Self::Medium,
            "high" => Self::High,
            "xhigh" => Self::XHigh,
            "max" => Self::Max,
            _ => return None,
        })
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    #[must_use]
    pub fn openai_label(self, _: &str) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::XHigh | Self::Max => Some("xhigh"),
            o => Some(o.as_str()),
        }
    }
}

#[async_trait]
pub trait Provider: Send + Sync {
    fn id(&self) -> &str;
    fn capabilities(&self, model: &ModelRef) -> Option<Capabilities>;
    fn reasoning_default(&self, _: &ModelRef) -> Option<ReasoningEffort> {
        None
    }
    fn reasoning_replay_policy(&self) -> ReasoningReplayPolicy {
        ReasoningReplayPolicy::None
    }
    fn sends_tool_images(&self, _: &Capabilities) -> bool {
        false
    }
    fn catalog(&self) -> Vec<ProviderModel> {
        Vec::new()
    }
    fn account_candidates(&self) -> Vec<ProviderAccountCandidate> {
        Vec::new()
    }
    fn supports_reasoning_effort(&self, m: &ModelRef, e: ReasoningEffort) -> Option<bool> {
        self.capabilities(m)
            .map(|c| e == ReasoningEffort::Off || c.reasoning_request)
    }
    async fn stream(
        &self,
        req: CompletionRequest,
        s: SessionId,
        m: MessageId,
    ) -> Result<EventStream, ProviderError>;
    async fn compact_responses(
        &self,
        _: &ModelRef,
        _: &[Message],
        _: Option<&str>,
    ) -> Result<Option<CompactedWindow>, ProviderError> {
        Ok(None)
    }
}

pub trait Protocol: Send + Sync {
    fn kind(&self) -> &str;
    fn description(&self) -> &str;
    fn encode(&self, req: &CompletionRequest) -> Result<serde_json::Value, ProviderError>;
    fn decoder(
        &self,
        session: SessionId,
        message: MessageId,
        reasoning: Option<ReasoningEffort>,
    ) -> Box<dyn Decoder>;
    fn aliases(&self) -> &[&str] {
        &[]
    }
    fn endpoint_url(&self, base: &str, _: &str) -> String {
        base.to_owned()
    }
    fn auth_headers(
        &self,
        c: Option<&RouteCredential>,
        _: RequestPurpose,
        _: Option<&str>,
    ) -> Vec<RequestHeader> {
        bearer_header(c).into_iter().collect()
    }
    fn gateway_auth_headers(
        &self,
        c: Option<&RouteCredential>,
        p: RequestPurpose,
        m: Option<&str>,
    ) -> Vec<RequestHeader> {
        self.auth_headers(c, p, m)
    }
    fn compaction(&self) -> Option<&dyn CompactWire> {
        None
    }
    fn min_output_tokens(&self) -> u32 {
        1
    }
    fn models_url(&self, base: &str) -> Result<String, CatalogFailure> {
        catalog_discovery::models_resource_url(base, None).map(String::from)
    }
    fn models_page_url(&self, ep: &str, cur: Option<&str>) -> Result<String, CatalogFailure> {
        cur.map_or_else(
            || Ok(ep.to_owned()),
            |c| catalog_discovery::append_query(ep, "after_id", c),
        )
    }
    fn models_next_cursor(&self, _: &serde_json::Value) -> Result<Option<String>, CatalogFailure> {
        Ok(None)
    }
    fn parse_models(&self, p: &serde_json::Value) -> Result<Vec<DiscoveredModel>, CatalogFailure> {
        catalog_discovery::parse_rows(p, &catalog_discovery::RowShape::DATA)
    }
    fn supports_prompt_cache(&self) -> bool {
        false
    }
    fn supports_tool_images(&self) -> bool {
        true
    }
    fn encode_with_compat(
        &self,
        r: &CompletionRequest,
        l: Option<u32>,
        img: bool,
        _: &ModelCompat,
    ) -> Result<serde_json::Value, ProviderError> {
        self.encode_for_model(r, l, img)
    }
    fn post_encode(&self, _: &mut serde_json::Value, _: &mut BTreeMap<String, String>, _: bool) {}
    fn reasoning_replay_policy(&self) -> ReasoningReplayPolicy {
        ReasoningReplayPolicy::None
    }
    fn reasoning_variant_labels(&self) -> &'static [&'static str] {
        &[]
    }
    fn encode_for_model(
        &self,
        r: &CompletionRequest,
        _: Option<u32>,
        _: bool,
    ) -> Result<serde_json::Value, ProviderError> {
        self.encode(r)
    }
}
