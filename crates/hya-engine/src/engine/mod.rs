pub use hya_runtime_catalog::{
    BARE_AGENT_ID, MAIN_AGENT_ID, PushService, RuntimeSourceOwner, agent_catalog, hooks, hya_bus,
    mount_table, permission_mode, runtime_registry,
};
pub mod attachments;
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
mod model_binding;
pub(crate) mod prompt;
mod service_activity;
pub mod sidecar;
pub mod skill_catalog;
#[cfg(test)]
mod storage_tests;
pub(crate) mod store_bridge;
#[cfg(test)]
pub(crate) mod test_support;

pub(crate) use effort::{agent_effort, resolve_effort};
pub use {
    agent_catalog::{AgentCatalog, AgentDefinition, AgentOrigin},
    bundle_apis::{HostSessionReads, SessionUsageReport, StoreSessionReads, UsageScope},
    bus::{EventBus, SessionActivity, SessionActivityObserver},
    catalog_scope::{CatalogScope, ScopeKey},
    category::{
        CategoryEntry, CategoryRegistry, ResolvedCategory, apply_agent_model_preference,
        resolve_configured_agent_model,
    },
    effort::{AgentEffortSource, EffectiveEffort, EffortSource},
    engine::{
        AdmittedTurn, AgentSpec, BACKGROUND_WORK_KEY, BundleActivityGuard, BundleRefresh,
        CatalogScopeCacheConfig, DepthAdmissionMetrics, DrivenTurnEnd, FencedSidecars, ForkAt,
        ForkError, ModelProbeReply, ProviderSnapshot, RevertError, RevertOutcome, RevertTarget,
        RuntimeCatalogRefresh, ServiceLease, SessionEngine, SessionGrantChange,
        SessionGrantChangeKind, SideCallOptions, SteerOutcome, StepApprovalBatch, StoreHostAdapter,
        StreamGovernorPolicy, TurnLease, TurnOutcome, TurnOutcomeWatch, fork_cut,
        session_state::{CreateSession, EphemeralReap, MAX_SESSION_INSTRUCTIONS_BYTES},
        shell::{ClaimedUserTool, ShellTurnOutcome},
        turn::{
            DrivenTurn, DrivenTurnAdmission, ExplicitModelRoute, ExplicitModelRouteCandidate,
            ExplicitTurnRoute,
        },
        turn_end::{DRAIN_DEADLINE, TurnDrainReport},
    },
    generation::{
        GenerationId, RuntimeConfigUpdate, RuntimeGeneration, SessionGenerationInfo,
        SessionRebindError,
    },
    hooks::{HookChain, HookEntry, HookPoint, ModelFailureClass, NativeHook},
    hya_domain::domain::context_tokens as tokens,
    hya_runtime_catalog::bundle_apis::{
        ApiMethod, ApiPathTemplate, ApiScope, BundleApiCall, BundleApiError, BundleApiOutcome,
        BundleApiProvider, BundleApiReply, BundleApiRequest, MAX_BUNDLE_API_BODY_BYTES,
        PublishedBundleApis, SourceApi, SourceApis,
    },
    permission_mode::{PublishedPermissionMode, RuntimePermissionMode, SessionPermissionMode},
    prompt::context_file_entries,
    runtime_registry::{
        AgentModelConfiguration, AgentResourcePolicy, BundleCommandTemplate, CatalogPublisher,
        IsolatedSource, RuntimeCandidate, RuntimeEffectiveManifest, RuntimeInput,
        RuntimeRefreshError, RuntimeRegistry, RuntimeSnapshot, RuntimeSource, RuntimeSourceExport,
        RuntimeSourceId, RuntimeSourceKind, RuntimeSourceManifest, ScopeOverlay, SourceSchema,
        TurnBinding,
    },
    sidecar::{
        BoundSidecarFactory, SidecarEnvironment, SidecarHandle, SidecarLifecycle, SidecarStart,
    },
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
