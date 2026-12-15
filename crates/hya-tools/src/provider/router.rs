use crate::provider::{
    Capabilities, CompactedWindow, CompletionRequest, EventStream, Provider,
    ProviderCatalogSnapshot, ProviderError, ProviderModel, ReasoningEffort, ReasoningReplayPolicy,
    http::{HttpProvider, RequestBodyCache},
    preflight,
};
use futures::{
    StreamExt as _,
    future::Either,
    stream::{BoxStream, iter},
};
use hya_native_v3_wire::domain::{Event, Message, MessageId, ModelRef, SessionId};
use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};

pub type BatchEventStream = BoxStream<'static, Result<Vec<Event>, ProviderError>>;
type RouteIndex = HashMap<String, Option<Arc<ResolvedRoute>>>;

pub(crate) fn flatten_batches(stream: BatchEventStream) -> EventStream {
    Box::pin(stream.flat_map(|i| match i {
        Ok(e) => Either::Left(iter(e.into_iter().map(Ok))),
        Err(e) => Either::Right(iter(std::iter::once(Err(e)))),
    }))
}

pub struct CompletionRequestView<'a> {
    request: &'a mut CompletionRequest,
    model: &'a ModelRef,
    reasoning: Option<ReasoningEffort>,
    body_cache: Option<&'a mut RequestBodyCache>,
    account_selector: Option<String>,
    skip_transient_retry: bool,
}

impl<'a> CompletionRequestView<'a> {
    pub fn new(
        request: &'a mut CompletionRequest,
        model: &'a ModelRef,
        reasoning: Option<ReasoningEffort>,
    ) -> Self {
        let account_selector = request.account_selector.clone();
        let skip_transient_retry = request.skip_transient_retry;
        Self {
            request,
            model,
            reasoning,
            body_cache: None,
            account_selector,
            skip_transient_retry,
        }
    }
    #[must_use]
    pub fn with_body_cache(mut self, c: &'a mut RequestBodyCache) -> Self {
        self.body_cache = Some(c);
        self
    }
    #[must_use]
    pub fn with_account_selector(mut self, selector: Option<String>) -> Self {
        self.account_selector = selector;
        self
    }
    #[must_use]
    pub fn with_skip_transient_retry(mut self, skip: bool) -> Self {
        self.skip_transient_retry = skip;
        self
    }
    pub fn model(&self) -> &ModelRef {
        self.model
    }
    pub fn request(&self) -> &CompletionRequest {
        self.request
    }
    pub fn account_selector(&self) -> Option<&str> {
        self.account_selector.as_deref()
    }
    pub fn skip_transient_retry(&self) -> bool {
        self.skip_transient_retry
    }
    pub(crate) fn into_host_parts(
        self,
    ) -> (
        &'a CompletionRequest,
        &'a ModelRef,
        Option<ReasoningEffort>,
        Option<&'a mut RequestBodyCache>,
        Option<String>,
        bool,
    ) {
        (
            self.request,
            self.model,
            self.reasoning,
            self.body_cache,
            self.account_selector,
            self.skip_transient_retry,
        )
    }
    pub(crate) fn encode<T>(
        self,
        f: impl FnOnce(&mut CompletionRequest, Option<&mut RequestBodyCache>) -> T,
    ) -> T {
        let req = self.request;
        let (m, r, mo, h) = (
            std::mem::replace(&mut req.model, self.model.clone()),
            std::mem::replace(&mut req.reasoning, self.reasoning),
            req.max_output_tokens,
            req.headers.clone(),
        );
        let res = f(req, self.body_cache);
        (req.model, req.reasoning, req.max_output_tokens, req.headers) = (m, r, mo, h);
        res
    }
}

#[derive(Default, Clone)]
pub struct ProviderRouter {
    providers: Vec<Arc<dyn Provider>>,
    http: HashMap<usize, Arc<HttpProvider>>,
    catalog_snapshot: Option<Arc<ProviderCatalogSnapshot>>,
    routes: Arc<RwLock<RouteIndex>>,
}

pub struct ResolvedRoute {
    provider: Arc<dyn Provider>,
    http: Option<Arc<HttpProvider>>,
    caps: Capabilities,
    tool_images: bool,
    replay: ReasoningReplayPolicy,
    reasoning_default: Option<ReasoningEffort>,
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
    #[must_use]
    pub fn with_http(mut self, p: Arc<HttpProvider>) -> Self {
        self.http.insert(self.providers.len(), Arc::clone(&p));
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

    pub fn retain(&mut self, mut keep: impl FnMut(&dyn Provider) -> bool) {
        let mut http = std::mem::take(&mut self.http);
        for (i, p) in std::mem::take(&mut self.providers).into_iter().enumerate() {
            if keep(p.as_ref()) {
                if let Some(r) = http.remove(&i) {
                    self.http.insert(self.providers.len(), r);
                }
                self.providers.push(p);
            }
        }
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
        let found = self.providers.iter().enumerate().find_map(|(i, p)| {
            let caps = p.capabilities(model)?;
            Some(Arc::new(ResolvedRoute {
                tool_images: p.sends_tool_images(&caps),
                replay: p.reasoning_replay_policy(),
                reasoning_default: p.reasoning_default(model),
                provider: Arc::clone(p),
                http: self.http.get(&i).cloned(),
                caps,
            }))
        });
        self.routes
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .entry(model.as_str().to_owned())
            .or_insert(found)
            .clone()
    }

    #[must_use]
    pub fn catalog(&self) -> Vec<ProviderModel> {
        let mut models: Vec<_> = self.providers.iter().flat_map(|p| p.catalog()).collect();
        models.sort_by(|a, b| {
            a.provider_id
                .cmp(&b.provider_id)
                .then(a.model_id.cmp(&b.model_id))
        });
        models.dedup_by(|a, b| a.provider_id == b.provider_id && a.model_id == b.model_id);
        models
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
}

impl ResolvedRoute {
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
        let req = self.prepare(req)?;
        if let Some(http) = &self.http {
            return http.stream_batches(req, s, m).await;
        }
        Ok(Box::pin(
            self.provider
                .stream(req, s, m)
                .await?
                .map(|i| i.map(|e| vec![e])),
        ))
    }

    pub async fn stream_view(
        &self,
        mut view: CompletionRequestView<'_>,
        s: SessionId,
        m: MessageId,
    ) -> Result<BatchEventStream, ProviderError> {
        preflight(&self.caps, view.request)?;
        if !self.caps.reasoning_request {
            view.reasoning = None;
        }
        if let Some(http) = &self.http {
            return http.stream_view(view, s, m).await;
        }
        let mut req = view.request.clone();
        (
            req.model,
            req.reasoning,
            req.account_selector,
            req.skip_transient_retry,
        ) = (
            view.model.clone(),
            view.reasoning,
            view.account_selector,
            view.skip_transient_retry,
        );
        Ok(Box::pin(
            self.provider
                .stream(req, s, m)
                .await?
                .map(|i| i.map(|e| vec![e])),
        ))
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
