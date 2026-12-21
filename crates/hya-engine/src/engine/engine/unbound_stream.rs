//! Model requests that belong to no turn, such as a bundle's host model call.
use super::{SessionEngine, turn_gate::held_session};
use crate::core_kernel::kernel::effort_fallback::{
    EffortFallback, EffortLimits, NOT_ADVERTISED, split_effort,
};
use crate::provider::{
    CompletionRequest, EventStream, ProviderError, ReasoningEffort, router::CompletionRequestView,
};
use futures::{StreamExt as _, stream};
use hya_domain::domain::{MessageId, SessionId};

impl SessionEngine {
    /// Open `req` on the current provider snapshot. An unsupported effort steps
    /// down as it does in a turn. The warning goes to the session whose turn
    /// is making the call, and otherwise only to the log.
    pub async fn stream_unbound(
        &self,
        mut req: CompletionRequest,
    ) -> Result<EventStream, ProviderError> {
        let router = self.provider_router();
        let caller = held_session();
        let mut limits = EffortLimits::default();
        if req.reasoning.is_some()
            && let Some(session) = caller
        {
            match self.store.read_projection_shared(session).await {
                Ok(proj) => limits = EffortLimits::of(&proj),
                Err(error) => tracing::warn!(%session, %error, "cannot read known effort limits"),
            }
        }
        let known = limits.clone();
        let (model, requested) = (req.model.clone(), req.reasoning);
        let mut rejection = None;
        let (sent, events) = loop {
            let sent = limits.to_send(router.as_ref(), &model, requested);
            req.reasoning = sent;
            let view = CompletionRequestView::new(&mut req, &model, sent);
            let opened = router
                .stream_view(view, SessionId::new(), MessageId::new())
                .await;
            let rejected = match opened {
                Ok(mut events) if sent.is_some_and(|e| e != ReasoningEffort::Off) => {
                    // Some endpoints accept the request, then reject the
                    // effort in the first frame.
                    match events.next().await {
                        Some(Err(e)) if limits.rejected(router.as_ref(), &model, sent, &e) => e,
                        first => break (sent, stream::iter(first).chain(events).boxed()),
                    }
                }
                Ok(events) => break (sent, events),
                Err(e) if limits.rejected(router.as_ref(), &model, sent, &e) => e,
                Err(e) => return Err(e),
            };
            rejection = Some(rejected.to_string());
        };
        let base = split_effort(&model).0;
        if let Some(requested) = requested
            && sent != Some(requested)
            && known.resolve(base, requested) != sent
        {
            let reason = rejection.as_deref().unwrap_or(NOT_ADVERTISED);
            let notice = EffortFallback::new(base, requested, sent, reason);
            tracing::warn!(session = ?caller, reason, "{}", notice.summary());
            if let Some(session) = caller
                && let Err(error) = self.emit_effort_fallback(session, notice).await
            {
                tracing::warn!(%session, %error, "failed to record reasoning effort fallback event");
            }
        }
        Ok(events
            .flat_map(|batch| match batch {
                Ok(events) => stream::iter(events.into_iter().map(Ok).collect::<Vec<_>>()),
                Err(e) => stream::iter(vec![Err(e)]),
            })
            .boxed())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::{fixture, turn_gate::scope_held_turn};
    use super::*;
    use crate::engine::{
        bus::EventBus,
        test_support::{runtime, stand_in_registry},
    };
    use crate::provider::{Capabilities, Provider, ProviderRouter};
    use crate::provider_test_support::{FakeProvider, FakeStep};
    use crate::tool::{PermissionPlane, PermissionPolicy};
    use hya_domain::domain::{AgentName, Event, FinishReason, ModelRef};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct UpToHigh(Mutex<Vec<Option<ReasoningEffort>>>);

    #[async_trait::async_trait]
    impl Provider for UpToHigh {
        fn id(&self) -> &str {
            "p"
        }
        fn capabilities(&self, _: &ModelRef) -> Option<Capabilities> {
            Some(Capabilities {
                reasoning_request: true,
                ..Default::default()
            })
        }
        async fn stream(
            &self,
            req: CompletionRequest,
            session: SessionId,
            message: MessageId,
        ) -> Result<EventStream, ProviderError> {
            self.0.lock().unwrap().push(req.reasoning);
            if let Some(effort) = req.reasoning.filter(|e| *e > ReasoningEffort::High) {
                return Err(ProviderError::Incompatible(format!(
                    "`p/m` does not support `{}` reasoning effort",
                    effort.as_str()
                )));
            }
            let steps = [FakeStep::Finish(FinishReason::Stop)];
            let events = FakeProvider::materialize(&steps, session, message);
            Ok(stream::iter(events.into_iter().map(Ok)).boxed())
        }
    }

    #[tokio::test]
    async fn a_call_inside_a_turn_warns_its_session_once() {
        let provider = Arc::new(UpToHigh::default());
        let engine = SessionEngine::new(
            crate::store::SessionStore::connect_memory().await.unwrap(),
            Arc::new(ProviderRouter::new().with(provider.clone())),
            runtime(stand_in_registry()),
            PermissionPlane::new(PermissionPolicy::default()).0,
            EventBus::default(),
        );
        let dir = tempfile::tempdir().unwrap();
        let spec = fixture::project(
            None,
            AgentName::new(crate::engine::MAIN_AGENT_ID),
            ModelRef::new("p/other"),
            dir.path().to_string_lossy().into_owned(),
        );
        let session = engine.create(spec).await.unwrap();
        for _ in 0..2 {
            let req = CompletionRequest {
                model: ModelRef::new("p/m"),
                system: None,
                messages: Vec::new(),
                tools: Vec::new(),
                temperature: None,
                max_output_tokens: None,
                reasoning: Some(ReasoningEffort::Max),
                headers: Default::default(),
                account_selector: None,
                skip_transient_retry: false,
            };
            let call = scope_held_turn(session, engine.stream_unbound(req));
            assert!(call.await.is_ok());
        }
        use ReasoningEffort::{High, Max, XHigh};
        assert_eq!(
            *provider.0.lock().unwrap(),
            [Some(Max), Some(XHigh), Some(High), Some(High)]
        );
        let notices = engine
            .replay(session)
            .await
            .unwrap()
            .into_iter()
            .filter(|env| matches!(&env.event, Event::Extension { kind, .. } if kind == "effort_fallback"))
            .count();
        assert_eq!(notices, 1);
    }
}
