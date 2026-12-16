use super::{CompletionRequest, ProviderError, ReasoningEffort};
use futures::stream::BoxStream;
use hya_domain::domain::{Event, ModelRef};
use std::{
    any::{Any, TypeId},
    collections::HashMap,
};

pub type BatchEventStream = BoxStream<'static, Result<Vec<Event>, ProviderError>>;

/// Encoding state belongs to an adapter. The engine only knows when a prefix
/// or tool revision changes, including on retries that switch providers.
pub trait RequestCacheEntry: Any + Send {
    fn begin_request(&mut self, unchanged: usize, tool_revision: Option<u64>);
    fn invalidate_from(&mut self, unchanged: usize);
}

#[derive(Default)]
pub struct RequestBodyCache {
    entries: HashMap<TypeId, Box<dyn RequestCacheEntry>>,
    unchanged: usize,
    tool_revision: Option<u64>,
}

impl RequestBodyCache {
    pub fn begin_request(&mut self, unchanged: usize, tool_revision: Option<u64>) {
        self.unchanged = unchanged;
        self.tool_revision = tool_revision;
        for entry in self.entries.values_mut() {
            entry.begin_request(unchanged, tool_revision);
        }
    }

    pub fn invalidate_from(&mut self, unchanged: usize) {
        self.unchanged = self.unchanged.min(unchanged);
        for entry in self.entries.values_mut() {
            entry.invalidate_from(unchanged);
        }
    }

    /// A new adapter sees the current request even if selected during failover.
    pub fn for_adapter<C: RequestCacheEntry + Default>(&mut self) -> Option<&mut C> {
        let entry = self.entries.entry(TypeId::of::<C>()).or_insert_with(|| {
            let mut cache = C::default();
            cache.begin_request(self.unchanged, self.tool_revision);
            Box::new(cache)
        });
        (entry.as_mut() as &mut dyn Any).downcast_mut()
    }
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
    pub(super) fn clear_reasoning(&mut self) {
        self.reasoning = None;
    }

    pub fn into_owned(self) -> CompletionRequest {
        let mut req = self.request.clone();
        (
            req.model,
            req.reasoning,
            req.account_selector,
            req.skip_transient_retry,
        ) = (
            self.model.clone(),
            self.reasoning,
            self.account_selector,
            self.skip_transient_retry,
        );
        req
    }

    pub fn into_host_parts(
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
    pub fn encode<T>(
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
