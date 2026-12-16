//! TOML configuration, layers, profiles, permissions, edits, and provider resolution.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context as _, ensure};
use serde::Deserialize;
use toml::Value as TV;
use toml_edit::{DocumentMut, Item, Table, TableLike, Value, value};

use crate::app::files::{atomic_replace, env_path, lock_for, stage_replace};
use crate::app::provider_kinds::ProviderKinds;
use crate::bundle::{BUILTIN_BUNDLES_ENV, BuiltinBundleSelection};
use crate::engine::{
    AgentModelConfiguration, CatalogScopeCacheConfig, CategoryEntry, CategoryRegistry,
    StreamGovernorPolicy, TokenAccountingMode,
};
use crate::plugin::{
    config::{PluginEntry, PluginSpec},
    mcp::McpServerConfig,
};
use crate::provider::ReasoningEffort;
use crate::tool::PermissionModel as PM;

mod effective;
mod model_file;
mod toml_input;
pub(crate) use toml_input::format_toml_error;
pub(super) use toml_input::parse_toml_err;
mod permission_policy;
pub mod permissions_file;
mod provider;
mod redaction;
pub mod state;
pub mod user_settings;

pub use super::auth::validate_base_url;
pub use redaction::redact_config_json;

pub use effective::load_effective_config;
pub use model_file::*;
pub use permissions_file::*;
pub use provider::{
    DiscoverMode, DiscoveryResult, ProviderRebuild, SavedProviderKey, active_models_path,
    is_local as is_local_provider, preset as provider_preset, probe_provider, rebuild_providers,
    refresh_pending_catalogs, store_discovery, unknown_kind,
};
pub use provider::{
    ParsedConfig, PendingCatalogDiscovery, ResolvedConfig, models_path_from_report, parse, resolve,
    validate_models_file,
};
pub(crate) use provider::{
    discover_raw, merged_provider_accounts, models_path, parse_at, rebuild_providers_at,
    require_endpoint, resolve_probe_target, resolve_secret,
    unavailable_bundles as unavailable_provider_bundles, update_pending, validated_proxy,
};
pub use schema::validate_tui_file;

pub(crate) const CONFIG_SCHEMA_VERSION: u32 = 3;
const DEFAULT_CONFIG_TOML: &str = "\
#:schema https://hya.ed-aisys.com/schema/v3/config.json
schema_version = 3
default_model = \"hya/offline\"

[bundles.builtin]
profile = \"full\"
";

#[derive(Debug, PartialEq, Eq)]
struct CliSelection {
    config: Option<PathBuf>,
    profile: Option<String>,
}

static CLI_SELECTION: OnceLock<CliSelection> = OnceLock::new();

impl CliSelection {
    fn install(self, slot: &OnceLock<Self>) -> anyhow::Result<()> {
        if let Err(other) = slot.set(self) {
            ensure!(
                slot.get() == Some(&other),
                "the CLI config and profile have already been selected"
            );
        }
        Ok(())
    }
}

/// Freeze the executable's launch defaults together, before resolving any
/// bundles. A later command cannot retarget a running server's file or profile.
pub fn select_cli_config(config: Option<&Path>, profile: Option<String>) -> anyhow::Result<()> {
    CliSelection {
        config: config.map(std::path::absolute).transpose()?,
        profile,
    }
    .install(&CLI_SELECTION)
}

#[must_use]
pub fn cli_profile() -> Option<String> {
    CLI_SELECTION.get().and_then(|s| s.profile.clone())
}

macro_rules! getters {
    ($ty:ty { $($vis:vis $name:ident -> $ret:ty : |$s:ident| $body:expr;)* }) => {
        impl $ty { $(#[must_use] $vis fn $name(&self) -> $ret { let $s = self; $body })* }
    };
}
pub(crate) use getters;

macro_rules! toml_structs {
    ($($vis:vis struct $name:ident { $($fvis:vis $f:ident : $ty:ty),* $(,)? })*) => {
        $(#[derive(Debug, Default, Deserialize)] #[serde(default, deny_unknown_fields)]
        $vis struct $name { $($fvis $f: $ty),* })*
    };
}
pub(super) use toml_structs;

macro_rules! str_enum {
    ($vis:vis enum $name:ident { $($var:ident => $lit:literal),* $(,)? }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)] $vis enum $name { $($var),* }
        impl $name { $vis const fn as_str(self) -> &'static str { match self { $(Self::$var => $lit),* } } }
    };
}
pub(crate) use str_enum;

pub mod schema {
    #[must_use]
    pub fn published_schema(kind: &str) -> Option<&'static str> {
        Some(match kind {
            "config" => include_str!("../../../../public/schema/v3/config.json"),
            "models" => include_str!("../../../../public/schema/v3/models.json"),
            "profile" => include_str!("../../../../public/schema/v3/profile.json"),
            "tui" => include_str!("../../../../public/schema/v3/tui.json"),
            "permissions" => include_str!("../../../../public/schema/v3/permissions.json"),
            _ => return None,
        })
    }

    pub fn validate_tui_file(path: &std::path::Path) -> anyhow::Result<()> {
        if let Some(raw) = super::read_opt(path)? {
            let f: toml::Table = super::parse_toml_err(&raw, &path.display().to_string())?;
            anyhow::ensure!(
                f.get("version").is_none_or(|v| v.as_integer() == Some(2)),
                "{} requires version = 2",
                path.display()
            );
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CodeJudgeConfig {
    pub endpoint: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub api_key_file: Option<String>,
    pub timeout_ms: Option<u64>,
}
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AgentFileSettings {
    pub model: Option<String>,
    pub reasoning: Option<String>,
}

#[derive(Debug, Default)]
pub struct EngineSettings {
    pub(crate) installed_source: super::InstalledSource,
    pub(crate) startup_provider_kinds: Option<Arc<ProviderKinds>>,
    pub(crate) file: FileConfig,
    config_file: Option<PathBuf>,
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
#[derive(Debug)]
pub struct ProfileSummary {
    pub name: String,
    pub path: PathBuf,
    pub description: Option<String>,
    pub extends: Option<String>,
}
#[derive(Debug)]
pub struct ProfileDetail {
    pub summary: ProfileSummary,
    pub chain: Vec<String>,
    pub effective: toml::Table,
}
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModelEntryOverride {
    pub display_name: Option<String>,
    pub context_limit: Option<u32>,
    pub output_limit: Option<u32>,
    pub reasoning: Option<bool>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderDeclaration {
    pub id: String,
    pub kind: String,
    pub base_url: String,
    /// The configured `proxy` with credentials redacted; empty when unset.
    pub proxy: String,
    pub inline_api_key: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct BundlesConfig {
    pub builtin: BuiltinBundleSelection,
    pub session_idle_secs: u64,
    #[serde(flatten)]
    pub inline: BTreeMap<String, toml::Table>,
}
impl Default for BundlesConfig {
    fn default() -> Self {
        Self {
            builtin: Default::default(),
            session_idle_secs: 3600,
            inline: BTreeMap::new(),
        }
    }
}

toml_structs! {
    struct ProviderRetryFile {
        max_attempts: Option<usize>, backoff_base_ms: Option<u64>, backoff_max_ms: Option<u64>,
    }
    pub(crate) struct FileConfig {
        schema_version: Option<u32>, profile: Option<String>, models_file: Option<String>,
        permissions_file: Option<String>, pub permission_preset: Option<String>,
        default_model: Option<String>, reasoning: Option<String>, default_agent: Option<String>,
        pub(crate) agents: BTreeMap<String, AgentFileSettings>, mcp: BTreeMap<String, McpServerConfig>,
        pub(crate) plugins: BTreeMap<String, PluginEntry>, pub(crate) bundles: BundlesConfig,
        tools: Option<ToolsConfig>, roles: BTreeMap<String, Role>,
        provider_retry: Option<ProviderRetryFile>, catalog_scopes: Option<CatalogScopesFile>,
        context: Option<ContextFile>, pub(crate) projection_cache_budget_bytes: Option<NonZeroUsize>,
        admission: AdmissionFile,
    }
    struct CatalogScopesFile { directory_max: Option<usize>, project_max: Option<usize>, idle_ttl_secs: Option<u64> }
    struct ToolsConfig { code: CodeToolConfig }
    struct CodeToolConfig { mode: CodeMode, judge: Option<CodeJudgeConfig> }
    struct ContextFile { token_accounting: Option<TokenAccountingMode>, compact_max_context: Option<u32> }
    pub struct ProfileConfig {
        pub description: Option<String>, pub extends: Option<String>, pub models_file: Option<String>,
        pub default_model: Option<String>, pub default_agent: Option<String>, pub reasoning: Option<String>,
        pub roles: Option<toml::Table>, pub agents: Option<toml::Table>, pub bundles: Option<toml::Table>,
        pub plugins: Option<toml::Table>, pub mcp: Option<toml::Table>, pub permissions_file: Option<String>,
        pub permission_preset: Option<String>, pub tools: Option<toml::Table>, pub context: Option<toml::Table>,
        pub provider_retry: Option<toml::Table>, pub projection_cache_budget_bytes: Option<NonZeroUsize>,
        pub catalog_scopes: Option<toml::Table>,
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct AdmissionFile {
    #[serde(deserialize_with = "depth3")]
    streams: Option<[NonZeroU32; 3]>,
    #[serde(deserialize_with = "depth3")]
    steps: Option<[NonZeroU32; 3]>,
    #[serde(deserialize_with = "depth3")]
    tools: Option<[NonZeroU32; 3]>,
    session_tools: Option<NonZeroU32>,
    queue_capacity: Option<u32>,
    wait_timeout_ms: Option<NonZeroU32>,
}

fn depth3<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<[NonZeroU32; 3]>, D::Error> {
    Vec::<NonZeroU32>::deserialize(de)?
        .try_into()
        .map(Some)
        .map_err(|v: Vec<_>| {
            serde::de::Error::invalid_length(v.len(), &"exactly three depth limits")
        })
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CodeMode {
    #[default]
    Normal,
    WithTools,
    Only,
}
impl CodeMode {
    pub const TOOL: &'static str = crate::code_mode::TOOL_NAME;
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Role {
    Single(String),
    Candidates(Vec<String>),
}

getters!(EngineSettings {
    pub active_profile -> &str : |s| s.file.profile.as_deref().unwrap_or("default");
    pub models_file -> Option<&str> : |s| s.file.models_file.as_deref();
    pub permission_preset -> Option<&str> : |s| s.file.permission_preset.as_deref();
    pub(crate) resolved_config_file -> PathBuf : |s| s.config_file.clone().unwrap_or_else(active_config_path);
    pub builtin_bundles -> &BuiltinBundleSelection : |s| &s.file.bundles.builtin;
    pub bundle_session_idle -> Duration : |s| Duration::from_secs(s.file.bundles.session_idle_secs);
    pub reasoning -> Option<ReasoningEffort> : |s| s.file.reasoning.as_deref().and_then(ReasoningEffort::parse);
    pub code_mode -> CodeMode : |s| s.file.tools.as_ref().map_or_else(CodeMode::default, |t| t.code.mode);
    pub(crate) code_judge -> Option<&CodeJudgeConfig> : |s| s.file.tools.as_ref()?.code.judge.as_ref();
    pub(crate) plugin_ids -> Vec<String> : |s| s.file.plugins.keys().cloned().collect();
    pub(crate) token_accounting -> TokenAccountingMode : |s| std::env::var("HYA_TOKEN_ACCOUNTING").ok().and_then(|v| TokenAccountingMode::parse(&v)).unwrap_or_else(|| s.file.context.as_ref().and_then(|f| f.token_accounting).unwrap_or_default());
    pub compact_max_context -> u32 : |s| std::env::var("HYA_COMPACT_MAX_CONTEXT").ok().and_then(|v| v.trim().parse().ok()).unwrap_or_else(|| s.file.context.as_ref().and_then(|f| f.compact_max_context).unwrap_or(crate::tool::rewrite::DEFAULT_COMPACT_MAX_CONTEXT));
});

fn agent_configuration(
    agents: &BTreeMap<String, AgentFileSettings>,
) -> anyhow::Result<(AgentModelConfiguration, BTreeMap<String, ReasoningEffort>)> {
    let (mut cfg, mut efforts) = (AgentModelConfiguration::default(), BTreeMap::new());
    for (id, e) in agents {
        if let Some(m) = &e.model {
            cfg.builtin
                .insert(id.clone(), hya_native_v3_wire::domain::ModelRef::new(m));
        }
        if let Some(l) = &e.reasoning {
            let parsed = ReasoningEffort::parse(l)
                .with_context(|| format!("invalid agents.{id}.reasoning: {l}"))?;
            efforts.insert(id.clone(), parsed);
        }
    }
    Ok((cfg, efforts))
}

impl EngineSettings {
    #[must_use]
    pub fn with_installed_source(mut self, source: super::InstalledSource) -> Self {
        self.installed_source = source;
        self.startup_provider_kinds = None;
        self
    }
}

impl EngineSettings {
    pub(super) fn bind_config(&mut self, file: PathBuf, profile: String) {
        self.config_file = Some(file);
        self.file.profile = Some(profile);
    }

    pub(super) fn runtime_profile(&self) -> anyhow::Result<String> {
        if self.config_file.is_some() {
            Ok(self.active_profile().to_owned())
        } else {
            state_profile()
        }
    }

    pub fn permissions_store(&self) -> Option<&Arc<PermissionsStore>> {
        self.permissions_store.as_ref()
    }
    #[cfg(unix)]
    pub(crate) fn has_stream_override(&self) -> bool {
        self.file.admission.streams.is_some()
    }
    pub(crate) fn load_at(p: &Path) -> anyhow::Result<Self> {
        Ok(load_existing_layers(p, &[])?.settings)
    }
    pub fn set_headless(&mut self) {
        self.permission_mode = RuntimePermissionMode::Headless;
    }
    pub fn set_builtin_bundles(&mut self, s: BuiltinBundleSelection) {
        self.file.bundles.builtin = s;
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
        servable: impl Fn(&hya_native_v3_wire::domain::ModelRef) -> bool,
    ) -> anyhow::Result<(AgentModelConfiguration, BTreeMap<String, ReasoningEffort>)> {
        let (mut ms, eff) = agent_configuration(&self.file.agents)?;
        for m in ms.builtin.values_mut() {
            if let Some(r) = m.as_str().strip_prefix('@') {
                *m = cats
                    .resolve_servable(r, &servable)
                    .with_context(|| format!("unknown agent model role @{r}"))?
                    .model;
            }
        }
        Ok((ms, eff))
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

pub fn read_opt(path: &Path) -> anyhow::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

#[must_use]
pub fn selected_config_path() -> Option<PathBuf> {
    CLI_SELECTION
        .get()
        .and_then(|s| s.config.clone())
        .or_else(|| env_path("HYA_CONFIG"))
}

#[must_use]
pub fn active_config_path() -> PathBuf {
    selected_config_path().unwrap_or_else(|| {
        crate::version::paths::config_dir()
            .unwrap_or_else(|| PathBuf::from("~/.config/hya"))
            .join("config.toml")
    })
}

fn builtin_bundle_spec() -> Option<String> {
    std::env::var(BUILTIN_BUNDLES_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty())
}

pub fn selection_override(
    bare: bool,
    bundles: Option<&str>,
) -> anyhow::Result<Option<BuiltinBundleSelection>> {
    ensure!(
        !(bare && bundles.is_some()),
        "`--bare` cannot be combined with `--bundles`; omit `--bare` or pass `--bundles bare`"
    );
    if bare {
        return Ok(Some(BuiltinBundleSelection::bare()));
    }
    if let Some(s) = bundles {
        return Ok(Some(BuiltinBundleSelection::parse_spec(s)?));
    }
    builtin_bundle_spec()
        .map(|spec| {
            let s = spec.trim();
            BuiltinBundleSelection::parse_spec(s)
                .with_context(|| format!("parse {BUILTIN_BUNDLES_ENV}={s:?}"))
        })
        .transpose()
}

pub fn builtin_selection_for(
    bare: bool,
    bundles: Option<&str>,
) -> anyhow::Result<BuiltinBundleSelection> {
    selection_override(bare, bundles)?.map_or_else(configured_builtin_bundles, Ok)
}

pub fn configured_builtin_bundles() -> anyhow::Result<BuiltinBundleSelection> {
    Ok(EngineSettings::load_at(&active_config_path())?
        .file
        .bundles
        .builtin)
}

pub fn configured_builtin_bundles_for_profile(
    cfg: &Path,
    profile: &str,
) -> anyhow::Result<BuiltinBundleSelection> {
    Ok(load_layers_for_profile(cfg, &[], Some(profile))?
        .settings
        .file
        .bundles
        .builtin)
}

pub fn first_run_config_bootstrap() -> anyhow::Result<Option<PathBuf>> {
    let path = active_config_path();
    if path.exists() {
        return Ok(None);
    }
    let created = (|| -> anyhow::Result<bool> {
        let _l = lock_for(&path)?;
        if path.try_exists()? {
            return Ok(false);
        }
        atomic_replace(&path, DEFAULT_CONFIG_TOML)?;
        Ok(true)
    })()
    .context("create default hya config")?;
    Ok(created.then_some(path))
}

fn parse_config_shape(raw: &str) -> anyhow::Result<FileConfig> {
    let f: FileConfig = parse_toml_err(raw, "hya config.toml")?;
    ensure!(
        f.schema_version == Some(CONFIG_SCHEMA_VERSION),
        "config.toml requires schema_version = 3"
    );
    for id in f.bundles.inline.keys() {
        split_bundle_id(id)?;
    }
    if let Some(j) = f.tools.as_ref().and_then(|t| t.code.judge.as_ref()) {
        ensure!(
            j.api_key.is_some() != j.api_key_file.is_some(),
            "set exactly one of tools.code.judge.api_key or tools.code.judge.api_key_file"
        );
        for (k, v) in [
            ("endpoint", &j.endpoint),
            ("model", &j.model),
            ("api_key", &j.api_key),
            ("api_key_file", &j.api_key_file),
        ] {
            ensure!(
                !v.as_ref().is_some_and(|s| s.trim().is_empty()),
                "tools.code.judge.{k} must not be blank"
            );
        }
        if let Some(p) = &j.api_key_file {
            ensure!(
                Path::new(p).is_absolute(),
                "tools.code.judge.api_key_file must be an absolute path"
            );
        }
        if let Some(t) = j.timeout_ms {
            ensure!(
                (1..=3_000_000).contains(&t),
                "tools.code.judge.timeout_ms must be between 1 and 3000000"
            );
        }
    }
    Ok(f)
}

pub fn validate_base_config(path: &Path) -> anyhow::Result<()> {
    if let Some(raw) = read_opt(path)? {
        parse_config_shape(&raw).with_context(|| format!("load {}", path.display()))?;
    }
    Ok(())
}

fn parse_config(raw: &str) -> anyhow::Result<FileConfig> {
    let f = parse_config_shape(raw)?;
    resolve_categories(&f)?;
    Ok(f)
}

fn resolve_mcp(f: &FileConfig) -> anyhow::Result<BTreeMap<String, McpServerConfig>> {
    for id in f.mcp.keys() {
        ensure!(
            crate::plugin::mcp::bridge::valid_server_name(id),
            "mcp server name `{id}` must contain only ASCII letters, digits, `-`, and `_`"
        );
    }
    Ok(f.mcp.clone())
}

#[must_use]
pub(crate) fn resolve_event_bus_capacity() -> usize {
    std::env::var("HYA_EVENT_BUS_CAPACITY")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(crate::engine::bus::DEFAULT_BUS_CAPACITY)
}

fn resolve_categories(f: &FileConfig) -> anyhow::Result<CategoryRegistry> {
    fn expand<'a>(
        n: &'a str,
        rs: &'a BTreeMap<String, Role>,
        vis: &mut Vec<&'a str>,
        out: &mut Vec<String>,
    ) -> anyhow::Result<()> {
        ensure!(!vis.contains(&n), "role alias cycle at @{n}");
        ensure!(vis.len() < 8, "role alias depth exceeds 8 at @{n}");
        let r = rs.get(n).with_context(|| format!("unknown role @{n}"))?;
        vis.push(n);
        let items = match r {
            Role::Single(v) => std::slice::from_ref(v),
            Role::Candidates(vs) => vs.as_slice(),
        };
        for v in items {
            if let Some(a) = v.strip_prefix('@') {
                expand(a, rs, vis, out)?;
            } else {
                out.push(v.clone());
            }
        }
        vis.pop();
        Ok(())
    }
    let mut entries = HashMap::new();
    for name in f.roles.keys() {
        let mut cands = Vec::new();
        expand(name, &f.roles, &mut Vec::new(), &mut cands)?;
        if let Some(e) = CategoryEntry::from_candidates(&cands) {
            entries.insert(name.clone(), e);
        }
    }
    Ok(CategoryRegistry::from_entries(entries))
}

pub(crate) fn parse_plugin_config(raw: &str) -> anyhow::Result<Vec<PluginSpec>> {
    let f = parse_config(raw)?;
    let decls = crate::plugin::config::merge(f.plugins.clone(), Vec::new());
    let mut specs = crate::app::plugins::resolve(f.plugins);
    let ids: BTreeSet<_> = specs.iter().map(|s| s.id.clone()).collect();
    specs.extend(decls.into_iter().filter(|s| !ids.contains(&s.id)));
    Ok(specs)
}

// --- Layers, profiles, and project-isolation validation ---

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConfigSource {
    Default,
    ExternalBundle(PathBuf),
    BaseConfig(PathBuf),
    Profile { name: String, path: PathBuf },
    ProjectShared(PathBuf),
    ProjectLocal(PathBuf),
    Env(String),
    Cli(String),
    Policy(PathBuf),
}
use ConfigSource as CS;
pub(crate) type LayerProvenance = BTreeMap<Vec<String>, Vec<CS>>;

pub fn profile_path(cfg: &Path, name: &str) -> anyhow::Result<PathBuf> {
    ensure!(
        crate::bundle::valid_profile_name(name),
        "invalid profile name {name:?}; use ASCII letters, digits, dots, underscores or hyphens"
    );
    Ok(cfg.with_file_name("profiles").join(format!("{name}.toml")))
}

pub fn profile_names(cfg: &Path) -> anyhow::Result<Vec<String>> {
    let dir = cfg.with_file_name("profiles");
    let es = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("list {}", dir.display())),
    };
    let mut out = Vec::new();
    for e in es {
        let p = e?.path();
        if let Some(n) = p.file_stem().and_then(|s| s.to_str())
            && p.extension().is_some_and(|x| x == "toml")
            && profile_path(cfg, n).is_ok()
            && p.is_file()
        {
            out.push(n.into());
        }
    }
    out.sort_unstable();
    Ok(out)
}

fn read_table(path: &Path) -> anyhow::Result<Option<toml::Table>> {
    read_opt(path)?
        .map(|raw| parse_toml_err(&raw, &path.display().to_string()))
        .transpose()
}

fn read_profile(
    path: &Path,
    name: &str,
    mut t: toml::Table,
) -> anyhow::Result<(ProfileSummary, toml::Table)> {
    let p: ProfileConfig = TV::Table(t.clone())
        .try_into()
        .with_context(|| format!("parse profile {}", path.display()))?;
    t.remove("description");
    t.remove("extends");
    Ok((
        ProfileSummary {
            name: name.into(),
            path: path.into(),
            description: p.description,
            extends: p.extends,
        },
        t,
    ))
}

pub fn list_profiles(cfg: &Path) -> anyhow::Result<Vec<ProfileSummary>> {
    profile_names(cfg)?
        .into_iter()
        .map(|n| {
            let p = profile_path(cfg, &n)?;
            let t = read_table(&p)?.with_context(|| format!("missing profile {}", p.display()))?;
            read_profile(&p, &n, t).map(|(s, _)| s)
        })
        .collect()
}

fn missing_profile(cfg: &Path, name: &str, path: &Path) -> anyhow::Error {
    let avail = match profile_names(cfg) {
        Ok(ns) if !ns.is_empty() => ns.join(", "),
        Ok(_) => "(none)".into(),
        Err(e) => return e,
    };
    anyhow::anyhow!(
        "profile {name:?} was not found at {}; available profiles: {avail}; create it with `hya profile create {name}`",
        path.display()
    )
}

/// The profile whose state directory holds the default database and server: `--profile`,
/// then `HYA_PROFILE`, then the base config's `profile`. Project layers choose only a config
/// overlay; the state directory cannot depend on them because they are found through the db.
/// The profile a launch without `--profile` or `HYA_PROFILE` uses: `profile` in config.toml,
/// else `default`.
pub fn base_profile() -> anyhow::Result<String> {
    let cfg = active_config_path();
    match read_table(&cfg)
        .context("parse hya config.toml")?
        .as_ref()
        .and_then(|t| t.get("profile"))
    {
        Some(v) => Ok(v
            .as_str()
            .with_context(|| format!("profile must be a string in {}", cfg.display()))?
            .to_owned()),
        None => Ok("default".to_owned()),
    }
}

pub fn env_profile() -> Option<String> {
    std::env::var("HYA_PROFILE").ok().filter(|p| !p.is_empty())
}

pub fn state_profile() -> anyhow::Result<String> {
    let cfg = active_config_path();
    let name = match cli_profile().or_else(env_profile) {
        Some(n) => n,
        None => base_profile()?,
    };
    let path = profile_path(&cfg, &name)?;
    if name != "default" && !path.is_file() {
        return Err(missing_profile(&cfg, &name, &path));
    }
    Ok(name)
}

fn profile_chain(
    cfg: &Path,
    name: &str,
    opt_default: bool,
) -> anyhow::Result<Vec<(ProfileSummary, toml::Table)>> {
    let (mut chain, mut cur): (Vec<(ProfileSummary, toml::Table)>, String) =
        (Vec::new(), name.into());
    loop {
        let path = profile_path(cfg, &cur)?;
        if let Some(i) = chain.iter().position(|(s, _)| s.name == cur) {
            let cyc: Vec<_> = chain[i..]
                .iter()
                .map(|(s, _)| s.name.as_str())
                .chain([cur.as_str()])
                .collect();
            anyhow::bail!("profile inheritance cycle: {}", cyc.join(" -> "));
        }
        ensure!(
            chain.len() < 8,
            "profile inheritance exceeds depth 8 at {cur:?}"
        );
        let Some(t) = read_table(&path)? else {
            if opt_default && chain.is_empty() && cur == "default" {
                break;
            }
            return Err(missing_profile(cfg, &cur, &path));
        };
        let (sum, t) = read_profile(&path, &cur, t)?;
        let next = sum.extends.clone();
        chain.push((sum, t));
        let Some(next) = next else { break };
        cur = next;
    }
    chain.reverse();
    Ok(chain)
}

pub fn show_profile(cfg: &Path, name: &str) -> anyhow::Result<ProfileDetail> {
    let (mut eff, mut prov, mut chain, mut sum) =
        (toml::Table::new(), LayerProvenance::new(), Vec::new(), None);
    for (p, t) in profile_chain(cfg, name, false)? {
        merge_layer(
            &mut eff,
            t,
            &mut prov,
            &CS::Profile {
                name: p.name.clone(),
                path: p.path.clone(),
            },
        );
        chain.push(p.name.clone());
        sum = Some(p);
    }
    Ok(ProfileDetail {
        summary: sum.context("missing profile")?,
        chain,
        effective: eff,
    })
}

fn merge_layer(table: &mut toml::Table, higher: toml::Table, prov: &mut LayerProvenance, src: &CS) {
    fn walk(
        t: &mut toml::Table,
        h: toml::Table,
        prov: &mut LayerProvenance,
        src: &CS,
        path: &mut Vec<String>,
    ) {
        for (k, v) in h {
            path.push(k.clone());
            match (t.get_mut(&k), v) {
                (ex, TV::Table(ht)) if !ht.is_empty() => {
                    if !matches!(ex, Some(TV::Table(_))) {
                        prov.retain(|p, _| !p.starts_with(path));
                    }
                    let slot = t.entry(k).or_insert_with(|| TV::Table(toml::Table::new()));
                    if !slot.is_table() {
                        *slot = TV::Table(toml::Table::new());
                    }
                    if let Some(b) = slot.as_table_mut() {
                        prov.remove(path);
                        walk(b, ht, prov, src, path);
                    }
                }
                (Some(TV::Table(_)), TV::Table(_)) => {}
                (_, v) => {
                    prov.retain(|p, _| !p.starts_with(path));
                    prov.insert(path.clone(), vec![src.clone()]);
                    t.insert(k, v);
                }
            }
            path.pop();
        }
    }
    walk(table, higher, prov, src, &mut Vec::new());
}

fn set_path(t: &mut toml::Table, prov: &mut LayerProvenance, keys: &[&str], val: TV, src: CS) {
    let nested = keys.iter().rev().fold(val, |acc, &k| {
        TV::Table(toml::Table::from_iter([(k.into(), acc)]))
    });
    if let TV::Table(tbl) = nested {
        merge_layer(t, tbl, prov, &src);
    }
}

fn set_builtin(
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

pub fn validate_project(cfg: &Path, t: &toml::Table) -> anyhow::Result<()> {
    const PERM: &[&str] = &[
        "permission",
        "permissions",
        "permissions_file",
        "permission_preset",
    ];
    const ALLOW: &[&str] = &[
        "default_model",
        "default_agent",
        "reasoning",
        "profile",
        "roles",
        "agents",
        "mcp",
        "tools",
        "context",
        "bundles",
        "plugins",
    ];
    for k in t.keys() {
        ensure!(
            !PERM.contains(&k.as_str()),
            "permissions and trust are user-local only; configure them in permissions.toml"
        );
        ensure!(
            ALLOW.contains(&k.as_str()),
            "forbidden project key {k:?}; move it to your user configuration"
        );
    }
    if let Some(v) = t.get("profile") {
        let n = v.as_str().context("project profile must be a name")?;
        let p = profile_path(cfg, n)?;
        ensure!(
            p.is_file(),
            "project profile {n:?} must exist at {}",
            p.display()
        );
    }
    if let Some(pl) = t.get("plugins") {
        for (id, e) in pl.as_table().context("plugins must be a table")? {
            for k in e
                .as_table()
                .context("plugin overrides must be tables")?
                .keys()
            {
                ensure!(
                    matches!(k.as_str(), "enabled" | "config"),
                    "forbidden project key plugins.{id}.{k}; use a plugin manifest or user configuration"
                );
            }
        }
    }
    if let Some(bs) = t.get("bundles") {
        for (id, v) in bs.as_table().context("bundles must be a table")? {
            if id == "builtin" {
                let sel: BuiltinBundleSelection = v.clone().try_into()?;
                ensure!(
                    v.get("profile").is_none() && sel.disable.is_empty(),
                    "project bundles.builtin cannot change the built-in profile or disable built-in bundles"
                );
                for en in &sel.enable {
                    split_bundle_id(en).with_context(|| {
                        format!("invalid project bundles.builtin.enable identity {en:?}")
                    })?;
                }
            } else {
                split_bundle_id(id)?;
                ensure!(
                    v.is_table(),
                    "project bundle {id:?} settings must be a table"
                );
            }
        }
    }
    Ok(())
}

pub fn load_existing_layers(
    cfg: &Path,
    roots: &[PathBuf],
) -> anyhow::Result<EffectiveConfigReport> {
    load_layers_for_profile(cfg, roots, None)
}

fn load_layers_for_profile(
    cfg: &Path,
    roots: &[PathBuf],
    profile: Option<&str>,
) -> anyhow::Result<EffectiveConfigReport> {
    let base = read_table(cfg).context("parse hya config.toml")?;
    load_layers_from_base(cfg, roots, profile, base)
}

fn project_layers(cfg: &Path, roots: &[PathBuf]) -> anyhow::Result<Vec<(toml::Table, CS)>> {
    let mut proj_layers = Vec::new();
    for (file, local) in [("config.toml", false), ("config.local.toml", true)] {
        for root in roots.iter().rev() {
            let p = root.join(".hya").join(file);
            if !p.exists() {
                continue;
            }
            ensure!(
                p.canonicalize()?.starts_with(root.canonicalize()?),
                "project config {} escapes project root {}",
                p.display(),
                root.display()
            );
            if let Some(proj) = read_table(&p)? {
                validate_project(cfg, &proj).with_context(|| format!("load {}", p.display()))?;
                let src = if local {
                    CS::ProjectLocal(p)
                } else {
                    CS::ProjectShared(p)
                };
                proj_layers.push((proj, src));
            }
        }
    }
    Ok(proj_layers)
}

fn profile_override(profile: Option<&str>) -> Option<(String, CS)> {
    profile
        .map(str::to_owned)
        .or_else(cli_profile)
        .map(|n| (n, CS::Cli("--profile".into())))
        .or_else(|| env_profile().map(|n| (n, CS::Env("HYA_PROFILE".into()))))
}

// A pending edit must resolve relative paths and profiles against the real config path.
fn load_layers_from_base(
    cfg: &Path,
    roots: &[PathBuf],
    profile: Option<&str>,
    base: Option<toml::Table>,
) -> anyhow::Result<EffectiveConfigReport> {
    if let Some(b) = &base {
        ensure!(
            b.get("schema_version").and_then(TV::as_integer)
                == Some(i64::from(CONFIG_SCHEMA_VERSION)),
            "{} requires schema_version = 3",
            cfg.display()
        );
    }
    let proj_layers = project_layers(cfg, roots)?;
    let (base_src, mut active) = (
        CS::BaseConfig(cfg.into()),
        ("default".to_owned(), CS::Default),
    );
    for (l, s) in base
        .iter()
        .map(|t| (t, &base_src))
        .chain(proj_layers.iter().map(|(t, s)| (t, s)))
    {
        if let Some(v) = l.get("profile") {
            let n = v
                .as_str()
                .with_context(|| format!("profile must be a string in {s:?}"))?;
            profile_path(cfg, n)?;
            active = (n.into(), s.clone());
        }
    }
    let (name, src) = profile_override(profile).unwrap_or(active);
    let (mut table, mut prov) = (toml::Table::new(), LayerProvenance::new());
    if let Some(b) = base {
        merge_layer(&mut table, b, &mut prov, &base_src);
    }
    for (p, layer) in profile_chain(cfg, &name, true)? {
        merge_layer(
            &mut table,
            layer,
            &mut prov,
            &CS::Profile {
                name: p.name,
                path: p.path,
            },
        );
    }
    if proj_layers.iter().any(|(l, _)| l.contains_key("plugins")) {
        let mut declared = BTreeSet::new();
        for root in roots {
            for e in std::fs::read_dir(crate::app::plugins::root_plugins_dir(root))
                .into_iter()
                .flatten()
                .flatten()
            {
                if let Ok(raw) = std::fs::read_to_string(e.path().join("plugin.toml"))
                    && let Ok(m) = crate::plugin::manifest::Manifest::parse(&raw)
                {
                    declared.insert(m.id);
                }
            }
        }
        let user_pl = table.get("plugins").and_then(TV::as_table);
        for (l, s) in &proj_layers {
            for id in l
                .get("plugins")
                .and_then(TV::as_table)
                .into_iter()
                .flat_map(toml::Table::keys)
            {
                ensure!(
                    declared.contains(id) || user_pl.is_some_and(|p| p.contains_key(id)),
                    "project plugins.{id} has no user declaration or project manifest in {s:?}"
                );
            }
        }
    }
    for (l, s) in proj_layers {
        merge_layer(&mut table, l, &mut prov, &s);
    }
    table.insert("profile".into(), TV::String(name));
    prov.insert(vec!["profile".into()], vec![src]);
    if !table.contains_key("schema_version") {
        table.insert(
            "schema_version".into(),
            TV::Integer(i64::from(CONFIG_SCHEMA_VERSION)),
        );
        prov.insert(vec!["schema_version".into()], vec![CS::Default]);
    }
    let file = parse_config(&toml::to_string(&table)?)
        .with_context(|| format!("load effective config for {}", cfg.display()))?;
    Ok(EffectiveConfigReport {
        settings: EngineSettings {
            file,
            config_file: Some(cfg.into()),
            ..Default::default()
        },
        table,
        provenance: prov,
    })
}

pub(super) fn user_bundle_config_root(cfg: &Path) -> PathBuf {
    cfg.parent()
        .unwrap_or_else(|| Path::new(""))
        .join("bundles")
}

pub(super) fn split_bundle_id(id: &str) -> anyhow::Result<(&str, &str)> {
    if crate::bundle::validation::is_bundle_identity(id)
        && let Some((ns, n)) = id.split_once('/')
        && !matches!(ns, "." | "..")
        && !matches!(n, "." | "..")
    {
        return Ok((ns, n));
    }
    anyhow::bail!("invalid bundle identity `{id}`; expected ASCII <namespace>/<name>")
}

fn add_external_bundles(cfg: &Path, r: &mut EffectiveConfigReport) -> anyhow::Result<()> {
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

fn validate_project_preset(f: &PermissionsFile, name: &str, profile: &str) -> anyhow::Result<()> {
    let p = f
        .presets
        .get(name)
        .with_context(|| format!("unknown permission preset {name:?}"))?;
    ensure!(
        p.default_mode != Some(PM::Bypass) && p.bypass_ignores_deny != Some(true),
        "project configuration cannot select profile {:?} with a bypass permission preset",
        profile
    );
    Ok(())
}

impl EffectiveConfigReport {
    /// The permission preset, when it comes from a profile that a Project file selected.
    fn project_selected_preset(&self) -> Option<&str> {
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

pub(super) fn user_file_path(
    cfg: &Path,
    r: &EffectiveConfigReport,
    env: &str,
    key: &str,
    configured: Option<&str>,
    default_name: &str,
) -> PathBuf {
    if let Some(p) = env_path(env) {
        return p;
    }
    let Some(c) = configured else {
        return cfg.with_file_name(default_name);
    };
    let anchor = r
        .provenance
        .get(&vec![key.into()])
        .and_then(|s| s.last())
        .and_then(|s| match s {
            CS::Profile { path, .. } | CS::BaseConfig(path) => Some(path.as_path()),
            _ => None,
        })
        .unwrap_or(cfg);
    anchor
        .parent()
        .map_or_else(|| PathBuf::from(c), |d| d.join(c))
}

// --- Minimal comment-preserving TOML document edits ---

#[derive(Debug, thiserror::Error)]
pub enum ConfigEditError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    NotFound(String),
    #[error(transparent)]
    Io(#[from] anyhow::Error),
}

fn save_doc(path: &Path, s: &str) -> Result<(), ConfigEditError> {
    stage_doc(path, s)?
        .persist(path)
        .map_err(|e| anyhow::Error::from(e.error))?;
    Ok(())
}

fn stage_doc(path: &Path, s: &str) -> anyhow::Result<tempfile::NamedTempFile> {
    let perms = match std::fs::metadata(path) {
        Ok(m) => Some(m.permissions()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    stage_replace(path, s.as_bytes(), perms)
}

pub fn parse_user_config_document(path: &Path, raw: Option<String>) -> anyhow::Result<DocumentMut> {
    let raw = raw.unwrap_or_else(|| DEFAULT_CONFIG_TOML.to_owned());
    parse_config(&raw)?;
    raw.parse()
        .with_context(|| format!("parse {}", path.display()))
}

pub fn validate_user_config_document(doc: &DocumentMut) -> Result<String, ConfigEditError> {
    let s = doc.to_string();
    parse_config(&s).map_err(|e| ConfigEditError::Invalid(format!("{e:#}")))?;
    Ok(s)
}

pub(crate) fn read_document(path: &Path) -> anyhow::Result<DocumentMut> {
    parse_user_config_document(path, read_opt(path)?)
}

pub(crate) fn write_document(path: &Path, doc: &DocumentMut) -> Result<(), ConfigEditError> {
    let s = validate_user_config_document(doc)?;
    save_doc(path, &s)
}

pub fn table_at<'a>(p: &'a mut dyn TableLike, key: &str) -> anyhow::Result<&'a mut dyn TableLike> {
    if !p.contains_key(key) {
        p.insert(key, Item::Table(Table::new()));
    }
    p.get_mut(key)
        .and_then(Item::as_table_like_mut)
        .with_context(|| format!("{key} must be a table"))
}

pub fn set_value(t: &mut dyn TableLike, key: &str, new: impl Into<Value>) {
    let mut new = new.into();
    if let Some(old) = t.get_mut(key).and_then(Item::as_value_mut) {
        *new.decor_mut() = old.decor().clone();
        *old = new;
    } else {
        t.insert(key, Item::Value(new));
    }
}

pub fn set_default_model(cfg: &Path, model: &str) -> Result<(), ConfigEditError> {
    let model = model.trim();
    if model.is_empty() {
        return Err(ConfigEditError::Invalid(
            "default_model must not be empty".into(),
        ));
    }
    let _l = lock_for(cfg)?;
    let mut doc = read_document(cfg)?;
    doc["default_model"] = value(model);
    write_document(cfg, &doc)
}

pub fn provider_model_references(pid: &str) -> anyhow::Result<Vec<String>> {
    provider_model_references_at(&active_config_path(), pid)
}

pub(crate) fn provider_model_references_at(path: &Path, pid: &str) -> anyhow::Result<Vec<String>> {
    fn walk(item: &Item, path: &str, pre: &str, out: &mut Vec<String>) {
        if item.as_str().is_some_and(|t| t.trim().starts_with(pre)) {
            out.push(path.into());
        } else if let Some(t) = item.as_table_like() {
            t.iter()
                .for_each(|(k, v)| walk(v, &format!("{path}.{k}"), pre, out));
        } else if let Some(a) = item.as_array() {
            a.iter().enumerate().for_each(|(i, v)| {
                walk(&Item::Value(v.clone()), &format!("{path}[{i}]"), pre, out)
            });
        }
    }
    if !path.exists() {
        return Ok(Vec::new());
    }
    let (doc, mut out, pre) = (read_document(path)?, Vec::new(), format!("{pid}/"));
    doc.iter()
        .filter(|(k, _)| *k != "providers")
        .for_each(|(k, v)| walk(v, k, &pre, &mut out));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_selection_is_atomic_and_cannot_be_retargeted() -> anyhow::Result<()> {
        let slot = OnceLock::new();
        let select = |path: &str, profile: &str| CliSelection {
            config: Some(path.into()),
            profile: Some(profile.to_owned()),
        };
        std::thread::scope(|scope| {
            let a = scope.spawn(|| select("a", "red").install(&slot));
            let b = scope.spawn(|| select("b", "blue").install(&slot));
            let a = a.join().ok().context("first selector panicked")?.is_ok();
            let b = b.join().ok().context("second selector panicked")?.is_ok();
            assert_ne!(a, b);
            let (path, profile) = if a { ("a", "red") } else { ("b", "blue") };
            assert!(select(path, profile).install(&slot).is_ok());
            assert!(select(path, "other").install(&slot).is_err());
            assert!(select("other", profile).install(&slot).is_err());
            assert_eq!(slot.get(), Some(&select(path, profile)));
            Ok(())
        })
    }

    #[test]
    fn login_names_respect_protocols_disabled_entries_and_saved_keys() -> anyhow::Result<()> {
        let Some(home) = crate::app::test_env::isolated_home(
            login_names_respect_protocols_disabled_entries_and_saved_keys,
        )?
        else {
            return Ok(());
        };
        let dir = home.join("config");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join("models.toml"),
            r#"schema_version = 1
[providers.org-demo]
kind = "other"
base_url = "https://other.invalid"
[providers.org-demo-2]
kind = "openai"
enabled = false
[providers.org-demo-4]
kind = "openai-compatible"
base_url = "https://example.invalid"
"#,
        )?;
        crate::app::auth::save_token("org-demo-3", "reserved")?;
        let kinds = ProviderKinds::core();
        let name = crate::app::provider_kinds::suggested_oauth_id("org.demo-plan");
        assert_eq!(name, "org-demo");
        assert_eq!(
            available_provider_id(&kinds, name.clone(), Some("openai"))?,
            "org-demo-4"
        );
        assert_eq!(available_provider_id(&kinds, name, None)?, "org-demo-5");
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

    #[test]
    fn shared_project_profile_blocks_bypass_preset_and_ignores_project_permissions_file()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (cfg, profs, proj) = (
            dir.path().join("config.toml"),
            dir.path().join("profiles"),
            dir.path().join("project"),
        );
        std::fs::create_dir_all(&profs)?;
        std::fs::create_dir_all(proj.join(".hya"))?;
        std::fs::write(&cfg, "schema_version = 3\n")?;
        std::fs::write(
            dir.path().join("permissions.toml"),
            "schema_version = 1\n[presets.auto]\ndefault_mode = 'bypass'\n[presets.safe]\ndefault_mode = 'plan'\n",
        )?;
        std::fs::write(profs.join("auto.toml"), "permission_preset = 'auto'\n")?;
        std::fs::write(profs.join("safe.toml"), "permission_preset = 'safe'\n")?;
        std::fs::write(proj.join(".hya/config.toml"), "profile = 'auto'\n")?;
        assert!(load_effective_config(&cfg, std::slice::from_ref(&proj)).is_err());
        std::fs::write(proj.join(".hya/config.toml"), "profile = 'safe'\n")?;
        assert_eq!(
            load_effective_config(&cfg, &[proj])?
                .settings
                .active_profile(),
            "safe"
        );
        Ok(())
    }
}
