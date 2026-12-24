//! Parse and validate configuration files and merge project and profile layers.
//! An on-disk read does not need the host's tool registry, provider state or store.
pub(super) mod locations;
pub(super) mod settings;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, ensure};
use serde::Deserialize;
use toml::Value as TV;

use crate::bundle::{BUILTIN_BUNDLES_ENV, BuiltinBundleSelection};
use crate::engine::{
    AgentModelConfiguration, CategoryEntry, CategoryRegistry, TokenAccountingMode,
};
use crate::plugin::{
    config::{PluginEntry, PluginSpec},
    mcp::McpServerConfig,
};
use crate::provider::ReasoningEffort;

use super::{
    launch::{active_config_path, builtin_bundle_spec},
    profiles::{
        ConfigSource as CS, LayerProvenance, merge_layer, profile_chain, profile_override,
        profile_path,
    },
    toml_input::{parse_toml_err, read_opt, read_table},
    toml_structs,
};

pub(crate) const CONFIG_SCHEMA_VERSION: u32 = 3;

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

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BusMountPolicyFile {
    pub owner: Option<String>,
    pub priority: BTreeMap<String, i32>,
    pub order: Vec<String>,
    pub disable: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BusRouteAction {
    Allow,
    Deny,
    DiscoverOnly,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusRouteRuleFile {
    /// Calling bundle, exact or a pattern in which `*` matches any characters.
    pub caller: String,
    /// Mount point or `<namespace>/<operation>`, exact or a pattern like `caller`.
    pub target: String,
    pub action: BusRouteAction,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BusConfigFile {
    pub mounts: BTreeMap<String, BusMountPolicyFile>,
    pub routes: Vec<BusRouteRuleFile>,
}

toml_structs! {
    pub(super) struct ProviderRetryFile {
        pub(super) max_attempts: Option<usize>,
        pub(super) backoff_base_ms: Option<u64>,
        pub(super) backoff_max_ms: Option<u64>,
    }
    pub(crate) struct FileConfig {
        schema_version: Option<u32>,
        pub(super) profile: Option<String>,
        pub(super) models_file: Option<String>,
        pub(super) permissions_file: Option<String>, pub permission_preset: Option<String>,
        pub(super) default_model: Option<String>,
        pub(super) reasoning: Option<String>,
        pub(super) default_agent: Option<String>,
        pub(crate) agents: BTreeMap<String, AgentFileSettings>, mcp: BTreeMap<String, McpServerConfig>,
        pub(crate) plugins: BTreeMap<String, PluginEntry>, pub(crate) bundles: BundlesConfig,
        pub(crate) bus: BusConfigFile,
        tools: Option<ToolsConfig>, roles: BTreeMap<String, Role>,
        pub(super) provider_retry: Option<ProviderRetryFile>, catalog_scopes: Option<CatalogScopesFile>,
        context: Option<ContextFile>, pub(crate) projection_cache_budget_bytes: Option<NonZeroUsize>,
        admission: AdmissionFile,
    }
    struct CatalogScopesFile { directory_max: Option<usize>, project_max: Option<usize>, idle_ttl_secs: Option<u64> }
    struct ToolsConfig { code: CodeToolConfig }
    struct CodeToolConfig { mode: CodeMode, judge: Option<CodeJudgeConfig> }
    struct ContextFile { token_accounting: Option<TokenAccountingMode>, compact_max_context: Option<u32> }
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
    #[cfg(feature = "code-mode")]
    pub const TOOL: &'static str = hya_code_mode::code_mode::TOOL_NAME;

    /// Startup and reload must agree on whether to expose the code tool.
    /// Explicitly requested execution must never degrade to a different tool set.
    pub fn active_tool(self, pure: bool) -> anyhow::Result<Option<&'static str>> {
        if pure || self == Self::Normal {
            return Ok(None);
        }
        #[cfg(feature = "code-mode")]
        {
            Ok(Some(Self::TOOL))
        }
        #[cfg(not(feature = "code-mode"))]
        {
            anyhow::bail!(
                "tools.code.mode requires an application built with the code-mode feature"
            )
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Role {
    Single(String),
    Candidates(Vec<String>),
}

fn agent_configuration(
    agents: &BTreeMap<String, AgentFileSettings>,
) -> anyhow::Result<(AgentModelConfiguration, BTreeMap<String, ReasoningEffort>)> {
    let (mut cfg, mut efforts) = (AgentModelConfiguration::default(), BTreeMap::new());
    for (id, e) in agents {
        if let Some(m) = &e.model {
            cfg.builtin
                .insert(id.clone(), hya_domain::domain::ModelRef::new(m));
        }
        if let Some(l) = &e.reasoning {
            let parsed = ReasoningEffort::parse(l)
                .with_context(|| format!("invalid agents.{id}.reasoning: {l}"))?;
            efforts.insert(id.clone(), parsed);
        }
    }
    Ok((cfg, efforts))
}

impl FileConfig {
    pub(in crate::app) fn load_at(path: &Path) -> anyhow::Result<Self> {
        Ok(load_layers_for_profile(path, &[], None)?.file)
    }
    pub(in crate::app) fn configured_agents(
        &self,
        servable: impl Fn(&hya_domain::domain::ModelRef) -> bool,
    ) -> anyhow::Result<(AgentModelConfiguration, BTreeMap<String, ReasoningEffort>)> {
        self.agents(&resolve_categories(self)?, servable)
    }
    fn agents(
        &self,
        cats: &CategoryRegistry,
        servable: impl Fn(&hya_domain::domain::ModelRef) -> bool,
    ) -> anyhow::Result<(AgentModelConfiguration, BTreeMap<String, ReasoningEffort>)> {
        let (mut ms, eff) = agent_configuration(&self.agents)?;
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
    Ok(FileConfig::load_at(&active_config_path())?.bundles.builtin)
}

pub fn configured_builtin_bundles_for_profile(
    cfg: &Path,
    profile: &str,
) -> anyhow::Result<BuiltinBundleSelection> {
    Ok(load_layers_for_profile(cfg, &[], Some(profile))?
        .file
        .bundles
        .builtin)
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
    validate_bus_config(&f.bus)?;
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

pub(super) fn parse_config(raw: &str) -> anyhow::Result<FileConfig> {
    let f = parse_config_shape(raw)?;
    resolve_categories(&f)?;
    Ok(f)
}

pub(super) fn resolve_mcp(f: &FileConfig) -> anyhow::Result<BTreeMap<String, McpServerConfig>> {
    for id in f.mcp.keys() {
        ensure!(
            crate::plugin::mcp::valid_server_name(id),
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

pub(super) fn resolve_categories(f: &FileConfig) -> anyhow::Result<CategoryRegistry> {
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
        "bus",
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

pub(super) struct FileLayers {
    pub(super) file: FileConfig,
    table: toml::Table,
    pub(super) provenance: LayerProvenance,
}

/// Read user declarations without constructing any engine bindings.
pub(super) fn user_layers(cfg: &Path) -> anyhow::Result<FileLayers> {
    load_layers_for_profile(cfg, &[], None)
}

fn load_layers_for_profile(
    cfg: &Path,
    roots: &[PathBuf],
    profile: Option<&str>,
) -> anyhow::Result<FileLayers> {
    let base = read_table(cfg).context("parse hya config.toml")?;
    merge_from_base(cfg, roots, profile, base)
}

pub(super) fn project_layers(
    cfg: &Path,
    roots: &[PathBuf],
) -> anyhow::Result<Vec<(toml::Table, CS)>> {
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

fn merge_from_base(
    cfg: &Path,
    roots: &[PathBuf],
    profile: Option<&str>,
    base: Option<toml::Table>,
) -> anyhow::Result<FileLayers> {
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

    Ok(FileLayers {
        file,
        table,
        provenance: prov,
    })
}

pub(in crate::app) fn user_bundle_config_root(cfg: &Path) -> PathBuf {
    cfg.parent()
        .unwrap_or_else(|| Path::new(""))
        .join("bundles")
}

pub(in crate::app) fn split_bundle_id(id: &str) -> anyhow::Result<(&str, &str)> {
    if crate::bundle::validation::is_bundle_identity(id)
        && let Some((ns, n)) = id.split_once('/')
        && !matches!(ns, "." | "..")
        && !matches!(n, "." | "..")
    {
        return Ok((ns, n));
    }
    anyhow::bail!("invalid bundle identity `{id}`; expected ASCII <namespace>/<name>")
}

fn validate_bus_config(bus: &BusConfigFile) -> anyhow::Result<()> {
    for (point, policy) in &bus.mounts {
        ensure!(
            !point.trim().is_empty() && point.contains('/'),
            "bus.mounts key `{point}` must be a `<domain>/<target>` mount point"
        );
        if let Some(owner) = &policy.owner {
            ensure!(
                !owner.trim().is_empty(),
                "bus.mounts.{point}.owner must not be blank"
            );
        }
        for id in policy
            .priority
            .keys()
            .chain(&policy.order)
            .chain(&policy.disable)
        {
            ensure!(
                !id.trim().is_empty(),
                "bus.mounts.{point} provider identity must not be blank"
            );
        }
    }
    for (idx, rule) in bus.routes.iter().enumerate() {
        ensure!(
            !rule.caller.trim().is_empty(),
            "bus.routes[{idx}].caller must not be blank"
        );
        ensure!(
            !rule.target.trim().is_empty(),
            "bus.routes[{idx}].target must not be blank"
        );
    }
    Ok(())
}
