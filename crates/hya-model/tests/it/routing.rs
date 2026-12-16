use async_trait::async_trait;
use futures::{StreamExt as _, stream};
use hya_domain::domain::{MessageId, ModelRef, SessionId};
use hya_model::provider::*;
use std::sync::Arc;

fn request() -> CompletionRequest {
    CompletionRequest {
        model: ModelRef::new("original"),
        system: None,
        messages: vec![],
        tools: vec![],
        temperature: None,
        max_output_tokens: None,
        reasoning: Some(ReasoningEffort::High),
        headers: [("key".into(), "value".into())].into(),
        account_selector: None,
        skip_transient_retry: false,
    }
}

struct Adapter;

#[async_trait]
impl Provider for Adapter {
    fn id(&self) -> &str {
        "custom"
    }
    fn capabilities(&self, _: &ModelRef) -> Option<Capabilities> {
        Some(Capabilities::default())
    }
    async fn stream(
        &self,
        _: CompletionRequest,
        _: SessionId,
        _: MessageId,
    ) -> Result<EventStream, ProviderError> {
        Err(ProviderError::Encode("called single-event stream".into()))
    }
    async fn stream_batches(
        &self,
        req: CompletionRequest,
        _: SessionId,
        _: MessageId,
    ) -> Result<BatchEventStream, ProviderError> {
        assert_eq!(req.model.as_str(), "custom/model");
        assert_eq!(req.reasoning, None);
        assert_eq!(req.account_selector.as_deref(), Some("second"));
        assert!(req.skip_transient_retry);
        assert_eq!(req.headers["key"], "value");
        Ok(Box::pin(stream::iter([Ok(Vec::new())])))
    }
}

#[tokio::test]
async fn any_registered_provider_can_batch_and_override_request_fields() -> Result<(), ProviderError>
{
    let mut router = ProviderRouter::new().with(Arc::new(Adapter));
    let mut req = request();
    let model = ModelRef::new("custom/model");
    let view = CompletionRequestView::new(&mut req, &model, Some(ReasoningEffort::Low))
        .with_account_selector(Some("second".into()))
        .with_skip_transient_retry(true);
    let mut batches = router
        .stream_view(view, SessionId::new(), MessageId::new())
        .await?;
    assert!(matches!(batches.next().await,Some(Ok(events)) if events.is_empty()));
    assert!(batches.next().await.is_none());
    assert_eq!(req.model.as_str(), "original");
    assert_eq!(req.reasoning, Some(ReasoningEffort::High));
    assert_eq!(req.account_selector, None);
    assert!(!req.skip_transient_retry);
    let prior = router.clone();
    router.retain(|_| false);
    assert!(router.resolve(&model).is_none());
    assert!(prior.resolve(&model).is_some());
    Ok(())
}

#[derive(Default, PartialEq, Debug)]
struct Encoder<const KIND: usize>(usize, Option<u64>);

impl<const KIND: usize> RequestCacheEntry for Encoder<KIND> {
    fn begin_request(&mut self, prefix: usize, revision: Option<u64>) {
        *self = Self(prefix, revision);
    }
    fn invalidate_from(&mut self, prefix: usize) {
        self.0 = self.0.min(prefix);
    }
}

#[test]
fn failover_preserves_each_encoders_revision_and_invalidates_prefixes() {
    let mut cache = RequestBodyCache::default();
    cache.begin_request(9, Some(41));
    assert_eq!(
        cache.for_adapter::<Encoder<1>>(),
        Some(&mut Encoder(9, Some(41)))
    );
    cache.invalidate_from(6);
    assert_eq!(
        cache.for_adapter::<Encoder<2>>(),
        Some(&mut Encoder(6, Some(41)))
    );
    assert_eq!(
        cache.for_adapter::<Encoder<1>>(),
        Some(&mut Encoder(6, Some(41)))
    );
    cache.begin_request(8, Some(42));
    assert_eq!(
        cache.for_adapter::<Encoder<2>>(),
        Some(&mut Encoder(8, Some(42)))
    );
    assert_eq!(
        cache.for_adapter::<Encoder<1>>(),
        Some(&mut Encoder(8, Some(42)))
    );
}
