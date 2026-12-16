pub mod agent_catalog;
pub mod attachments;
pub(crate) mod builtin_agents;
pub mod bundle_apis;
mod bundle_hooks;
pub mod bus;
pub mod catalog_scope;
pub(crate) mod category;
pub(crate) mod chat_params;
pub(crate) mod effort;
#[allow(clippy::module_inception)]
pub(crate) mod engine;
pub mod generation;
#[cfg(test)]
mod generation_tests;
pub mod hooks;
mod model_binding;
pub mod permission_mode;
pub(crate) mod prompt;
pub mod runtime_registry;
mod service_activity;
pub mod sidecar;
pub mod skill_catalog;
mod source;
#[cfg(test)]
mod storage_tests;
pub(crate) mod store_bridge;
#[cfg(test)]
mod test_support;
mod tool_hooks;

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
    catalog_scope::{CatalogScope, ScopeKey},
    category::{
        CategoryEntry, CategoryRegistry, ResolvedCategory, apply_agent_model_preference,
        resolve_configured_agent_model,
    },
    effort::{AgentEffortSource, EffectiveEffort, EffortSource},
    engine::{
        AdmittedTurn, AgentSpec, BundleRefresh, CatalogScopeCacheConfig, ClaimedUserTool,
        CreateSession, DRAIN_DEADLINE, DepthAdmissionMetrics, DrivenTurn, DrivenTurnAdmission,
        DrivenTurnEnd, EphemeralReap, ExplicitModelRoute, ExplicitModelRouteCandidate,
        ExplicitTurnRoute, FencedSidecars, ForkAt, ForkError, MAX_SESSION_INSTRUCTIONS_BYTES,
        ModelProbeReply, ProviderSnapshot, RevertError, RevertOutcome, RevertTarget,
        RuntimeCatalogRefresh, ServiceLease, SessionEngine, SessionGrantChange,
        SessionGrantChangeKind, ShellTurnOutcome, SideCallOptions, StepApprovalBatch,
        StoreHostAdapter, StreamGovernorPolicy, TurnDrainReport, TurnLease, TurnOutcome,
        TurnOutcomeWatch, fork_cut,
    },
    generation::{
        GenerationId, RuntimeConfigUpdate, RuntimeGeneration, SessionGenerationInfo,
        SessionRebindError,
    },
    hooks::{HookChain, HookEntry, HookPoint, ModelFailureClass, NativeHook},
    hya_domain::domain::context_tokens as tokens,
    permission_mode::{PublishedPermissionMode, RuntimePermissionMode, SessionPermissionMode},
    prompt::context_file_entries,
    runtime_registry::{
        AgentModelConfiguration, AgentResourcePolicy, BundleCommandTemplate, CatalogPublisher,
        RuntimeCandidate, RuntimeEffectiveManifest, RuntimeInput, RuntimeRefreshError,
        RuntimeRegistry, RuntimeSnapshot, RuntimeSource, RuntimeSourceExport, RuntimeSourceId,
        RuntimeSourceKind, RuntimeSourceManifest, ScopeOverlay, SourceSchema, TurnBinding,
    },
    service_activity::PushService,
    sidecar::{
        BoundSidecarFactory, SidecarEnvironment, SidecarHandle, SidecarLifecycle, SidecarStart,
    },
    source::RuntimeSourceOwner,
    store_bridge::SessionStoreExt,
    tokens::{
        CalibratedTokenizer, TokenAccounting, TokenAccountingMode, TokenCount, TokenSource,
        Tokenizer,
    },
};

pub fn render_transcript(projection: &hya_domain::domain::Projection) -> String {
    let mut s = String::new();
    for m in &projection.session.messages {
        let mut text = String::new();
        for p in &m.parts {
            match p {
                hya_domain::domain::PartProjection::Text { text: t, .. } => text.push_str(t),
                hya_domain::domain::PartProjection::Tool { name, state, .. } => {
                    text.push_str(&format!("[tool:{name}:{state:?}]"))
                }
                hya_domain::domain::PartProjection::Reasoning { .. } => {}
            }
        }
        s.push_str(&format!("[{:?}] {}\n", m.role, text));
    }
    s
}
