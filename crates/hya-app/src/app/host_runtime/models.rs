use super::{AppHostRuntime, bad, unavail};
use crate::engine::SessionEngine;
use crate::provider::{CompletionRequest, ReasoningEffort};
use crate::tool::host_runtime::{
    HostError, ModelCallRequest, ModelCallResponse, ModelCatalogEntry, ModelCatalogSnapshot,
    ModelRouteEntry, ModelStreamChunk, ModelToolCall, ResolvedModelRoute,
    ResolvedModelRouteCandidate, ports,
};
use futures::StreamExt as _;
use hya_domain::domain::{Event, FinishReason, Message, MessageId, ModelRef, SessionId};
use std::collections::BTreeSet;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

type ModelRx = mpsc::Receiver<Result<ModelStreamChunk, HostError>>;

async fn open_model_rx(
    engine: &SessionEngine,
    default_model: &ModelRef,
    req: ModelCallRequest,
    cancel: CancellationToken,
) -> Result<(ModelRef, ModelRx), HostError> {
    if cancel.is_cancelled() {
        return Err(HostError::Cancelled);
    }
    if req.json_schema.is_some() {
        return Err(HostError::InvalidInput(
            "json_schema is not supported by the host model plane".into(),
        ));
    }
    let reasoning =
        match req.reasoning_effort.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(r) => Some(ReasoningEffort::parse(r).ok_or_else(|| {
                HostError::InvalidInput(format!("invalid reasoning effort `{r}`"))
            })?),
        };
    let permit = engine.admit_unbound_stream(&cancel).await?;
    let model = req.model.unwrap_or_else(|| default_model.clone());
    let comp = CompletionRequest {
        model: model.clone(),
        system: req.system,
        messages: req.messages,
        tools: req.tools,
        temperature: req.temperature,
        max_output_tokens: req.max_tokens,
        reasoning,
        headers: Default::default(),
        account_selector: None,
        skip_transient_retry: false,
    };
    let router = engine.provider_router();
    let mut stream = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(HostError::Cancelled),
        res = router.stream(comp, SessionId::new(), MessageId::new()) => res.map_err(unavail)?,
    };
    let (tx, rx) = mpsc::channel(32);
    tokio::spawn(crate::tool::deadline::inherit(async move {
        let pump = async {
            while let Some(item) = stream.next().await {
                let (c1, c2) = match item {
                    Ok(Event::TextDelta { delta, .. }) => {
                        (Some(ModelStreamChunk::TextDelta(delta)), None)
                    }
                    Ok(Event::ReasoningDelta { delta, .. }) => {
                        (Some(ModelStreamChunk::ReasoningDelta(delta)), None)
                    }
                    Ok(Event::ToolCallRequested {
                        call, name, input, ..
                    }) => (
                        Some(ModelStreamChunk::ToolCall(ModelToolCall {
                            id: call,
                            name,
                            arguments: input,
                        })),
                        None,
                    ),
                    Ok(Event::UsageRecorded { tokens, .. }) => {
                        (Some(ModelStreamChunk::Usage(tokens)), None)
                    }
                    Ok(Event::MessageFinished { finish, tokens, .. }) => (
                        tokens.map(ModelStreamChunk::Usage),
                        Some(ModelStreamChunk::Finished(finish)),
                    ),
                    Ok(_) => continue,
                    Err(e) => {
                        let _ = tx.send(Err(unavail(e))).await;
                        break;
                    }
                };
                for c in [c1, c2].into_iter().flatten() {
                    if tx.send(Ok(c)).await.is_err() {
                        return;
                    }
                }
            }
        };
        let cancelled = tokio::select! { biased; () = tx.closed() => false, () = cancel.cancelled() => true, () = pump => false };
        drop((stream, permit));
        if cancelled {
            let _ = tx.send(Err(HostError::Cancelled)).await;
        }
    }));
    Ok((model, rx))
}

impl ports::ModelCalls for AppHostRuntime {
    host_on! { self;
        complete(req: ModelCallRequest, cancel: CancellationToken) -> ModelCallResponse {
            let (model, mut rx) = open_model_rx(&*self.engine()?, &self.default_agent.model, req, cancel).await?;
            let (mut text, mut reasoning, mut tool_calls, mut finish_reason, mut usage) = (String::new(), String::new(), Vec::new(), FinishReason::Stop, None);
            while let Some(c) = rx.recv().await {
                match c? {
                    ModelStreamChunk::TextDelta(d) => text.push_str(&d),
                    ModelStreamChunk::ReasoningDelta(d) => reasoning.push_str(&d),
                    ModelStreamChunk::ToolCall(t) => tool_calls.push(t),
                    ModelStreamChunk::Usage(u) => usage = Some(u),
                    ModelStreamChunk::Finished(f) => finish_reason = f,
                }
            }
            Ok(ModelCallResponse { model, text, reasoning: (!reasoning.is_empty()).then_some(reasoning), tool_calls, finish_reason, usage })
        }
        stream(req: ModelCallRequest, cancel: CancellationToken) -> ModelRx {
            Ok(open_model_rx(&*self.engine()?, &self.default_agent.model, req, cancel).await?.1)
        }
        model_catalog() -> ModelCatalogSnapshot {
            let p = self.engine()?.provider_snapshot();
            let (cat, router) = (p.catalog(), p.router());
            let models = cat.models().iter().map(|r| ModelCatalogEntry {
                provider_id: r.provider_id.clone(), model_id: r.model_id.clone(),
                servable: router.resolve(&ModelRef::new(format!("{}/{}", r.provider_id, r.model_id))).is_some(),
                reasoning_variants: r.reasoning_variants.clone(),
            }).collect();
            Ok(ModelCatalogSnapshot {
                default_model: self.default_agent.model.clone(),
                providers: cat.providers().iter().map(|s| s.provider_id.clone()).collect(),
                models, categories: self.categories.resolution_candidates().into_iter().collect(),
            })
        }
    }
    host_async! { self;
        compact_window(_model: &'a ModelRef, _messages: &'a [Message]) -> Option<String> { Ok(None) }
        resolve_model_route(entries: &'a [ModelRouteEntry]) -> ResolvedModelRoute {
            if entries.is_empty() { return Err(bad("explicit model route must declare at least one candidate")); }
            let router = self.engine()?.provider_router();
            let (mut seen, mut candidates, mut selected_index) = (BTreeSet::new(), Vec::with_capacity(entries.len()), None);
            for e in entries {
                let ms = e.model.as_str().trim();
                if ms.is_empty() { return Err(bad("model candidate id must not be empty")); }
                let req = e.reasoning.as_deref().map(|r| ReasoningEffort::parse(r).ok_or_else(|| bad(format!("invalid reasoning effort `{r}`")))).transpose()?;
                let prov = router.resolve(&e.model);
                if let Some(eff) = req && eff != ReasoningEffort::Off
                    && let Some(ref p) = prov && p.capabilities(&e.model).is_some_and(|c| !c.reasoning_request)
                {
                    return Err(bad(format!("model `{}` does not support explicit reasoning effort `{}`", e.model, eff.as_str())));
                }
                let reasoning = req.or_else(|| router.reasoning_default(&e.model)).unwrap_or(ReasoningEffort::Off).as_str().to_string();
                if !seen.insert((ms.to_string(), reasoning.clone())) { return Err(bad(format!("duplicate model route candidate `{ms}` with reasoning `{reasoning}`"))); }
                if selected_index.is_none() && prov.is_some() { selected_index = Some(candidates.len()); }
                candidates.push(ResolvedModelRouteCandidate { model: e.model.clone(), reasoning });
            }
            let selected_index = selected_index.ok_or_else(|| bad("no candidate in explicit model route is currently servable"))?;
            Ok(ResolvedModelRoute { candidates, selected_index })
        }
    }
}
