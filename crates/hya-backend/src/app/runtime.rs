//! Backend runtime bootstrap: config -> store -> session engine -> optional HTTP router.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use hya_native_v3_wire::domain::{AgentName, FinishCause, ModelRef, OwnerRunId, SessionId};

use super::control::McpControl;
use super::tasks::TaskGroup;
use crate::app::agent_model_config::AgentModelConfigFiles;
use crate::app::agent_model_control::PersistentAgentModelControl;
use crate::app::bundle_runtime::sidecar::environment::BundleSidecarEnvironment;
use crate::app::config::{self, getters};
use crate::app::host_runtime::{AppHostRuntime, InteractionQueues};
use crate::app::installed_bundle_refresh::{
    ActiveBundles, PreloadedRegistry, resolve_active_bundles,
};
use crate::app::permissions_control::PermissionsManager;
use crate::app::project_plugins::ProjectPluginSettings;
use crate::app::project_scope::RuntimePermissions;
use crate::app::provider_kinds::ProviderKinds;
use crate::app::runtime_reconcile::{
    DesiredSource, RuntimeMcpControl, RuntimeReconciler, SourceId,
};
use crate::app::{
    InstalledBundleRefresh, ProjectScopeRefresh, ProviderManager, bundle_registry_path, code_mode,
    plugins, startup_trace,
};
use crate::bundle::{BuiltinBundleSelection, BundleCatalog, BundleError, PreparedCatalog};
use crate::core_kernel::{CoreError, kernel::tools::standard_registry};
use crate::engine::agent_catalog::AgentCatalog;
use crate::engine::{
    AgentSpec, CategoryRegistry, DRAIN_DEADLINE, EventBus, RuntimeRegistry, SessionEngine,
    StoreSessionReads, TokenAccounting, TurnDrainReport, skill_catalog,
};
use crate::plugin::{HostInfo, config::PluginSpec, mcp::McpServerConfig};
use crate::provider::{DevProvider, ProviderCatalogSnapshot, ProviderRouter, ReasoningEffort};
use crate::server::{AppState, AppStateBuilder, ShutdownReason};
use crate::store::SessionStore;
use crate::tool::host_runtime::{HostProcessKind, HostRuntime, HostRuntimeContext, NativeDriver};
use crate::tool::{
    AskRequest, InteractionPlane, PermissionModel, PermissionPlane, PermissionPolicy,
    QuestionRequest, ToolPermission,
};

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

pub(crate) async fn installed_agent_catalog(
    selection: &BuiltinBundleSelection,
    pure: bool,
) -> anyhow::Result<Arc<AgentCatalog>> {
    let active = resolve_active_bundles(selection, pure).await?;
    catalog_from_prepared(&active.installed.iter().collect::<Vec<_>>())
}

pub fn bare_tool_registry() -> crate::tool::ToolRegistry {
    standard_registry()
}

pub fn host_info() -> HostInfo {
    HostInfo {
        name: "hya".into(),
        version: crate::version::BACKEND_VERSION.into(),
    }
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

pub(crate) fn agent_for_runtime(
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

pub(crate) async fn resolve_headless_agent_name(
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
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RuntimeFlags {
    pub bare: bool,
    pub bundles: Option<String>,
    pub pure: bool,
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

struct RuntimeOwnerGuard {
    store: SessionStore,
    owner: Option<OwnerRunId>,
}
#[must_use]
pub struct BuiltSessionEngine {
    engine: Arc<SessionEngine>,
    agent_model_control: PersistentAgentModelControl,
    catalog_refresh: Arc<ProjectScopeRefresh>,
    provider_manager: Arc<ProviderManager>,
    asks: Option<tokio::sync::mpsc::UnboundedReceiver<AskRequest>>,
    questions: Option<tokio::sync::mpsc::UnboundedReceiver<QuestionRequest>>,
    mcp_control: Arc<dyn McpControl>,
    host_runtime: Arc<dyn HostRuntime>,
    pub(crate) app_host_runtime: Arc<AppHostRuntime>,
    lifecycle: RuntimeTaskOwner,
    #[cfg(unix)]
    deferred_services_ready: Option<tokio::sync::watch::Receiver<bool>>,
    runtime_owner: Option<OwnerRunId>,
}
#[must_use]
pub struct ServerEngine {
    built: BuiltSessionEngine,
    agent: Arc<AgentSpec>,
    default_agent: Option<String>,
    pure: bool,
    pending_discovery: Vec<config::PendingCatalogDiscovery>,
}
#[must_use]
pub struct ServerRuntime {
    built: BuiltSessionEngine,
    state: AppState,
    provider_manager: Arc<ProviderManager>,
    pending_discovery: Vec<config::PendingCatalogDiscovery>,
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

pub(crate) fn env_builtin_bundles() -> Option<String> {
    std::env::var(crate::bundle::BUILTIN_BUNDLES_ENV)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

impl RuntimeConfig {
    pub(crate) fn with_yolo(mut self, yolo: bool) -> Self {
        if yolo {
            self.permission = PermissionModel::Bypass;
            self.settings.permission_mode =
                config::RuntimePermissionMode::Override(PermissionModel::Bypass);
        }
        self
    }

    pub(crate) fn with_active_permissions(mut self) -> anyhow::Result<Self> {
        let path = config::active_config_path();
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

    pub(crate) fn with_flags(mut self, flags: RuntimeFlags) -> Self {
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

pub(crate) fn selection_override(
    bare: bool,
    bundles: Option<&str>,
) -> anyhow::Result<Option<BuiltinBundleSelection>> {
    anyhow::ensure!(
        !(bare && bundles.is_some()),
        "`--bare` cannot be combined with `--bundles`; omit `--bare` or pass `--bundles bare`"
    );
    if bare {
        return Ok(Some(BuiltinBundleSelection::bare()));
    }
    if let Some(s) = bundles {
        return Ok(Some(BuiltinBundleSelection::parse_spec(s)?));
    }
    env_builtin_bundles()
        .map(|s| {
            BuiltinBundleSelection::parse_spec(&s)
                .with_context(|| format!("parse {}={s:?}", crate::bundle::BUILTIN_BUNDLES_ENV))
        })
        .transpose()
}

pub(crate) fn builtin_selection_for(
    bare: bool,
    bundles: Option<&str>,
) -> anyhow::Result<BuiltinBundleSelection> {
    selection_override(bare, bundles)?.map_or_else(config::configured_builtin_bundles, Ok)
}

pub(crate) fn offline_runtime(
    model_override: Option<String>,
    kinds: Arc<ProviderKinds>,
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
        offline_notice: Some(OfflineNotice {
            config_path: config::active_config_path(),
        }),
        permission: PermissionModel::Default,
        pending_discovery: Vec::new(),
        settings: config::EngineSettings::default(),
        pure: false,
        active_bundles: None,
    }
}

pub async fn resolve_runtime(
    model_override: Option<String>,
    flags: RuntimeFlags,
) -> anyhow::Result<RuntimeConfig> {
    let (overridden, parsed) = (
        selection_override(flags.bare, flags.bundles.as_deref())?,
        config::parse()?,
    );
    let selection = overridden.clone().unwrap_or_else(|| {
        parsed
            .as_ref()
            .map_or_else(Default::default, |p| p.builtin_bundles().clone())
    });
    let active_bundles = resolve_active_bundles(&selection, flags.pure).await?;
    let kinds = crate::app::provider_kinds::load_from_active(&active_bundles).await?;
    let perm_settings = parsed
        .as_ref()
        .map(config::ParsedConfig::permission_settings);
    let mut runtime = match parsed {
        None => offline_runtime(model_override, kinds),
        Some(p) => match configured_runtime(model_override.clone(), p, Arc::clone(&kinds)).await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("hya: config error ({e:#}); using the offline provider");
                offline_runtime(model_override, kinds)
            }
        },
    };
    if runtime.settings.permissions_store.is_none() {
        let (store, preset) = match perm_settings {
            Some(sp) => sp,
            None => (
                Arc::new(config::PermissionsStore::open(
                    config::active_permissions_path()?,
                )?),
                None,
            ),
        };
        runtime.settings.permissions_store = Some(store);
        runtime.settings.file.permission_preset = preset;
    }
    if overridden.is_some() {
        runtime.apply_selection(selection);
    }
    runtime.settings.startup_provider_kinds = Some(Arc::clone(&runtime.kinds));
    let mut runtime = runtime.with_flags(flags);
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
        config_path: config::active_config_path(),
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

#[derive(Debug, thiserror::Error)]
#[error("{context}")]
pub(crate) struct RuntimeStoreOpenError {
    context: String,
    #[source]
    source: crate::store::StoreError,
}

impl RuntimeStoreOpenError {
    pub(crate) fn is_owner_busy(&self) -> bool {
        matches!(self.source, crate::store::StoreError::RuntimeOwnerBusy)
    }

    fn into_anyhow(self) -> anyhow::Error {
        anyhow::Error::new(self.source).context(self.context)
    }
}

pub(crate) async fn open_runtime_store(db: &str) -> Result<SessionStore, RuntimeStoreOpenError> {
    open_store_inner(db, false, false).await
}

pub(crate) async fn open_runtime_store_handoff(
    db: &str,
) -> Result<SessionStore, RuntimeStoreOpenError> {
    open_store_inner(db, false, true).await
}

pub(crate) async fn open_runtime_store_or_memory(
    db: &str,
) -> Result<SessionStore, RuntimeStoreOpenError> {
    let store = open_store_inner(db, true, false).await?;
    if let Some((path, reason)) = store.memory_fallback() {
        eprintln!(
            "warning: could not open store at {} ({reason}); running in memory — nothing will be persisted",
            path.display()
        );
    }
    Ok(store)
}

async fn open_store_inner(
    db: &str,
    fallback: bool,
    handoff: bool,
) -> Result<SessionStore, RuntimeStoreOpenError> {
    // This process can run tools: stop those that hya processes which died
    // without cleaning up left behind.
    crate::core_kernel::kernel::tools::tool_owner::sweep_orphans_in_background();
    let res = match (db, fallback, handoff) {
        ("", _, _) => SessionStore::connect_memory().await,
        (_, _, true) => SessionStore::connect_runtime_handoff(db).await,
        (_, true, false) => SessionStore::connect_runtime_or_memory(db).await,
        (_, false, false) => SessionStore::connect_runtime(db).await,
    };
    res.map_err(|source| RuntimeStoreOpenError {
        context: if db.is_empty() {
            "open in-memory store".into()
        } else {
            format!("open store at {db}")
        },
        source,
    })
}

pub async fn open_store(db: &str) -> anyhow::Result<SessionStore> {
    open_runtime_store(db)
        .await
        .map_err(RuntimeStoreOpenError::into_anyhow)
}

getters!(BuiltSessionEngine {
    pub engine -> Arc<SessionEngine>: |s| Arc::clone(&s.engine);
    pub host_runtime -> Arc<dyn HostRuntime>: |s| Arc::clone(&s.host_runtime);
    pub(crate) agent_model_control -> PersistentAgentModelControl: |s| s.agent_model_control.clone();
    pub(crate) mcp_control -> Arc<dyn McpControl>: |s| Arc::clone(&s.mcp_control);
});

impl BuiltSessionEngine {
    pub(crate) fn driver(&self, name: &str) -> Option<Arc<dyn NativeDriver>> {
        self.app_host_runtime.driver(name)
    }

    pub fn take_asks(&mut self) -> Option<tokio::sync::mpsc::UnboundedReceiver<AskRequest>> {
        self.asks.take()
    }

    pub(crate) fn take_questions(
        &mut self,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<QuestionRequest>> {
        self.questions.take()
    }

    pub(crate) async fn effective_root_model(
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

    pub(crate) async fn resume_interrupted(
        &self,
        state: &AppState,
    ) -> Result<Vec<SessionId>, CoreError> {
        let restored = state.resume_interrupted_turns().await;
        #[cfg(unix)]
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
            return Ok(restored);
        }
        self.engine.notify_runtime_restored().await?;
        Ok(restored)
    }

    /// Finish in-flight turns while bundle sources stay loaded, so projection
    /// reads that need their reducers still work until `shutdown`.
    pub(crate) fn drain_turns(
        &self,
        cause: FinishCause,
    ) -> impl std::future::Future<Output = TurnDrainReport> + Send + 'static + use<> {
        let (engine, shutdown) = (self.engine.clone(), self.lifecycle.work.shutdown());
        async move {
            engine.begin_drain(cause);
            shutdown.await;
            engine.drain_turns(cause, DRAIN_DEADLINE).await
        }
    }

    pub(crate) fn drain(
        &self,
        cause: FinishCause,
    ) -> impl std::future::Future<Output = TurnDrainReport> + Send + 'static + use<> {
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

    async fn finish_shutdown(&mut self) -> Result<(), CoreError> {
        self.engine
            .store()
            .drain_and_report_exit(crate::store::EXIT_DRAIN_TIMEOUT)
            .await;
        if let Some(owner) = self.runtime_owner.take() {
            self.engine.store().release_runtime_owner(owner)?;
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
    let state_dir =
        std::path::absolute(crate::state_dir_path()).context("resolve the hya state directory")?;
    let profile_state_dir = crate::profile_state_dir(&state_dir, &profile);
    Ok(HostRuntimeContext {
        profile,
        config_file,
        config_dir,
        state_dir,
        profile_state_dir,
        process_kind,
    })
}

pub(crate) fn category_model_fallbacks(
    categories: &CategoryRegistry,
) -> HashMap<ModelRef, Vec<ModelRef>> {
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

impl Drop for RuntimeOwnerGuard {
    fn drop(&mut self) {
        if let Some(o) = self.owner.take()
            && let Err(e) = self.store.release_runtime_owner(o)
        {
            tracing::warn!(owner = ?o, error = %e, "failed to release runtime owner");
        }
    }
}

pub async fn build_session_engine(
    store: SessionStore,
    router: ProviderRouter,
    agent: &AgentSpec,
    mcp: BTreeMap<String, McpServerConfig>,
    plugins: Vec<PluginSpec>,
    tool_config: (PermissionModel, config::EngineSettings),
    options: EngineBuild,
) -> anyhow::Result<BuiltSessionEngine> {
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
async fn build_session_engine_inner(
    store: SessionStore,
    router: ProviderRouter,
    agent: &AgentSpec,
    mcp: BTreeMap<String, McpServerConfig>,
    plugins: Vec<PluginSpec>,
    tool_config: (PermissionModel, config::EngineSettings),
    options: EngineBuild,
    preloaded_bundles: Option<PreloadedRegistry>,
) -> anyhow::Result<BuiltSessionEngine> {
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
async fn build_session_engine_inner_excluding(
    store: SessionStore,
    router: ProviderRouter,
    agent: &AgentSpec,
    mcp: BTreeMap<String, McpServerConfig>,
    plugins: Vec<PluginSpec>,
    tool_config: (PermissionModel, config::EngineSettings),
    options: EngineBuild,
    preloaded_bundles: Option<PreloadedRegistry>,
    exclude_recovery: &HashSet<SessionId>,
) -> anyhow::Result<BuiltSessionEngine> {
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
    if exclude_recovery.is_empty() {
        store
            .recover_interrupted_turns(owner_run_id)
            .await
            .context("close turns a stopped process left open")?;
    } else {
        store
            .recover_interrupted_turns_excluding(owner_run_id, exclude_recovery)
            .await
            .context("close non-pinned turns a stopped process left open")?;
    }
    startup_trace::mark("interrupted_turns_recovered", None);
    startup_trace::mark("store_recovery", None);
    let (builtins, categories, router) = (
        settings.builtin_bundles().clone(),
        Arc::new(settings.categories()?),
        Arc::new(router),
    );
    let profile = config::state_profile()?;
    let config_file = settings.resolved_config_file();
    let mut app_host_runtime = AppHostRuntime::new(
        store.clone(),
        owner_run_id,
        config_file.clone(),
        #[cfg(test)]
        Arc::clone(&router),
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
    #[cfg(unix)]
    let app_host_runtime =
        app_host_runtime.with_governor(settings.admission(), settings.has_stream_override());
    let app_host_runtime = Arc::new(app_host_runtime);
    let host_runtime: Arc<dyn HostRuntime> = app_host_runtime.clone();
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
        InstalledBundleRefresh::new(bundle_registry_path())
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
    #[cfg(not(unix))]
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
    let provider_manager = Arc::new(ProviderManager::new(
        Arc::clone(&engine),
        startup_provider_kinds.unwrap_or_else(|| Arc::new(ProviderKinds::core())),
    ));
    installed_refresh.attach_providers(&provider_manager);
    app_host_runtime.attach_provider_kinds(provider_manager.shared_kinds());
    app_host_runtime.attach_engine(&engine);
    super::job_sink::AppJobSink::attach(&app_host_runtime, &engine);
    app_host_runtime.attach_sidecar_environment(sidecar_env);
    #[cfg(unix)]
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
    #[cfg(unix)]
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
        engine.store().clone(),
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
        #[cfg(unix)]
        deferred_services_ready,
        runtime_owner: owner_guard.owner.take(),
    })
}

pub(crate) fn spawn_service<F: std::future::Future<Output = ()> + Send + 'static>(
    name: &'static str,
    task: F,
) -> tokio::task::JoinHandle<()> {
    startup_trace::mark("service", Some(name));
    tokio::spawn(task)
}

impl AppHostRuntime {
    pub(super) fn attach_interactions(self: &Arc<Self>, state: &AppState) {
        let st = &**state;
        let _ = self.interactions.set(InteractionQueues {
            permissions: st.permission_requests.clone(),
            questions: st.question_requests.clone(),
            control: st.permissions_control.clone(),
            catalog_updates: st.catalog_updates.clone(),
            metadata_epoch: st.metadata_epoch.clone(),
            drain_client: Arc::clone(&st.drain_client),
        });
        for rx in [
            st.permission_requests.subscribe(),
            st.question_requests.subscribe(),
        ] {
            state
                .handlers
                .spawn(Self::observe_interactions(Arc::downgrade(self), rx));
        }
    }
}

impl ServerEngine {
    pub async fn build(store: SessionStore, runtime: RuntimeConfig) -> anyhow::Result<Self> {
        Self::build_with_handoff(store, runtime, &HashSet::new()).await
    }

    pub(crate) async fn build_with_handoff(
        store: SessionStore,
        mut runtime: RuntimeConfig,
        exclude_recovery: &HashSet<SessionId>,
    ) -> anyhow::Result<Self> {
        let selection = runtime.settings.builtin_bundles().clone();
        let (catalog, preloaded) = match runtime.active_bundles.take() {
            Some(a) => (
                catalog_from_prepared(&a.installed.iter().collect::<Vec<_>>())?,
                a.preloaded,
            ),
            None => (
                installed_agent_catalog(&selection, runtime.pure).await?,
                None,
            ),
        };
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

    pub fn assemble(
        mut self,
        configure: impl FnOnce(AppStateBuilder) -> AppStateBuilder,
    ) -> anyhow::Result<ServerRuntime> {
        let asks = self.built.take_asks().context("asks receiver missing")?;
        let questions = self
            .built
            .take_questions()
            .context("questions receiver missing")?;
        let engine = self.built.engine();
        let provider_manager = Arc::clone(&self.built.provider_manager);
        let perms = PermissionsManager::new(engine.clone(), self.built.catalog_refresh.clone());
        let state = configure(
            AppState::builder(engine, self.agent)
                .with_permissions_control(Arc::new(perms))
                .with_provider_control(provider_manager.clone())
                .with_question_requests(questions)
                .with_mcp_control(self.built.mcp_control())
                .with_agent_model_control(self.built.agent_model_control())
                .with_default_agent(self.default_agent)
                .with_pure_guidance(self.pure)
                .with_permission_requests(asks),
        )
        .build();
        self.built.app_host_runtime.attach_interactions(&state);
        Ok(ServerRuntime {
            built: self.built,
            state,
            provider_manager,
            pending_discovery: self.pending_discovery,
        })
    }
}

impl ServerRuntime {
    pub fn app_state(&self) -> &AppState {
        &self.state
    }

    pub(crate) fn owner_run_id(&self) -> Option<OwnerRunId> {
        self.built.runtime_owner
    }

    pub(crate) fn catalog_refresh(&self) -> Arc<ProjectScopeRefresh> {
        Arc::clone(&self.built.catalog_refresh)
    }

    pub(crate) fn provider_manager(&self) -> Arc<ProviderManager> {
        Arc::clone(&self.provider_manager)
    }

    pub fn spawn_provider_catalog_refresh(
        &mut self,
        report_error: impl FnOnce(anyhow::Error) + Send + 'static,
    ) {
        let pending = std::mem::take(&mut self.pending_discovery);
        if pending.is_empty() {
            return;
        }
        let (mgr, state) = (self.provider_manager.clone(), self.state.clone());
        tokio::spawn(async move {
            match mgr.refresh_pending(pending).await {
                Ok(true) => state.notify_catalog_updated(),
                Ok(false) => {}
                Err(e) => report_error(e),
            }
        });
    }

    pub(crate) async fn resume_interrupted(&self) -> Result<Vec<SessionId>, CoreError> {
        self.built.resume_interrupted(&self.state).await
    }

    pub async fn drain(&self, reason: ShutdownReason, on_fenced: impl FnOnce()) {
        self.state.streams().close(reason);
        self.state.begin_shutdown();
        on_fenced();
        self.built.drain(FinishCause::Shutdown).await;
        self.state.shutdown().await;
    }

    pub async fn finish_shutdown(&mut self) -> Result<(), CoreError> {
        self.built.finish_shutdown().await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn open_store_strict_vs_fallback_and_owner_guard() {
        let dir = tempfile::tempdir().unwrap();
        let (strict, fb) = (dir.path().join("strict"), dir.path().join("fallback"));
        std::fs::create_dir_all(&strict).unwrap();
        std::fs::create_dir_all(&fb).unwrap();
        assert!(
            open_store(&strict.to_string_lossy())
                .await
                .err()
                .unwrap()
                .to_string()
                .contains("open store")
        );
        assert!(
            open_runtime_store_or_memory(&fb.to_string_lossy())
                .await
                .unwrap()
                .memory_fallback()
                .is_some()
        );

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
