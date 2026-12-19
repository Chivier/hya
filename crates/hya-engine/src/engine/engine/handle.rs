//! State shared across requests and the explicit capabilities of each clone.
use super::agents::{agent_from_definition, agent_roster};
use super::{
    hook_captures, host_runtime, observers, permission_state, scope_work, sidecars::FencedSidecars,
    stream_governor, turn_cache, turn_gate,
};
use crate::core_kernel::CoreError;
use crate::engine::{
    AgentResourcePolicy, TurnBinding,
    model_binding::{AgentSpec, ProviderSnapshot},
};
use crate::engine::{
    CategoryRegistry, HookChain, RuntimeGeneration, RuntimeRegistry, bus::EventBus,
    catalog_scope::RuntimeCatalogRefresh, model_binding::CodeTool,
    runtime_registry::CompiledResourceView, sidecar::SidecarEnvironment, tokens::TokenAccounting,
};
use crate::provider::{ModelRouting, ProviderCatalogSnapshot, ReasoningEffort};
use crate::storage::EngineStorage;
use crate::store::ports::{EffortPreferences, ProjectCatalog};
use crate::tool::AgentDef;
use crate::tool::{InteractionPlane, PermissionPlane, handle::ArtifactPlane};
use arc_swap::ArcSwap;
use hya_domain::domain::Event;
use hya_domain::domain::{ModelRef, OwnerRunId, SessionId};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// A session runtime with shared storage, admission, and catalog state.
/// Per-request execution limits and visitor capabilities remain local to a clone.
#[derive(Clone)]
pub struct SessionEngine {
    pub(super) workspace_watches: crate::core_kernel::kernel::WorkspaceWatches,
    pub(super) turn_caches: Arc<turn_cache::TurnCaches>,
    pub(super) store: Arc<dyn EngineStorage>,
    pub(super) projects: Arc<dyn ProjectCatalog>,
    pub(super) preferences: Arc<dyn EffortPreferences>,
    pub(super) pure_context: bool,
    pub(super) action_mode: Option<crate::core_kernel::kernel::request::ActionView>,
    // An explicit, closed execution surface on a per-request engine clone.
    // Never install these capabilities in the shared runtime registry.
    pub(super) visitor: Option<(
        Arc<CompiledResourceView>,
        tokio_util::sync::CancellationToken,
    )>,
    pub(super) _runtime_subscription: Arc<crate::engine::runtime_registry::SnapshotObserver>,
    pub(super) generation: Arc<ArcSwap<RuntimeGeneration>>,
    pub(super) model_fallbacks: Arc<HashMap<ModelRef, Vec<ModelRef>>>,
    pub(super) global_reasoning: Option<ReasoningEffort>,
    pub(super) code_tool: Option<CodeTool>,
    pub(super) model_categories: Arc<CategoryRegistry>,
    pub(super) runtime: Arc<RuntimeRegistry>,
    pub(super) catalog_refresh: Option<Arc<dyn RuntimeCatalogRefresh>>,
    pub(super) scope_invalidations: Arc<scope_work::ScopeInvalidations>,
    pub(super) permission: Arc<PermissionPlane>,
    pub(super) session_permissions: Arc<permission_state::SessionPermissions>,
    pub(super) interaction: InteractionPlane,
    pub(super) service_leases: Arc<crate::engine::service_activity::ServiceActivity>,
    pub(super) artifacts: ArtifactPlane,
    pub(super) bus: EventBus,
    pub(super) token_accounting: TokenAccounting,
    pub(super) hooks: Arc<HookChain>,
    pub(super) session_bundle_hooks: Arc<hook_captures::SessionHookMap>,
    pub(super) transient_state: host_runtime::TransientState,
    pub(super) staged_events: host_runtime::StagedEvents,
    pub(super) tool_completion:
        Arc<std::sync::Mutex<HashMap<SessionId, Arc<tokio::sync::Mutex<()>>>>>,
    pub(super) sidecar_environment: Option<Arc<dyn SidecarEnvironment>>,
    pub(super) fenced_sidecars: Arc<FencedSidecars>,
    pub(super) runtime_owner: OwnerRunId,
    pub(super) turn_gate: Arc<turn_gate::TurnGate>,
    pub(super) executions: Arc<super::executions::ExecutionSupervisor>,
    pub(super) stream_governor: Arc<stream_governor::StreamGovernor>,
    pub(super) permission_mode_revisions: permission_state::ModeRevisions,
    pub(super) round_retry_waits: &'static [Duration],
    pub(super) event_observers: Arc<observers::EventObserverDispatcher>,
    pub(super) job_sink: Arc<std::sync::OnceLock<Arc<dyn crate::tool::jobs::JobSink>>>,
}

impl SessionEngine {
    /// Shares the event store and turn gate but cannot resolve workstation
    /// tools, delegate to a sidecar, or refresh into a more privileged catalog.
    pub fn for_visitor(
        &self,
        tools: Vec<crate::tool::ResolvedTool>,
        revoked: tokio_util::sync::CancellationToken,
    ) -> Self {
        let mut engine = self.clone();
        engine.visitor = Some((Arc::new(CompiledResourceView::visitor(tools)), revoked));
        engine.hooks = Arc::new(HookChain::new(Vec::new()));
        engine.session_bundle_hooks = Arc::default();
        engine.sidecar_environment = None;
        engine.pure_context = true;
        engine
    }

    /// A focused view for one headless run. Share the store, gates, permission
    /// plane and cancellation state without modifying other engine handles.
    #[must_use]
    pub fn for_actions(&self, tables: bool) -> Self {
        use crate::core_kernel::kernel::request::ActionView;
        let mut view = self.clone();
        view.action_mode = Some(if tables {
            ActionView::Tables
        } else {
            ActionView::Json
        });
        view
    }
    /// Attach the sink background `bash` jobs use to record their events
    /// and wake idle sessions. The first attachment wins.
    pub fn attach_job_sink(&self, sink: Arc<dyn crate::tool::jobs::JobSink>) {
        let _ = self.job_sink.set(sink);
    }
    /// Bind a session's MCP sources until this connection drops or a new one replaces it.
    pub fn lease_session_mcp_sources(
        &self,
        session: SessionId,
        sources: Vec<crate::engine::RuntimeSource>,
    ) -> crate::engine::runtime_registry::SessionSourceLease {
        self.runtime.lease_session_sources(session, sources)
    }
    /// Engine clones, including scoped visitors, share the owner of the turn gate.
    pub fn job_hub(&self) -> &Arc<crate::tool::jobs::JobHub> {
        &self.turn_gate.jobs
    }
    pub fn job_sink(&self) -> Option<Arc<dyn crate::tool::jobs::JobSink>> {
        self.job_sink.get().cloned()
    }
    pub fn set_session_mcp_sources(&self, s: SessionId, src: Vec<crate::engine::RuntimeSource>) {
        self.runtime.set_session_sources(s, src);
    }
    pub fn runtime_owner(&self) -> OwnerRunId {
        self.runtime_owner
    }
    pub fn is_pure_context(&self) -> bool {
        self.pure_context
    }
    pub fn process_hooks(&self) -> &Arc<HookChain> {
        &self.hooks
    }
    pub fn bus(&self) -> &EventBus {
        &self.bus
    }
    pub fn project_catalog(&self) -> &dyn ProjectCatalog {
        self.projects.as_ref()
    }
    pub fn store(&self) -> &(dyn EngineStorage + 'static) {
        self.store.as_ref()
    }
    pub fn permission_plane(&self) -> &PermissionPlane {
        &self.permission
    }
    pub fn provider_snapshot(&self) -> Arc<ProviderSnapshot> {
        Arc::clone(&self.generation.load().providers)
    }
    pub fn provider_catalog_snapshot(&self) -> Arc<ProviderCatalogSnapshot> {
        Arc::clone(&self.provider_snapshot().catalog)
    }
    pub fn provider_router(&self) -> Arc<dyn ModelRouting> {
        Arc::clone(&self.provider_snapshot().router)
    }
    pub fn get_transient_state(&self, b: &str, s: SessionId, k: &str) -> Option<Value> {
        host_runtime::get_transient(&self.transient_state, b, s, k)
    }
    pub fn set_transient_state(&self, b: &str, s: SessionId, k: &str, v: Option<Value>) {
        host_runtime::set_transient(&self.transient_state, b, s, k, v);
        if k == host_runtime::BACKGROUND_WORK_KEY {
            self.turn_gate.released.notify_waiters();
        }
    }
    pub fn bundle_background_work(&self, s: SessionId) -> Option<bool> {
        host_runtime::background_work(&self.transient_state, s)
    }
    pub fn subscribe_transient_state(
        &self,
        b: &str,
        s: SessionId,
        k: &str,
    ) -> tokio::sync::watch::Receiver<Option<Value>> {
        host_runtime::subscribe_transient(&self.transient_state, b, s, k)
    }
    pub fn stage_extension_event(
        &self,
        d: SessionId,
        t: SessionId,
        b: &str,
        k: &str,
        p: Value,
        cb: Option<Box<dyn FnOnce() + Send>>,
    ) -> Result<(), crate::tool::host_runtime::HostError> {
        host_runtime::stage_event(&self.staged_events, d, t, b, k, p, cb)
    }
    pub fn observe_session_activity(&self, o: &Arc<crate::engine::SessionActivityObserver>) {
        self.service_leases
            .observe(o, || self.turn_gate.observe_activity(o));
    }
    pub fn agent_spec_for_binding(
        &self,
        b: &TurnBinding,
        base: &AgentSpec,
        id: &str,
    ) -> Result<AgentSpec, CoreError> {
        agent_from_definition(base, id, b)
    }
    pub fn agent_roster_for_binding(
        &self,
        b: &TurnBinding,
        caller: &str,
    ) -> Result<Arc<[AgentDef]>, CoreError> {
        agent_roster(b, caller)
    }
    pub fn agent_resource_policy_for_binding(
        &self,
        b: &TurnBinding,
        id: &str,
    ) -> Result<AgentResourcePolicy, CoreError> {
        b.agent_resource_policy(id).map_err(CoreError::bundle)
    }
    pub fn capture_event_stager(
        &self,
        s: SessionId,
    ) -> Option<
        impl Fn(
            Event,
            crate::tool::tool_host::OnCommit,
        ) -> Result<(), crate::tool::host_runtime::HostError>
        + Send
        + Sync
        + use<>,
    > {
        let (key, staged) = (
            host_runtime::ACTIVE_STAGED_CALL_KEY
                .try_with(|&k| k)
                .ok()
                .filter(|k| k.0 == s)?,
            Arc::clone(&self.staged_events),
        );
        Some(move |ev, cb| host_runtime::stage_for_call(&staged, key, ev, cb))
    }
}
