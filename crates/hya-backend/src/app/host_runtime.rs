//! App-layer [`HostRuntime`] implementation for native bundles.

use super::pending::{
    InteractionSnapshot, PendingEvent, PendingReceiver, PermissionReply, PermissionRequestView,
    PermissionRequests, QuestionRequestView, QuestionRequests,
};
use hya_native_v3_wire::domain::projection::INTERACTION_STARTERS_KEY;

use std::collections::BTreeSet;
use std::fmt::Display;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::task::{Context, Poll};

use crate::bundle::{Bundle, PreparedAgent};
use crate::core_kernel::CoreError;
use crate::engine::{
    AgentSpec, BundleApiCall, BundleApiError, CategoryRegistry, CreateSession, DrivenTurn,
    DrivenTurnAdmission, DrivenTurnEnd, ExplicitModelRoute, ExplicitModelRouteCandidate,
    ExplicitTurnRoute, FencedSidecars, HookChain, SessionEngine, SidecarEnvironment as _,
    StoreHostAdapter, TurnBinding, apply_agent_model_preference, resolve_configured_agent_model,
};
use crate::provider::{CompletionRequest, ReasoningEffort};
use crate::store::SessionStore;
use crate::tool::{AgentDef, host_runtime::*};
use futures::{StreamExt as _, future::BoxFuture};
use hya_native_v3_wire::domain::{
    ActorClaim, AgentName, Envelope, Event, EventSeq, FinishCause, FinishReason, Message,
    MessageId, ModelRef, OwnerRunId, PartProjection, ProjectChanges, ProjectId, Projection, Role,
    SessionId, SessionKind, TurnId,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::app::bundle_runtime::sidecar::environment::BundleSidecarEnvironment;

fn bad(m: impl Into<String>) -> HostError {
    HostError::InvalidInput(m.into())
}
fn unavail(e: impl Display) -> HostError {
    HostError::Unavailable(e.to_string())
}
fn denied(e: impl Display) -> HostError {
    HostError::PermissionDenied(e.to_string())
}
fn map_core(e: CoreError) -> HostError {
    match e {
        CoreError::Cancelled => HostError::Cancelled,
        CoreError::Invalid(m) => HostError::InvalidInput(m),
        CoreError::Store(err) => HostError::Storage(err.to_string()),
        CoreError::TurnAlreadyActive { .. } => unavail(e),
        CoreError::Tool(err) if matches!(&*err, crate::tool::ToolError::Overloaded(_)) => {
            unavail(err)
        }
        other => HostError::Internal(other.to_string()),
    }
}
fn map_turn(e: CoreError) -> HostError {
    match e {
        CoreError::Store(crate::store::StoreError::StaleBundleClaim { .. }) => {
            HostError::StaleClaim(e.to_string())
        }
        other => map_core(other),
    }
}

pub(crate) struct AppHostRuntime {
    storage: StoreHostAdapter,
    config_file: PathBuf,
    runtime_context: Option<HostRuntimeContext>,
    auth_file: Option<PathBuf>,
    models_file: Option<PathBuf>,
    default_agent: AgentSpec,
    categories: Arc<CategoryRegistry>,
    tokio_handle: tokio::runtime::Handle,
    engine: OnceLock<Weak<SessionEngine>>,
    interactions: OnceLock<HostControls>,
    sidecar_environment: OnceLock<Arc<BundleSidecarEnvironment>>,
    provider_kinds: OnceLock<Arc<arc_swap::ArcSwap<crate::app::provider_kinds::ProviderKinds>>>,
    #[cfg(unix)]
    governor: super::governor::Control,
    #[cfg(test)]
    declared_hooks: std::sync::RwLock<BTreeSet<String>>,
    pub(crate) fenced_sidecars: Arc<FencedSidecars>,
}

/// The server and native host must observe the same queues, catalog and handoff.
#[derive(Clone)]
pub(crate) struct HostControls {
    pub(crate) permissions: PermissionRequests,
    pub(crate) questions: QuestionRequests,
    pub(crate) rules: Option<Arc<dyn super::control::PermissionsControl>>,
    pub(crate) catalog_updates: tokio::sync::broadcast::Sender<Value>,
    pub(crate) metadata_epoch: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) drain_client: Arc<std::sync::Mutex<Option<Arc<crate::daemon_handoff::DrainClient>>>>,
}

struct HostContextFuture<F> {
    handle: tokio::runtime::Handle,
    future: std::mem::ManuallyDrop<F>,
}
impl<F: Future> Future for HostContextFuture<F> {
    type Output = F::Output;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };
        let _g = this.handle.enter();
        unsafe { Pin::new_unchecked(&mut *this.future) }.poll(cx)
    }
}
impl<F> Drop for HostContextFuture<F> {
    fn drop(&mut self) {
        let _g = self.handle.enter();
        unsafe { std::mem::ManuallyDrop::drop(&mut self.future) };
    }
}

fn empty_outcome(session: SessionId, turn_id: Option<TurnId>) -> TurnOutcome {
    TurnOutcome {
        session,
        turn_id,
        message_id: None,
        finish_reason: None,
        output_text: String::new(),
        error: None,
        route_outcomes: Vec::new(),
    }
}

async fn extract_turn_outcome(
    engine: &SessionEngine,
    session: SessionId,
    turn_id: Option<TurnId>,
    message: MessageId,
    result: Result<DrivenTurnEnd, CoreError>,
) -> Result<TurnOutcome, HostError> {
    let end = match result {
        Err(CoreError::Cancelled) if turn_id.is_some() => {
            DrivenTurnEnd::Finished(FinishReason::Cancelled)
        }
        other => other.map_err(map_turn)?,
    };
    let finish = match end {
        DrivenTurnEnd::Skipped => return Ok(empty_outcome(session, turn_id)),
        DrivenTurnEnd::SidecarLost => return Err(unavail(SIDECAR_LOST)),
        DrivenTurnEnd::SidecarLostStopFailed(e) => {
            return Err(unavail(format!(
                "{SIDECAR_LOST}; sidecar did not stop: {e}"
            )));
        }
        DrivenTurnEnd::Finished(finish) => finish,
    };
    let proj = engine
        .read_projection_shared(session)
        .await
        .map_err(map_core)?;
    let Some(msg) = proj
        .session
        .messages
        .iter()
        .rev()
        .find(|m| m.id == message && m.role == Role::Assistant)
    else {
        return Ok(TurnOutcome {
            finish_reason: Some(finish),
            ..empty_outcome(session, turn_id)
        });
    };
    let output_text = msg
        .parts
        .iter()
        .filter_map(|p| match p {
            PartProjection::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    Ok(TurnOutcome {
        session,
        turn_id,
        message_id: Some(msg.id),
        finish_reason: msg.finish,
        output_text,
        error: None,
        route_outcomes: Vec::new(),
    })
}

fn lease_fence(lease: &BundleClaimLease) -> Option<ActorClaim> {
    if lease.bundle != hya_native_v3_wire::domain::SESSION_FENCE_CLAIMS {
        return None;
    }
    Some(ActorClaim {
        actor_id: lease.resource_key.parse().ok()?,
        epoch: hya_native_v3_wire::domain::ActorEpoch::from_storage(lease.epoch),
        owner_run_id: serde_json::from_value(Value::String(lease.owner_id.clone())).ok()?,
    })
}

impl AppHostRuntime {
    // Native title/summarizer bundles report usage after a host-model call.
    // Their event names the model returned by that call. Price the side call
    // before it enters the log, not when rebuilding projections.
    fn price_side_call(router: &crate::provider::ProviderRouter, event: &mut Event) {
        if let Event::UsageRecorded {
            model,
            purpose:
                hya_native_v3_wire::domain::UsagePurpose::Title
                | hya_native_v3_wire::domain::UsagePurpose::Compaction,
            tokens,
            cost,
            ..
        } = event
        {
            *cost = router
                .route(model)
                .and_then(|route| route.capabilities().cost)
                .and_then(|price| price.usd_for(*tokens));
        }
    }

    pub(super) fn ports(self: &Arc<Self>) -> ports::HostPorts {
        ports::HostPorts {
            sessions: self.clone(),
            feed: self.clone(),
            catalog: self.clone(),
            agents: self.clone(),
            authorization: self.clone(),
            interactions: self.clone(),
            models: self.clone(),
            accounts: self.clone(),
            state: self.clone(),
            transient: self.clone(),
            status: self.clone(),
            ..ports::HostPorts::from_runtime(self.clone())
        }
    }

    pub fn new(
        store: SessionStore,
        owner_run_id: OwnerRunId,
        config_file: PathBuf,
        #[cfg(unix)] governor: super::governor::Control,
        default_agent: AgentSpec,
        categories: Arc<CategoryRegistry>,
    ) -> Self {
        Self {
            storage: StoreHostAdapter::new(store, owner_run_id),
            config_file,
            runtime_context: None,
            auth_file: None,
            models_file: None,
            default_agent,
            categories,
            tokio_handle: tokio::runtime::Handle::current(),
            engine: OnceLock::new(),
            interactions: OnceLock::new(),
            sidecar_environment: OnceLock::new(),
            provider_kinds: OnceLock::new(),
            #[cfg(unix)]
            governor,
            #[cfg(test)]
            declared_hooks: Default::default(),
            fenced_sidecars: Arc::default(),
        }
    }

    pub(crate) fn with_runtime_context(mut self, context: HostRuntimeContext) -> Self {
        self.runtime_context = Some(context);
        self
    }

    pub(crate) fn attach_provider_kinds(
        &self,
        kinds: Arc<arc_swap::ArcSwap<crate::app::provider_kinds::ProviderKinds>>,
    ) {
        let _ = self.provider_kinds.set(kinds);
    }

    #[cfg(test)]
    pub(crate) fn with_provider_kinds(
        self,
        kinds: Arc<crate::app::provider_kinds::ProviderKinds>,
    ) -> Self {
        let _ = self
            .provider_kinds
            .set(Arc::new(arc_swap::ArcSwap::from(kinds)));
        self
    }

    #[cfg(unix)]
    pub(crate) fn governor(&self) -> &super::governor::Control {
        &self.governor
    }
    #[cfg(test)]
    pub(crate) fn with_account_files(mut self, auth_file: PathBuf, models_file: PathBuf) -> Self {
        self.auth_file = Some(auth_file);
        self.models_file = Some(models_file);
        self
    }
    #[cfg(all(test, unix))]
    pub(crate) fn declare_native_v3_hook_points(&self, pts: &[String]) {
        self.declared_hooks
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(pts.iter().cloned());
    }
    #[cfg(unix)]
    pub(crate) fn subscribe_native_events(
        &self,
        interest: Arc<dyn Fn(&Envelope) -> bool + Send + Sync>,
    ) -> Result<broadcast::Receiver<Envelope>, HostError> {
        Ok(self.engine()?.bus().subscribe_filtered(interest))
    }
    pub(crate) fn attach_engine(&self, engine: &Arc<SessionEngine>) {
        let _ = self.engine.set(Arc::downgrade(engine));
    }
    pub(crate) fn attach_sidecar_environment(&self, sidecar: Arc<BundleSidecarEnvironment>) {
        let _ = self.sidecar_environment.set(sidecar);
    }
    pub(crate) fn driver(&self, name: &str) -> Option<Arc<dyn NativeDriver>> {
        self.engine().ok()?.runtime_registry().native_driver(name)
    }
    pub(crate) fn engine(&self) -> Result<Arc<SessionEngine>, HostError> {
        self.engine
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(|| unavail("session engine is not attached"))
    }
    fn on_host<F: Future>(&self, future: F) -> HostContextFuture<F> {
        let obs = self
            .engine
            .get()
            .and_then(Weak::upgrade)
            .is_some_and(|e| e.in_event_observer_context());
        let handle = if obs {
            tokio::runtime::Handle::current()
        } else {
            self.tokio_handle.clone()
        };
        HostContextFuture {
            handle,
            future: std::mem::ManuallyDrop::new(future),
        }
    }
    fn pin_proj(&self, session: SessionId) -> Option<crate::store::ProjectionPinGuard> {
        self.engine()
            .ok()
            .filter(|e| e.has_active_service_work(session))
            .map(|e| e.store().pin_projection(session))
    }
    async fn publish_and_close_archived(&self, appended: &[Envelope]) {
        if let Ok(e) = self.engine() {
            e.publish_envelopes(appended.to_vec());
        }
        for env in appended {
            if let Event::SessionArchived { session, .. } = &env.event {
                crate::tool::jobs::stop_archived(*session);
                self.fenced_sidecars.close_session(*session).await;
            }
        }
    }
    fn is_declared_hook(&self, engine: &SessionEngine, point: &str) -> bool {
        #[cfg(test)]
        if self
            .declared_hooks
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(point)
        {
            return true;
        }
        engine.runtime_registry().declares_native_hook(point)
    }

    async fn declared_hook_chain(
        &self,
        session: Option<SessionId>,
        point: &str,
    ) -> Result<HookChain, HostError> {
        self.on_host(async move {
            let engine = self.engine()?;
            let (wd, agent) = match session {
                Some(id) => {
                    let s = &ports::SessionRead::read_projection(self, id).await?.session;
                    let wd = s
                        .workdir
                        .as_deref()
                        .filter(|w| !w.is_empty())
                        .map_or_else(|| self.default_agent.workdir.clone(), PathBuf::from);
                    let ag = s.agent.as_ref().map_or_else(
                        || self.default_agent.name.as_str().to_owned(),
                        |a| a.as_str().to_owned(),
                    );
                    (wd, ag)
                }
                None => (
                    self.default_agent.workdir.clone(),
                    self.default_agent.name.as_str().to_owned(),
                ),
            };
            let b = match session {
                Some(s) => engine.bind_session_runtime(s, &wd).await,
                None => engine.bind_root_runtime(&wd).await,
            }
            .map_err(map_core)?;
            let owner = point.split_once(':').map(|(o, _)| o);
            let is_owner = b
                .resolve_agent(&agent)
                .is_some_and(|a| a.origin.bundle_id() == owner);
            let sel = b.bundle_hooks_for_agent(if is_owner {
                crate::engine::MAIN_AGENT_ID
            } else {
                &agent
            });
            let agless: Vec<_> = b
                .bundle_catalog()
                .bundles()
                .iter()
                .filter(|x| x.agents().is_empty() && Some(x.identity().id.as_str()) != owner)
                .flat_map(|x| b.bundle_hook_entries(&x.identity().id).iter().cloned())
                .collect();
            let mut entries = engine.process_hooks().entries().to_vec();
            for e in b
                .native_hooks()
                .cloned()
                .chain(b.global_plugin_hooks())
                .chain(agless)
                .chain(sel)
                .chain(
                    owner
                        .into_iter()
                        .flat_map(|o| b.bundle_hook_entries(o).iter().cloned()),
                )
            {
                if !entries.iter().any(|x| Arc::ptr_eq(x.hook(), e.hook())) {
                    entries.push(e);
                }
            }
            let hooks = HookChain::new(entries);
            if !hooks.declares(point) && !self.is_declared_hook(&engine, point) {
                return Err(bad(format!(
                    "no loaded bundle declares hook point `{point}`"
                )));
            }
            Ok(hooks)
        })
        .await
    }

    async fn spawn_session_inner(
        &self,
        req: TurnSpawnRequest,
        starter: Option<&str>,
        started: Option<TurnStarted>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        if cancel.is_cancelled() {
            return Err(HostError::Cancelled);
        }
        let engine = self.engine()?;
        let pm = match req.parent {
            Some(p) => ports::SessionRead::session_metadata(self, p)
                .await
                .ok()
                .flatten(),
            None => None,
        };
        let wd = req
            .workdir
            .or_else(|| {
                pm.as_ref()
                    .and_then(|m| m.workdir.as_ref())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| self.default_agent.workdir.clone());
        let model = req
            .model
            .or_else(|| pm.as_ref().and_then(|m| m.model.clone()))
            .unwrap_or_else(|| self.default_agent.model.clone());
        let child = engine
            .create_with_options(
                None,
                CreateSession {
                    parent: req.parent,
                    agent: req.agent.clone(),
                    model: model.clone(),
                    workdir: wd.to_string_lossy().into_owned(),
                    project: None,
                    kind: SessionKind::Project,
                    additional_roots: Vec::new(),
                },
                req.metadata,
                false,
                starter,
            )
            .await
            .map_err(map_core)?;
        // If this process is a draining Tier 2 predecessor, immediately pin the newly
        // spawned subagent session so its turns & events stay isolated in this generation.
        if let Some(dc) = self
            .interactions
            .get()
            .and_then(|q| q.drain_client.lock().ok().and_then(|g| g.clone()))
        {
            dc.pin_sessions(vec![child]).await;
        }
        let lease = engine.try_begin_turn(child).map_err(map_turn)?;
        let turn_id = lease.turn_id();
        if let Some(started) = started {
            started(child, turn_id).await?;
        }
        let b = engine
            .bind_session_runtime(req.parent.unwrap_or(child), &wd)
            .await
            .map_err(map_core)?;
        engine
            .capture_session_bundle_hooks(child, &b, req.agent.as_str())
            .await;
        engine
            .admit_user_prompt_with_binding(None, child, req.prompt, &b, req.agent.as_str())
            .await
            .map_err(map_core)?;
        let spec = AgentSpec {
            name: req.agent,
            model,
            system_prompt: self.default_agent.system_prompt.clone(),
            workdir: wd,
            reasoning: self.default_agent.reasoning,
        };
        let turn = DrivenTurn {
            agent: spec,
            binding: b,
            resolved: None,
            claim: None,
            guidance: None,
            route: None,
            lease: Some(lease),
            admitted_prompt: None,
        };
        let message = MessageId::new();
        let result = engine
            .run_driven_turn_with_admission(
                child,
                turn,
                &self.fenced_sidecars,
                None,
                cancel,
                message,
            )
            .await;
        extract_turn_outcome(&engine, child, Some(turn_id), message, result).await
    }

    async fn run_turn_inner(
        &self,
        req: TurnStartRequest,
        starter: Option<&str>,
        admission: Option<Arc<dyn TurnAdmission>>,
        started: Option<TurnStarted>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        if cancel.is_cancelled() {
            return Err(HostError::Cancelled);
        }
        let (engine, session) = (self.engine()?, req.session);
        let meta = ports::SessionRead::session_metadata(self, session).await?;
        let wd = meta
            .as_ref()
            .and_then(|m| m.workdir.as_deref())
            .filter(|w| !w.is_empty())
            .map_or_else(|| self.default_agent.workdir.clone(), PathBuf::from);
        let agent = req
            .agent
            .or_else(|| meta.as_ref().and_then(|m| m.agent.clone()))
            .unwrap_or_else(|| self.default_agent.name.clone());
        let (fenced, has_adm) = (req.actor_claim.is_some(), admission.is_some());
        let lease = match req.start {
            TurnStart::Always => engine
                .begin_turn(session, &cancel)
                .await
                .map_err(map_turn)?,
            TurnStart::IfIdle => match engine.try_begin_session_turn(session).await {
                Ok(l) => Some(l),
                Err(CoreError::Cancelled) if !fenced && req.prompt.is_none() => None,
                Err(CoreError::TurnAlreadyActive { .. }) => {
                    return Err(HostError::Conflict(format!(
                        "session `{session}` has an active turn"
                    )));
                }
                Err(e) => return Err(map_turn(e)),
            },
        };
        if lease.is_none() && (fenced || req.prompt.is_some() || cancel.is_cancelled()) {
            return Err(HostError::Cancelled);
        }
        let turn_id = lease.as_ref().map(|lease| lease.turn_id());
        if let (Some(started), Some(turn_id)) = (started, turn_id) {
            started(session, turn_id).await?;
        }
        let (binding, spec, resolved) = if fenced {
            let parent = meta.as_ref().and_then(|m| m.parent).ok_or_else(|| {
                bad(format!(
                    "fenced turn on `{session}`, which has no parent session"
                ))
            })?;
            let lr = lease.as_ref().ok_or(HostError::Cancelled)?;
            let pb = engine
                .prepare_fenced_turn_runtime(lr, parent, &wd)
                .await
                .map_err(map_core)?;
            let (mut s, r, p) =
                self.resolve_member(&engine, &pb, &wd, None, &agent, req.route.as_ref())?;
            if let Some(sys) = req.system_override {
                s.system_prompt = sys;
            }
            if let Some(m) = req.model {
                s.model = m;
            }
            (pb, s, Some((r, p)))
        } else {
            let b = match &lease {
                Some(l) => engine.prepare_turn_runtime(l).await,
                None => engine.bind_session_runtime(session, &wd).await,
            }
            .map_err(map_core)?;
            let model = req
                .model
                .or_else(|| meta.as_ref().and_then(|m| m.model.clone()))
                .unwrap_or_else(|| self.default_agent.model.clone());
            let sys = req
                .system_override
                .unwrap_or_else(|| self.default_agent.system_prompt.clone());
            (
                b,
                AgentSpec {
                    name: agent.clone(),
                    model,
                    system_prompt: sys,
                    workdir: wd,
                    reasoning: self.default_agent.reasoning,
                },
                None,
            )
        };
        let admitted_prompt = if let Some(prompt) = req.prompt {
            let id = engine
                .admit_user_prompt_with_binding(
                    req.actor_claim.as_ref(),
                    session,
                    prompt,
                    &binding,
                    agent.as_str(),
                )
                .await
                .map_err(map_turn)?;
            fenced.then_some(id)
        } else if fenced || has_adm {
            None
        } else {
            let p = engine
                .read_projection_shared(session)
                .await
                .map_err(map_core)?;
            p.session
                .messages
                .last()
                .filter(|m| m.role == Role::User)
                .map(|m| m.id)
        };
        let adm_err: Arc<Mutex<Option<HostError>>> = Arc::default();
        let starter = starter
            .filter(|bundle| {
                meta.as_ref().is_none_or(|m| {
                    !m.metadata
                        .get(INTERACTION_STARTERS_KEY)
                        .and_then(Value::as_array)
                        .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some(*bundle)))
                })
            })
            .map(str::to_owned);
        if admission.is_none()
            && lease.is_some()
            && let Some(bundle) = &starter
        {
            engine
                .emit_for_actor(
                    req.actor_claim.as_ref(),
                    session,
                    Event::InteractionStarterRecorded {
                        session,
                        bundle: bundle.clone(),
                    },
                )
                .await
                .map_err(map_core)?;
        }
        let driven_adm = admission.map(|adm| {
            let slot = Arc::clone(&adm_err);
            let engine = engine.clone();
            let claim = req.actor_claim;
            let cb: DrivenTurnAdmission = Box::new(move |cancel| {
                Box::pin(async move {
                    let prompt = adm.admit(turn_id, cancel.clone()).await.map_err(|e| {
                        if cancel.is_cancelled() && matches!(e, HostError::Cancelled) {
                            return CoreError::Cancelled;
                        }
                        let m = e.to_string();
                        *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(e);
                        CoreError::Invalid(m)
                    })?;
                    if prompt.is_some()
                        && let Some(bundle) = starter
                    {
                        engine
                            .emit_for_actor(
                                claim.as_ref(),
                                session,
                                Event::InteractionStarterRecorded { session, bundle },
                            )
                            .await?;
                    }
                    Ok(prompt)
                })
            });
            cb
        });
        let route = req.route.as_ref().map(|r| {
            ExplicitTurnRoute::new(ExplicitModelRoute {
                candidates: r
                    .candidates
                    .iter()
                    .map(|c| ExplicitModelRouteCandidate {
                        model: c.model.clone(),
                        reasoning: ReasoningEffort::parse(&c.reasoning)
                            .unwrap_or(ReasoningEffort::Off),
                    })
                    .collect(),
                selected_index: r.selected_index,
            })
        });
        let turn = DrivenTurn {
            agent: spec,
            binding,
            resolved,
            claim: req.actor_claim,
            guidance: req.guidance.map(Arc::from),
            route: route.clone(),
            lease,
            admitted_prompt,
        };
        let message = MessageId::new();
        let result = engine
            .run_driven_turn_with_admission(
                session,
                turn,
                &self.fenced_sidecars,
                driven_adm,
                cancel,
                message,
            )
            .await;
        if result.is_err()
            && let Some(err) = adm_err
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
        {
            return Err(err);
        }
        let mut out = extract_turn_outcome(&engine, session, turn_id, message, result).await?;
        out.route_outcomes = route
            .as_ref()
            .map_or_else(Vec::new, ExplicitTurnRoute::outcomes);
        Ok(out)
    }

    async fn invoke_api_with_offers(
        &self,
        c: BundleApiInvocation,
    ) -> Result<(BundleApiResult, Vec<Event>), HostError> {
        self.on_host(async move {
            let call = BundleApiCall {
                bundle: c.bundle,
                method: c.method,
                session: c.session,
                path: c.path,
                query: c.query,
                body: c.body,
            };
            let out = self
                .engine()?
                .invoke_bundle_api(call)
                .await
                .map_err(|e| match e {
                    BundleApiError::NotFound { .. } | BundleApiError::SessionNotFound(_) => {
                        HostError::NotFound(e.to_string())
                    }
                    BundleApiError::BadRequest(m) => bad(m),
                    BundleApiError::MethodNotAllowed { .. } => bad(e.to_string()),
                    BundleApiError::Failed { .. } | BundleApiError::Core(_) => {
                        HostError::Internal(e.to_string())
                    }
                })?;
            Ok((
                BundleApiResult {
                    status: out.status,
                    body: out.body,
                },
                out.prepared_events,
            ))
        })
        .await
    }
}

impl super::job_sink::JobHost for AppHostRuntime {
    fn record_job_event(
        &self,
        session: SessionId,
        event: Event,
    ) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            self.append_events(session, None, vec![event])
                .await
                .map(|_| ())
        })
    }
    fn job_busy(&self, session: SessionId) -> BoxFuture<'_, bool> {
        Box::pin(
            async move { matches!(self.turn_status(session).await, Ok(TurnStatus::Running(_))) },
        )
    }
    fn can_wake(&self, session: SessionId) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            matches!(ports::SessionRead::session_metadata(self, session).await, Ok(Some(m)) if !m.archived)
        })
    }
    fn try_start(&self, request: TurnStartRequest) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            self.run_turn(request, CancellationToken::new())
                .await
                .map(|_| ())
        })
    }
}

macro_rules! host_storage {
    ($($fn_name:ident ( $($arg:ident : $ty:ty),* ) -> $ret:ty => ($($call:expr),*);)*) => {
        $(fn $fn_name<'a>(&'a self, $($arg: $ty),*) -> BoxFuture<'a, Result<$ret, HostError>> {
            Box::pin(async move {
                $(let $arg = $arg.to_owned();)*
                self.on_host(async move { self.storage.$fn_name($($call),*).await }).await
            })
        })*
    };
}

macro_rules! host_on {
    ($self:ident; $($fn_name:ident ( $($arg:ident : $ty:ty),* ) -> $ret:ty { $($body:tt)* })*) => {
        $(fn $fn_name<'a>(&'a $self, $($arg: $ty),*) -> BoxFuture<'a, Result<$ret, HostError>> {
            Box::pin(async move { $self.on_host(async move { $($body)* }).await })
        })*
    };
}

macro_rules! host_async {
    ($self:ident; $($fn_name:ident ( $($arg:ident : $ty:ty),* ) -> $ret:ty { $($body:tt)* })*) => {
        $(fn $fn_name<'a>(&'a $self, $($arg: $ty),*) -> BoxFuture<'a, Result<$ret, HostError>> {
            Box::pin(async move { $($body)* })
        })*
    };
}

mod sessions;

mod catalog;
mod interactions;

mod accounts;
mod models;

mod state;

impl HostRuntime for AppHostRuntime {
    host_storage! {
        acquire_claim(r: BundleClaimRequest) -> BundleClaimLease => (r);
        renew_claim(l: &'a BundleClaimLease, t: u64) -> BundleClaimLease => (&l, t);
        read_claim(b: &'a str, k: &'a str) -> Option<BundleClaimLease> => (&b, &k);
        list_claims(b: &'a str) -> Vec<BundleClaimLease> => (&b);
    }
    host_on! { self;
        append_events(session: SessionId, claim: Option<ActorClaim>, events: Vec<Event>) -> Vec<Envelope> {
            let _p = self.pin_proj(session);
            let mut events = events;
            if let Ok(engine) = self.engine() {
                let router = engine.provider_router_for_session(Some(session));
                for event in &mut events { Self::price_side_call(&router, event); }
            }
            let app = self.storage.append_events(session, claim, events).await?;
            self.publish_and_close_archived(&app).await;
            Ok(app)
        }
        append_batch(batch: AppendBatch) -> AppendedBatch {
            let fences: Vec<_> = batch.release.iter().filter_map(lease_fence).collect();
            let mut batch = batch;
            if let Ok(engine) = self.engine() {
                for (sid, event) in &mut batch.events {
                    let router = engine.provider_router_for_session(Some(*sid));
                    Self::price_side_call(&router, event);
                }
            }
            let app = self.storage.append_batch(batch).await?;
            self.publish_and_close_archived(&app.envelopes).await;
            for f in &fences { self.fenced_sidecars.release(f).await; }
            Ok(app)
        }
        release_claim(lease: &'a BundleClaimLease) -> () {
            self.storage.release_claim(lease).await?;
            if let Some(f) = lease_fence(lease) { self.fenced_sidecars.release(&f).await; }
            Ok(())
        }
        run_turn(req: TurnStartRequest, cancel: CancellationToken) -> TurnOutcome { self.run_turn_inner(req, None, None, None, cancel).await }
        run_turn_with_admission(req: TurnStartRequest, adm: Arc<dyn TurnAdmission>, cancel: CancellationToken) -> TurnOutcome { self.run_turn_inner(req, None, Some(adm), None, cancel).await }
        stop_fenced_sidecar(claim: ActorClaim) -> () { self.fenced_sidecars.release_checked(&claim).await.map_err(map_core) }
        spawn_session_and_run(req: TurnSpawnRequest, cancel: CancellationToken) -> TurnOutcome { self.spawn_session_inner(req, None, None, cancel).await }
        spawn_bundle_session_and_run(bundle: &'a str, req: TurnSpawnRequest, started: Option<TurnStarted>, cancel: CancellationToken) -> TurnOutcome { self.spawn_session_inner(req, Some(bundle), started, cancel).await }
        run_bundle_turn(bundle: &'a str, req: TurnStartRequest, adm: Option<Arc<dyn TurnAdmission>>, started: Option<TurnStarted>, cancel: CancellationToken) -> TurnOutcome { self.run_turn_inner(req, Some(bundle), adm, started, cancel).await }
        user_text(session: SessionId, text: String) -> String { self.engine()?.user_text_for(session, text).await.map_err(map_core) }
        invoke_hook(session: Option<SessionId>, point: &'a str, input: Value) -> Option<Value> {
            Ok(self.declared_hook_chain(session, point).await?.invoke_declared_in(session, point, input).await)
        }
    }
    host_async! { self;
        append_extension_event(session: SessionId, bundle: &'a str, kind: &'a str, payload: Value, claim: Option<ActorClaim>) -> Envelope {
            let ev = Event::Extension { session, bundle: bundle.into(), kind: kind.into(), payload };
            self.append_events(session, claim, vec![ev]).await?.pop().ok_or_else(|| HostError::Internal("append_extension_event produced no envelope".into()))
        }
        cancel_turn(session: SessionId, reason: Option<String>, turn_id: Option<String>) -> bool {
            if turn_id.as_ref().is_some_and(|id| id.trim().is_empty()) {
                return Err(bad("turn_id must not be blank"));
            }
            let cause = reason.map_or(FinishCause::UserCancel, |r| serde_json::from_value(Value::String(r)).unwrap_or(FinishCause::Other));
            let engine = self.engine()?;
            Ok(match turn_id.as_deref() {
                Some(id) => engine.cancel_turn_with_id(session, cause, id),
                None => engine.cancel_turn(session, cause),
            })
        }
        turn_status(session: SessionId) -> TurnStatus { Ok(self.engine()?.active_turn_id(session).map_or(TurnStatus::Idle, TurnStatus::Running)) }
        publish_extension(session: SessionId, bundle: &'a str, kind: &'a str, payload: Value) -> () {
            let _ = self.append_extension_event(session, bundle, kind, payload, None).await?; Ok(())
        }
        has_bundle(bundle_id: &'a str) -> bool { Ok(self.get_bundle(bundle_id).await?.is_some()) }
        invoke_bundle_api(call: BundleApiInvocation) -> BundleApiResult { self.invoke_api_with_offers(call).await.map(|(r, _)| r) }
        has_hook(session: Option<SessionId>, point: &'a str) -> bool { Ok(self.declared_hook_chain(session, point).await?.declares(point)) }
    }
    fn session_exists<'a>(&'a self, session: SessionId) -> ports::Call<'a, bool> {
        ports::SessionRead::session_exists(self, session)
    }
    fn read_events<'a>(
        &'a self,
        session: SessionId,
        after: Option<EventSeq>,
        limit: Option<usize>,
    ) -> ports::Call<'a, Vec<Envelope>> {
        ports::SessionRead::read_events(self, session, after, limit)
    }
    fn read_projection<'a>(&'a self, session: SessionId) -> ports::Call<'a, Arc<Projection>> {
        ports::SessionRead::read_projection(self, session)
    }
    fn session_metadata<'a>(
        &'a self,
        session: SessionId,
    ) -> ports::Call<'a, Option<SessionSummaryMeta>> {
        ports::SessionRead::session_metadata(self, session)
    }
    fn find_sessions_with_extension<'a>(
        &'a self,
        bundle: &'a str,
        kind: &'a str,
    ) -> ports::Call<'a, Vec<SessionId>> {
        ports::SessionRead::find_sessions_with_extension(self, bundle, kind)
    }
    fn project_changes<'a>(
        &'a self,
        project: ProjectId,
        since: i64,
        limit: usize,
        exclude: Option<SessionId>,
    ) -> ports::Call<'a, ProjectChanges> {
        ports::SessionRead::project_changes(self, project, since, limit, exclude)
    }
    fn allowed_workspace_roots<'a>(&'a self) -> ports::Call<'a, Vec<PathBuf>> {
        ports::SessionRead::allowed_workspace_roots(self)
    }
    fn subscribe(&self) -> Result<broadcast::Receiver<Envelope>, HostError> {
        ports::EventFeed::subscribe(self)
    }
    fn get_bundle<'a>(&'a self, id: &'a str) -> ports::Call<'a, Option<Bundle>> {
        ports::OfflineCatalogRead::get_bundle(self, id)
    }
    fn bundle_config<'a>(&'a self, id: &'a str) -> ports::Call<'a, Value> {
        ports::OfflineCatalogRead::bundle_config(self, id)
    }
    fn runtime_context<'a>(&'a self) -> ports::Call<'a, Option<HostRuntimeContext>> {
        ports::OfflineCatalogRead::runtime_context(self)
    }
    fn resolve_scope_catalog<'a>(
        &'a self,
        session: Option<SessionId>,
        directory: Option<&'a Path>,
    ) -> ports::Call<'a, ScopeCatalogSnapshot> {
        ports::OfflineCatalogRead::resolve_scope_catalog(self, session, directory)
    }
    fn get_agent<'a>(
        &'a self,
        name: &'a AgentName,
        session: Option<SessionId>,
    ) -> ports::Call<'a, Option<PreparedAgent>> {
        ports::AgentCatalog::get_agent(self, name, session)
    }
    fn global_config<'a>(&'a self) -> ports::Call<'a, Value> {
        ports::AgentCatalog::global_config(self)
    }
    fn agent_call_options<'a>(
        &'a self,
        session: SessionId,
        agent: &'a AgentName,
    ) -> ports::Call<'a, Option<AgentCallOptions>> {
        ports::AgentCatalog::agent_call_options(self, session, agent)
    }
    fn authorize_agent_run<'a>(
        &'a self,
        session: SessionId,
        caller: &'a AgentName,
        agent: &'a AgentName,
    ) -> ports::Call<'a, ()> {
        ports::Authorization::authorize_agent_run(self, session, caller, agent)
    }
    fn authorize_permission<'a>(
        &'a self,
        action: crate::tool::Action,
        resource: crate::tool::Resource,
        tool: Option<&'a str>,
        read_only: bool,
    ) -> ports::Call<'a, ()> {
        ports::Authorization::authorize_permission(self, action, resource, tool, read_only)
    }
    fn list_interactions<'a>(
        &'a self,
        bundle: &'a str,
        session: Option<SessionId>,
    ) -> ports::Call<'a, Vec<PendingInteraction>> {
        ports::Interactions::list_interactions(self, bundle, session)
    }
    fn respond_interaction<'a>(
        &'a self,
        bundle: &'a str,
        request: InteractionResponse,
    ) -> ports::Call<'a, ()> {
        ports::Interactions::respond_interaction(self, bundle, request)
    }
    fn complete<'a>(
        &'a self,
        request: ModelCallRequest,
        cancel: CancellationToken,
    ) -> ports::Call<'a, ModelCallResponse> {
        ports::ModelCalls::complete(self, request, cancel)
    }
    fn stream<'a>(
        &'a self,
        request: ModelCallRequest,
        cancel: CancellationToken,
    ) -> ports::Call<'a, mpsc::Receiver<Result<ModelStreamChunk, HostError>>> {
        ports::ModelCalls::stream(self, request, cancel)
    }
    fn compact_window<'a>(
        &'a self,
        model: &'a ModelRef,
        messages: &'a [Message],
    ) -> ports::Call<'a, Option<String>> {
        ports::ModelCalls::compact_window(self, model, messages)
    }
    fn resolve_model_route<'a>(
        &'a self,
        entries: &'a [ModelRouteEntry],
    ) -> ports::Call<'a, ResolvedModelRoute> {
        ports::ModelCalls::resolve_model_route(self, entries)
    }
    fn model_catalog<'a>(&'a self) -> ports::Call<'a, ModelCatalogSnapshot> {
        ports::ModelCalls::model_catalog(self)
    }
    fn list_provider_accounts<'a>(
        &'a self,
        provider: Option<&'a str>,
    ) -> ports::Call<'a, Vec<(String, Vec<ProviderAccountCandidate>)>> {
        ports::ProviderAccounts::list_provider_accounts(self, provider)
    }
    fn set_active_provider_account<'a>(
        &'a self,
        provider: &'a str,
        account: &'a str,
    ) -> ports::Call<'a, ProviderAccountCandidate> {
        ports::ProviderAccounts::set_active_provider_account(self, provider, account)
    }
    fn probe_provider_account<'a>(
        &'a self,
        provider: &'a str,
        account: &'a str,
    ) -> ports::Call<'a, ProviderAccountProbeResult> {
        ports::ProviderAccounts::probe_provider_account(self, provider, account)
    }
    fn get_state<'a>(
        &'a self,
        bundle: &'a str,
        scope: &'a str,
        key: &'a str,
    ) -> ports::Call<'a, Option<BundleStateEntry>> {
        ports::BundleState::get_state(self, bundle, scope, key)
    }
    fn put_state<'a>(
        &'a self,
        bundle: &'a str,
        scope: &'a str,
        key: &'a str,
        value: Value,
        expected_version: Option<u64>,
    ) -> ports::Call<'a, BundleStateEntry> {
        ports::BundleState::put_state(self, bundle, scope, key, value, expected_version)
    }
    fn get_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
    ) -> Result<Option<Value>, HostError> {
        ports::TransientState::get_transient_state(self, bundle, session, key)
    }
    fn set_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
        value: Option<Value>,
    ) -> Result<(), HostError> {
        ports::TransientState::set_transient_state(self, bundle, session, key, value)
    }
    fn subscribe_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
    ) -> Result<tokio::sync::watch::Receiver<Option<Value>>, HostError> {
        ports::TransientState::subscribe_transient_state(self, bundle, session, key)
    }
    fn runtime_owner_id(&self) -> Option<OwnerRunId> {
        ports::RuntimeStatus::runtime_owner_id(self)
    }
    fn drain_cause(&self) -> Option<FinishCause> {
        ports::RuntimeStatus::drain_cause(self)
    }
}

#[cfg(unix)]
impl crate::tool_loader::PreparedApi for AppHostRuntime {
    fn invoke<'a>(
        &'a self,
        call: BundleApiInvocation,
    ) -> BoxFuture<'a, Result<crate::tool_loader::PreparedApiReply, HostError>> {
        Box::pin(self.invoke_api_with_offers(call))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::engine::{AgentCatalog, EventBus, RuntimeRegistry};
    use crate::provider::ProviderRouter;
    use crate::provider_test_support::{FakeProvider, FakeStep};
    use crate::tool::{PermissionPlane, PermissionPolicy, ToolRegistry};

    #[tokio::test]
    async fn host_polls_and_drops_on_its_runtime_unless_in_an_observer() {
        use tokio::runtime::{Handle, Id};

        struct Record<'a> {
            log: &'a Mutex<Vec<(Id, &'static str)>>,
            ready: bool,
        }
        impl Future for Record<'_> {
            type Output = ();
            fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
                let id = Handle::current().id();
                self.log.lock().unwrap().push((id, "poll"));
                if self.ready {
                    self.log.lock().unwrap().push((id, "complete"));
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }
        }
        impl Drop for Record<'_> {
            fn drop(&mut self) {
                self.log
                    .lock()
                    .unwrap()
                    .push((Handle::current().id(), "drop"));
            }
        }
        fn probe(host: &AppHostRuntime, expected: Id) {
            let before = Handle::current().id();
            let log = Mutex::new(Vec::new());
            for ready in [true, false] {
                let mut fut = Box::pin(host.on_host(Record { log: &log, ready }));
                let mut cx = Context::from_waker(std::task::Waker::noop());
                assert_eq!(fut.as_mut().poll(&mut cx).is_ready(), ready);
                drop(fut);
                assert_eq!(Handle::current().id(), before);
            }
            assert_eq!(
                log.into_inner().unwrap(),
                [
                    (expected, "poll"),
                    (expected, "complete"),
                    (expected, "drop"),
                    (expected, "poll"),
                    (expected, "drop"),
                ]
            );
        }
        struct Observer(Weak<AppHostRuntime>, Mutex<Vec<Id>>);
        impl NativeHook for Observer {
            fn id(&self) -> &'static str {
                "runtime-observer"
            }
            fn hook_points(&self) -> &[HookPoint] {
                &[HookPoint::EventObserve]
            }
            fn on_event(&self, _: &Envelope) {
                let host = self.0.upgrade().unwrap();
                let here = Handle::current().id();
                assert_ne!(here, host.tokio_handle.id());
                probe(&host, here);
                self.1.lock().unwrap().push(here);
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::connect_memory().await.unwrap();
        let host = Arc::new(AppHostRuntime::new(
            store.clone(),
            OwnerRunId::new(),
            dir.path().join("config.toml"),
            #[cfg(unix)]
            Default::default(),
            crate::fixtures::agent(crate::engine::BARE_AGENT_ID, "fake", dir.path().into()),
            Arc::new(CategoryRegistry::default()),
        ));
        let ports = host.ports();
        assert!(matches!(
            ports.feed.subscribe(),
            Err(HostError::Unavailable(_))
        ));
        let observer = Arc::new(Observer(Arc::downgrade(&host), Mutex::new(Vec::new())));
        let catalog = crate::bundle::BundleCatalog::from_verified_catalogs(&[]).unwrap();
        let engine = Arc::new(
            SessionEngine::new(
                store,
                FakeProvider::scripted(vec![]).router(),
                Arc::new(RuntimeRegistry::from_snapshot(
                    ToolRegistry::default().snapshot(),
                    Arc::new(AgentCatalog::new(Arc::new(catalog)).unwrap()),
                )),
                PermissionPlane::new(PermissionPolicy::default()).0,
                EventBus::default(),
            )
            .with_hooks(observer.clone()),
        );
        let engine_weak = Arc::downgrade(&engine);
        let count = Arc::strong_count(&engine);
        host.attach_engine(&engine);
        let facade: Arc<dyn HostRuntime> = Arc::new(host.ports());
        assert_eq!(Arc::strong_count(&engine), count);
        assert!(facade.subscribe().is_ok());
        let here = Handle::current().id();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let other = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap();
                let _entered = other.enter();
                assert_ne!(Handle::current().id(), here);
                probe(&host, here);
            });
        });
        engine.publish_envelopes(vec![Envelope {
            seq: EventSeq(1),
            ts_millis: 1,
            event: Event::SessionTitled {
                session: SessionId::new(),
                title: "probe".into(),
            },
        }]);
        engine.flush_event_observers().await;
        assert_eq!(observer.1.lock().unwrap().len(), 1);
        drop(engine);
        assert!(engine_weak.upgrade().is_none());
        assert!(matches!(facade.subscribe(), Err(HostError::Unavailable(_))));
    }

    #[tokio::test]
    async fn host_runtime_config_catalog_and_model_handoff() {
        let dir = std::env::temp_dir().join(format!("hya-app-host-runtime-{}", SessionId::new()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let config_file = dir.join("config.toml");
        tokio::fs::write(
            &config_file,
            "schema_version = 3\n[references.docs]\npath = \"./docs\"\n",
        )
        .await
        .unwrap();
        let prepared = crate::bundle::prepare::prepare_package(crate::bundle::BundleSource::new(
            "native",
            vec![
                crate::bundle::SourceFile::new(
                    "bundle.yaml",
                    "kind: Bundle\nschema_version: 2\nidentity: { id: test/native, version: 1.0.0, publisher: test }\nruntime: { kind: native, abi_version: 3, library: native/library.so }\n",
                ),
                crate::bundle::SourceFile::new("native/library.so", vec![0x7f, b'E', b'L', b'F']),
            ],
        ))
        .unwrap();
        let mut expected = prepared.bundles()[0].clone();
        for r in &mut expected.extensions {
            r.binary_base64 = None;
        }
        let store = SessionStore::connect_memory().await.unwrap();
        let steps = vec![
            FakeStep::Reasoning("brief".into()),
            FakeStep::Text("hand".into()),
            FakeStep::Text("off".into()),
            FakeStep::Usage(hya_native_v3_wire::domain::TokenUsage {
                output: 17,
                ..Default::default()
            }),
            FakeStep::Finish(FinishReason::Stop),
        ];
        let router = FakeProvider::scripted_turns(vec![
            steps.clone(),
            steps,
            vec![FakeStep::Text("pending".into()); 128],
        ])
        .router();
        let build = |pure: bool| {
            let agent = crate::fixtures::agent(crate::engine::BARE_AGENT_ID, "fake", dir.clone());
            let host = Arc::new(
                AppHostRuntime::new(
                    store.clone(),
                    OwnerRunId::new(),
                    config_file.clone(),
                    #[cfg(unix)]
                    Default::default(),
                    agent,
                    Arc::new(CategoryRegistry::default()),
                )
                .with_runtime_context(HostRuntimeContext {
                    profile: "default".into(),
                    config_file: config_file.clone(),
                    config_dir: dir.clone(),
                    state_dir: dir.join("state"),
                    profile_state_dir: dir.join("state"),
                    process_kind: HostProcessKind::Cli,
                }),
            );
            let cat = crate::bundle::BundleCatalog::from_verified_catalogs(&[&prepared]).unwrap();
            let engine = Arc::new(
                SessionEngine::new(
                    store.clone(),
                    Arc::clone(&router),
                    Arc::new(RuntimeRegistry::from_snapshot(
                        ToolRegistry::default().snapshot(),
                        Arc::new(AgentCatalog::new(Arc::new(cat)).unwrap()),
                    )),
                    PermissionPlane::new(PermissionPolicy::default()).0,
                    EventBus::default(),
                )
                .with_pure_context(pure),
            );
            host.attach_engine(&engine);
            (host, engine)
        };
        let (host, engine) = build(false);
        assert_eq!(
            host.global_config().await.unwrap()["references"]["docs"]["path"],
            "./docs"
        );
        assert_eq!(
            host.get_bundle("test/native").await.unwrap(),
            Some(expected.clone())
        );
        assert_eq!(
            host.resolve_scope_catalog(None, Some(&dir))
                .await
                .unwrap()
                .bundles,
            [expected]
        );
        let req = ModelCallRequest {
            model: None,
            system: None,
            messages: Vec::new(),
            tools: Vec::new(),
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
            json_schema: None,
            purpose: None,
        };
        let ports = host.ports();
        let response = ports
            .complete(req.clone(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(response.text, "handoff");
        assert_eq!(response.reasoning.as_deref(), Some("brief"));
        assert_eq!(response.usage.unwrap().output, 17);
        let mut stream = ports
            .models
            .stream(req.clone(), CancellationToken::new())
            .await
            .unwrap();
        let (mut text, mut reasoning, mut usage, mut finish) =
            (String::new(), String::new(), None, None);
        while let Some(c) = stream.recv().await {
            match c.unwrap() {
                ModelStreamChunk::TextDelta(t) => text.push_str(&t),
                ModelStreamChunk::ReasoningDelta(t) => reasoning.push_str(&t),
                ModelStreamChunk::Usage(u) => usage = Some(u),
                ModelStreamChunk::Finished(f) => finish = Some(f),
                ModelStreamChunk::ToolCall(_) => unreachable!(),
            }
        }
        assert_eq!(
            (text, Some(reasoning), usage, finish),
            (
                response.text,
                response.reasoning,
                response.usage,
                Some(response.finish_reason)
            )
        );
        assert_eq!(
            engine.stream_governor_metrics().map(|t| t.streams.admitted),
            [0, 2, 0]
        );
        let model = ports.models.model_catalog().await.unwrap().default_model;
        assert_eq!(model, response.model);
        assert!(
            ports
                .models
                .compact_window(&model, &[])
                .await
                .unwrap()
                .is_none()
        );
        let entry = ModelRouteEntry {
            model,
            reasoning: None,
        };
        let route = ports
            .models
            .resolve_model_route(std::slice::from_ref(&entry))
            .await
            .unwrap();
        assert_eq!(route.candidates[route.selected_index].model, entry.model);
        assert!(matches!(
            ports
                .models
                .resolve_model_route(&[entry.clone(), entry])
                .await,
            Err(HostError::InvalidInput(_))
        ));

        // Let the producer reach the channel's backpressure limit, then cancel.
        let cancel = CancellationToken::new();
        let mut rx = ports
            .models
            .stream(req.clone(), cancel.clone())
            .await
            .unwrap();
        let deadline = std::time::Duration::from_secs(2);
        tokio::time::timeout(deadline, async {
            while rx.capacity() > 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(engine.stream_governor_metrics()[1].streams.active, 1);
        cancel.cancel();
        tokio::time::timeout(deadline, async {
            while engine.stream_governor_metrics()[1].streams.active != 0 {
                tokio::task::yield_now().await;
            }
            loop {
                match rx.recv().await.unwrap() {
                    Ok(ModelStreamChunk::TextDelta(_)) => continue,
                    Err(HostError::Cancelled) => break,
                    unexpected => panic!("unexpected stream terminal item: {unexpected:?}"),
                }
            }
            assert!(rx.recv().await.is_none());
        })
        .await
        .unwrap();
        assert_eq!(
            ports.models.complete(req, cancel).await,
            Err(HostError::Cancelled)
        );
        assert_eq!(engine.stream_governor_metrics()[1].streams.admitted, 3);
        let (pure_host, _pe) = build(true);
        assert_eq!(pure_host.global_config().await.unwrap(), Value::Null);
        assert!(host.runtime_context().await.unwrap().is_some());
        assert!(pure_host.runtime_context().await.unwrap().is_none());
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn model_call_rejects_json_schema_and_unknown_reasoning_effort() {
        let dir = std::env::temp_dir().join(format!("hya-model-call-{}", SessionId::new()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let store = SessionStore::connect_memory().await.unwrap();
        let fake = Arc::new(FakeProvider::scripted(vec![FakeStep::Text("ok".into())]));
        let router = Arc::new(ProviderRouter::new().with(fake.clone()));
        let agent = crate::fixtures::agent(crate::engine::BARE_AGENT_ID, "fake", dir.clone());
        let host = Arc::new(AppHostRuntime::new(
            store.clone(),
            OwnerRunId::new(),
            dir.join("config.toml"),
            #[cfg(unix)]
            Default::default(),
            agent,
            Arc::new(CategoryRegistry::default()),
        ));
        let cat = crate::bundle::BundleCatalog::from_verified_catalogs(&[]).unwrap();
        let engine = Arc::new(SessionEngine::new(
            store.clone(),
            Arc::clone(&router),
            Arc::new(RuntimeRegistry::from_snapshot(
                ToolRegistry::default().snapshot(),
                Arc::new(AgentCatalog::new(Arc::new(cat)).unwrap()),
            )),
            PermissionPlane::new(PermissionPolicy::default()).0,
            EventBus::default(),
        ));
        host.attach_engine(&engine);
        let req = ModelCallRequest {
            model: None,
            system: None,
            messages: Vec::new(),
            tools: Vec::new(),
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
            json_schema: None,
            purpose: Some(hya_native_v3_wire::domain::UsagePurpose::Title),
        };
        let schema = ModelCallRequest {
            json_schema: Some(serde_json::json!({"type": "object"})),
            ..req.clone()
        };
        let bogus = ModelCallRequest {
            reasoning_effort: Some("bogus".into()),
            ..req.clone()
        };
        for bad in [schema, bogus] {
            let res = host.complete(bad, CancellationToken::new()).await;
            assert!(
                matches!(res, Err(HostError::InvalidInput(_))),
                "{:?}",
                res.map(|r| r.text)
            );
        }
        assert!(fake.requests().is_empty());
        let res = host.complete(req, CancellationToken::new()).await.unwrap();
        assert_eq!(res.text, "ok");
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn probe_account_uses_real_provider_protocol_auth_headers_not_generic_bearer() {
        use crate::app::auth::{
            AuthCredential, JsonFileCredentialStore, SaveAccountMode, SaveAccountOptions,
        };
        use crate::provider::{
            CatalogFailure, CompletionRequest, Decoder, Protocol, ProviderError, ProviderKindEntry,
            ReasoningEffort, RequestHeader, RequestPurpose, RouteCredential,
        };
        use http_body_util::Full;
        use hyper::{Response, server::conn::http1, service::service_fn};
        use hyper_util::rt::TokioIo;
        use std::collections::BTreeMap;
        use std::convert::Infallible;
        use tokio::net::TcpListener;

        struct AnthropicLikeProtocol;
        impl Protocol for AnthropicLikeProtocol {
            fn kind(&self) -> &'static str {
                "anthropic-probe-test"
            }
            fn description(&self) -> &'static str {
                "Anthropic-style x-api-key protocol"
            }
            fn models_url(&self, base: &str) -> Result<String, CatalogFailure> {
                Ok(format!("{}/models", base.trim_end_matches('/')))
            }
            fn auth_headers(
                &self,
                cred: Option<&RouteCredential>,
                _purpose: RequestPurpose,
                _model: Option<&str>,
            ) -> Vec<RequestHeader> {
                let mut h = vec![RequestHeader::new("anthropic-version", "2023-06-01", false)];
                if let Some(c) = cred {
                    h.push(RequestHeader::new("x-api-key", c.token(), true));
                }
                h
            }
            fn encode(&self, _: &CompletionRequest) -> Result<Value, ProviderError> {
                Err(ProviderError::Http("unused".into()))
            }
            fn decoder(
                &self,
                _: SessionId,
                _: MessageId,
                _: Option<ReasoningEffort>,
            ) -> Box<dyn Decoder> {
                unreachable!()
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<(
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        )>::new()));
        let seen_srv = seen.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let seen = seen_srv.clone();
                tokio::spawn(async move {
                    let _ = http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(socket),
                            service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                                let seen = seen.clone();
                                async move {
                                    let hdr = |name: &str| {
                                        req.headers()
                                            .get(name)
                                            .and_then(|v| v.to_str().ok())
                                            .map(str::to_owned)
                                    };
                                    seen.lock().unwrap().push((
                                        req.uri().path().to_owned(),
                                        hdr("authorization"),
                                        hdr("x-api-key"),
                                        hdr("anthropic-version"),
                                    ));
                                    Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(200)
                                            .body(Full::new(hyper::body::Bytes::from_static(
                                                br#"{"data":[]}"#,
                                            )))
                                            .unwrap(),
                                    )
                                }
                            }),
                        )
                        .await;
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let auth_path = dir.path().join("auth.json");
        let models_path = dir.path().join("models.toml");
        let base_url = format!("http://127.0.0.1:{}/v1", addr.port());
        std::fs::write(
            &models_path,
            format!(
                "schema_version = 1\n[providers.anthropic-custom]\nkind = \"anthropic-probe-test\"\nbase_url = \"{base_url}\"\n"
            ),
        )
        .unwrap();
        JsonFileCredentialStore::new(auth_path.clone())
            .save_account(
                "anthropic-custom",
                &AuthCredential::Api {
                    token: "sk-ant-key-123".into(),
                },
                SaveAccountOptions {
                    mode: SaveAccountMode::InsertNew,
                    label: Some("main".into()),
                    base_url: None,
                    headers: BTreeMap::new(),
                },
            )
            .unwrap();

        let mut kinds = crate::app::provider_kinds::ProviderKinds::core();
        kinds
            .register(
                "test",
                ProviderKindEntry {
                    protocol: Arc::new(AnthropicLikeProtocol),
                    auth_flow: None,
                },
            )
            .unwrap();

        let store = SessionStore::connect_memory().await.unwrap();
        let agent = crate::fixtures::agent("build", "fake", dir.path().to_path_buf());
        let host = AppHostRuntime::new(
            store,
            OwnerRunId::new(),
            dir.path().join("config.toml"),
            #[cfg(unix)]
            Default::default(),
            agent,
            Arc::new(CategoryRegistry::default()),
        )
        .with_account_files(auth_path, models_path)
        .with_provider_kinds(Arc::new(kinds));

        let res = host
            .probe_provider_account("anthropic-custom", "main")
            .await
            .unwrap();
        srv.abort();
        assert!(res.ok, "probe failed: {:?}", res.error);
        assert_eq!(res.http_status, Some(200));
        assert_eq!(
            *seen.lock().unwrap(),
            vec![(
                "/v1/models".into(),
                None, // MUST NOT send Authorization: Bearer
                Some("sk-ant-key-123".into()),
                Some("2023-06-01".into()),
            )]
        );
    }

    #[tokio::test]
    async fn probe_account_process_provider_transport_error_with_auth_required_is_not_http_401() {
        use crate::app::auth::{
            AuthCredential, JsonFileCredentialStore, SaveAccountMode, SaveAccountOptions,
        };
        use crate::app::installed_bundle_refresh::ActiveBundles;
        use crate::app::provider_loader::load_from_active;
        use crate::bundle::{BundleSource, SourceFile, prepare::prepare_package};
        use std::collections::BTreeMap;

        const PROBE_MOCK_PY: &str = r#"import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocol_version": 1,
            "plugin": {"id": "mock-probe-prov", "version": "0.1.0", "kind": "bun"},
            "tools": [],
            "hooks": [],
            "providers": [{
                "kind": "mock-probe-proc",
                "endpoint": "none",
                "aliases": [],
                "description": "Mock probe error provider",
                "prompt_cache": False,
                "tool_images": False,
                "min_output_tokens": 1,
                "reasoning_replay": "none",
                "reasoning_variant_labels": [],
                "supports_subscription_auth": True
            }]
        }})
    elif method == "shutdown":
        send({"jsonrpc": "2.0", "id": mid, "result": {}})
        break
    elif method == "provider/models":
        mode = (params.get("headers") or {}).get("x-test-mode", "")
        if mode == "transport":
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "auth": "auth_required",
                "models": [],
                "error": {"kind": "transport", "message": "claude executable not found"}
            }})
        elif mode == "timeout":
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "auth": "auth_required",
                "models": [],
                "error": {"kind": "timeout", "message": "probe timed out"}
            }})
        elif mode == "http_403":
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "auth": "auth_rejected",
                "models": [],
                "error": {"kind": "http_status", "status": 403, "message": "forbidden"}
            }})
        elif mode == "auth_required_only":
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "auth": "auth_required",
                "models": []
            }})
        else:
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "auth": "credentialed",
                "models": [{"id": "claude-ok"}]
            }})
"#;

        let prepared = prepare_package(BundleSource::new(
            "mock-probe-prov",
            vec![
                SourceFile::new(
                    "bundle.yaml",
                    r#"kind: Bundle
schema_version: 2
identity:
  id: test/provider-probe-err
  version: 0.1.0
  publisher: test
namespace: mock-probe-prov
runtime:
  kind: js
  mode: process
  command: [python3, '${BUNDLE_ROOT}/dist/main.py']
  capabilities: [providers]
assets:
  - { id: main, path: dist/main.py }
"#
                    .as_bytes(),
                ),
                SourceFile::new("dist/main.py", PROBE_MOCK_PY.as_bytes()),
            ],
        ))
        .unwrap();
        let active = ActiveBundles {
            installed: vec![prepared],
            ..Default::default()
        };
        let kinds = load_from_active(&active).await.unwrap();

        let dir = tempfile::tempdir().unwrap();
        let auth_path = dir.path().join("auth.json");
        let models_path = dir.path().join("models.toml");
        std::fs::write(
            &models_path,
            "schema_version = 1\n[providers.anthropic-proc]\nkind = \"mock-probe-proc\"\nbase_url = \"https://api.anthropic.com/v1\"\n",
        )
        .unwrap();
        let cred_store = JsonFileCredentialStore::new(auth_path.clone());
        for (label, mode) in [
            ("transport", "transport"),
            ("timeout", "timeout"),
            ("forbidden", "http_403"),
            ("unauth", "auth_required_only"),
            ("healthy", "ok"),
        ] {
            cred_store
                .save_account(
                    "anthropic-proc",
                    &AuthCredential::Api {
                        token: format!("sk-ant-{label}"),
                    },
                    SaveAccountOptions {
                        mode: SaveAccountMode::InsertNew,
                        label: Some(label.into()),
                        base_url: None,
                        headers: BTreeMap::from([("x-test-mode".into(), mode.into())]),
                    },
                )
                .unwrap();
        }

        let store = SessionStore::connect_memory().await.unwrap();
        let agent = crate::fixtures::agent("build", "fake", dir.path().to_path_buf());
        let host = AppHostRuntime::new(
            store,
            OwnerRunId::new(),
            dir.path().join("config.toml"),
            #[cfg(unix)]
            Default::default(),
            agent,
            Arc::new(CategoryRegistry::default()),
        )
        .with_account_files(auth_path, models_path.clone())
        .with_provider_kinds(kinds);

        // Transport failure alongside auth_required MUST NOT report HTTP 401.
        let transport = host
            .probe_provider_account("anthropic-proc", "transport")
            .await
            .unwrap();
        assert!(!transport.ok);
        assert_eq!(transport.http_status, None);
        assert_eq!(transport.error.as_deref(), Some("transport error"));

        // Timeout alongside auth_required MUST NOT report HTTP 401.
        let timed_out = host
            .probe_provider_account("anthropic-proc", "timeout")
            .await
            .unwrap();
        assert!(!timed_out.ok);
        assert_eq!(timed_out.http_status, None);
        assert_eq!(timed_out.error.as_deref(), Some("probe timed out"));

        // HTTP 403 alongside auth_rejected MUST preserve exact HTTP 403 status.
        let forbidden = host
            .probe_provider_account("anthropic-proc", "forbidden")
            .await
            .unwrap();
        assert!(!forbidden.ok);
        assert_eq!(forbidden.http_status, Some(403));
        assert_eq!(forbidden.error.as_deref(), Some("HTTP 403"));

        // Pure auth_required with no overriding local error still maps to HTTP 401.
        let unauth = host
            .probe_provider_account("anthropic-proc", "unauth")
            .await
            .unwrap();
        assert!(!unauth.ok);
        assert_eq!(unauth.http_status, Some(401));
        assert_eq!(unauth.error.as_deref(), Some("authentication required"));

        // A process provider that needs no endpoint still probes its account.
        std::fs::write(
            &models_path,
            "schema_version = 1\n[providers.anthropic-proc]\nkind = 'mock-probe-proc'\n",
        )
        .unwrap();
        let healthy = host
            .probe_provider_account("anthropic-proc", "healthy")
            .await
            .unwrap();
        assert!(healthy.ok);
        assert_eq!(healthy.http_status, Some(200));
        assert_eq!(healthy.error, None);
    }
}
