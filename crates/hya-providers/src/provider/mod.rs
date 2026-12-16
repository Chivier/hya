mod authorization;
pub mod catalog_discovery;
mod catalog_payload;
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
pub mod stream_error;
mod transport;
pub mod wire;

use std::collections::BTreeMap;

use hya_domain::domain::{Event, Message, MessageId, ModelRef, SessionId};
pub use hya_model::provider::*;

pub use {
    catalog_discovery::{
        AuthPresence, CatalogDiscoveryRequest, CatalogFailure, DiscoveredModel,
        ProviderDiscoveryOutcome, discover_models, parse_catalog_payload,
    },
    dev::DevProvider,
    http::HttpProvider,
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
    secrecy::{ExposeSecret, SecretString},
};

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
pub fn bearer_header(c: Option<&RouteCredential>) -> Option<RequestHeader> {
    c.map(|c| RequestHeader::new("authorization", format!("Bearer {}", c.token()), true))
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
        catalog_payload::models_resource_url(base, None).map(String::from)
    }
    fn models_page_url(&self, ep: &str, cur: Option<&str>) -> Result<String, CatalogFailure> {
        cur.map_or_else(
            || Ok(ep.to_owned()),
            |c| catalog_payload::append_query(ep, "after_id", c),
        )
    }
    fn models_next_cursor(&self, _: &serde_json::Value) -> Result<Option<String>, CatalogFailure> {
        Ok(None)
    }
    fn parse_models(&self, p: &serde_json::Value) -> Result<Vec<DiscoveredModel>, CatalogFailure> {
        catalog_payload::parse_rows(p, &catalog_payload::RowShape::DATA)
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
