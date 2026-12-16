//! State shared across requests and the explicit capabilities of each clone.
use super::{
    hook_captures, host_runtime, observers, permission_state, scope_work, sidecars::FencedSidecars,
    stream_governor, turn_cache, turn_gate,
};
use crate::engine::{
    CategoryRegistry, HookChain, RuntimeGeneration, RuntimeRegistry, bus::EventBus,
    catalog_scope::RuntimeCatalogRefresh, model_binding::CodeTool,
    runtime_registry::CompiledResourceView, sidecar::SidecarEnvironment, tokens::TokenAccounting,
};
use crate::provider::ReasoningEffort;
use crate::storage::EngineStorage;
use crate::store::ports::{EffortPreferences, ProjectCatalog};
use crate::tool::{InteractionPlane, PermissionPlane, handle::ArtifactPlane};
use arc_swap::ArcSwap;
use hya_domain::domain::{ModelRef, OwnerRunId, SessionId};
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
    pub(super) stream_governor: Arc<stream_governor::StreamGovernor>,
    pub(super) permission_mode_revisions: permission_state::ModeRevisions,
    pub(super) round_retry_waits: &'static [Duration],
    pub(super) event_observers: Arc<observers::EventObserverDispatcher>,
    pub(super) job_sink: Arc<std::sync::OnceLock<Arc<dyn crate::tool::jobs::JobSink>>>,
}
