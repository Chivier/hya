//! Resolve host settings and compose the session engine.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use hya_domain::domain::{AgentName, FinishCause, ModelRef, OwnerRunId, SessionId};

use super::control::McpControl;
use super::tasks::TaskGroup;
use crate::app::agent_model_config::AgentModelConfigFiles;
use crate::app::agent_model_control::PersistentAgentModelControl;
use crate::app::bundle_runtime::sidecar::environment::BundleSidecarEnvironment;
use crate::app::config;
use crate::app::host_runtime::AppHostRuntime;
use crate::app::installed_bundle_refresh::{
    ActiveBundles, PreloadedRegistry, resolve_active_bundles, resolve_profile_bundles,
};
use crate::app::project_plugins::ProjectPluginSettings;
use crate::app::project_scope::RuntimePermissions;
use crate::app::provider_registry::ProviderKinds;
use crate::app::runtime_reconcile::{DesiredSource, RuntimeMcpControl, RuntimeReconciler};
use crate::app::runtime_source::SourceId;
use crate::app::{
    InstalledBundleRefresh, InstalledSource, ProjectScopeRefresh, ProviderManager, code_mode,
    plugins, startup_trace,
};
use crate::bundle::{BuiltinBundleSelection, BundleCatalog, BundleError, PreparedCatalog};
use crate::core_kernel::CoreError;
use crate::engine::agent_catalog::AgentCatalog;
use crate::engine::{
    AgentSpec, CategoryRegistry, DRAIN_DEADLINE, EventBus, RuntimeRegistry, SessionEngine,
    StoreSessionReads, TokenAccounting, TurnDrainReport, skill_catalog,
};
use crate::plugin::{config::PluginSpec, mcp::McpServerConfig};
use crate::provider::{DevProvider, ProviderCatalogSnapshot, ProviderRouter, ReasoningEffort};
use hya_builtins::tools::standard_registry;
// Preserve the app::runtime path for callers of the server adapter.
pub use super::host_info;
use crate::tool::host_runtime::{HostProcessKind, HostRuntime, HostRuntimeContext, NativeDriver};
use crate::tool::{
    AskRequest, InteractionPlane, PermissionModel, PermissionPlane, PermissionPolicy,
    QuestionRequest, ToolPermission,
};
use hya_engine::storage::{EngineStorage, HostStorage};
use hya_session::store::application::{AgentModelPreferences, RuntimeLifecycle};
use hya_session::store::ports::EffortPreferences;

pub(crate) const HARNESS_AGENT_BASE: &str = "You are hya, a coding agent.";
pub(crate) const BUILTIN_DEFAULT_AGENT_ID: &str = crate::engine::MAIN_AGENT_ID;
const CATALOG_SCOPE_SWEEP_PERIOD: std::time::Duration = std::time::Duration::from_secs(60);

pub fn builtin_agent_catalog() -> anyhow::Result<Arc<AgentCatalog>> {
    catalog_from_prepared(&[])
}

fn catalog_from_prepared(prepared: &[&PreparedCatalog]) -> anyhow::Result<Arc<AgentCatalog>> {
    Ok(Arc::new(AgentCatalog::new(Arc::new(
        BundleCatalog::from_verified_catalogs(prepared)?,
    ))?))
}

pub async fn installed_agent_catalog(
    selection: &BuiltinBundleSelection,
    pure: bool,
    source: &InstalledSource,
) -> anyhow::Result<Arc<AgentCatalog>> {
    let active = resolve_active_bundles(selection, pure, source).await?;
    catalog_from_prepared(&active.installed.iter().collect::<Vec<_>>())
}

pub fn bare_tool_registry() -> crate::tool::ToolRegistry {
    standard_registry()
}

pub fn offline_router(model_override: Option<String>) -> (ProviderRouter, String) {
    (
        ProviderRouter::new().with(Arc::new(DevProvider::new())),
        model_override.unwrap_or_else(|| "hya/offline".into()),
    )
}

pub fn agent_base_with_model(model: &str, reasoning: Option<ReasoningEffort>) -> AgentSpec {
    AgentSpec {
        name: AgentName::new(BUILTIN_DEFAULT_AGENT_ID),
        model: ModelRef::new(model),
        system_prompt: HARNESS_AGENT_BASE.into(),
        workdir: PathBuf::new(),
        reasoning,
    }
}

fn caller_workdir() -> PathBuf {
    std::env::current_dir()
        .ok()
        .and_then(|c| std::path::absolute(c).ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

pub(crate) fn agent_base_for_runtime(
    runtime: &RuntimeConfig,
    reasoning: Option<ReasoningEffort>,
) -> anyhow::Result<AgentSpec> {
    Ok(AgentSpec {
        name: AgentName::new(builtin_agent_catalog()?.default_agent_id()),
        ..agent_base_with_model(&runtime.model, reasoning)
    })
}

pub fn agent_for_runtime(
    runtime: &RuntimeConfig,
    reasoning: Option<ReasoningEffort>,
) -> anyhow::Result<AgentSpec> {
    Ok(AgentSpec {
        workdir: caller_workdir(),
        ..agent_base_for_runtime(runtime, reasoning)?
    })
}

pub fn agent_with_model(model: &str, reasoning: Option<ReasoningEffort>) -> AgentSpec {
    AgentSpec {
        workdir: caller_workdir(),
        ..agent_base_with_model(model, reasoning)
    }
}

pub async fn resolve_headless_agent_name(
    engine: &SessionEngine,
    workdir: &Path,
    explicit: Option<&str>,
    default_agent: Option<&str>,
) -> Result<AgentName, CoreError> {
    let binding = engine.bind_root_runtime(workdir).await?;
    let candidate = explicit
        .or(default_agent)
        .unwrap_or_else(|| binding.agent_catalog().default_agent_id());
    binding
        .resolve_agent(candidate)
        .map(|d| AgentName::new(d.stable_id))
        .ok_or_else(|| {
            CoreError::bundle(BundleError::UnknownAgentId {
                agent_id: candidate.into(),
            })
        })
}

pub struct OfflineNotice {
    pub config_path: PathBuf,
}
pub struct RuntimeConfig {
    pub router: ProviderRouter,
    pub catalog: Arc<ProviderCatalogSnapshot>,
    pub kinds: Arc<ProviderKinds>,
    pub model: String,
    pub mcp: BTreeMap<String, McpServerConfig>,
    pub plugins: Vec<PluginSpec>,
    pub default_agent: Option<String>,
    pub offline_notice: Option<OfflineNotice>,
    /// Process permission mode when no `permissions.toml` store is attached.
    pub permission: PermissionModel,
    pub pending_discovery: Vec<config::PendingCatalogDiscovery>,
    pub pure: bool,
    pub settings: config::EngineSettings,
    pub(crate) active_bundles: Option<ActiveBundles>,
}

pub use super::options::RuntimeFlags;

impl RuntimeFlags {
    pub async fn load_provider_kinds(
        &self,
        source: &InstalledSource,
    ) -> anyhow::Result<Arc<ProviderKinds>> {
        crate::app::provider_loader::load_for_selection(
            self.bare,
            self.bundles.as_deref(),
            self.pure,
            source,
        )
        .await
    }
}

#[derive(Clone, Copy, Debug)]
pub struct EngineBuild {
    pub process_kind: HostProcessKind,
    pub pure: bool,
    pub project_plugins: bool,
    pub defer_mcp: bool,
    pub defer_cached_services: bool,
}
// I/O work drains separately from tasks cancelled during a runtime shutdown.
#[must_use]
#[derive(Default)]
struct RuntimeTaskOwner {
    work: TaskGroup,
    io_tasks: tokio_util::task::TaskTracker,
}

/// Requirements for assembling a complete local application. Clones must
/// share the log and owner claim. Components receive narrower capabilities.
pub trait ApplicationStorage:
    EngineStorage
    + HostStorage
    + AgentModelPreferences
    + EffortPreferences
    + RuntimeLifecycle
    + Clone
    + 'static
{
}
impl<T> ApplicationStorage for T where
    T: EngineStorage
        + HostStorage
        + AgentModelPreferences
        + EffortPreferences
        + RuntimeLifecycle
        + Clone
        + 'static
{
}

struct RuntimeOwnerGuard<S: RuntimeLifecycle> {
    store: S,
    owner: Option<OwnerRunId>,
}
#[must_use]
pub struct BuiltSessionEngine<S> {
    storage: S,
    engine: Arc<SessionEngine>,
    agent_model_control: PersistentAgentModelControl,
    catalog_refresh: Arc<ProjectScopeRefresh>,
    provider_manager: Arc<ProviderManager>,
    asks: Option<tokio::sync::mpsc::UnboundedReceiver<AskRequest>>,
    questions: Option<tokio::sync::mpsc::UnboundedReceiver<QuestionRequest>>,
    mcp_control: Arc<dyn McpControl>,
    host_runtime: Arc<dyn HostRuntime>,
    app_host_runtime: Arc<AppHostRuntime>,
    lifecycle: RuntimeTaskOwner,
    #[cfg(all(unix, feature = "native-v3"))]
    deferred_services_ready: Option<tokio::sync::watch::Receiver<bool>>,
    runtime_owner: Option<OwnerRunId>,
}
#[must_use]
pub struct PreparedServer<S> {
    pub built: BuiltSessionEngine<S>,
    pub agent: Arc<AgentSpec>,
    pub default_agent: Option<String>,
    pub pure: bool,
    pub pending_discovery: Vec<config::PendingCatalogDiscovery>,
}
impl OfflineNotice {
    pub fn render(&self) -> String {
        let p = self.config_path.display();
        format!(
            "hya: no usable provider config found at {p}\n\
             hya: running in OFFLINE mode — the built-in provider only echoes input, so models cannot reason or use tools.\n\
             hya: to connect a real model, edit {p} (see docs/configuration.md)\n\
             hya:   and/or save a provider token with `hya auth login <provider>`."
        )
    }
}

impl RuntimeConfig {
    pub fn with_yolo(mut self, yolo: bool) -> Self {
        if yolo {
            self.permission = PermissionModel::Bypass;
            self.settings.permission_mode =
                config::RuntimePermissionMode::Override(PermissionModel::Bypass);
        }
        self
    }

    pub fn with_active_permissions(mut self) -> anyhow::Result<Self> {
        let path = self.settings.resolved_config_file();
        let report = config::load_existing_layers(&path, &[])?;
        let preset = report.settings.file.permission_preset.clone();
        let perm_path = config::permissions_path_from_report(&path, &report);
        self.settings.permissions_store = Some(Arc::new(config::PermissionsStore::with_preset(
            perm_path,
            preset.clone(),
        )?));
        self.settings.file.permission_preset = preset;
        Ok(self)
    }

    fn apply_selection(&mut self, sel: BuiltinBundleSelection) {
        if !sel.is_enabled("hya/core-agents")
            && self.default_agent.as_deref() == Some(BUILTIN_DEFAULT_AGENT_ID)
        {
            self.default_agent = None;
        }
        self.settings.set_builtin_bundles(sel);
    }

    pub fn with_flags(mut self, flags: RuntimeFlags) -> Self {
        self.settings.launch_trust = flags.trust;
        if flags.bare {
            self.settings
                .set_builtin_bundles(BuiltinBundleSelection::bare());
            self.default_agent = None;
            self.active_bundles = None;
        } else if let Some(spec) = flags.bundles.as_deref()
            && let Ok(sel) = BuiltinBundleSelection::parse_spec(spec)
        {
            self.apply_selection(sel);
            self.active_bundles = None;
        }
        if flags.pure {
            self.mcp.clear();
            self.plugins.clear();
            self.pure = true;
            self.active_bundles = None;
        }
        self
    }
}

pub fn offline_runtime(
    model_override: Option<String>,
    kinds: Arc<ProviderKinds>,
    source: InstalledSource,
) -> RuntimeConfig {
    offline_runtime_at(model_override, kinds, source, config::active_config_path())
}

fn offline_runtime_at(
    model_override: Option<String>,
    kinds: Arc<ProviderKinds>,
    source: InstalledSource,
    config_path: PathBuf,
) -> RuntimeConfig {
    let (router, model) = offline_router(model_override);
    let catalog = Arc::new(ProviderCatalogSnapshot::build(
        Vec::new(),
        Vec::new(),
        Some(ModelRef::new("hya/offline")),
    ));
    RuntimeConfig {
        router: router.with_catalog_snapshot(Arc::clone(&catalog)),
        catalog,
        kinds,
        model,
        mcp: BTreeMap::new(),
        plugins: Vec::new(),
        default_agent: None,
        offline_notice: Some(OfflineNotice { config_path }),
        permission: PermissionModel::Default,
        pending_discovery: Vec::new(),
        settings: config::EngineSettings::default().with_installed_source(source),
        pure: false,
        active_bundles: None,
    }
}

pub async fn resolve_runtime(
    model_override: Option<String>,
    flags: RuntimeFlags,
    source: InstalledSource,
) -> anyhow::Result<RuntimeConfig> {
    resolve_runtime_at(&config::active_config_path(), model_override, flags, source).await
}

/// Resolve an application using a specific config.toml. The selected file is
/// also used by provider edits, bundle reloads and permission refreshes. Process
/// defaults such as HYA_PROFILE and credential storage remain in effect.
pub async fn resolve_runtime_at(
    config_file: &Path,
    model_override: Option<String>,
    flags: RuntimeFlags,
    source: InstalledSource,
) -> anyhow::Result<RuntimeConfig> {
    let config_file = std::path::absolute(config_file)?;
    let (overridden, parsed) = (
        config::selection_override(flags.bare, flags.bundles.as_deref())?,
        config::parse_at(&config_file)?,
    );
    let profile = parsed
        .as_ref()
        .map_or("default", config::ParsedConfig::profile)
        .to_owned();
    let selection = overridden.clone().unwrap_or_else(|| {
        parsed
            .as_ref()
            .map_or_else(Default::default, |p| p.builtin_bundles().clone())
    });
    let active_bundles = resolve_profile_bundles(&selection, flags.pure, &source, &profile).await?;
    let kinds = crate::app::provider_loader::load_from_file(&active_bundles, &config_file).await?;
    let perm_settings = parsed
        .as_ref()
        .map(config::ParsedConfig::permission_settings);
    let mut runtime = match parsed {
        None => offline_runtime_at(model_override, kinds, source.clone(), config_file.clone()),
        Some(p) => match configured_runtime(model_override.clone(), p, Arc::clone(&kinds)).await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("hya: config error ({e:#}); using the offline provider");
                offline_runtime_at(model_override, kinds, source.clone(), config_file.clone())
            }
        },
    };
    if runtime.settings.permissions_store.is_none() {
        let (store, preset) = match perm_settings {
            Some(sp) => sp,
            None => (
                Arc::new(config::PermissionsStore::open(config::path_for_config(
                    &config_file,
                )?)?),
                None,
            ),
        };
        runtime.settings.permissions_store = Some(store);
        runtime.settings.file.permission_preset = preset;
    }
    if overridden.is_some() {
        runtime.apply_selection(selection);
    }
    runtime.settings.bind_config(config_file, profile);
    runtime.settings.startup_provider_kinds = Some(Arc::clone(&runtime.kinds));
    let mut runtime = runtime.with_flags(flags);
    runtime.settings.installed_source = source;
    runtime.active_bundles = Some(active_bundles);
    Ok(runtime)
}

async fn configured_runtime(
    model_override: Option<String>,
    parsed: config::ParsedConfig,
    kinds: Arc<ProviderKinds>,
) -> anyhow::Result<RuntimeConfig> {
    let cfg = config::resolve(parsed, &kinds).await?;
    let model = model_override
        .or_else(|| std::env::var("HYA_MODEL").ok())
        .unwrap_or_else(|| cfg.default_model.clone());
    let offline_notice = cfg.catalog.notice().map(|_| OfflineNotice {
        config_path: cfg.settings.resolved_config_file(),
    });
    Ok(RuntimeConfig {
        router: cfg.router,
        catalog: cfg.catalog,
        kinds,
        model,
        mcp: cfg.mcp,
        plugins: plugins::resolve(cfg.plugins),
        default_agent: cfg.default_agent,
        offline_notice,
        permission: cfg.permission.default_mode(),
        pending_discovery: cfg.pending_discovery,
        settings: cfg.settings,
        pure: false,
        active_bundles: None,
    })
}

impl<S: RuntimeLifecycle> BuiltSessionEngine<S> {
    #[must_use]
    pub fn catalog_refresh(&self) -> Arc<ProjectScopeRefresh> {
        Arc::clone(&self.catalog_refresh)
    }
    #[must_use]
    pub fn provider_manager(&self) -> Arc<ProviderManager> {
        Arc::clone(&self.provider_manager)
    }
    #[must_use]
    pub fn owner_run_id(&self) -> Option<OwnerRunId> {
        self.runtime_owner
    }
    #[must_use]
    pub fn engine(&self) -> Arc<SessionEngine> {
        Arc::clone(&self.engine)
    }
    #[must_use]
    pub fn host_runtime(&self) -> Arc<dyn HostRuntime> {
        Arc::clone(&self.host_runtime)
    }
    #[must_use]
    pub fn agent_model_control(&self) -> PersistentAgentModelControl {
        self.agent_model_control.clone()
    }
    #[must_use]
    pub fn mcp_control(&self) -> Arc<dyn McpControl> {
        Arc::clone(&self.mcp_control)
    }

    pub fn attach_interactions(
        &self,
        controls: &Arc<super::HostControls>,
        handlers: &super::tasks::TaskGroup,
    ) {
        self.app_host_runtime
            .attach_interactions(controls, handlers);
    }

    /// Administrative access belongs to the runtime that opened this store.
    pub fn store(&self) -> &S {
        &self.storage
    }

    pub(crate) fn driver(&self, name: &str) -> Option<Arc<dyn NativeDriver>> {
        self.app_host_runtime.driver(name)
    }

    pub fn take_asks(&mut self) -> Option<tokio::sync::mpsc::UnboundedReceiver<AskRequest>> {
        self.asks.take()
    }

    pub fn take_questions(
        &mut self,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<QuestionRequest>> {
        self.questions.take()
    }

    pub async fn effective_root_model(
        &self,
        agent: &AgentSpec,
        workdir: &Path,
    ) -> anyhow::Result<ModelRef> {
        let binding = self
            .engine
            .bind_root_runtime(workdir)
            .await
            .context("bind root runtime for Agent model resolution")?;
        self.agent_model_control
            .effective_model(&binding, agent.name.as_str(), &agent.model)
            .context("resolve effective root Agent model")
    }

    pub async fn notify_runtime_restored(&self) -> Result<(), CoreError> {
        #[cfg(all(unix, feature = "native-v3"))]
        if let Some(mut ready_rx) = self.deferred_services_ready.clone() {
            let (engine, stop) = (Arc::clone(&self.engine), self.lifecycle.work.stop.clone());
            spawn_service(
                "runtime_restored",
                self.lifecycle.work.tasks.track_future(async move {
                    while !*ready_rx.borrow_and_update() {
                        if stop.is_cancelled() || ready_rx.changed().await.is_err() {
                            return;
                        }
                    }
                    if !stop.is_cancelled()
                        && let Err(e) = engine.notify_runtime_restored().await
                    {
                        tracing::warn!(%e, "deferred runtime.restored hook failed");
                    }
                }),
            );
            return Ok(());
        }
        self.engine.notify_runtime_restored().await
    }

    /// Finish in-flight turns while bundle sources stay loaded, so projection
    /// reads that need their reducers still work until `shutdown`.
    pub fn drain_turns(
        &self,
        cause: FinishCause,
    ) -> impl std::future::Future<Output = TurnDrainReport> + Send + 'static + use<S> {
        let (engine, shutdown) = (self.engine.clone(), self.lifecycle.work.shutdown());
        async move {
            engine.begin_drain(cause);
            shutdown.await;
            engine.drain_turns(cause, DRAIN_DEADLINE).await
        }
    }

    pub fn drain(
        &self,
        cause: FinishCause,
    ) -> impl std::future::Future<Output = TurnDrainReport> + Send + 'static + use<S> {
        let (turns, engine, io_tasks) = (
            self.drain_turns(cause),
            self.engine.clone(),
            self.lifecycle.io_tasks.clone(),
        );
        async move {
            let r = turns.await;
            engine.runtime_registry().shutdown_sources().await;
            io_tasks.close();
            io_tasks.wait().await;
            r
        }
    }

    pub async fn shutdown(&mut self) -> Result<(), CoreError> {
        self.drain(FinishCause::Shutdown).await;
        self.finish_shutdown().await
    }

    pub async fn finish_shutdown(&mut self) -> Result<(), CoreError> {
        self.storage.drain_before_exit().await;
        if let Some(owner) = self.runtime_owner.take() {
            self.storage.release_runtime_owner(owner)?;
        }
        Ok(())
    }
}

fn defer_sideplanes() -> bool {
    std::env::var("HYA_DEFER_SIDEPLANES").map_or(true, |v| {
        !["0", "false", "off", "no"].contains(&v.trim().to_ascii_lowercase().as_str())
    })
}

impl Default for EngineBuild {
    fn default() -> Self {
        Self {
            process_kind: HostProcessKind::Cli,
            pure: false,
            project_plugins: true,
            defer_mcp: defer_sideplanes(),
            defer_cached_services: false,
        }
    }
}

pub(super) fn resolve_host_runtime_context(
    config_file: &Path,
    profile: String,
    process_kind: HostProcessKind,
) -> anyhow::Result<HostRuntimeContext> {
    let config_file = std::path::absolute(config_file).context("resolve the hya config file")?;
    let config_dir = config_file
        .parent()
        .context("the hya config file must have a parent directory")?
        .to_path_buf();
    let state_dir = std::path::absolute(config::state::state_dir_path())
        .context("resolve the hya state directory")?;
    let profile_state_dir = config::state::profile_state_dir(&state_dir, &profile);
    Ok(HostRuntimeContext {
        profile,
        config_file,
        config_dir,
        state_dir,
        profile_state_dir,
        process_kind,
    })
}

pub fn category_model_fallbacks(categories: &CategoryRegistry) -> HashMap<ModelRef, Vec<ModelRef>> {
    let mut out = HashMap::new();
    for (_, cs) in categories.resolution_candidates() {
        for (i, c) in cs.iter().enumerate() {
            if cs.len() - i > 1 {
                out.entry(c.clone()).or_insert_with(|| cs[i..].to_vec());
            }
        }
    }
    out
}

impl<S: RuntimeLifecycle> Drop for RuntimeOwnerGuard<S> {
    fn drop(&mut self) {
        if let Some(o) = self.owner.take()
            && let Err(e) = self.store.release_runtime_owner(o)
        {
            tracing::warn!(owner = ?o, error = %e, "failed to release runtime owner");
        }
    }
}

pub async fn build_session_engine<S: ApplicationStorage>(
    store: S,
    router: ProviderRouter,
    agent: &AgentSpec,
    mcp: BTreeMap<String, McpServerConfig>,
    plugins: Vec<PluginSpec>,
    tool_config: (PermissionModel, config::EngineSettings),
    options: EngineBuild,
) -> anyhow::Result<BuiltSessionEngine<S>> {
    build_session_engine_inner(
        store,
        router,
        agent,
        mcp,
        plugins,
        tool_config,
        options,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn build_session_engine_inner<S: ApplicationStorage>(
    store: S,
    router: ProviderRouter,
    agent: &AgentSpec,
    mcp: BTreeMap<String, McpServerConfig>,
    plugins: Vec<PluginSpec>,
    tool_config: (PermissionModel, config::EngineSettings),
    options: EngineBuild,
    preloaded_bundles: Option<PreloadedRegistry>,
) -> anyhow::Result<BuiltSessionEngine<S>> {
    build_session_engine_inner_excluding(
        store,
        router,
        agent,
        mcp,
        plugins,
        tool_config,
        options,
        preloaded_bundles,
        &HashSet::new(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn build_session_engine_inner_excluding<S: ApplicationStorage>(
    store: S,
    router: ProviderRouter,
    agent: &AgentSpec,
    mcp: BTreeMap<String, McpServerConfig>,
    plugins: Vec<PluginSpec>,
    tool_config: (PermissionModel, config::EngineSettings),
    options: EngineBuild,
    preloaded_bundles: Option<PreloadedRegistry>,
    exclude_recovery: &HashSet<SessionId>,
) -> anyhow::Result<BuiltSessionEngine<S>> {
    let (process_model, mut settings) = tool_config;
    let startup_provider_kinds = settings.startup_provider_kinds.take();
    let store = settings
        .file
        .projection_cache_budget_bytes
        .map_or(store.clone(), |b| store.with_projection_cache_budget(b));
    let (lifecycle, owner_run_id) = (RuntimeTaskOwner::default(), OwnerRunId::new());
    store
        .claim_runtime_owner(owner_run_id)
        .context("claim runtime owner before startup recovery")?;
    let mut owner_guard = RuntimeOwnerGuard {
        store: store.clone(),
        owner: Some(owner_run_id),
    };
    store
        .recover_interrupted_turns_excluding(owner_run_id, exclude_recovery)
        .await
        .context(if exclude_recovery.is_empty() {
            "close turns a stopped process left open"
        } else {
            "close non-pinned turns a stopped process left open"
        })?;
    startup_trace::mark("interrupted_turns_recovered", None);
    startup_trace::mark("store_recovery", None);
    let (builtins, categories, router) = (
        settings.builtin_bundles().clone(),
        Arc::new(settings.categories()?),
        Arc::new(router),
    );
    let profile = settings.runtime_profile()?;
    let config_file = settings.resolved_config_file();
    let mut app_host_runtime = AppHostRuntime::new(
        store.clone(),
        owner_run_id,
        config_file.clone(),
        #[cfg(all(unix, feature = "native-v3"))]
        super::governor::Control::new(settings.admission(), settings.has_stream_override()),
        agent.clone(),
        Arc::clone(&categories),
    );
    if !options.pure {
        app_host_runtime = app_host_runtime.with_runtime_context(resolve_host_runtime_context(
            &config_file,
            profile.clone(),
            options.process_kind,
        )?);
    }
    let app_host_runtime = Arc::new(app_host_runtime);
    let host_runtime: Arc<dyn HostRuntime> = Arc::new(app_host_runtime.ports());
    let project_plugins = if options.pure || !options.project_plugins {
        ProjectPluginSettings::disabled()
    } else {
        let configured = settings.plugin_ids();
        ProjectPluginSettings::new(host_info()).with_configured_ids(
            plugins
                .iter()
                .map(|s| s.id.clone())
                .filter(|id| !configured.contains(id)),
        )
    };
    let (defer_mcp, code_mode) = (options.defer_mcp && !mcp.is_empty(), settings.code_mode());
    let mut rt_reg = RuntimeRegistry::new(standard_registry(), catalog_from_prepared(&[])?)
        .with_skill_discovery(skill_catalog::discover, Vec::new);
    if !options.pure
        && let Some(tool) = code_mode::tool_for_mode(
            code_mode,
            &settings.resolved_config_file(),
            settings.code_judge().cloned(),
            false,
        )
    {
        let agent_tool = code_mode::tool_for_mode(
            code_mode,
            &settings.resolved_config_file(),
            settings.code_judge().cloned(),
            true,
        )
        .context("configured code mode must offer an agent tool")?;
        rt_reg = rt_reg.with_tool_configuration(move |reg| {
            let chosen = if reg.has_permission(ToolPermission::Task) {
                Arc::clone(&agent_tool)
            } else {
                Arc::clone(&tool)
            };
            crate::code_mode::register(reg, chosen)?;
            Ok(())
        })?;
    }
    let runtime = Arc::new(rt_reg.with_pure_skills(options.pure));
    let reconciler =
        Arc::new(RuntimeReconciler::new(runtime.clone()).with_io_tasks(lifecycle.io_tasks.clone()));
    let mcp_control = Arc::new(RuntimeMcpControl::new(reconciler.clone()));
    let (permission, asks) = PermissionPlane::new(PermissionPolicy::with_mode(process_model));
    if settings.launch_trust.is_some() {
        let store = match settings.permissions_store.take() {
            Some(store) => store,
            None => Arc::new(config::PermissionsStore::with_preset(
                config::path_for_config(&settings.resolved_config_file())?,
                settings.file.permission_preset.clone(),
            )?),
        };
        settings.permissions_store = Some(store.for_launch(settings.launch_trust));
    }
    let permissions = settings
        .permissions_store
        .as_ref()
        .map(|s| {
            let (snap, preset, mode) = (
                s.snapshot(),
                settings.file.permission_preset.clone(),
                settings.permission_mode,
            );
            let policy = mode.compile(&snap, preset.as_deref(), &[])?;
            Ok::<_, anyhow::Error>(RuntimePermissions::new(
                s.clone(),
                preset,
                mode,
                permission.with_policy(policy),
                snap,
            ))
        })
        .transpose()?;
    if let Some(p) = &permissions {
        p.refresh_global().await?;
    }
    let permission = permissions
        .as_ref()
        .map_or(permission, |p| p.global().clone());
    let installed_refresh = Arc::new(
        InstalledBundleRefresh::new(settings.installed_source.clone())
            .with_builtin_selection(if options.pure {
                BuiltinBundleSelection::bare()
            } else {
                builtins
            })
            .with_config_file(settings.resolved_config_file())
            .with_io_tasks(lifecycle.io_tasks.clone())
            .with_host_reads(Arc::new(StoreSessionReads::new(store.clone())))
            .with_host_runtime(app_host_runtime.clone())
            .with_startup_provider_kinds(startup_provider_kinds.clone())
            .with_preloaded_registry(preloaded_bundles)
            .with_defer_cached_services(options.defer_cached_services)
            .with_process_kind(options.process_kind)
            .with_profile(profile),
    );
    let catalog_refresh = Arc::new(
        ProjectScopeRefresh::new(Arc::clone(&installed_refresh))
            .with_project_plugins(project_plugins)
            .with_permissions(permissions)
            .with_config_plugins(reconciler.clone(), options.pure)?,
    );
    let (interaction, questions) = InteractionPlane::new();
    let bus = EventBus::new(config::resolve_event_bus_capacity());
    let sidecar_env = Arc::new(BundleSidecarEnvironment::production(
        lifecycle.io_tasks.clone(),
    ));
    let (agent_cfg, agent_efforts) =
        settings.agents(&categories, |m| router.resolve(m).is_some())?;
    let engine = SessionEngine::new(store.clone(), router, runtime, permission, bus);
    #[cfg(not(all(unix, feature = "native-v3")))]
    engine.configure_stream_governor(settings.admission())?;
    let engine = Arc::new(
        engine
            .with_pure_context(options.pure)
            .with_runtime_owner(owner_run_id)
            .with_global_reasoning(settings.reasoning())
            .with_catalog_scope_cache(settings.scopes())
            .with_bundle_session_idle(settings.bundle_session_idle())
            .with_catalog_refresh(catalog_refresh.clone())
            .with_sidecar_environment(sidecar_env.clone())
            .with_fenced_sidecars(app_host_runtime.fenced_sidecars.clone())
            .with_model_categories(categories.clone())
            .with_model_fallbacks(category_model_fallbacks(&categories))
            .with_token_accounting(TokenAccounting::new(settings.token_accounting()))
            .with_compact_max_context(settings.compact_max_context())
            .with_code_tool(
                (!options.pure && code_mode != config::CodeMode::Normal)
                    .then(|| config::CodeMode::TOOL.into()),
                code_mode == config::CodeMode::Only,
            )
            .with_interaction(interaction),
    );
    let provider_manager = Arc::new(ProviderManager::for_config(
        Arc::clone(&engine),
        startup_provider_kinds.unwrap_or_else(|| Arc::new(ProviderKinds::core())),
        config_file.clone(),
    ));
    installed_refresh.attach_providers(&provider_manager);
    app_host_runtime.attach_provider_kinds(provider_manager.shared_kinds());
    app_host_runtime.attach_engine(&engine);
    super::job_sink::AppJobSink::attach(&app_host_runtime, &engine);
    app_host_runtime.attach_sidecar_environment(sidecar_env);
    #[cfg(all(unix, feature = "native-v3"))]
    app_host_runtime.governor().attach(&engine)?;
    match installed_refresh
        .refresh_watched(&engine.runtime_registry())
        .await
    {
        Ok(_) => {}
        Err(CoreError::BundleRefresh(errs)) => {
            for (bundle_id, error) in errs {
                tracing::warn!(%bundle_id, %error, "initial bundle publication skipped a source");
            }
        }
        Err(e) => return Err(e.into()),
    }
    #[cfg(all(unix, feature = "native-v3"))]
    let deferred_services_ready = {
        let deferred = installed_refresh.take_deferred_services();
        if deferred.is_empty() {
            None
        } else {
            let ((all_tx, all_rx), stop) = (
                tokio::sync::watch::channel(false),
                lifecycle.work.stop.clone(),
            );
            let (refresh, runtime) = (Arc::clone(&installed_refresh), engine.runtime_registry());
            spawn_service(
                "native_v3_services",
                lifecycle.work.tasks.track_future(async move {
                    let started = futures::future::join_all(deferred.into_iter().map(|(n, tx)| {
                        let stop = stop.clone();
                        async move {
                            let res = if stop.is_cancelled() {
                                Ok(())
                            } else {
                                n.start_services().await
                            };
                            if let Err(e) = &res {
                                tracing::warn!(
                                    bundle = n.loaded.description.bundle_id,
                                    %e,
                                    "deferred native v3 service start failed"
                                );
                            }
                            let _ = tx.send(true);
                            res
                        }
                    }))
                    .await;
                    // A failed generation stays published until a refresh replaces it.
                    if !stop.is_cancelled()
                        && started.iter().any(Result::is_err)
                        && let Err(e) = refresh.refresh_after_failed_start(&runtime).await
                    {
                        tracing::warn!(%e, "bundle refresh after a failed service start failed");
                    }
                    let _ = all_tx.send(true);
                }),
            );
            Some(all_rx)
        }
    };
    let agent_model_control = PersistentAgentModelControl::load(
        store.clone(),
        owner_run_id,
        engine.runtime_registry(),
        engine.clone(),
    )
    .await
    .context("load Agent model preferences before engine readiness")?
    .with_categories(categories)
    .with_configuration_snapshot(
        AgentModelConfigFiles::new(settings.resolved_config_file()),
        agent_cfg,
    )
    .await;
    engine
        .runtime_registry()
        .publish_agent_effort_configuration(agent_efforts);
    let mut all: Vec<_> = plugins
        .into_iter()
        .map(|s| DesiredSource::plugin(SourceId::plugin(s.id.clone()), s))
        .collect();
    let mcp_desired: Vec<_> = mcp
        .iter()
        .map(|(n, c)| DesiredSource::mcp(SourceId::mcp(n.clone()), c.clone()))
        .collect();
    if defer_mcp {
        let plan = reconciler
            .replace_desired(all.clone())
            .context("plan startup plugin reconciliation")?;
        if let Err(e) = reconciler
            .reconcile_plan(plan, lifecycle.work.stop.clone())
            .await
        {
            eprintln!("hya: plugin reconciliation rejected ({e})");
        }
    }
    all.extend(mcp_desired);
    let plan = reconciler.replace_desired(all).context(if defer_mcp {
        "plan deferred MCP reconciliation"
    } else {
        "plan startup runtime reconciliation"
    })?;
    if defer_mcp {
        let (r_bg, stop) = (reconciler.clone(), lifecycle.work.stop.clone());
        spawn_service(
            "mcp_reconcile",
            lifecycle.work.tasks.track_future(async move {
                if let Err(e) = r_bg.reconcile_plan(plan, stop).await {
                    eprintln!("hya: MCP runtime refresh rejected ({e})");
                }
            }),
        );
    } else if let Err(e) = reconciler
        .reconcile_plan(plan, lifecycle.work.stop.clone())
        .await
    {
        eprintln!("hya: startup runtime reconciliation rejected ({e})");
    }
    startup_trace::mark("engine_runtime", None);
    let (weak_eng, stop) = (Arc::downgrade(&engine), lifecycle.work.stop.clone());
    spawn_service(
        "catalog_scope_sweeper",
        lifecycle.work.tasks.track_future(async move {
            let mut ticks = tokio::time::interval(CATALOG_SCOPE_SWEEP_PERIOD);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticks.tick().await;
            loop {
                tokio::select! {
                    biased;
                    () = stop.cancelled() => break,
                    _ = ticks.tick() => {}
                }
                let Some(eng) = weak_eng.upgrade() else {
                    break;
                };
                eng.sweep_catalog_scopes();
                tokio::select! {
                    biased;
                    () = stop.cancelled() => break,
                    () = eng.sweep_idle_workspace_readers() => {}
                }
            }
        }),
    );
    Ok(BuiltSessionEngine {
        storage: store,
        engine,
        asks: Some(asks),
        questions: Some(questions),
        mcp_control,
        host_runtime,
        app_host_runtime,
        lifecycle,
        agent_model_control,
        catalog_refresh,
        provider_manager,
        #[cfg(all(unix, feature = "native-v3"))]
        deferred_services_ready,
        runtime_owner: owner_guard.owner.take(),
    })
}

pub(crate) fn spawn_service<F: std::future::Future<Output = ()> + Send + 'static>(
    name: &'static str,
    task: F,
) -> tokio::task::JoinHandle<()> {
    startup_trace::mark("service", Some(name));
    tokio::spawn(crate::tool::deadline::inherit(task))
}

impl<S: ApplicationStorage> PreparedServer<S> {
    pub async fn build(store: S, runtime: RuntimeConfig) -> anyhow::Result<Self> {
        Self::build_with_handoff(store, runtime, &HashSet::new()).await
    }

    pub async fn build_with_handoff(
        store: S,
        mut runtime: RuntimeConfig,
        exclude_recovery: &HashSet<SessionId>,
    ) -> anyhow::Result<Self> {
        let selection = runtime.settings.builtin_bundles().clone();
        let active = match runtime.active_bundles.take() {
            Some(active) => active,
            None => {
                resolve_profile_bundles(
                    &selection,
                    runtime.pure,
                    &runtime.settings.installed_source,
                    &runtime.settings.runtime_profile()?,
                )
                .await?
            }
        };
        let catalog = catalog_from_prepared(&active.installed.iter().collect::<Vec<_>>())?;
        let preloaded = active.preloaded;
        let agent = Arc::new(AgentSpec {
            name: AgentName::new(catalog.default_agent_id()),
            ..agent_base_with_model(&runtime.model, None)
        });
        let options = EngineBuild {
            process_kind: HostProcessKind::Server,
            pure: runtime.pure,
            defer_cached_services: defer_sideplanes(),
            ..Default::default()
        };
        let built = build_session_engine_inner_excluding(
            store,
            runtime.router,
            &agent,
            runtime.mcp,
            runtime.plugins,
            (runtime.permission, runtime.settings),
            options,
            preloaded,
            exclude_recovery,
        )
        .await?;
        Ok(Self {
            built,
            agent,
            default_agent: runtime.default_agent,
            pure: runtime.pure,
            pending_discovery: runtime.pending_discovery,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    use hya_store::store::SessionStore;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_launches_keep_separate_trust_across_policy_reloads() -> anyhow::Result<()> {
        use config::ProjectTrust::{All, Limited};
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let path = root.join("permissions.toml");
        let write_trust = |level| {
            std::fs::write(
                &path,
                format!(
                    "schema_version = 1\n[projects.'{}']\ntrust = '{level}'\n",
                    root.display()
                ),
            )
        };
        write_trust("limited")?;
        let store = Arc::new(config::PermissionsStore::open(path.clone())?);
        let start = |trust| {
            let mut runtime =
                offline_runtime(None, Arc::new(ProviderKinds::core()), Default::default());
            runtime.settings.permissions_store = Some(store.clone());
            let runtime = runtime.with_flags(RuntimeFlags {
                trust,
                pure: true,
                bare: true,
                ..Default::default()
            });
            async move {
                let log = SessionStore::connect_memory().await?;
                PreparedServer::build(log, runtime).await
            }
        };
        let (mut elevated, mut restricted, mut configured) =
            tokio::try_join!(start(Some(All)), start(Some(Limited)), start(None))?;
        let roots = std::slice::from_ref(&root);
        let trust = |app: &PreparedServer<SessionStore>| -> anyhow::Result<_> {
            let snapshot = app.built.catalog_refresh().permissions_snapshot()?;
            Ok(config::runtime_roots_trust(&snapshot, roots))
        };
        assert_eq!(trust(&elevated)?.trusted_all_roots, roots);
        assert!(trust(&restricted)?.trusted_all_roots.is_empty());
        assert!(trust(&configured)?.trusted_all_roots.is_empty());
        assert!(
            config::effective_roots_trust(
                elevated
                    .built
                    .catalog_refresh()
                    .permissions_snapshot()?
                    .as_ref(),
                roots,
            )
            .trusted_all_roots
            .is_empty()
        );

        write_trust("all")?;
        assert_eq!(trust(&configured)?.trusted_all_roots, roots);
        assert!(trust(&restricted)?.trusted_all_roots.is_empty());
        write_trust("none")?;
        for app in [&elevated, &restricted, &configured] {
            assert!(trust(app)?.has_blocked);
            assert!(
                app.built
                    .engine()
                    .validate_scope_trust(&root, roots)
                    .is_err()
            );
        }
        // An unrecognized key must not inject a decision or erase the last valid denial.
        std::fs::write(&path, "schema_version = 1\nlaunch_trust = 'all'\n")?;
        assert!(config::PermissionsStore::open(path.clone()).is_err());
        assert!(trust(&elevated)?.has_blocked);
        write_trust("limited")?;
        assert_eq!(trust(&elevated)?.trusted_all_roots, roots);
        assert!(trust(&configured)?.trusted_all_roots.is_empty());
        assert!(trust(&restricted)?.trusted_all_roots.is_empty());
        tokio::try_join!(
            elevated.built.shutdown(),
            restricted.built.shutdown(),
            configured.built.shutdown()
        )?;
        Ok(())
    }

    #[tokio::test]
    async fn failed_startup_releases_runtime_owner() {
        let store = SessionStore::connect_memory().await.unwrap();
        let first = OwnerRunId::new();
        store.claim_runtime_owner(first).unwrap();
        {
            let _g = RuntimeOwnerGuard {
                store: store.clone(),
                owner: Some(first),
            };
            assert!(store.claim_runtime_owner(OwnerRunId::new()).is_err());
        }
        let second = OwnerRunId::new();
        store.claim_runtime_owner(second).unwrap();
        store.release_runtime_owner(second).unwrap();
    }
}
