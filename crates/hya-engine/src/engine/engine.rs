#[cfg(test)]
mod additional_roots_tests;
mod admission;
pub(crate) mod bundle_sessions;
#[cfg(test)]
mod event_publication_tests;
mod events;
mod executions;
#[cfg(test)]
pub(crate) mod fixture;
#[cfg(test)]
mod grant_dispatch_tests;
mod handle;
mod hook_captures;
mod host_runtime;
mod hya_bus;
mod lineage;
mod locks;
mod observers;
mod permission_state;
mod permissions;
mod pinned;
mod recorded_modes;
mod restore;
#[cfg(test)]
mod rewrite_tests;
mod roots;
#[cfg(test)]
mod round_rebind_tests;
mod scope_binding;
mod scope_work;
mod scoped_grants;
#[cfg(test)]
mod service_scope_tests;
mod session_hooks;
#[cfg(test)]
mod session_instructions_tests;
pub(super) mod session_state;
mod sidecars;
#[cfg(test)]
mod steer_answer_tests;
#[cfg(test)]
mod steer_key_tests;
pub use handle::SessionEngine;
pub use sidecars::{DrivenTurnEnd, FencedSidecars};
pub(super) mod shell;
mod steering;
pub use steering::SteerOutcome;
mod stream_governor;
mod stream_round;
mod summary;
mod tool_completion;
mod tool_error;
pub(super) mod turn;
mod turn_cache;
mod turn_control;
pub(super) mod turn_end;
mod turn_failure;
mod turn_gate;
mod workspace;

mod agents;
mod effort;
mod history;
mod model_probe;
mod services;
mod unbound_stream;

use crate::core_kernel::{CoreError, kernel::round::CompleteText};
use crate::engine::generation::publish_generation;
use crate::engine::{
    CategoryRegistry, GenerationId, HookChain, RuntimeConfigUpdate, RuntimeGeneration,
    RuntimeInput, SessionRebindError, bus::EventBus, hooks::NativeTextCompleteInput,
    sidecar::SidecarEnvironment, tokens::TokenAccounting,
};
use crate::provider::{ModelRouting, ProviderCatalogSnapshot, ReasoningEffort};
use crate::storage::StoragePorts;
use crate::tool::{
    InteractionPlane, PermissionPlane, ResolvedTool, ToolError, handle::ArtifactPlane,
};
use arc_swap::ArcSwap;
use futures::future::BoxFuture;
use hya_domain::domain::{MessageId, ModelRef, OwnerRunId, PartId, SessionId, ToolCallId};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

pub use history::{ForkAt, ForkError, RevertError, RevertOutcome, RevertTarget, fork_cut};
pub(crate) use lineage::projection_workdir;
pub use model_probe::ModelProbeReply;
pub use services::ServiceLease;
pub use {
    crate::engine::catalog_scope::RuntimeCatalogRefresh,
    admission::AdmittedTurn,
    host_runtime::{BACKGROUND_WORK_KEY, StoreHostAdapter},
    permission_state::StepApprovalBatch,
    scope_binding::{BundleRefresh, CatalogScopeCacheConfig},
    scoped_grants::{SessionGrantChange, SessionGrantChangeKind},
    stream_governor::{DepthAdmissionMetrics, StreamGovernorPolicy},
    turn_gate::{BundleActivityGuard, TurnLease, TurnOutcome, TurnOutcomeWatch},
};

async fn authorize_tool_call(
    r: &ResolvedTool,
    input: &Value,
    perm: &permissions::ToolPermission,
    msg: MessageId,
    call: ToolCallId,
    own: bool,
) -> Result<(PermissionPlane, u64), ToolError> {
    let inv = r.invocation(input)?;
    let call = Arc::new(crate::tool::PermissionToolCall {
        call_id: call,
        tool: r.tool.name().into(),
        input: input.clone(),
    });
    loop {
        let (g, plane) = perm.view();
        let mut plane = plane.for_tool_call(msg, call.clone());
        if own {
            plane = plane.approving_own_call();
        }
        let auth = plane.authorize(&inv).await?;
        if perm.generation() == g {
            return Ok((perm.follow_approval(auth, g), g));
        }
    }
}

pub(crate) use super::model_binding::CodeTool;
pub use super::model_binding::ProviderSnapshot;
pub use super::model_binding::{AgentSpec, SideCallOptions};

fn model_fallbacks(
    routes: HashMap<ModelRef, Vec<ModelRef>>,
) -> Arc<HashMap<ModelRef, Vec<ModelRef>>> {
    Arc::new(
        routes
            .into_iter()
            .filter(|(p, c)| c.first() == Some(p))
            .collect(),
    )
}

macro_rules! setters {
    ($($fn:ident($field:ident: $ty:ty) $(=> $wrap:expr)?;)*) => {$(pub fn $fn(mut self, $field: $ty) -> Self { self.$field = setters!(@v $field $(, $wrap)?); self })*};
    (@v $v:ident) => { $v }; (@v $v:ident, $wrap:expr) => { ($wrap)($v) };
}

impl SessionEngine {
    pub fn new(
        store: impl Into<StoragePorts>,
        providers: Arc<dyn ModelRouting>,
        runtime: impl RuntimeInput,
        permission: PermissionPlane,
        bus: EventBus,
    ) -> Self {
        let runtime = runtime.attach();
        let ((interaction, _rx), session_permissions) = (
            InteractionPlane::new(),
            Arc::<permission_state::SessionPermissions>::default(),
        );
        let StoragePorts {
            log: store,
            projects,
            preferences,
        } = store.into();
        let turn_gate = Arc::new(turn_gate::TurnGate::new(
            store.clone(),
            Arc::clone(&session_permissions.grants),
            bus.clone(),
        ));
        let executions = Arc::new(executions::ExecutionSupervisor::default());
        turn_gate.jobs.bind_executions(executions.clone());
        let providers = ProviderSnapshot::initial(providers);
        let hooks = Arc::new(HookChain::default());
        let model_categories = Arc::new(CategoryRegistry::default());
        let snapshot = runtime.active_snapshot();
        let model_fallbacks = Arc::default();
        let generation = Arc::new(ArcSwap::from_pointee(RuntimeGeneration {
            id: 1,
            snapshot: Arc::clone(&snapshot),
            providers,
            reducers: store.current_reducer_registry(),
            model_fallbacks: Arc::clone(&model_fallbacks),
            global_reasoning: None,
            compact_max_context: crate::tool::rewrite::DEFAULT_COMPACT_MAX_CONTEXT,
            bundle_session_idle: Duration::from_secs(bundle_sessions::DEFAULT_IDLE_SECS),
            code_tool: None,
            model_categories: Arc::clone(&model_categories),
            known_bundle_tools: runtime.known_bundle_tools_snapshot(),
            base_hooks: Arc::clone(&hooks),
        }));
        let subscription = {
            let current = Arc::clone(&generation);
            let log = Arc::clone(&store);
            runtime.observe_publications(&snapshot, move |runtime| {
                // Read the active snapshot on every retry. Notifications can arrive
                // out of order when scope publication races with a catalog reload.
                current.rcu(|cur| {
                    Arc::new(RuntimeGeneration {
                        id: cur.id + 1,
                        snapshot: runtime.active_snapshot(),
                        reducers: log.current_reducer_registry(),
                        known_bundle_tools: runtime.known_bundle_tools_snapshot(),
                        ..(**cur).clone()
                    })
                });
            })
        };
        Self {
            workspace_watches: Default::default(),
            turn_caches: Arc::default(),
            store,
            projects,
            preferences,
            _runtime_subscription: subscription,
            generation,
            pure_context: false,
            action_mode: None,
            visitor: None,
            global_reasoning: None,
            code_tool: None,
            model_fallbacks,
            model_categories,
            runtime,
            catalog_refresh: None,
            scope_invalidations: Arc::new(scope_work::ScopeInvalidations::new()),
            permission: Arc::new(permission),
            session_permissions,
            interaction,
            service_leases: Arc::default(),
            artifacts: ArtifactPlane,
            bus,
            token_accounting: TokenAccounting::default(),
            hooks,
            session_bundle_hooks: Arc::default(),
            transient_state: Arc::default(),
            staged_events: Arc::default(),
            tool_completion: Arc::default(),
            sidecar_environment: None,
            fenced_sidecars: Arc::default(),
            runtime_owner: OwnerRunId::new(),
            turn_gate,
            executions,
            stream_governor: Arc::default(),
            permission_mode_revisions: Default::default(),
            round_retry_waits: &crate::core_kernel::kernel::ROUND_RETRY_WAITS,
            event_observers: Arc::new(observers::EventObserverDispatcher::new()),
            job_sink: Arc::default(),
        }
    }
    setters! {
        with_runtime_owner(runtime_owner: OwnerRunId); with_pure_context(pure_context: bool);
        with_sidecar_environment(sidecar_environment: Arc<dyn SidecarEnvironment>) => Some; with_fenced_sidecars(fenced_sidecars: Arc<FencedSidecars>);
        with_catalog_refresh(catalog_refresh: Arc<dyn RuntimeCatalogRefresh>) => Some; with_interaction(interaction: InteractionPlane);
        with_token_accounting(token_accounting: TokenAccounting); with_round_retry_waits(round_retry_waits: &'static [Duration]);
    }
    fn sync_builder_generation(&self) {
        publish_generation!(
            self.generation,
            model_fallbacks: Some(&self.model_fallbacks),
            global_reasoning: Some(&self.global_reasoning),
            code_tool: Some(&self.code_tool),
            model_categories: Some(&self.model_categories),
            base_hooks: Some(&self.hooks),
        );
    }
    pub fn with_model_categories(mut self, model_categories: Arc<CategoryRegistry>) -> Self {
        self.model_categories = model_categories;
        self.sync_builder_generation();
        self
    }
    pub fn with_global_reasoning(mut self, global_reasoning: Option<ReasoningEffort>) -> Self {
        self.global_reasoning = global_reasoning;
        self.sync_builder_generation();
        self
    }
    pub fn with_compact_max_context(self, compact_max_context: u32) -> Self {
        publish_generation!(self.generation, compact_max_context: Some(&compact_max_context));
        self
    }
    pub fn with_hook_chain(mut self, hooks: HookChain) -> Self {
        self.hooks = Arc::new(hooks);
        self.sync_builder_generation();
        self
    }
    /// Rebind `session`'s root tree to the latest [`RuntimeGeneration`] if idle
    /// (`active_work == 0`); if busy, marks `reload_pending` and returns
    /// [`SessionRebindError::Busy`].
    pub fn rebind_session_generation(
        &self,
        session: SessionId,
    ) -> Result<(u64, u64), SessionRebindError> {
        let latest = self.current_generation();
        let (prev, new_id, members) = self
            .turn_gate
            .bundle_sessions
            .rebind_generation(session, Arc::clone(&latest))
            .ok_or(SessionRebindError::Busy)?;
        for member in members {
            self.store.pin_session_reducers(member, latest.reducers());
        }
        Ok((prev, new_id))
    }
    /// Mark `session`'s root tree to rotate to the latest [`RuntimeGeneration`]
    /// on its next turn start once idle.
    pub fn mark_rebind_on_next_start(&self, session: SessionId) {
        self.turn_gate
            .bundle_sessions
            .mark_rebind_on_next_start(session);
    }
    /// Root session IDs whose pinned generation currently has active work
    /// (turns, subagents, service leases, or scoped API work).
    #[must_use]
    pub fn pinned_active_roots(&self) -> HashSet<SessionId> {
        self.turn_gate.bundle_sessions.active_roots()
    }
    /// Atomically publish updated runtime configuration fields into a new
    /// [`RuntimeGeneration`] without disturbing pinned sessions.
    pub fn publish_config_update(&self, update: RuntimeConfigUpdate) -> GenerationId {
        let fallbacks = update.model_fallbacks.map(model_fallbacks);
        let code_tool = update.code_tool.map(|t| {
            t.map(|(n, exclusive)| CodeTool {
                name: Arc::from(n),
                exclusive,
            })
        });
        publish_generation!(
            advance self.generation,
            model_fallbacks: fallbacks.as_ref(),
            global_reasoning: update.global_reasoning.as_ref(),
            compact_max_context: update.compact_max_context.as_ref(),
            bundle_session_idle: update.bundle_session_idle.as_ref(),
            code_tool: code_tool.as_ref(),
            model_categories: update.model_categories.as_ref(),
            base_hooks: update.base_hooks.as_ref(),
        )
    }
    /// Publish a new [`crate::store::ReducerRegistry`] into both the store
    /// (without evicting pinned sessions) and a new [`RuntimeGeneration`].
    pub fn publish_reducers(&self, reducers: crate::store::ReducerRegistry) -> GenerationId {
        self.store.set_reducer_registry(&reducers);
        let previous = self.generation.rcu(|cur| {
            Arc::new(RuntimeGeneration {
                id: cur.id + 1,
                reducers: self.store.current_reducer_registry(),
                ..(**cur).clone()
            })
        });
        previous.id + 1
    }

    /// Publish updated `[bus.mounts]` policies into the live `BusMountTable` and
    /// advance catalog invalidations so idle sessions pick up the new
    /// `SnapshotDirectory` / `BusMountTable` atomically at their next turn-idle
    /// boundary while active turns remain strictly pinned.
    pub fn publish_bus_policy_reload(
        &self,
        policies: std::collections::BTreeMap<
            String,
            crate::engine::mount_table::MountPolicyOverride,
        >,
    ) -> Result<hya_domain::domain::ConfigGeneration, crate::engine::RuntimeRefreshError> {
        let gen_ = self.runtime.publish_bus_policies(policies)?;
        self.scope_invalidations.advance();
        Ok(gen_)
    }
    pub fn with_model_fallbacks(mut self, f: HashMap<ModelRef, Vec<ModelRef>>) -> Self {
        self.model_fallbacks = model_fallbacks(f);
        self.sync_builder_generation();
        self
    }
    pub fn with_code_tool(mut self, tool: Option<String>, exclusive: bool) -> Self {
        self.code_tool = tool.map(|n| CodeTool {
            name: Arc::from(n),
            exclusive,
        });
        self.sync_builder_generation();
        self
    }
    pub fn with_hooks(mut self, h: Arc<dyn crate::tool::host_runtime::NativeHook>) -> Self {
        Arc::make_mut(&mut self.hooks).push(crate::engine::hooks::HookEntry::new(h));
        self.sync_builder_generation();
        self
    }
    pub fn with_hook_list(self, h: Vec<Arc<dyn crate::tool::host_runtime::NativeHook>>) -> Self {
        self.with_hook_chain(HookChain::of_hooks(h))
    }
    pub fn with_catalog_scope_cache(self, cfg: CatalogScopeCacheConfig) -> Self {
        self.set_catalog_scope_cache_config(cfg);
        self
    }
    pub fn publish_provider_catalog(
        &self,
        providers: Arc<dyn ModelRouting>,
        catalog: Arc<ProviderCatalogSnapshot>,
    ) {
        self.generation.rcu(|cur| {
            let providers = Arc::new(ProviderSnapshot {
                generation: cur.providers.generation + 1,
                router: Arc::clone(&providers),
                catalog: Arc::clone(&catalog),
            });
            Arc::new(RuntimeGeneration {
                id: cur.id + 1,
                providers,
                ..(**cur).clone()
            })
        });
    }
    pub async fn inject_restart_prompt(
        &self,
        s: SessionId,
    ) -> Result<Option<MessageId>, CoreError> {
        let suffix: String = match self.session_hook_dispatcher(s) {
            Some(h) => h
                .session_restore(s)
                .await
                .iter()
                .map(|t| format!("\n\n{t}"))
                .collect(),
            None => String::new(),
        };
        let Some((prompt, envs)) = self
            .store
            .take_restart_resume_with_suffix(
                s,
                self.runtime_owner,
                (!suffix.is_empty()).then_some(suffix.as_str()),
            )
            .await?
        else {
            return Ok(None);
        };
        self.emit_committed(envs).await;
        Ok(Some(prompt))
    }
    pub async fn notify_runtime_restored(&self) -> Result<(), CoreError> {
        let (g, n) = (self.global_hooks(), self.runtime.native_hook_chain(false));
        HookChain::concat([Some(&g), n.as_deref()].into_iter().flatten())
            .runtime_restored()
            .await
            .map_err(|e| CoreError::Tool(Arc::new(e.into())))
    }
}

impl CompleteText for SessionEngine {
    fn complete<'a>(
        &'a self,
        session: SessionId,
        message: MessageId,
        part: PartId,
        text: String,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let (hooks, orig) = (self.active_hook_dispatcher(session)?, text.clone());
            let text = hooks
                .text_complete(NativeTextCompleteInput {
                    session,
                    message,
                    part,
                    text,
                })
                .await;
            (text != orig).then_some(text)
        })
    }
}
