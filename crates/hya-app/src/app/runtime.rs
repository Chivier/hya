//! Assemble a local session engine or prepare a server from resolved settings.
mod agents;
mod host;
mod lifecycle;
mod selection;

use anyhow::Context as _;
use hya_domain::domain::{AgentName, OwnerRunId, SessionId};
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
    sync::Arc,
};

use super::defaults::catalog_from_prepared;
use super::defaults::tools::bare_tool_registry;
pub use super::options::RuntimeFlags;
use super::tasks::spawn_service;
use crate::app::agent_model_config::AgentModelConfigFiles;
use crate::app::agent_model_control::PersistentAgentModelControl;
use crate::app::bundle_runtime::sidecar::BundleSidecarEnvironment;
use crate::app::config;
use crate::app::host_runtime::AppHostRuntime;
use crate::app::installed_bundle_refresh::{PreloadedRegistry, resolve_profile_bundles};
use crate::app::project_plugins::ProjectPluginSettings;
use crate::app::project_scope::RuntimePermissions;
use crate::app::provider_registry::ProviderKinds;
use crate::app::runtime_reconcile::{DesiredSource, RuntimeMcpControl, RuntimeReconciler};
use crate::app::runtime_source::SourceId;
use crate::app::{InstalledBundleRefresh, ProjectScopeRefresh, ProviderManager, startup_trace};
use crate::bundle::{BuiltinBundleSelection, BundleError};
use crate::core_kernel::CoreError;
use crate::engine::{
    AgentSpec, EventBus, RuntimeRegistry, SessionEngine, StoreSessionReads, TokenAccounting,
    skill_catalog,
};
use crate::plugin::{config::PluginSpec, mcp::McpServerConfig};
use crate::provider::ProviderRouter;
pub use agents::{agent_base_with_model, agent_with_model, category_model_fallbacks};
pub use host::EngineBuild;
use host::defer_sideplanes;
pub(super) use host::resolve_host_runtime_context;
pub use lifecycle::BuiltSessionEngine;
use lifecycle::{RuntimeOwnerGuard, RuntimeTaskOwner};
pub use selection::{
    OfflineNotice, RuntimeConfig, agent_for_runtime, installed_agent_catalog, offline_router,
    offline_runtime, resolve_for_process, resolve_runtime, resolve_runtime_at, resolve_with_bus,
};
// Preserve the app::runtime path for callers of the server adapter.
use super::host_info;
use crate::tool::host_runtime::{HostProcessKind, HostRuntime};
use crate::tool::{InteractionPlane, PermissionModel, PermissionPlane, PermissionPolicy};
use hya_engine::storage::{EngineStorage, HostStorage};
use hya_session::store::application::{AgentModelPreferences, RuntimeLifecycle};
use hya_session::store::ports::EffortPreferences;

const CATALOG_SCOPE_SWEEP_PERIOD: std::time::Duration = std::time::Duration::from_secs(60);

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

#[must_use]
pub struct PreparedServer<S> {
    pub built: BuiltSessionEngine<S>,
    pub agent: Arc<AgentSpec>,
    pub default_agent: Option<String>,
    pub pure: bool,
    pub pending_discovery: Vec<config::PendingCatalogDiscovery>,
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
    build_session_engine_with_driver_policy(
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
/// Only an explicitly configured CLI driver may request the bus.
pub async fn build_session_engine_with_driver_policy<S: ApplicationStorage>(
    store: S,
    router: ProviderRouter,
    agent: &AgentSpec,
    mcp: BTreeMap<String, McpServerConfig>,
    plugins: Vec<PluginSpec>,
    tool_config: (PermissionModel, config::EngineSettings),
    options: EngineBuild,
    driver_policy: Option<std::path::PathBuf>,
) -> anyhow::Result<BuiltSessionEngine<S>> {
    build_session_engine_inner_excluding(
        store,
        router,
        agent,
        mcp,
        plugins,
        tool_config,
        options,
        None,
        &HashSet::new(),
        driver_policy,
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
    driver_policy: Option<std::path::PathBuf>,
) -> anyhow::Result<BuiltSessionEngine<S>> {
    let (process_model, mut settings) = tool_config;
    let code_mode = settings.code_mode();
    let code_tool = code_mode.active_tool(options.pure)?;
    let startup_providers = settings.startup_providers.take();
    let store = settings
        .file
        .projection_cache_budget_bytes
        .map_or(store.clone(), |b| store.with_projection_cache_budget(b));
    let (lifecycle, owner_run_id) = (RuntimeTaskOwner::default(), OwnerRunId::new());

    let owner_guard =
        RuntimeOwnerGuard::claim_and_recover(&store, owner_run_id, exclude_recovery).await?;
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
    #[cfg(all(unix, feature = "native-v3"))]
    {
        if !options.pure
            && matches!(options.process_kind, HostProcessKind::Cli)
            && let Some(path) = driver_policy
        {
            app_host_runtime = app_host_runtime.with_bus_policy(Some(path));
        }
        app_host_runtime
            .bus
            .policy
            .apply_config(settings.bus_config().clone());
    }
    #[cfg(not(all(unix, feature = "native-v3")))]
    let _ = driver_policy;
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
    let defer_mcp = options.defer_mcp && !mcp.is_empty();
    let tools = settings
        .take_base_tools()
        .unwrap_or_else(bare_tool_registry);
    let rt_reg = RuntimeRegistry::new(tools, catalog_from_prepared(&[])?)
        .with_skill_discovery(skill_catalog::discover, Vec::new);
    #[cfg(feature = "code-mode")]
    let rt_reg = if code_tool.is_some() {
        super::code_mode::configure(rt_reg, &settings)?
    } else {
        rt_reg
    };
    let runtime = Arc::new(rt_reg.with_pure_skills(options.pure));
    {
        #[cfg(all(unix, feature = "native-v3"))]
        let mount_policies = app_host_runtime.bus.policy.snapshot().mount_policies();
        #[cfg(not(all(unix, feature = "native-v3")))]
        let mount_policies: std::collections::BTreeMap<_, _> = settings
            .bus_config()
            .mounts
            .iter()
            .map(|(point, file)| {
                (
                    point.clone(),
                    crate::engine::mount_table::MountPolicyOverride {
                        admin_owner: None,
                        owner: file.owner.clone(),
                        priority: file.priority.clone(),
                        order: file.order.clone(),
                        disable: file.disable.iter().cloned().collect(),
                    },
                )
            })
            .collect();
        if !mount_policies.is_empty() {
            runtime.publish_bus_policies(mount_policies)?;
        }
    }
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
            .with_startup_providers(startup_providers.clone())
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
                code_tool.map(String::from),
                code_mode == config::CodeMode::Only,
            )
            .with_interaction(interaction),
    );
    let provider_manager = Arc::new(ProviderManager::with_host(
        engine.clone(),
        startup_providers
            .map(|startup| Arc::clone(&startup.kinds))
            .unwrap_or_else(|| Arc::new(ProviderKinds::core())),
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
        runtime_owner: owner_guard.into_owner(),
    })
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
            None,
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
}
