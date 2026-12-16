use super::{PluginError, messages::*};
use futures::{future::BoxFuture, stream::BoxStream};
use hya_domain::domain::Event;
use std::time::Duration;

#[derive(Debug, Clone)]
pub enum ProviderStreamFrame {
    Events(Vec<Event>),
    End(Option<ProviderWireError>),
    Closed(String),
}

/// Dropping the stream cancels the outstanding request on a live connection.
pub type ProviderStream = BoxStream<'static, ProviderStreamFrame>;

/// Only the six calls consumed by process model adapters. Implementations
/// own admission, connection reuse, cancellation and child process lifetime.
pub trait ProviderConnection: Send + Sync {
    fn call_provider_models(
        &self,
        params: ProviderModelsParams,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<ProviderModelsResult, PluginError>>;
    fn call_provider_oauth_start(
        &self,
        params: ProviderOAuthStartParams,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<ProviderOAuthStartResult, PluginError>>;
    fn call_provider_oauth_exchange(
        &self,
        params: ProviderOAuthExchangeParams,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<ProviderOAuthResult, PluginError>>;
    fn call_provider_oauth_refresh(
        &self,
        params: ProviderOAuthRefreshParams,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<ProviderOAuthResult, PluginError>>;
    fn call_provider_oauth_revoke(
        &self,
        params: ProviderOAuthRevokeParams,
        timeout: Duration,
    ) -> BoxFuture<'_, Result<ProviderOAuthRevokeResult, PluginError>>;
    fn start_provider_stream_ref<'a>(
        &'a self,
        params: &'a ProviderStreamStartParams,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<ProviderStream, PluginError>>;
}
