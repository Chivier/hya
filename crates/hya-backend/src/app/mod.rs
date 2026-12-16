//! `crate::app` — backend bootstrap library shared by `hya` and other hosts.
//!
//! Assembles the live runtime from config, auth, providers, MCP, plugins, agent
//! base, and the session store: [`resolve_runtime`], [`build_session_engine`],
//! and [`PreparedServer`] are the main entry points. Headless CLI commands
//! and the HTTP server both call into this crate so they share one composition
//! path without duplicating bootstrap glue in each binary.

/// Configuration-file model defaults for built-in and installed-bundle Agents.
pub mod agent_model_config;
/// Durable per-Agent model preference control owned by the application layer.
pub(crate) mod agent_model_control;
/// Provider credential files under `~/.config/hya/auth/`.
pub mod auth;
mod bundle_cli;
/// Per-bundle `config.toml` location, environment contract, and scope resolver.
pub(crate) mod bundle_config;
/// SQLite registry and install types for user bundles.
pub mod bundle_registry;
pub(crate) mod bundle_runtime;
/// Core Code Mode runtime promoted into `hya-bare` (ADR-0039).
pub(crate) mod code_mode;
/// `config.toml` load, first-run bootstrap, and Compat import.
pub mod config;
pub(crate) mod control;
mod file_changes;
pub(crate) mod files;
#[cfg(unix)]
mod governor;
mod headless;
mod headless_run;
mod host_runtime;
pub(crate) use host_runtime::HostControls;
pub(crate) mod installed_bundle_refresh;
mod job_sink;
/// SQLite remote-model cache (`$XDG_CACHE_HOME/hya/model_cache.db`).
pub mod model_cache;
#[cfg(unix)]
mod native_generation;
#[cfg(unix)]
mod native_rpc;
#[cfg(all(test, unix))]
mod native_test_support;
#[cfg(unix)]
mod native_v3;
/// Interactive OAuth login and access-token refresh.
pub(crate) mod oauth;
pub(crate) mod pending;
/// Headless permission auto-reject responder for non-interactive runs.
pub(crate) mod permission;
/// Live provider management behind the v1 provider routes.
mod permissions_control;
pub(crate) use permissions_control::PermissionsManager;
mod options;
/// Adapt plugin process handles to the engine runtime.
pub mod plugin_adapter;
/// Resolve plugin specs from config and per-root `.hya/plugins` manifests.
pub(crate) mod plugins;
pub mod project_bundles;
pub(crate) mod project_plugins;
mod project_scope;
pub(crate) mod provider_control;
/// Provider kinds the runtime routes, by config `kind` label.
pub mod provider_kinds;
pub(crate) mod provider_loader;
pub(crate) mod provider_login;
/// Runtime assembly for storage, the engine and native bundles.
pub mod runtime;
pub(crate) use options::RunFlags;
mod runtime_reconcile;
mod runtime_source;
/// Opt-in `HYA_STARTUP_TRACE` phase marks for `hya server` startup.
pub(crate) mod startup_trace;
pub(crate) mod tasks;
#[cfg(test)]
mod test_env;

pub use crate::server::assembly::{ServerEngine, ServerRuntime};
pub use agent_model_control::{
    AgentModelControlError, AgentModelIdentity, PersistentAgentModelControl,
};
pub(crate) use bundle_cli::{
    CliContribution, cli_contributions_for, cli_resolution_for, invoke_read_only_bundle_api_for,
    invoke_stateless_bundle_api_for,
};
pub(crate) use bundle_registry::bundle_registry_path;
pub(crate) use config::builtin_selection_for;
pub(crate) use headless::prepare_driver;
pub(crate) use headless_run::run_headless_lead;
pub use installed_bundle_refresh::InstalledBundleRefresh;
pub use project_scope::ProjectScopeRefresh;
pub use provider_control::ProviderManager;
pub use runtime::{
    BuiltSessionEngine, EngineBuild, OfflineNotice, PreparedServer, RuntimeConfig, RuntimeFlags,
    agent_base_with_model, agent_with_model, bare_tool_registry, build_session_engine,
    builtin_agent_catalog, offline_router, open_store, resolve_runtime,
};
pub(crate) use runtime::{
    RuntimeStoreOpenError, agent_for_runtime, installed_agent_catalog, offline_runtime,
    open_ro_store, open_runtime_store, open_runtime_store_handoff, open_runtime_store_or_memory,
    resolve_headless_agent_name,
};

pub fn host_info() -> crate::plugin::HostInfo {
    crate::plugin::HostInfo {
        name: "hya".into(),
        version: crate::version::BACKEND_VERSION.into(),
    }
}

pub(crate) fn lock_unpoison<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
