use crate::provider::{
    Capabilities, CompactedWindow, CompletionRequest, EventStream, Provider,
    ProviderCatalogSnapshot, ProviderError, ProviderModel, ReasoningEffort, ReasoningReplayPolicy,
    preflight,
};
use hya_domain::domain::{Message, MessageId, ModelRef, SessionId};
use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};

pub use super::{BatchEventStream, CompletionRequestView};
use futures::{StreamExt as _, future::Either, stream::iter};

type RouteIndex = HashMap<String, Option<Arc<ResolvedRoute>>>;

pub fn flatten_batches(stream: BatchEventStream) -> EventStream {
    Box::pin(stream.flat_map(|i| match i {
        Ok(e) => Either::Left(iter(e.into_iter().map(Ok))),
        Err(e) => Either::Right(iter(std::iter::once(Err(e)))),
    }))
}

#[derive(Default, Clone)]
pub struct ProviderRouter {
    providers: Vec<Arc<dyn Provider>>,
    catalog_snapshot: Option<Arc<ProviderCatalogSnapshot>>,
    routes: Arc<RwLock<RouteIndex>>,
}

pub struct ResolvedRoute {
    provider: Arc<dyn Provider>,
    caps: Capabilities,
    tool_images: bool,
    replay: ReasoningReplayPolicy,
    reasoning_default: Option<ReasoningEffort>,
}

/// An immutable selection policy pinned for the lifetime of a turn.
/// A resolver can supply routes on demand without building a provider table.
/// Advertise installed providers when supporting configuration reloads.
pub trait ModelRouting: Send + Sync {
    fn route(&self, model: &ModelRef) -> Option<Arc<ResolvedRoute>>;

    fn providers(&self) -> &[Arc<dyn Provider>] {
        &[]
    }

    fn catalog_snapshot_arc(&self) -> Option<Arc<ProviderCatalogSnapshot>> {
        None
    }

    #[must_use]
    fn catalog(&self) -> Vec<ProviderModel> {
        let mut models: Vec<_> = self.providers().iter().flat_map(|p| p.catalog()).collect();
        models.sort_by(|a, b| {
            a.provider_id
                .cmp(&b.provider_id)
                .then(a.model_id.cmp(&b.model_id))
        });
        models.dedup_by(|a, b| a.provider_id == b.provider_id && a.model_id == b.model_id);
        models
    }
}

impl ModelRouting for ProviderRouter {
    fn route(&self, model: &ModelRef) -> Option<Arc<ResolvedRoute>> {
        ProviderRouter::route(self, model)
    }
    fn providers(&self) -> &[Arc<dyn Provider>] {
        &self.providers
    }
    fn catalog_snapshot_arc(&self) -> Option<Arc<ProviderCatalogSnapshot>> {
        self.catalog_snapshot.clone()
    }
}

// Both entry points go through ResolvedRoute's preflight and stream handling.
// These operations cannot be overridden by a custom model selector.
macro_rules! route_operations {
    () => {
        #[must_use]
        pub fn resolve(&self, m: &ModelRef) -> Option<Arc<dyn Provider>> {
            self.route(m).map(|r| Arc::clone(&r.provider))
        }
        #[must_use]
        pub fn capabilities(&self, m: &ModelRef) -> Option<Capabilities> {
            self.route(m).map(|r| r.caps.clone())
        }
        #[must_use]
        pub fn sends_tool_images(&self, m: &ModelRef) -> bool {
            self.route(m).is_some_and(|r| r.tool_images)
        }
        #[must_use]
        pub fn reasoning_replay_policy(&self, m: &ModelRef) -> ReasoningReplayPolicy {
            self.route(m)
                .map_or(ReasoningReplayPolicy::None, |r| r.replay)
        }
        #[must_use]
        pub fn reasoning_default(&self, m: &ModelRef) -> Option<ReasoningEffort> {
            self.route(m).and_then(|r| r.reasoning_default)
        }
        #[must_use]
        pub fn supports_reasoning_effort(&self, m: &ModelRef, e: ReasoningEffort) -> Option<bool> {
            self.route(m)?.provider.supports_reasoning_effort(m, e)
        }
        fn require_route(&self, m: &ModelRef) -> Result<Arc<ResolvedRoute>, ProviderError> {
            self.route(m)
                .ok_or_else(|| ProviderError::UnknownModel(m.to_string()))
        }

        pub async fn stream(
            &self,
            req: CompletionRequest,
            s: SessionId,
            m: MessageId,
        ) -> Result<EventStream, ProviderError> {
            self.require_route(&req.model)?.stream(req, s, m).await
        }
        pub async fn stream_batches(
            &self,
            req: CompletionRequest,
            s: SessionId,
            m: MessageId,
        ) -> Result<BatchEventStream, ProviderError> {
            self.require_route(&req.model)?
                .stream_batches(req, s, m)
                .await
        }
        pub async fn stream_view(
            &self,
            req: CompletionRequestView<'_>,
            s: SessionId,
            m: MessageId,
        ) -> Result<BatchEventStream, ProviderError> {
            self.require_route(req.model())?
                .stream_view(req, s, m)
                .await
        }
        pub async fn compact_if_supported(
            &self,
            model: &ModelRef,
            msgs: &[Message],
            sys: Option<&str>,
        ) -> Result<Option<CompactedWindow>, ProviderError> {
            self.require_route(model)?.compact(model, msgs, sys).await
        }
    };
}

impl dyn ModelRouting + '_ {
    route_operations!();
}

impl FromIterator<Arc<dyn Provider>> for ProviderRouter {
    fn from_iter<I: IntoIterator<Item = Arc<dyn Provider>>>(providers: I) -> Self {
        Self {
            providers: providers.into_iter().collect(),
            ..Default::default()
        }
    }
}

impl ProviderRouter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }
    #[must_use]
    pub fn providers(&self) -> &[Arc<dyn Provider>] {
        &self.providers
    }
    #[must_use]
    pub fn with(mut self, p: Arc<dyn Provider>) -> Self {
        self.providers.push(p);
        self.routes = Arc::default();
        self
    }
    /// Compatibility alias. Registration and batch dispatch are transport independent.
    #[must_use]
    pub fn with_http<P: Provider + 'static>(self, p: Arc<P>) -> Self {
        self.with(p)
    }
    #[must_use]
    pub fn with_catalog_snapshot(mut self, s: Arc<ProviderCatalogSnapshot>) -> Self {
        self.catalog_snapshot = Some(s);
        self
    }
    #[must_use]
    pub fn catalog_snapshot(&self) -> Option<&ProviderCatalogSnapshot> {
        self.catalog_snapshot.as_deref()
    }
    #[must_use]
    pub fn catalog_snapshot_arc(&self) -> Option<Arc<ProviderCatalogSnapshot>> {
        self.catalog_snapshot.clone()
    }
    route_operations!();
    #[must_use]
    pub fn catalog(&self) -> Vec<ProviderModel> {
        ModelRouting::catalog(self)
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&dyn Provider) -> bool) {
        self.providers.retain(|p| keep(p.as_ref()));
        (self.catalog_snapshot, self.routes) = (None, Arc::default());
    }

    #[must_use]
    pub fn route(&self, model: &ModelRef) -> Option<Arc<ResolvedRoute>> {
        if let Some(r) = self
            .routes
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(model.as_str())
        {
            return r.clone();
        }
        let found = self
            .providers
            .iter()
            .find_map(|p| ResolvedRoute::for_model(p.clone(), model));
        self.routes
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .entry(model.as_str().to_owned())
            .or_insert(found)
            .clone()
    }
}

impl ResolvedRoute {
    /// Pin capabilities to the same provider that will handle this request.
    pub fn for_model(provider: Arc<dyn Provider>, model: &ModelRef) -> Option<Arc<Self>> {
        let caps = provider.capabilities(model)?;
        Some(Arc::new(Self {
            tool_images: provider.sends_tool_images(&caps),
            replay: provider.reasoning_replay_policy(),
            reasoning_default: provider.reasoning_default(model),
            provider,
            caps,
        }))
    }
    pub fn provider_id(&self) -> &str {
        self.provider.id()
    }
    pub fn account_candidates(&self) -> Vec<crate::provider::ProviderAccountCandidate> {
        self.provider.account_candidates()
    }
    pub fn capabilities(&self) -> &Capabilities {
        &self.caps
    }
    pub fn sends_tool_images(&self) -> bool {
        self.tool_images
    }
    pub fn reasoning_replay_policy(&self) -> ReasoningReplayPolicy {
        self.replay
    }
    pub fn reasoning_default(&self) -> Option<ReasoningEffort> {
        self.reasoning_default
    }

    fn prepare(&self, mut req: CompletionRequest) -> Result<CompletionRequest, ProviderError> {
        preflight(&self.caps, &req)?;
        if !self.caps.reasoning_request {
            req.reasoning = None;
        }
        Ok(req)
    }

    pub async fn stream(
        &self,
        req: CompletionRequest,
        s: SessionId,
        m: MessageId,
    ) -> Result<EventStream, ProviderError> {
        self.provider.stream(self.prepare(req)?, s, m).await
    }

    pub async fn stream_batches(
        &self,
        req: CompletionRequest,
        s: SessionId,
        m: MessageId,
    ) -> Result<BatchEventStream, ProviderError> {
        self.provider.stream_batches(self.prepare(req)?, s, m).await
    }

    pub async fn stream_view(
        &self,
        mut view: CompletionRequestView<'_>,
        s: SessionId,
        m: MessageId,
    ) -> Result<BatchEventStream, ProviderError> {
        preflight(&self.caps, view.request())?;
        if !self.caps.reasoning_request {
            view.clear_reasoning();
        }
        self.provider.stream_view(view, s, m).await
    }

    pub async fn compact(
        &self,
        model: &ModelRef,
        msgs: &[Message],
        sys: Option<&str>,
    ) -> Result<Option<CompactedWindow>, ProviderError> {
        self.provider.compact_responses(model, msgs, sys).await
    }
}
