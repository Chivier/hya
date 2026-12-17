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
mod protocol;
pub mod proxy;
#[cfg(test)]
mod proxy_tests;
pub mod registry;
mod route;
pub mod stream_error;
mod transport;
pub mod wire;

pub use hya_model::provider::*;

pub use {
    authorization::OAuthError,
    catalog_discovery::{
        AuthPresence, CatalogDiscoveryRequest, CatalogFailure, DiscoveredModel,
        ProviderDiscoveryOutcome, discover_models, parse_catalog_payload,
    },
    dev::DevProvider,
    http::HttpProvider,
    kinds::{KindConflict, OAuthKind, ProviderKindEntry, ProviderKinds},
    oauth::{
        OAuthCredential, OAuthHttpClient, OAuthHttpResponse, OAuthLoginRequest, ProviderAuthFlow,
        ReqwestOAuthHttpClient,
    },
    openai::{OpenAiChatDecoder, OpenAiChatProtocol},
    process::{ProcessProvider, ProcessProviderKind},
    protocol::{CompactWire, Decoder, Protocol, RequestHeader, RouteCredential, bearer_header},
    proxy::{apply_proxy, redact_proxy_url, validate_proxy_url},
    route::{
        AccountLister, AccountRefresher, AccountResolver, AuthRefresher, BearerResolver,
        CredentialResolver, ModelLimitOverride, ModelMetadata, ResolvedAccount, RetryConfig,
        RouteModel, merge_account_headers,
    },
    secrecy::{ExposeSecret, SecretString},
};
