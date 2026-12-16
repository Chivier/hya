pub mod catalog;
pub mod compact;
pub mod compat;
mod request;
pub mod router;
mod types;

use async_trait::async_trait;
use futures::StreamExt as _;
use hya_domain::domain::{Message, MessageId, ModelRef, SessionId};

pub use {
    catalog::{
        CatalogNotice, ProviderAuthState, ProviderCatalogResult, ProviderCatalogSnapshot,
        ProviderCatalogSource, ProviderCatalogState,
    },
    compact::{
        COMPACT_CONTEXT_MARKER, RESPONSES_COMPACT_ITEMS_MARKER, format_responses_compact_system,
        parse_responses_compact_items,
    },
    compat::{MaxTokensField, ModelCompat, ModelCost, ReasoningField},
    hya_domain::domain::context::{ReasoningReplayPolicy, current_turn_start},
    request::{BatchEventStream, CompletionRequestView, RequestBodyCache, RequestCacheEntry},
    router::{ModelRouting, ProviderRouter, ResolvedRoute},
    types::*,
};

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
    /// Providers can forward a native batch without serializing individual events.
    async fn stream_batches(
        &self,
        req: CompletionRequest,
        s: SessionId,
        m: MessageId,
    ) -> Result<BatchEventStream, ProviderError> {
        Ok(Box::pin(
            self.stream(req, s, m).await?.map(|i| i.map(|e| vec![e])),
        ))
    }

    /// The default adapts providers accepting owned requests. Streaming encoders
    /// may override this to share the conversation and their per-turn cache.
    async fn stream_view(
        &self,
        view: CompletionRequestView<'_>,
        s: SessionId,
        m: MessageId,
    ) -> Result<BatchEventStream, ProviderError> {
        self.stream_batches(view.into_owned(), s, m).await
    }

    async fn compact_responses(
        &self,
        _: &ModelRef,
        _: &[Message],
        _: Option<&str>,
    ) -> Result<Option<CompactedWindow>, ProviderError> {
        Ok(None)
    }
}
