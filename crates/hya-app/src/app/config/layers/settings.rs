//! Bind validated file layers to runtime settings and describe the effective configuration.
use super::super::{
    getters,
    launch::active_config_path,
    permission_policy::{
        PermissionsFile, PermissionsStore, ProjectTrustStatus, RuntimePermissionMode,
    },
    profiles::{ConfigSource as CS, LayerProvenance, merge_layer, set_path, state_profile},
    toml_input::read_table,
};
#[cfg(feature = "code-mode")]
use super::CodeJudgeConfig;
#[cfg(test)]
use super::parse_config;
use super::{
    CodeMode, FileConfig, FileLayers, builtin_selection_for, load_layers_for_profile,
    merge_from_base, resolve_categories, split_bundle_id, user_bundle_config_root,
};
use crate::app::provider_sources::StartupProviders;
use crate::bundle::BuiltinBundleSelection;
use crate::engine::{
    AgentModelConfiguration, CatalogScopeCacheConfig, CategoryRegistry, StreamGovernorPolicy,
    TokenAccountingMode,
};
use crate::plugin::mcp::McpServerConfig;
use crate::provider::ReasoningEffort;
use crate::tool::{PermissionModel as PM, SessionPermissionMode as SM};
use anyhow::{Context as _, ensure};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use toml::Value as TV;

struct HostTools(crate::tool::ToolRegistry);

impl std::fmt::Debug for HostTools {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostTools").finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
pub struct EngineSettings {
    base_tools: Option<HostTools>,
    pub(crate) installed_source: crate::app::InstalledSource,
    pub(crate) startup_providers: Option<Arc<StartupProviders>>,
    pub(crate) file: FileConfig,
    config_file: Option<PathBuf>,
    /// The launch chose its own bundles instead of the configured ones.
    bundles_overridden: bool,
    pub(crate) permissions_store: Option<Arc<PermissionsStore>>,
    pub(crate) launch_trust: ProjectTrustStatus,
    pub(crate) permission_mode: RuntimePermissionMode,
}
#[derive(Debug)]
pub struct EffectiveConfigReport {
    pub settings: EngineSettings,
    pub table: toml::Table,
    pub provenance: LayerProvenance,
}

getters!(EngineSettings {
    pub active_profile -> &str : |s| s.file.profile.as_deref().unwrap_or("default");
    pub models_file -> Option<&str> : |s| s.file.models_file.as_deref();
    pub permission_preset -> Option<&str> : |s| s.file.permission_preset.as_deref();
    pub(crate) resolved_config_file -> PathBuf : |s| s.config_file.clone().unwrap_or_else(active_config_path);
    pub builtin_bundles -> &BuiltinBundleSelection : |s| &s.file.bundles.builtin;
    pub bundle_session_idle -> Duration : |s| Duration::from_secs(s.file.bundles.session_idle_secs);
    pub full_plane_grants -> &std::collections::BTreeSet<String> : |s| &s.file.bundles.full_tool_plane;
    pub reasoning -> Option<ReasoningEffort> : |s| s.file.reasoning.as_deref().and_then(ReasoningEffort::parse);
    pub code_mode -> CodeMode : |s| s.file.tools.as_ref().and_then(|t| t.code.mode).unwrap_or_else(|| s.default_code_mode());
    pub code_repl -> bool : |s| s.file.tools.as_ref().and_then(|t| t.code.repl).unwrap_or(true);
    pub(crate) plugin_ids -> Vec<String> : |s| s.file.plugins.keys().cloned().collect();
    pub(crate) token_accounting -> TokenAccountingMode : |s| std::env::var("HYA_TOKEN_ACCOUNTING").ok().and_then(|v| TokenAccountingMode::parse(&v)).unwrap_or_else(|| s.file.context.as_ref().and_then(|f| f.token_accounting).unwrap_or_default());
    pub compact_max_context -> u32 : |s| std::env::var("HYA_COMPACT_MAX_CONTEXT").ok().and_then(|v| v.trim().parse().ok()).unwrap_or_else(|| s.file.context.as_ref().and_then(|f| f.compact_max_context).unwrap_or(crate::tool::rewrite::DEFAULT_COMPACT_MAX_CONTEXT));
});

#[cfg(feature = "code-mode")]
getters!(EngineSettings {
    pub(crate) code_judge -> Option<&CodeJudgeConfig> : |s| s.file.tools.as_ref()?.code.judge.as_ref();
});

impl EngineSettings {
    pub(in crate::app::config) fn from_file(
        path: PathBuf,
        file: FileConfig,
        permissions_store: Option<Arc<PermissionsStore>>,
    ) -> Self {
        Self {
            file,
            config_file: Some(path),
            permissions_store,
            ..Default::default()
        }
    }

    /// Replace the host's base registry, even when the supplied registry is empty.
    /// Additional runtime sources, such as process plugins, are configured separately.
    #[must_use]
    pub fn with_base_tools(mut self, tools: crate::tool::ToolRegistry) -> Self {
        self.base_tools = Some(HostTools(tools));
        self
    }

    /// Whether the runtime uses its configuration file, every builtin tool and
    /// the configured bundles, rather than a set reduced for one launch.
    pub(crate) fn has_whole_installation(&self) -> bool {
        cfg!(feature = "builtins")
            && self.config_file.is_some()
            && self.base_tools.is_none()
            && !self.bundles_overridden
    }

    /// Scripts are on by default, except in the bare kernel, for a host that
    /// supplies its own tools, and in a build without them.
    fn default_code_mode(&self) -> CodeMode {
        if cfg!(feature = "code-mode")
            && self.base_tools.is_none()
            && !self.builtin_bundles().is_bare()
        {
            CodeMode::WithTools
        } else {
            CodeMode::Normal
        }
    }

    pub(crate) fn take_base_tools(&mut self) -> Option<crate::tool::ToolRegistry> {
        self.base_tools.take().map(|t| t.0)
    }

    #[must_use]
    pub fn with_installed_source(mut self, source: crate::app::InstalledSource) -> Self {
        self.installed_source = source;
        self.startup_providers = None;
        self
    }

    pub(in crate::app) fn bind_config(&mut self, file: PathBuf, profile: String) {
        self.config_file = Some(file);
        self.file.profile = Some(profile);
    }

    pub(in crate::app) fn runtime_profile(&self) -> anyhow::Result<String> {
        if self.config_file.is_some() {
            Ok(self.active_profile().to_owned())
        } else {
            state_profile()
        }
    }

    pub fn permissions_store(&self) -> Option<&Arc<PermissionsStore>> {
        self.permissions_store.as_ref()
    }
    #[cfg(all(unix, feature = "native-v3"))]
    pub(crate) fn has_stream_override(&self) -> bool {
        self.file.admission.streams.is_some()
    }
    pub fn set_headless(&mut self) {
        self.permission_mode = RuntimePermissionMode::Headless;
    }
    pub fn set_builtin_bundles(&mut self, s: BuiltinBundleSelection) {
        self.file.bundles.builtin = s;
        self.bundles_overridden = true;
    }
    pub fn mcp_servers(&self) -> BTreeMap<String, McpServerConfig> {
        self.file.mcp.clone()
    }
    pub fn categories(&self) -> anyhow::Result<CategoryRegistry> {
        resolve_categories(&self.file)
    }
    pub(crate) fn admission(&self) -> StreamGovernorPolicy {
        let (a, mut p) = (&self.file.admission, StreamGovernorPolicy::default());
        for (i, d) in p.depths.iter_mut().enumerate() {
            if let Some(l) = a.streams {
                d.streams = l[i].get();
            }
            if let Some(l) = a.steps {
                d.steps = l[i].get();
            }
            if let Some(l) = a.tools {
                d.tools = l[i].get();
            }
        }
        if let Some(l) = a.session_tools {
            p.session_tools = l.get();
        }
        if let Some(l) = a.queue_capacity {
            p.queue_capacity = l;
        }
        if let Some(ms) = a.wait_timeout_ms {
            p.wait_timeout = Duration::from_millis(u64::from(ms.get()));
        }
        p
    }
    pub(crate) fn agents(
        &self,
        cats: &CategoryRegistry,
        servable: impl Fn(&hya_domain::domain::ModelRef) -> bool,
    ) -> anyhow::Result<(AgentModelConfiguration, BTreeMap<String, ReasoningEffort>)> {
        self.file.agents(cats, servable)
    }
    pub(crate) fn scopes(&self) -> CatalogScopeCacheConfig {
        let (d, f) = (
            CatalogScopeCacheConfig::default(),
            self.file.catalog_scopes.as_ref(),
        );
        CatalogScopeCacheConfig {
            max_directory_scopes: f
                .and_then(|f| f.directory_max)
                .unwrap_or(d.max_directory_scopes),
            max_project_scopes: f
                .and_then(|f| f.project_max)
                .unwrap_or(d.max_project_scopes),
            idle_ttl: f
                .and_then(|f| f.idle_ttl_secs)
                .map_or(d.idle_ttl, Duration::from_secs),
        }
    }
}

pub(in crate::app::config) fn set_builtin(
    r: &mut EffectiveConfigReport,
    sel: BuiltinBundleSelection,
    src: CS,
) -> anyhow::Result<()> {
    r.provenance
        .retain(|k, _| !k.starts_with(&["bundles".into(), "builtin".into()]));
    r.table
        .entry("bundles")
        .or_insert_with(|| TV::Table(toml::Table::new()))
        .as_table_mut()
        .context("bundles must be a table")?
        .insert("builtin".into(), TV::try_from(sel)?);
    for k in ["profile", "enable", "disable"] {
        r.provenance.insert(
            vec!["bundles".into(), "builtin".into(), k.into()],
            vec![src.clone()],
        );
    }
    Ok(())
}

pub fn models_path_from_report(cfg: &Path, r: &EffectiveConfigReport) -> PathBuf {
    r.settings.file.models_path(cfg, &r.provenance)
}

pub fn load_existing_layers(
    cfg: &Path,
    roots: &[PathBuf],
) -> anyhow::Result<EffectiveConfigReport> {
    Ok(EffectiveConfigReport::from_layers(
        cfg,
        load_layers_for_profile(cfg, roots, None)?,
    ))
}

pub(in crate::app::config) fn load_layers_from_base(
    cfg: &Path,
    roots: &[PathBuf],
    profile: Option<&str>,
    base: Option<toml::Table>,
) -> anyhow::Result<EffectiveConfigReport> {
    Ok(EffectiveConfigReport::from_layers(
        cfg,
        merge_from_base(cfg, roots, profile, base)?,
    ))
}

impl EffectiveConfigReport {
    fn from_layers(cfg: &Path, layers: FileLayers) -> Self {
        Self {
            settings: EngineSettings::from_file(cfg.into(), layers.file, None),
            table: layers.table,
            provenance: layers.provenance,
        }
    }
}

pub(in crate::app::config) fn add_external_bundles(
    cfg: &Path,
    r: &mut EffectiveConfigReport,
) -> anyhow::Result<()> {
    let root = user_bundle_config_root(cfg);
    let nss = match std::fs::read_dir(&root) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("list {}", root.display())),
    };
    for ns in nss {
        let ns = ns?;
        if !ns.file_type()?.is_dir() {
            continue;
        }
        for e in std::fs::read_dir(ns.path())? {
            let p = e?.path();
            if p.extension().is_none_or(|x| x != "toml") || !p.is_file() {
                continue;
            }
            let id = format!(
                "{}/{}",
                ns.file_name().to_string_lossy(),
                p.file_stem().unwrap_or_default().to_string_lossy()
            );
            if split_bundle_id(&id).is_err() {
                continue;
            }
            let Some(ext) = read_table(&p)? else { continue };
            let (mut esrc, mut merged) = (LayerProvenance::new(), toml::Table::new());
            merge_layer(&mut merged, ext, &mut esrc, &CS::ExternalBundle(p));
            if let Some(inline) = r.settings.file.bundles.inline.get(&id) {
                merge_layer(&mut merged, inline.clone(), &mut esrc, &CS::Default);
            }
            for (k, s) in esrc {
                r.provenance
                    .entry(
                        ["bundles".into(), id.clone()]
                            .into_iter()
                            .chain(k)
                            .collect(),
                    )
                    .or_insert(s);
            }
            r.table
                .entry("bundles")
                .or_insert_with(|| TV::Table(toml::Table::new()))
                .as_table_mut()
                .context("bundles must be a table")?
                .insert(id, TV::Table(merged));
        }
    }
    Ok(())
}

pub(in crate::app::config) fn validate_project_preset(
    f: &PermissionsFile,
    name: &str,
    profile: &str,
) -> anyhow::Result<()> {
    let p = f
        .presets
        .get(name)
        .with_context(|| format!("unknown permission preset {name:?}"))?;
    ensure!(
        p.default_mode != Some(SM::Builtin(PM::Bypass)) && p.bypass_ignores_deny != Some(true),
        "project configuration cannot select profile {:?} with a bypass permission preset",
        profile
    );
    Ok(())
}

impl EffectiveConfigReport {
    /// The permission preset, when it comes from a profile that a Project file selected.
    pub(in crate::app::config) fn project_selected_preset(&self) -> Option<&str> {
        let src = |k: &str| self.provenance.get(&vec![k.into()]).and_then(|s| s.last());
        self.settings.file.permission_preset.as_deref().filter(|_| {
            matches!(
                src("profile"),
                Some(CS::ProjectShared(_) | CS::ProjectLocal(_))
            ) && matches!(src("permission_preset"), Some(CS::Profile { .. }))
        })
    }
    pub(crate) fn validate_project_permission_preset(
        &self,
        f: &PermissionsFile,
    ) -> anyhow::Result<()> {
        if let Some(name) = self.project_selected_preset() {
            validate_project_preset(f, name, self.settings.active_profile())?;
        }
        Ok(())
    }
    pub fn apply_cli(
        &mut self,
        model: Option<String>,
        bare: bool,
        bundles: Option<&str>,
        yolo: bool,
    ) -> anyhow::Result<()> {
        let mut cli = |p: &[&str], v: TV, f: &str| {
            set_path(
                &mut self.table,
                &mut self.provenance,
                p,
                v,
                CS::Cli(f.into()),
            );
        };
        if let Some(m) = model {
            cli(&["default_model"], m.into(), "--model");
        }
        if yolo {
            cli(&["permission_mode"], "bypass".into(), "--yolo");
        }
        if bare || bundles.is_some() {
            let flag = if bare { "--bare" } else { "--bundles" };
            set_builtin(
                self,
                builtin_selection_for(bare, bundles)?,
                CS::Cli(flag.into()),
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scripts_are_on_by_default_except_in_reduced_hosts() -> anyhow::Result<()> {
        let mode = |body: &str| -> anyhow::Result<CodeMode> {
            Ok(EngineSettings {
                file: parse_config(&format!("schema_version = 3\n{body}"))?,
                ..Default::default()
            }
            .code_mode())
        };
        let on = if cfg!(feature = "code-mode") {
            CodeMode::WithTools
        } else {
            CodeMode::Normal
        };
        assert_eq!(mode("")?, on);
        assert_eq!(mode("[tools.code]\nrepl = false")?, on);
        assert_eq!(mode("[tools.code]\nmode = \"normal\"")?, CodeMode::Normal);
        let bare = "[bundles.builtin]\nprofile = \"bare\"\n";
        assert_eq!(mode(bare)?, CodeMode::Normal);
        assert_eq!(
            mode(&format!("{bare}[tools.code]\nmode = \"only\""))?,
            CodeMode::Only
        );
        let own = EngineSettings::default().with_base_tools(crate::tool::ToolRegistry::default());
        assert_eq!(own.code_mode(), CodeMode::Normal);
        Ok(())
    }

    #[test]
    fn admission_validation_and_defaults() -> anyhow::Result<()> {
        let f = parse_config(
            "schema_version = 3\n[admission]\nstreams = [1000, 200, 100]\nqueue_capacity = 0",
        )?;
        let p = EngineSettings {
            file: f,
            ..Default::default()
        }
        .admission();
        assert_eq!(p.depths.map(|t| t.streams), [1000, 200, 100]);
        assert_eq!(p.queue_capacity, 0);
        for bad in [
            "streams = [0, 1, 1]",
            "streams = [1, 1]",
            "session_tools = 0",
            "unknown = 3",
        ] {
            assert!(parse_config(&format!("schema_version = 3\n[admission]\n{bad}")).is_err());
        }
        Ok(())
    }
}
