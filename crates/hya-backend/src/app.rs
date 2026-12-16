//! Compatibility entry points for application bootstrap and server assembly.
//! Keep server-specific construction here so the application can run without a transport.
pub(crate) use hya_app::app::*;
pub use hya_app::app::{
    AgentModelControlError, AgentModelIdentity, InstalledBundleRefresh,
    PersistentAgentModelControl, ProjectScopeRefresh, ProviderManager, agent_model_config, auth,
    bundle_registry, config, host_info, model_cache, plugin_adapter, project_bundles,
    provider_kinds,
};
pub use runtime::*;

pub mod runtime {
    pub use crate::server::assembly::{ServerEngine, ServerRuntime};
    pub use hya_app::app::runtime::{
        BuiltSessionEngine, EngineBuild, OfflineNotice, PreparedServer, RuntimeConfig,
        RuntimeFlags, agent_base_with_model, agent_with_model, bare_tool_registry,
        build_session_engine, builtin_agent_catalog, host_info, offline_router, open_store,
        resolve_runtime,
    };
}
