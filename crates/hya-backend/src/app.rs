//! Compatibility entry points for application bootstrap and server assembly.
//! Keep server-specific construction here so the application can run without a transport.
pub(crate) use hya_app::app::*;
pub use hya_app::app::{
    AgentModelControlError, AgentModelIdentity, InstalledBundleRefresh,
    PersistentAgentModelControl, ProjectScopeRefresh, ProviderManager, agent_model_config, auth,
    bundle_registry, config, host_info, model_cache, plugin_adapter, project_bundles,
    provider_kinds,
};
mod storage;
pub use runtime::{
    BuiltSessionEngine, EngineBuild, OfflineNotice, PreparedServer, RuntimeConfig, RuntimeFlags,
    ServerEngine, ServerRuntime, agent_base_with_model, agent_with_model, bare_tool_registry,
    build_session_engine, builtin_agent_catalog, offline_router, open_store, resolve_runtime,
};
pub(crate) use storage::{
    RuntimeStoreOpenError, open_ro_store, open_runtime_store, open_runtime_store_handoff,
    open_runtime_store_or_memory,
};

pub mod runtime {
    pub use super::storage::open_store;
    pub use crate::server::assembly::{ServerEngine, ServerRuntime};
    pub type BuiltSessionEngine = hya_app::app::BuiltSessionEngine<crate::store::SessionStore>;
    pub type PreparedServer = hya_app::app::PreparedServer<crate::store::SessionStore>;
    pub use hya_app::app::runtime::{
        EngineBuild, OfflineNotice, RuntimeConfig, RuntimeFlags, agent_base_with_model,
        agent_with_model, bare_tool_registry, build_session_engine, builtin_agent_catalog,
        host_info, offline_router, resolve_runtime,
    };
}
