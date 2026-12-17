//! Context rewrite services for live turns and explicit summaries.
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures::StreamExt as _;
use futures::future::BoxFuture;
use hya_domain::domain::{
    ActorClaim, Event, FinishReason, Message, MessageId, ModelRef, Part, PartId, Projection,
    SessionId,
};
use tokio_util::sync::CancellationToken;

use super::super::locks::lock;
use super::super::{AgentSpec, SessionEngine};
use super::messages::AttachmentData;
use super::messages::summary_messages;
use crate::core_kernel::{CoreError, kernel::request::projection_to_transcript};
use crate::engine::bus::CompactionProgress;
use crate::engine::hooks::{
    NativeCompactionAfterInput, NativeCompactionBeforeInput, NativeCompactionTrigger,
};
use crate::provider::{CompletionRequest, ModelRouting, ProviderError, router::ResolvedRoute};
use crate::tool::rewrite::{
    CompactionEnd, CompactionHooks, ModelHost, ModelWindow, SessionLog, Summary, ToolError,
    Transcript, effective_compact_window,
};

const SUMMARIZE_TIMEOUT: Duration = Duration::from_secs(120);

pub(in crate::engine::engine) fn model_window(
    r: &dyn ModelRouting,
    m: &ModelRef,
    cap: u32,
) -> Option<ModelWindow> {
    r.route(m).as_deref().map(|r| resolved_window(r, cap))
}

pub(super) fn resolved_window(route: &ResolvedRoute, cap: u32) -> ModelWindow {
    let c = route.capabilities();
    ModelWindow {
        max_context: effective_compact_window(c.max_context, cap),
        usage_reporting: c.usage_reporting,
        reasoning_replay: route.reasoning_replay_policy(),
        sends_tool_images: route.sends_tool_images(),
    }
}

#[derive(Default)]
pub(in crate::engine::engine) struct HostErrors(Mutex<Option<CoreError>>);
impl HostErrors {
    fn record(&self, e: CoreError) -> ToolError {
        let t = ToolError::Other(e.to_string());
        *lock(&self.0) = Some(e);
        t
    }
    pub(in crate::engine::engine) fn into_error(self, e: ToolError) -> CoreError {
        self.0
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .unwrap_or_else(|| e.into())
    }
}

pub(in crate::engine::engine) struct TurnLog<'a> {
    pub(in crate::engine::engine) engine: &'a SessionEngine,
    pub(in crate::engine::engine) actor_claim: Option<&'a ActorClaim>,
    pub(in crate::engine::engine) cancel: Option<&'a CancellationToken>,
    pub(in crate::engine::engine) errors: &'a HostErrors,
}
impl SessionLog for TurnLog<'_> {
    fn projection<'a>(&'a self, s: SessionId) -> BoxFuture<'a, Result<Arc<Projection>, ToolError>> {
        Box::pin(async move {
            self.engine
                .store
                .read_projection_shared(s)
                .await
                .map_err(|e| self.errors.record(e.into()))
        })
    }
    fn append<'a>(&'a self, s: SessionId, evs: Vec<Event>) -> BoxFuture<'a, Result<(), ToolError>> {
        Box::pin(async move {
            // A cancelled summarizer can return no summary; do not persist the
            // fallback compaction (or a bundle's staged rewrite) for that turn.
            if self.cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(self.errors.record(CoreError::Cancelled));
            }
            self.engine
                .emit_batch_for_actor(self.actor_claim, s, evs)
                .await
                .map_err(|e| self.errors.record(e))
        })
    }
}

/// Publishes the end frame of a compaction when dropped, so every start
/// frame is paired even if the rewrite fails or its future is dropped.
struct ProgressEnd<'a>(&'a SessionEngine, CompactionProgress);
impl Drop for ProgressEnd<'_> {
    fn drop(&mut self) {
        self.0.bus.publish_compaction(CompactionProgress {
            active: false,
            ..self.1
        });
    }
}

impl CompactionHooks for SessionEngine {
    fn before<'a>(
        &'a self,
        session: SessionId,
        tokens: usize,
        manual: bool,
    ) -> BoxFuture<'a, CompactionEnd<'a>> {
        Box::pin(async move {
            let progress = CompactionProgress {
                session,
                active: true,
                manual,
            };
            self.bus.publish_compaction(progress);
            let end: CompactionEnd<'a> = Box::new(ProgressEnd(self, progress));
            if let Some(h) = self.active_hook_dispatcher(session) {
                h.compaction_before(NativeCompactionBeforeInput {
                    session,
                    trigger: NativeCompactionTrigger::Overflow,
                    messages_token_estimate: tokens,
                })
                .await;
            }
            end
        })
    }
    fn after<'a>(&'a self, session: SessionId, summary_tokens: usize) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Some(h) = self.active_hook_dispatcher(session) {
                h.compaction_after(NativeCompactionAfterInput {
                    session,
                    summary_tokens,
                })
                .await;
            }
        })
    }
}

pub(in crate::engine::engine) struct TurnModels<'a> {
    pub(in crate::engine::engine) engine: &'a SessionEngine,
    pub(in crate::engine::engine) depth: u32,
    pub(in crate::engine::engine) router: &'a dyn ModelRouting,
    pub(in crate::engine::engine) resolved: Option<(&'a ModelRef, Option<&'a ResolvedRoute>)>,
    pub(in crate::engine::engine) cancel: Option<&'a CancellationToken>,
    pub(in crate::engine::engine) errors: &'a HostErrors,
}

impl ModelHost for TurnModels<'_> {
    fn model_cost(&self, model: &ModelRef) -> Option<crate::provider::ModelCost> {
        match self.resolved {
            Some((c, r)) if c == model => r?.capabilities().cost,
            _ => self.router.route(model)?.capabilities().cost,
        }
    }

    fn compact_window<'a>(
        &'a self,
        model: &'a ModelRef,
        msgs: &'a [Message],
    ) -> BoxFuture<'a, Result<Option<String>, ToolError>> {
        Box::pin(async move {
            let win = match self.resolved {
                Some((c, Some(r))) if c == model => r.compact(model, msgs, None).await,
                Some((c, None)) if c == model => {
                    Err(ProviderError::UnknownModel(model.to_string()))
                }
                _ => self.router.compact_if_supported(model, msgs, None).await,
            }
            .map_err(|e| self.errors.record(e.into()))?;
            Ok(win.map(|w| crate::provider::format_responses_compact_system(&w.items)))
        })
    }

    fn summarize_window<'a>(
        &'a self,
        model: &'a ModelRef,
        system: &'a str,
        user: &'a str,
    ) -> BoxFuture<'a, Result<Summary, ToolError>> {
        Box::pin(async move {
            if self.cancel.is_some_and(CancellationToken::is_cancelled) {
                return Ok((None, None));
            }
            let budget = match crate::tool::deadline::current() {
                Some(d) => {
                    let s = d.remaining() / 4;
                    if s < Duration::from_secs(5) {
                        return Ok((None, None));
                    }
                    SUMMARIZE_TIMEOUT.min(s)
                }
                None => SUMMARIZE_TIMEOUT,
            };
            let req = CompletionRequest {
                model: model.clone(),
                system: Some(system.to_string()),
                messages: vec![Message::User {
                    id: MessageId::new(),
                    parts: vec![Part::Text {
                        id: PartId::new(),
                        text: user.to_string(),
                    }],
                }],
                tools: Vec::new(),
                temperature: None,
                max_output_tokens: None,
                reasoning: None,
                headers: Default::default(),
                account_selector: None,
                skip_transient_retry: false,
            };
            let fb = CancellationToken::new();
            let cancel = self.cancel.unwrap_or(&fb);
            let mut tokens = None;
            let run = async {
                let _permit = self
                    .engine
                    .admit_model_stream(self.depth, cancel)
                    .await
                    .ok()?;
                let (sid, mid) = (SessionId::new(), MessageId::new());
                let mut stream = match self.resolved {
                    Some((c, Some(r))) if c == model => r.stream(req, sid, mid).await.ok()?,
                    Some((c, None)) if c == model => return None,
                    _ => self.router.stream(req, sid, mid).await.ok()?,
                };
                let (mut parts, mut finish): (Vec<(PartId, String)>, Option<FinishReason>) =
                    (Vec::new(), None);
                while let Some(item) = stream.next().await {
                    match item.ok()? {
                        Event::TextStart { part, .. } if !parts.iter().any(|(i, _)| *i == part) => {
                            parts.push((part, String::new()))
                        }
                        Event::TextDelta { part, delta, .. } => {
                            match parts.iter_mut().find(|(i, _)| *i == part) {
                                Some((_, b)) => b.push_str(&delta),
                                None => parts.push((part, delta)),
                            }
                        }
                        Event::TextReplace { part, text, .. } => {
                            match parts.iter_mut().find(|(i, _)| *i == part) {
                                Some((_, b)) => *b = text,
                                None => parts.push((part, text)),
                            }
                        }
                        Event::ToolInputStart { .. } | Event::ToolCallRequested { .. } => {
                            return None;
                        }
                        Event::MessageFinished {
                            finish: r,
                            tokens: t,
                            ..
                        } => (finish, tokens) = (Some(r), t),
                        _ => {}
                    }
                }
                matches!(finish, Some(FinishReason::Stop)).then(|| {
                    let text: String = parts.into_iter().map(|(_, b)| b).collect();
                    let t = text.trim();
                    (!t.is_empty()).then(|| t.to_string())
                })?
            };
            let text = match self.cancel {
                Some(c) => tokio::select! {
                    biased;
                    () = c.cancelled() => None,
                    s = tokio::time::timeout(budget, run) => s.ok().flatten(),
                },
                None => tokio::time::timeout(budget, run).await.ok().flatten(),
            };
            Ok((text, tokens))
        })
    }
}

pub(in crate::engine::engine) struct TurnTranscript<'a> {
    pub(in crate::engine::engine) agent: &'a AgentSpec,
    pub(in crate::engine::engine) model: &'a ModelRef,
    pub(in crate::engine::engine) attachments: &'a AttachmentData,
}
impl Transcript for TurnTranscript<'_> {
    fn messages<'a>(&'a self, p: &'a Projection) -> BoxFuture<'a, Result<Vec<Message>, ToolError>> {
        Box::pin(async move {
            Ok(projection_to_transcript(
                &self.agent.name,
                p,
                self.model,
                self.attachments,
            ))
        })
    }
}

pub(in crate::engine::engine) struct WindowTranscript;
impl Transcript for WindowTranscript {
    fn messages<'a>(&'a self, p: &'a Projection) -> BoxFuture<'a, Result<Vec<Message>, ToolError>> {
        Box::pin(async move { summary_messages(p).map_err(|e| ToolError::Other(e.to_string())) })
    }
}
