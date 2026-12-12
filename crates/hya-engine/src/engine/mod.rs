pub mod agent_catalog;
pub mod attachments;
pub(crate) mod builtin_agents;
pub mod bundle_apis;
mod bundle_hooks;
pub mod bus;
pub mod catalog_scope;
pub(crate) mod category;
pub(crate) mod effort;
#[allow(clippy::module_inception)]
pub(crate) mod engine;
pub mod generation;
#[cfg(test)]
mod generation_tests;
pub mod hooks;
pub mod permission_mode;
pub(crate) mod prompt;
pub mod runtime_registry;
mod service_activity;
pub mod sidecar;
pub mod skill_catalog;
pub(crate) mod store_bridge;
#[cfg(test)]
mod test_support;

pub(crate) use effort::{agent_effort, resolve_effort};
pub use {
    agent_catalog::{AgentCatalog, AgentDefinition, AgentOrigin},
    builtin_agents::{BARE_AGENT_ID, MAIN_AGENT_ID},
    bundle_apis::{
        ApiMethod, ApiPathTemplate, ApiScope, BundleApiCall, BundleApiError, BundleApiOutcome,
        BundleApiProvider, BundleApiReply, BundleApiRequest, HostSessionReads,
        MAX_BUNDLE_API_BODY_BYTES, PublishedBundleApis, SessionUsageReport, SourceApi, SourceApis,
        StoreSessionReads, UsageScope,
    },
    bus::{EventBus, SessionActivity, SessionActivityObserver},
    catalog_scope::{CatalogScope, ScopeKey, ScopeOverlay},
    category::{
        CategoryEntry, CategoryRegistry, ResolvedCategory, apply_agent_model_preference,
        resolve_configured_agent_model,
    },
    effort::{AgentEffortSource, EffectiveEffort, EffortSource},
    engine::{
        AdmittedTurn, AgentSpec, BundleRefresh, CatalogScopeCacheConfig, ClaimedUserTool,
        CreateSession, DRAIN_DEADLINE, DepthAdmissionMetrics, DrivenTurn, DrivenTurnAdmission,
        DrivenTurnEnd, ExplicitModelRoute, ExplicitModelRouteCandidate, ExplicitTurnRoute,
        FencedSidecars, ForkAt, ForkError, MAX_SESSION_INSTRUCTIONS_BYTES, ModelProbeReply,
        ProviderSnapshot, RevertError, RevertOutcome, RevertTarget, RuntimeCatalogRefresh,
        SessionEngine, SessionGrantChange, SessionGrantChangeKind, ShellTurnOutcome,
        SideCallOptions, StepApprovalBatch, StoreHostAdapter, StreamGovernorPolicy,
        TurnDrainReport, TurnLease, TurnOutcome, TurnOutcomeWatch, fork_cut,
    },
    generation::{
        GenerationId, RuntimeConfigUpdate, RuntimeGeneration, SessionGenerationInfo,
        SessionRebindError,
    },
    hooks::{HookChain, HookEntry, HookPoint, ModelFailureClass, NativeHook},
    hya_native_v3_wire::domain::context_tokens as tokens,
    permission_mode::{PublishedPermissionMode, RuntimePermissionMode, SessionPermissionMode},
    prompt::context_file_entries,
    runtime_registry::{
        AgentModelConfiguration, AgentResourcePolicy, BundleCommandTemplate, RuntimeCandidate,
        RuntimeEffectiveManifest, RuntimeRefreshError, RuntimeRegistry, RuntimeSource,
        RuntimeSourceExport, RuntimeSourceId, RuntimeSourceKind, RuntimeSourceManifest,
        RuntimeSourceOwner, SourceSchema, TurnBinding,
    },
    service_activity::{PushService, ServiceLease},
    sidecar::{
        BoundSidecarFactory, SidecarEnvironment, SidecarHandle, SidecarLifecycle, SidecarStart,
    },
    store_bridge::SessionStoreExt,
    tokens::{
        CalibratedTokenizer, TokenAccounting, TokenAccountingMode, TokenCount, TokenSource,
        Tokenizer,
    },
};

pub fn render_transcript(projection: &hya_native_v3_wire::domain::Projection) -> String {
    let mut s = String::new();
    for m in &projection.session.messages {
        let mut text = String::new();
        for p in &m.parts {
            match p {
                hya_native_v3_wire::domain::PartProjection::Text { text: t, .. } => {
                    text.push_str(t)
                }
                hya_native_v3_wire::domain::PartProjection::Tool { name, state, .. } => {
                    text.push_str(&format!("[tool:{name}:{state:?}]"))
                }
                hya_native_v3_wire::domain::PartProjection::Reasoning { .. } => {}
            }
        }
        s.push_str(&format!("[{:?}] {}\n", m.role, text));
    }
    s
}
