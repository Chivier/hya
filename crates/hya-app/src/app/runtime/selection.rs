//! Resolve provider, bundle and agent choices before allocating runtime resources.
use super::agents::{BUILTIN_DEFAULT_AGENT_ID, agent_base_with_model, caller_workdir};
use crate::app::{
    InstalledSource, config,
    defaults::{builtin_agent_catalog, catalog_from_prepared},
    installed_bundle_refresh::{ActiveBundles, resolve_active_bundles, resolve_profile_bundles},
    options::RuntimeFlags,
    plugins,
    provider_registry::ProviderKinds,
};
use crate::bundle::BuiltinBundleSelection;
use crate::engine::{AgentSpec, agent_catalog::AgentCatalog};
use crate::plugin::{config::PluginSpec, mcp::McpServerConfig};
use crate::provider::{DevProvider, ProviderCatalogSnapshot, ProviderRouter, ReasoningEffort};
use crate::tool::PermissionModel;
use hya_domain::domain::{AgentName, ModelRef};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

pub async fn installed_agent_catalog(
    selection: &BuiltinBundleSelection,
    pure: bool,
    source: &InstalledSource,
) -> anyhow::Result<Arc<AgentCatalog>> {
    let active = resolve_active_bundles(selection, pure, source).await?;
    catalog_from_prepared(&active.installed.iter().collect::<Vec<_>>())
}

pub fn offline_router(model_override: Option<String>) -> (ProviderRouter, String) {
    (
        ProviderRouter::new().with(Arc::new(DevProvider::new())),
        model_override.unwrap_or_else(|| "hya/offline".into()),
    )
}

fn agent_base_for_runtime(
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

/// Match provider preload to the server's bus policy.
pub async fn resolve_for_process(
    model_override: Option<String>,
    flags: RuntimeFlags,
    kind: crate::tool::host_runtime::HostProcessKind,
    source: InstalledSource,
) -> anyhow::Result<RuntimeConfig> {
    #[cfg(all(unix, feature = "native-v3"))]
    let offer_bus = matches!(kind, crate::tool::host_runtime::HostProcessKind::Server)
        && crate::app::host_runtime::bus::Policy::configured();
    #[cfg(not(all(unix, feature = "native-v3")))]
    let offer_bus = {
        let _ = kind;
        false
    };
    resolve_with_bus(model_override, flags, offer_bus, source).await
}

/// CLI drivers opt in explicitly. Ordinary CLI invocations keep this disabled.
pub async fn resolve_with_bus(
    model_override: Option<String>,
    flags: RuntimeFlags,
    offer_bus: bool,
    source: InstalledSource,
) -> anyhow::Result<RuntimeConfig> {
    resolve_runtime_at_with_bus(
        &config::active_config_path(),
        model_override,
        flags,
        source,
        offer_bus,
    )
    .await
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
    resolve_runtime_at_with_bus(config_file, model_override, flags, source, false).await
}

async fn resolve_runtime_at_with_bus(
    config_file: &Path,
    model_override: Option<String>,
    flags: RuntimeFlags,
    source: InstalledSource,
    offer_bus: bool,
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
    let startup = crate::app::provider_loader::load_for_host(
        &active_bundles,
        &config_file,
        !flags.pure && offer_bus,
    )
    .await?;
    let kinds = Arc::clone(&startup.kinds);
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
    runtime.settings.startup_providers = Some(Arc::new(startup));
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
