use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, MutexGuard, PoisonError, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use arc_swap::ArcSwap;

use crate::bundle::{
    BundleCatalog, BundleCatalogEntry, BundleError as BE, ExportKind, PreparedResource,
    PreparedRuntimeKind, ResourceView,
};
use crate::provider::ReasoningEffort;
use crate::tool::{
    DuplicateName, NamedTool, PermissionPlane, PostWriteNormalizer, PostWritePlane, ResolvedTool,
    SkillCatalogEntry, SkillCatalogOrigin, SkillDiscovery, SkillPlane, Tool, ToolCtx, ToolError,
    ToolNamespace, ToolPermission, ToolRegistry, ToolRegistrySnapshot, ToolResultPolicy,
    ToolViewFlags, ToolViewInject,
    effects::EffectSelector,
    handle::{
        DynamicUriHandler, SchemeBinding, SchemeDispatch, SchemeHandler, SchemeReadTool,
        SchemeRegistry, SchemeWriteTool, UriSchemaPlane,
    },
    host_runtime::{
        BinaryDriverReport, BinaryDriverRequest, DriverReport, DriverRequest, HostError,
        NativeDriver,
    },
    rewrite::Rewriter,
};
use crate::{
    agent_catalog::{AgentCatalog, AgentDefinition, AgentOrigin},
    bundle_apis::{BundleApiProvider, PublishedBundleApis, SourceApi, SourceApis},
    catalog_scope::{CatalogScope, ScopeCache, ScopeKey, ScopePin},
    hooks::{HookChain, HookEntry, NativeHook},
    mount_table::effect_allowed,
    mount_table::{
        BusMountTable, ExecutionMode, MountDiagnostic, MountNode, MountPoint, MountTopology,
        ResolvedMount, ScopeTier, ToolPriority, layered_priority,
    },
    permission_mode::{PublishedPermissionMode, RuntimePermissionMode},
};
use futures::future::BoxFuture;
use hya_domain::domain::{
    ConfigGeneration, ModelRef, SessionId, ToolName, ToolSchema, effects::EffectClass,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::watch;

mod bus_binding;
mod directory;
use RuntimeRefreshError as RRE;
use directory::SnapshotDirectory;

type RefRes<T> = Result<T, RuntimeRefreshError>;
type BRes<T> = Result<T, BE>;
type SMap = BTreeMap<String, String>;
type CMap = BTreeMap<String, Cand>;
/// An agent's own names, with the ID and the name of what each refers to.
type AliasMap = BTreeMap<String, (String, String)>;
type SharedSkillDiscover = Arc<dyn Fn(Option<&Path>, &[PathBuf]) -> SkillDiscovery + Send + Sync>;
type ConfigureTools = Arc<dyn Fn(&ToolRegistry) -> RefRes<()> + Send + Sync>;
type ModelCfg = Arc<AgentModelConfiguration>;
type SelectedEntry = Arc<(AgentResourcePolicy, [CMap; 3], [BTreeSet<String>; 3])>;
struct SessionEntry {
    sources: Vec<RuntimeSource>,
    composed: Option<(ConfigGeneration, ScopeKey, Arc<RuntimeSnapshot>)>,
    lease: Option<Arc<()>>,
}

impl SessionEntry {
    fn new(sources: Vec<RuntimeSource>, lease: Option<Arc<()>>) -> Option<Self> {
        (!sources.is_empty()).then_some(Self {
            sources,
            composed: None,
            lease,
        })
    }
}

/// Owns only this registration. Closing an old stream cannot detach a newer
/// editor, and a client that keeps a stream open cannot keep the engine alive.
#[must_use]
pub struct SessionSourceLease {
    registry: Weak<RuntimeRegistry>,
    session: SessionId,
    token: Arc<()>,
}

impl Drop for SessionSourceLease {
    fn drop(&mut self) {
        if let Some(registry) = self.registry.upgrade() {
            registry.replace_session_sources(self.session, None, Some(&self.token));
        }
    }
}

const KIND: [&str; 3] = ["tool", "skill", "mcp"];

macro_rules! setters {
    ($($fn:ident($f:ident: $t:ty)),* $(,)?) => {
        $(pub fn $fn(mut self, v: $t) -> Self { self.$f = v; self })*
    };
}
macro_rules! getters {
    ($($v:vis $n:ident -> &$r:ty : $($f:ident).+;)*) => {
        $($v fn $n(&self) -> &$r { &self.$($f).+ })*
    };
    (val $($v:vis $n:ident -> $r:ty : $($f:ident).+;)*) => {
        $($v fn $n(&self) -> $r { self.$($f).+ })*
    };
    (deref $($v:vis $n:ident -> Option<&$r:ty> : $($f:ident).+;)*) => {
        $($v fn $n(&self) -> Option<&$r> { self.$($f).+.as_deref() })*
    };
}
macro_rules! enc {
    ($e:ident; $($t:literal => $m:ident($($a:expr),*)),* $(,)?) => {
        $($e.tag($t); $e.$m($($a),*);)*
    };
}

pub use crate::agent_catalog::AgentModelConfiguration;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeEffectiveManifest {
    pub generation: ConfigGeneration,
    pub sources: BTreeMap<RuntimeSourceId, RuntimeSourceManifest>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeEffectiveSchemes {
    pub generation: ConfigGeneration,
    pub schemes: BTreeMap<String, SchemeBinding>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RuntimeSourceKind {
    Bundle,
    Mcp,
    Plugin,
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RuntimeSourceId {
    kind: RuntimeSourceKind,
    configured_id: String,
}
#[derive(Clone)]
pub struct RuntimeSourceExport {
    declared_id: String,
    canonical_name: String,
    aliases: Vec<String>,
    tool: Arc<dyn Tool>,
    permission: ToolPermission,
    effects: Option<EffectSelector>,
    code_only: bool,
    namespace: Option<Arc<ToolNamespace>>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundleCommandTemplate {
    pub name: String,
    pub description: String,
    pub template: String,
    pub hints: Vec<String>,
    pub subtask: Option<bool>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceSchema {
    pub scheme: String,
    pub canonical_tool: String,
    pub writable: bool,
}
#[derive(Clone, PartialEq, Eq)]
pub struct RuntimeSourceSkill {
    stable_id: String,
    local_id: String,
    aliases: Vec<String>,
    digest: String,
    content: String,
    entry: SkillCatalogEntry,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeSourceManifest {
    pub id: RuntimeSourceId,
    pub declaration_digest: [u8; 32],
    pub exports: Vec<String>,
    pub skills: Vec<String>,
    pub skill_entries: Vec<SkillCatalogEntry>,
    pub resources: Arc<BTreeMap<String, Value>>,
}
/// Record of a bundle or plugin source excluded as a whole after failing runtime validation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IsolatedSource {
    pub id: RuntimeSourceId,
    pub provider_id: String,
    pub point: String,
    pub reason: String,
}

impl IsolatedSource {
    /// Convert into a [`MountDiagnostic::SourceIsolated`] entry.
    #[must_use]
    pub fn to_diagnostic(&self) -> MountDiagnostic {
        MountDiagnostic::SourceIsolated {
            provider_id: self.provider_id.clone(),
            point: self.point.clone(),
            reason: self.reason.clone(),
        }
    }
}

#[derive(Clone)]
pub struct RuntimeSource {
    id: RuntimeSourceId,
    project_plugin: bool,
    declaration_digest: [u8; 32],
    owner: Arc<dyn RuntimeSourceOwner>,
    exports: Vec<RuntimeSourceExport>,
    skills: Vec<RuntimeSourceSkill>,
    resources: Arc<BTreeMap<String, Value>>,
    schemas: Vec<SourceSchema>,
    hooks: Arc<[HookEntry]>,
    native_hooks: Arc<[HookEntry]>,
    // A source and all its clones share one immutable validation result.
    offers: Result<Arc<[crate::hya_bus::Offer]>, &'static str>,
    mount_handlers: Arc<[crate::hya_bus::MountHandler]>,
    stream_handlers: Arc<[crate::hya_bus::StreamHandler]>,
    bus_instance: u64,
    rewriters: Vec<(String, Arc<dyn Rewriter>)>,
    normalizers: Vec<(String, Arc<dyn PostWriteNormalizer>)>,
    uri_handlers: Vec<(String, Arc<dyn DynamicUriHandler>)>,
    stateful: bool,
    commands: Vec<BundleCommandTemplate>,
    apis: Option<Arc<SourceApis>>,
    permission_modes: Vec<RuntimePermissionMode>,
    scope_tier: ScopeTier,
    mount_nodes: Vec<MountNode>,
    explicit_mounts: bool,
    installed_at: i64,
    /// Shared by all clones, so the provider is marked in every scope at once.
    available: Arc<AtomicBool>,
}
#[derive(Clone)]
pub struct ScopeOverlay {
    pub catalog: Arc<AgentCatalog>,
    pub bundle_sources: Vec<RuntimeSource>,
    pub plugin_sources: Vec<RuntimeSource>,
    pub bundle_models: BTreeMap<String, BTreeMap<String, ModelRef>>,
    pub bundle_efforts: BTreeMap<String, BTreeMap<String, crate::provider::ReasoningEffort>>,
    pub project_bundle_dirs: BTreeMap<String, PathBuf>,
    pub fingerprint: [u8; 32],
    pub trusted_skill_roots: Option<Vec<PathBuf>>,
    pub permission: Option<crate::tool::PermissionPlane>,
    /// The scope's own order of tool providers. It comes before the user's.
    pub tool_priority: ToolPriority,
    /// When true, invalid bundle/plugin sources are isolated individually with
    /// [`MountDiagnostic::SourceIsolated`] instead of failing scope composition.
    pub isolate_invalid_sources: bool,
    /// Pre-composition isolated sources (e.g. bundles that failed decode/prepare).
    pub isolated_sources: Vec<IsolatedSource>,
}
impl ScopeOverlay {
    pub fn new(catalog: Arc<AgentCatalog>) -> Self {
        Self {
            catalog,
            bundle_sources: Vec::new(),
            plugin_sources: Vec::new(),
            bundle_models: BTreeMap::new(),
            bundle_efforts: BTreeMap::new(),
            project_bundle_dirs: BTreeMap::new(),
            fingerprint: [0; 32],
            trusted_skill_roots: None,
            permission: None,
            tool_priority: ToolPriority::new(),
            isolate_invalid_sources: false,
            isolated_sources: Vec::new(),
        }
    }
}
pub struct RuntimeCandidate {
    catalog: Arc<AgentCatalog>,
    discover_skills: Option<SharedSkillDiscover>,
    configure_tools: Option<ConfigureTools>,
    tools: ToolRegistry,
    skills: BTreeMap<PathBuf, Arc<Vec<SkillCatalogEntry>>>,
    sources: BTreeMap<RuntimeSourceId, RuntimeSource>,
    isolated_sources: Vec<IsolatedSource>,
    schemes: BTreeMap<String, SchemeBinding>,
    tool_priority: ToolPriority,
    scope_priority: ToolPriority,
}
#[derive(Clone)]
/// Immutable base catalog. Only the registry may derive and publish a new generation.
pub struct RuntimeSnapshot {
    generation: ConfigGeneration,
    catalog: Arc<AgentCatalog>,
    base_tools: ToolRegistrySnapshot,
    basic_tools: ToolRegistrySnapshot,
    configure_tools: Option<ConfigureTools>,
    source_tools: ToolRegistrySnapshot,
    tools: ToolRegistrySnapshot,
    skills: BTreeMap<PathBuf, Arc<Vec<SkillCatalogEntry>>>,
    sources: BTreeMap<RuntimeSourceId, RuntimeSource>,
    isolated_sources: Arc<Vec<IsolatedSource>>,
    global_plugin_hooks: Option<Arc<HookChain>>,
    directory: Arc<SnapshotDirectory>,
    mount_table: Arc<BusMountTable>,
    tool_priority: Arc<ToolPriority>,
    /// Sources that could not be called when this snapshot was built.
    unavailable: Arc<BTreeSet<RuntimeSourceId>>,
    masks: Arc<SMap>,
    schemes: Arc<BTreeMap<String, SchemeBinding>>,
    rewriters: Vec<Arc<dyn Rewriter>>,
    post_write: PostWritePlane,
    uri_plane: UriSchemaPlane,
    uri_schemes: Arc<SMap>,
    native_hooks: Option<Arc<HookChain>>,
    stateful_hooks: Option<Arc<HookChain>>,
}

/// A tool that a globally installed provider has, whether it is active or not.
pub struct ToolOffer {
    /// Bundle ID or `plugin:<id>`.
    pub provider: String,
    pub tool: String,
    pub installed_at: i64,
    /// What a native tool declares to override.
    pub overrides: Option<String>,
}

impl RuntimeSnapshot {
    /// The default order of the providers of each tool name: the builtins and
    /// plugins of this snapshot together with `offers`, and no other bundles.
    #[must_use]
    pub fn default_tool_order(&self, offers: Vec<ToolOffer>) -> ToolPriority {
        let mounts = self.mount_table.entries().values();
        let layers = mounts.filter_map(ResolvedMount::exclusive);
        let mut nodes: Vec<_> = layers
            .filter(|stack| stack.point.starts_with("hya.tool/"))
            .flat_map(|stack| &stack.stack)
            .filter(|n| n.provider_id == "builtin" || n.provider_id.starts_with("plugin:"))
            .cloned()
            .collect();
        for offer in offers {
            if crate::tool::is_reserved_kernel_tool(&offer.tool)
                || keeps_protected(&self.source_tools, &offer.tool, offer.overrides.as_deref())
            {
                continue;
            }
            let mut node = MountNode::new(
                format!("hya.tool/{}", offer.tool),
                offer.provider,
                MountTopology::ExclusiveStack,
                ExecutionMode::Scoped,
                ScopeTier::Global,
            );
            node.installed_at = offer.installed_at;
            nodes.push(node);
        }
        let table = BusMountTable::build(nodes, &ToolPriority::new());
        let mounts = table.entries().iter();
        mounts
            .filter_map(|(point, mount)| {
                let name = point.strip_prefix("hya.tool/")?.to_owned();
                let stack = &mount.exclusive()?.stack;
                Some((name, stack.iter().map(|n| n.provider_id.clone()).collect()))
            })
            .collect()
    }
    fn provider(&self, label: &str) -> Option<&RuntimeSource> {
        self.sources.values().find(|s| s.provider_label() == label)
    }
    /// Start a catalog from exactly the supplied tools and agents.
    #[must_use]
    pub fn initial(tools: ToolRegistrySnapshot, catalog: Arc<AgentCatalog>) -> Self {
        let mount_table = Arc::new(build_mount_table(
            tool_nodes(&tools, &BTreeMap::new(), &HashSet::new()),
            &BTreeMap::new(),
            &BTreeMap::new(),
        ));
        Self {
            generation: ConfigGeneration::INITIAL,
            catalog,
            base_tools: tools.clone(),
            basic_tools: tools.clone(),
            configure_tools: None,
            source_tools: tools.clone(),
            tools,
            skills: BTreeMap::new(),
            sources: BTreeMap::new(),
            isolated_sources: Arc::default(),
            global_plugin_hooks: None,
            directory: Arc::default(),
            mount_table,
            tool_priority: Arc::default(),
            unavailable: Arc::default(),
            masks: Arc::default(),
            schemes: Arc::default(),
            rewriters: Vec::new(),
            post_write: PostWritePlane::default(),
            uri_plane: UriSchemaPlane::default(),
            uri_schemes: Arc::default(),
            native_hooks: None,
            stateful_hooks: None,
        }
    }
    pub fn mount_table(&self) -> &BusMountTable {
        &self.mount_table
    }
    /// Sources excluded as a whole during publication due to validation or conflict errors.
    pub fn isolated_sources(&self) -> &[IsolatedSource] {
        &self.isolated_sources
    }
    /// The user's order of the providers of each tool name.
    pub fn tool_priority(&self) -> &ToolPriority {
        &self.tool_priority
    }
    pub fn generation(&self) -> ConfigGeneration {
        self.generation
    }
    pub fn agent_catalog(&self) -> &AgentCatalog {
        &self.catalog
    }
    pub fn bundle_catalog(&self) -> &BundleCatalog {
        self.catalog.bundles()
    }
    pub fn tools(&self) -> &ToolRegistrySnapshot {
        &self.tools
    }
    pub fn published_bundle_apis(&self) -> Vec<PublishedBundleApis> {
        snap_published_apis(self)
    }
    pub fn published_permission_modes(&self) -> Vec<PublishedPermissionMode> {
        snap_permission_modes(self)
    }
    pub fn bundle_commands(&self) -> Vec<BundleCommandTemplate> {
        self.sources
            .values()
            .flat_map(|s| s.commands.iter().cloned())
            .collect()
    }
    #[allow(dead_code)]
    pub fn push_services(&self) -> Vec<Arc<dyn crate::PushService>> {
        self.sources
            .values()
            .flat_map(|s| s.owner.push_services())
            .collect()
    }
    pub fn stateful_hooks(&self) -> Option<Arc<HookChain>> {
        self.stateful_hooks.clone()
    }
}

/// Owns the active base catalog. Scope authorization, per-session overlays and
/// publication ordering always stay with the engine. The publisher has one writer.
/// Implementations must not call back into the registry during validation or publication.
pub trait CatalogPublisher: Send + Sync {
    /// Return the last published snapshot (the same Arc until the next publication).
    fn load(&self) -> Arc<RuntimeSnapshot>;
    /// Reject a candidate before any host preparation is committed.
    fn validate(&self, _candidate: &RuntimeSnapshot) -> Result<(), RuntimeRefreshError> {
        Ok(())
    }
    /// Atomically replace the active snapshot. All fallible work must finish in validate.
    fn publish(&self, snapshot: Arc<RuntimeSnapshot>);
}

impl CatalogPublisher for ArcSwap<RuntimeSnapshot> {
    fn load(&self) -> Arc<RuntimeSnapshot> {
        self.load_full()
    }
    fn publish(&self, snapshot: Arc<RuntimeSnapshot>) {
        self.store(snapshot);
    }
}

/// Reuse a live registry or give an engine its own catalog publisher.
pub trait RuntimeInput {
    fn attach(self) -> Arc<RuntimeRegistry>;
}
impl RuntimeInput for Arc<RuntimeRegistry> {
    fn attach(self) -> Arc<RuntimeRegistry> {
        self
    }
}
impl<C: CatalogPublisher + 'static> RuntimeInput for C {
    fn attach(self) -> Arc<RuntimeRegistry> {
        Arc::new(RuntimeRegistry::with_publisher(self))
    }
}

pub type SnapshotObserver = dyn Fn(&RuntimeRegistry) + Send + Sync;

pub struct RuntimeRegistry {
    // Lock `publication` before `scopes`, and both before `session_sources`.
    publication: Mutex<ConfigGeneration>,
    binding_revision: AtomicU64,
    publisher: Box<dyn CatalogPublisher>,
    publish_observers: Mutex<Vec<Weak<SnapshotObserver>>>,
    plugin_hook_generation: AtomicU64,
    scopes: Mutex<HashMap<ScopeKey, ScopeEntry>>,
    scope_cache: Arc<ScopeCache>,
    agent_model_preferences: watch::Sender<Arc<BTreeMap<String, ModelRef>>>,
    agent_model_configuration: watch::Sender<ModelCfg>,
    agent_effort_configuration: watch::Sender<Arc<BTreeMap<String, ReasoningEffort>>>,
    pure_skills: bool,
    discover_skills: SharedSkillDiscover,
    builtin_skills: Arc<dyn Fn() -> Vec<SkillCatalogEntry> + Send + Sync>,
    session_sources: Mutex<SessionSourceCache>,
    source_owners: Mutex<Vec<Weak<dyn RuntimeSourceOwner>>>,
    known_bundle_tools: ArcSwap<BTreeSet<String>>,
    /// Installed bundles whose agents the user gave the full tool plane.
    full_plane_grants: ArcSwap<BTreeSet<String>>,
}
#[derive(Default)]
struct SessionSourceCache {
    entries: HashMap<SessionId, SessionEntry>,
    by_scope: HashMap<ScopeKey, BTreeSet<SessionId>>,
}
struct ScopeEntry {
    overlay: Arc<ScopeOverlay>,
    inherits_base_catalog: bool,
    bundles: Arc<ScopedBundles>,
    base_generation: ConfigGeneration,
    snapshot: Option<Arc<RuntimeSnapshot>>,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentToolPlane {
    Full,
    InternalPublic,
}
#[derive(Clone, Debug)]
pub struct AgentResourcePolicy {
    agent_id: String,
    bundle_id: Option<String>,
    plane: AgentToolPlane,
    resource_view: Arc<ResourceView>,
    advertise: BTreeSet<String>,
    spawn_rights: bool,
    selected_bundle_tool_ids: Arc<Vec<String>>,
    selected_bundle_skill_ids: Arc<Vec<String>>,
    canonical_hook_ids: Arc<[String]>,
    /// Tools the sessions that spawned this agent were refused. See
    /// [`TurnBinding::withheld_tools`].
    inherited_denials: Option<Arc<BTreeSet<String>>>,
    /// Optional explicit effect ceiling enforced by `EffectCeilingGuard`.
    effect_ceiling: Option<EffectClass>,
}
#[derive(Clone)]
pub struct BoundAgentHook {
    pub dispatcher: HookEntry,
    pub source: Arc<dyn NativeHook>,
    pub hook_ids: Option<Arc<[String]>>,
}
#[derive(PartialEq, Eq)]
pub enum BundleSourceIdentity {
    Runtime([u8; 32]),
    Prepared(String),
}
#[derive(Clone)]
pub struct TurnBinding {
    snapshot: Arc<RuntimeSnapshot>,
    agent_model_preferences: Arc<BTreeMap<String, ModelRef>>,
    agent_model_configuration: ModelCfg,
    session_agent_models: Option<Arc<BTreeMap<String, ModelRef>>>,
    place: Arc<Place>,
}
/// Copied once when an overlay is published. Bindings can keep its bundle
/// settings without retaining the overlay's sources and runtime owners.
struct ScopedBundles {
    dirs: BTreeMap<String, PathBuf>,
    efforts: BTreeMap<String, BTreeMap<String, ReasoningEffort>>,
}
struct Place {
    binding_revision: u64,
    workdir: PathBuf,
    permission: Option<PermissionPlane>,
    trusted_skill_roots: Option<Vec<PathBuf>>,
    scope: CatalogScope,
    bundles: Option<Arc<ScopedBundles>>,
    known_bundle_tools: Arc<BTreeSet<String>>,
    full_plane_grants: Arc<BTreeSet<String>>,
    selections: Mutex<BTreeMap<String, SelectedEntry>>,
    scope_pin: Option<ScopePin>,
    skills_suppressed: bool,
}
pub struct CompiledResourceView {
    tools: BTreeMap<String, ResolvedTool>,
    schemas: Vec<ToolSchema>,
    advertise: BTreeSet<String>,
    undeniable: BTreeSet<String>,
    skills: Arc<Vec<SkillCatalogEntry>>,
    skill_facade_selected: bool,
    mount_diagnostics: Vec<MountDiagnostic>,
    effect_ceiling: Option<EffectClass>,
    layers: BTreeMap<String, Vec<ToolLayer>>,
}
/// One provider of a tool name in an agent's view.
pub struct ToolLayer {
    pub provider: String,
    pub tool: ResolvedTool,
}
#[derive(Clone)]
struct Cand {
    short: String,
    /// The other shared names that this tool serves. The agent sees each.
    more: Vec<String>,
    qual: String,
    aliases: Vec<String>,
    local: bool,
    /// Another tool serves this tool's own name.
    masked: bool,
    kind: CandKind,
}
#[derive(Clone)]
enum CandKind {
    Local,
    Skill(SkillCatalogEntry),
    Tool(ResolvedTool, ToolViewFlags),
    Mcp(ResolvedTool),
}
#[derive(Clone, Debug, Error)]
pub enum RuntimeRefreshError {
    #[error(transparent)]
    DuplicateTool(#[from] DuplicateName),
    #[error("contributed source names rejected:\n{0}")]
    NamingConflicts(String),
    #[error("contributed source schemas rejected:\n{0}")]
    SchemaConflicts(String),
    #[error("configuration generation exhausted")]
    GenerationExhausted,
    #[error("invalid runtime candidate: {0}")]
    InvalidCandidate(String),
    #[error("catalog scope {scope} did not compose: {source}")]
    ScopeCompose {
        scope: String,
        #[source]
        source: Box<RuntimeRefreshError>,
    },
}

pub use super::source::RuntimeSourceOwner;

impl RuntimeSourceId {
    getters!(val pub kind -> RuntimeSourceKind : kind;);
    getters!(pub configured_id -> &str : configured_id;);
    pub fn new(kind: RuntimeSourceKind, id: impl Into<String>) -> Self {
        Self {
            kind,
            configured_id: id.into(),
        }
    }
    pub fn bundle(id: impl Into<String>) -> Self {
        Self::new(RuntimeSourceKind::Bundle, id)
    }
    pub fn mcp(id: impl Into<String>) -> Self {
        Self::new(RuntimeSourceKind::Mcp, id)
    }
    pub fn plugin(id: impl Into<String>) -> Self {
        Self::new(RuntimeSourceKind::Plugin, id)
    }
}
impl std::fmt::Display for RuntimeSourceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let k = match self.kind {
            RuntimeSourceKind::Bundle => "bundle",
            RuntimeSourceKind::Mcp => "mcp",
            RuntimeSourceKind::Plugin => "plugin",
        };
        write!(f, "{k}:{}", self.configured_id)
    }
}
impl RuntimeSourceExport {
    setters!(
        with_code_only(code_only: bool),
        with_namespace(namespace: Option<Arc<ToolNamespace>>),
        with_effect_selector(effects: Option<EffectSelector>)
    );
    pub fn tool(
        declared_id: impl Into<String>,
        canonical_name: impl Into<String>,
        aliases: Vec<String>,
        tool: Arc<dyn Tool>,
        permission: ToolPermission,
    ) -> Self {
        Self {
            declared_id: declared_id.into(),
            canonical_name: canonical_name.into(),
            aliases,
            tool,
            permission,
            effects: None,
            code_only: false,
            namespace: None,
        }
    }
    fn resolved_tool(&self) -> ResolvedTool {
        ResolvedTool::new(self.tool.clone(), self.permission)
            .with_effect_selector(self.effects.clone())
            .with_code_only(self.code_only)
            .with_namespace(self.namespace.clone())
    }
    fn matches(&self, o: &Self) -> bool {
        let a = (
            &self.declared_id,
            &self.canonical_name,
            &self.aliases,
            self.permission,
            &self.effects,
            self.code_only,
            &self.namespace,
        );
        let b = (
            &o.declared_id,
            &o.canonical_name,
            &o.aliases,
            o.permission,
            &o.effects,
            o.code_only,
            &o.namespace,
        );
        a == b && Arc::ptr_eq(&self.tool, &o.tool)
    }
}
impl RuntimeSourceSkill {
    getters! {
        pub stable_id -> &str : stable_id;
        pub local_id -> &str : local_id;
        pub digest -> &str : digest;
        pub content -> &str : content;
        pub entry -> &SkillCatalogEntry : entry;
    }
    pub fn new(
        stable_id: impl Into<String>,
        local_id: impl Into<String>,
        aliases: Vec<String>,
        digest: impl Into<String>,
        content: impl Into<String>,
        entry: SkillCatalogEntry,
    ) -> Self {
        Self {
            stable_id: stable_id.into(),
            local_id: local_id.into(),
            aliases,
            digest: digest.into(),
            content: content.into(),
            entry,
        }
    }
}
impl RuntimeSource {
    setters!(
        with_bus_instance(bus_instance: u64),
        with_commands(commands: Vec<BundleCommandTemplate>),
        with_stateful(stateful: bool),
        with_skills(skills: Vec<RuntimeSourceSkill>),
        with_schemas(schemas: Vec<SourceSchema>),
        with_scope_tier(scope_tier: ScopeTier),
        with_mount_nodes(mount_nodes: Vec<MountNode>),
        with_explicit_mounts(explicit_mounts: bool),
        with_installed_at(installed_at: i64)
    );
    getters!(val pub is_stateful -> bool : stateful;);
    getters!(val pub declaration_digest -> [u8; 32] : declaration_digest;);
    getters!(val pub scope_tier -> ScopeTier : scope_tier;);
    getters!(val pub explicit_mounts -> bool : explicit_mounts;);
    getters! {
        pub id -> &RuntimeSourceId : id;
        pub permission_modes -> &[RuntimePermissionMode] : permission_modes;
        pub mount_nodes -> &[MountNode] : mount_nodes;
    }
    pub fn provider_label(&self) -> String {
        match self.id.kind {
            RuntimeSourceKind::Bundle => self.id.configured_id.clone(),
            _ => self.id.to_string(),
        }
    }
    pub fn apis(&self) -> Option<&SourceApis> {
        self.apis.as_deref()
    }
    fn tool_effect_class(&self, slot: &str) -> Option<EffectClass> {
        match self
            .exports
            .iter()
            .find(|e| e.canonical_name == slot || e.aliases.iter().any(|a| a == slot))
        {
            Some(export) => Some(effect_class_for_export(export)),
            None => {
                let tool = self.owner.native_tools()?.resolve(slot)?;
                // The class of a declared selector does not depend on the input.
                Some(if tool.has_declared_effects() {
                    tool.call_effects(&Value::Null, Path::new("")).effect_class
                } else {
                    permission_effect_class(tool.permission)
                })
            }
        }
    }
    /// This source's layer of the tool `name`, which its manifest need not declare.
    fn tool_node(&self, name: &str, canonical: &str, effect: Option<EffectClass>) -> MountNode {
        let point = format!("hya.tool/{name}");
        let declared = self.mount_nodes.iter().find(|m| m.point == point);
        let mut node = declared.cloned().unwrap_or_else(|| {
            MountNode::new(
                point,
                String::new(),
                MountTopology::ExclusiveStack,
                ExecutionMode::Scoped,
                self.scope_tier,
            )
        });
        node.provider_id = self.provider_label();
        node.instance_id = self.bus_instance;
        node.tier = self.scope_tier;
        node.installed_at = self.installed_at;
        node.canonical_name = Some(canonical.to_owned());
        node.effect_class = node.effect_class.or(effect);
        node
    }
    /// The tool this source exports under the slot name of a `hya.tool/*` point.
    fn mounted_tool(&self, slot: &str) -> Option<ResolvedTool> {
        self.exports
            .iter()
            .find(|e| e.canonical_name == slot || e.aliases.iter().any(|a| a == slot))
            .map(RuntimeSourceExport::resolved_tool)
            .or_else(|| self.owner.native_tools()?.resolve(slot))
    }
    pub fn new(
        id: RuntimeSourceId,
        declaration_digest: [u8; 32],
        owner: Arc<dyn RuntimeSourceOwner>,
        exports: Vec<RuntimeSourceExport>,
    ) -> Self {
        Self {
            id,
            declaration_digest,
            owner,
            exports,
            project_plugin: false,
            stateful: false,
            skills: Vec::new(),
            resources: Arc::default(),
            schemas: Vec::new(),
            hooks: Arc::default(),
            native_hooks: Arc::default(),
            offers: Ok(Arc::default()),
            mount_handlers: Arc::default(),
            stream_handlers: Arc::default(),
            bus_instance: 0,
            rewriters: Vec::new(),
            normalizers: Vec::new(),
            uri_handlers: Vec::new(),
            commands: Vec::new(),
            apis: None,
            permission_modes: Vec::new(),
            scope_tier: ScopeTier::Global,
            mount_nodes: Vec::new(),
            explicit_mounts: false,
            installed_at: 0,
            available: Arc::new(AtomicBool::new(true)),
        }
    }
    /// When this source comes from a bundle with explicit `mounts`, verify that
    /// every runtime export corresponds to a declared mount point in `mount_nodes`.
    fn validate_explicit_mounts(&self) -> Result<(), (String, String)> {
        if !self.explicit_mounts {
            return Ok(());
        }
        let declared: BTreeSet<&str> = self.mount_nodes.iter().map(|m| m.point.as_str()).collect();
        for ex in &self.exports {
            if ex.permission == ToolPermission::Mcp {
                continue;
            }
            let by_decl = format!("hya.tool/{}", ex.declared_id);
            let by_canon = format!("hya.tool/{}", ex.canonical_name);
            if !declared.contains(by_decl.as_str()) && !declared.contains(by_canon.as_str()) {
                return Err((
                    by_decl.clone(),
                    format!(
                        "source {}: runtime tool export `{}` is missing explicit mount `{by_decl}`",
                        self.id, ex.declared_id
                    ),
                ));
            }
        }
        if let Some(native) = self.owner.native_tools() {
            for (name, _) in native.canonical_tools() {
                if crate::tool::is_reserved_kernel_tool(&name) {
                    continue;
                }
                let point = format!("hya.tool/{name}");
                if !declared.contains(point.as_str()) {
                    return Err((
                        point.clone(),
                        format!(
                            "source {}: native tool `{name}` is missing explicit mount `{point}`",
                            self.id
                        ),
                    ));
                }
            }
        }
        for sk in &self.skills {
            let point = format!("hya.skill/{}", sk.local_id);
            if !declared.contains(point.as_str()) {
                return Err((
                    point.clone(),
                    format!(
                        "source {}: skill `{}` is missing explicit mount `{point}`",
                        self.id, sk.local_id
                    ),
                ));
            }
        }
        for cmd in &self.commands {
            let point = format!("hya.command/{}", cmd.name);
            if !declared.contains(point.as_str()) {
                return Err((
                    point.clone(),
                    format!(
                        "source {}: command `{}` is missing explicit mount `{point}`",
                        self.id, cmd.name
                    ),
                ));
            }
        }
        for entry in self.hooks.iter().chain(self.native_hooks.iter()) {
            let hook = entry.hook();
            for hp in hook.hook_points() {
                if !entry.admits(hp.name()) {
                    continue;
                }
                let point = format!("hya.hook/{}", hp.name());
                if !declared.contains(point.as_str()) {
                    return Err((
                        point.clone(),
                        format!(
                            "source {}: runtime hook `{}` is missing explicit mount `{point}`",
                            self.id,
                            hp.name()
                        ),
                    ));
                }
            }
            for dp in hook.declared_points() {
                // A bundle's own point is one that others implement, not an export.
                let own = dp
                    .split_once(':')
                    .is_some_and(|(owner, _)| owner == self.id.configured_id);
                if own || !entry.admits(dp) {
                    continue;
                }
                let point = format!("hya.hook/{dp}");
                if !declared.contains(point.as_str()) {
                    return Err((
                        point.clone(),
                        format!(
                            "source {}: declared hook `{dp}` is missing explicit mount `{point}`",
                            self.id
                        ),
                    ));
                }
            }
        }
        for (name, _) in &self.rewriters {
            let point = format!("hya.rewriter/{name}");
            if !declared.contains(point.as_str()) {
                return Err((
                    point.clone(),
                    format!(
                        "source {}: rewriter `{name}` is missing explicit mount `{point}`",
                        self.id
                    ),
                ));
            }
        }
        for (name, _) in &self.normalizers {
            let point = format!("hya.post_write/{name}");
            if !declared.contains(point.as_str()) {
                return Err((
                    point.clone(),
                    format!(
                        "source {}: post-write normalizer `{name}` is missing explicit mount `{point}`",
                        self.id
                    ),
                ));
            }
        }
        for sc in &self.schemas {
            let point = format!("hya.uri/{}", sc.scheme);
            if !declared.contains(point.as_str()) {
                return Err((
                    point.clone(),
                    format!(
                        "source {}: schema `{}` is missing explicit mount `{point}`",
                        self.id, sc.scheme
                    ),
                ));
            }
        }
        for (_, h) in &self.uri_handlers {
            let point = format!("hya.uri/{}", h.scheme());
            if !declared.contains(point.as_str()) {
                return Err((
                    point.clone(),
                    format!(
                        "source {}: URI handler `{}` is missing explicit mount `{point}`",
                        self.id,
                        h.scheme()
                    ),
                ));
            }
        }
        if self.apis.is_some() {
            let provider = self.provider_label();
            let service = provider
                .split_once('/')
                .map_or(provider.as_str(), |(_, name)| name);
            let point = format!("hya.api/{service}");
            if !declared.contains(point.as_str()) {
                return Err((
                    point.clone(),
                    format!(
                        "source {}: runtime API export is missing explicit `{point}` mount",
                        self.id
                    ),
                ));
            }
        }
        if let Ok(offers) = &self.offers {
            for offer in offers.iter() {
                let point = format!("{}/{}", offer.spec.namespace, offer.spec.operation);
                if !declared.contains(point.as_str()) {
                    return Err((
                        point.clone(),
                        format!(
                            "source {}: capability offer `{point}` is missing from explicit mounts",
                            self.id
                        ),
                    ));
                }
            }
        }
        for h in self.mount_handlers.iter() {
            if !declared.contains(h.point.as_str()) {
                return Err((
                    h.point.clone(),
                    format!(
                        "source {}: mount handler `{}` is missing from explicit mounts",
                        self.id, h.point
                    ),
                ));
            }
        }
        for s in self.stream_handlers.iter() {
            if !declared.contains(s.point.as_str()) {
                return Err((
                    s.point.clone(),
                    format!(
                        "source {}: stream handler `{}` is missing from explicit mounts",
                        self.id, s.point
                    ),
                ));
            }
        }
        Ok(())
    }
    pub fn with_resources(mut self, resources: BTreeMap<String, Value>) -> Self {
        self.resources = Arc::new(resources);
        self
    }
    pub fn with_hooks(mut self, hook: Arc<dyn NativeHook>) -> Self {
        self.hooks =
            Arc::new([HookEntry::retaining(hook, Arc::clone(&self.owner)).with_live_events()]);
        self
    }
    pub fn with_permission_modes(mut self, mut modes: Vec<RuntimePermissionMode>) -> Self {
        modes.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        self.permission_modes = modes;
        self
    }
    pub fn with_apis(
        mut self,
        mut apis: Vec<SourceApi>,
        provider: Arc<dyn BundleApiProvider>,
    ) -> Self {
        apis.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        self.apis = (!apis.is_empty()).then(|| {
            Arc::new(SourceApis {
                apis,
                provider,
                _owner: Some(Arc::clone(&self.owner)),
            })
        });
        self
    }
    pub fn with_native_integrations(
        mut self,
        hooks: Vec<HookEntry>,
        rewriters: Vec<(String, Arc<dyn Rewriter>)>,
        normalizers: Vec<(String, Arc<dyn PostWriteNormalizer>)>,
        uri_handlers: Vec<(String, Arc<dyn DynamicUriHandler>)>,
    ) -> Self {
        self.native_hooks = hooks
            .into_iter()
            .map(|e| e.retain_owner(Arc::clone(&self.owner)))
            .collect();
        (self.rewriters, self.normalizers, self.uri_handlers) =
            (rewriters, normalizers, uri_handlers);
        self
    }
}

impl RuntimeCandidate {
    pub fn replace_catalog(&mut self, catalog: Arc<AgentCatalog>) {
        self.catalog = catalog;
    }
    pub fn register_tool(&mut self, tool: Arc<dyn Tool>) -> RefRes<()> {
        self.register_tool_with_permission(tool, ToolPermission::Tool)
    }
    pub fn register_tool_with_permission(
        &mut self,
        tool: Arc<dyn Tool>,
        p: ToolPermission,
    ) -> RefRes<()> {
        self.tools.register_with_permission(tool, p)?;
        Ok(())
    }
    pub fn remove_tool(&mut self, name: &str) {
        if self.tools.resolve(name).is_some() {
            self.tools.remove(name);
        }
    }
    pub fn refresh_skills(&mut self, w: &Path) {
        if let Some(d) = &self.discover_skills {
            self.replace_skills(w, d(Some(w), &[]).skills);
        }
    }
    pub fn replace_tool_priority(&mut self, priority: ToolPriority) {
        self.tool_priority = priority;
    }
    fn from_snapshot(s: &RuntimeSnapshot) -> Self {
        Self {
            catalog: Arc::clone(&s.catalog),
            discover_skills: None,
            configure_tools: s.configure_tools.clone(),
            tools: ToolRegistry::from_snapshot(&s.source_tools),
            skills: s.skills.clone(),
            sources: s.sources.clone(),
            isolated_sources: s.isolated_sources.as_ref().clone(),
            schemes: s.schemes.as_ref().clone(),
            tool_priority: s.tool_priority.as_ref().clone(),
            scope_priority: s.mount_table.scope_priority().clone(),
        }
    }
    fn replace_skills(&mut self, w: &Path, skills: Vec<SkillCatalogEntry>) {
        if self.skills.get(w).map_or(&[][..], |s| s.as_slice()) == skills {
            return;
        }
        if skills.is_empty() {
            self.skills.remove(w);
        } else {
            self.skills.insert(w.to_path_buf(), Arc::new(skills));
        }
    }
    pub fn record_isolated_source(&mut self, isolated: IsolatedSource) {
        self.isolated_sources.retain(|e| e.id != isolated.id);
        self.isolated_sources.push(isolated);
        self.isolated_sources.sort_by(|a, b| {
            a.id.cmp(&b.id)
                .then_with(|| a.point.cmp(&b.point))
                .then_with(|| a.reason.cmp(&b.reason))
        });
    }
    pub fn clear_isolated_sources_of_kind(&mut self, kind: RuntimeSourceKind) {
        self.isolated_sources.retain(|e| e.id.kind != kind);
    }
    pub fn replace_sources_of_kind(
        &mut self,
        kind: RuntimeSourceKind,
        sources: Vec<RuntimeSource>,
    ) -> RefRes<()> {
        if let Some(s) = sources.iter().find(|s| s.id.kind != kind) {
            return Err(inv(format!("source {} not of kind {kind:?}", s.id)));
        }
        let rem: BTreeSet<_> = self
            .sources
            .keys()
            .filter(|id| id.kind == kind)
            .cloned()
            .collect();
        self.remove_sources(&rem);
        self.clear_isolated_sources_of_kind(kind);
        self.upsert_sources(sources)
    }
    /// Replace all sources of `kind` using whole-source fault isolation so one
    /// offending bundle or plugin never prevents healthy peers from activating.
    pub fn replace_sources_of_kind_isolating(
        &mut self,
        kind: RuntimeSourceKind,
        sources: Vec<RuntimeSource>,
    ) -> Vec<IsolatedSource> {
        let rem: BTreeSet<_> = self
            .sources
            .keys()
            .filter(|id| id.kind == kind)
            .cloned()
            .collect();
        self.remove_sources(&rem);
        self.clear_isolated_sources_of_kind(kind);
        let (matching, wrong_kind): (Vec<_>, Vec<_>) =
            sources.into_iter().partition(|s| s.id.kind == kind);
        let mut isolated = Vec::new();
        for bad in wrong_kind {
            let provider_id = bad.provider_label();
            let iso = IsolatedSource {
                point: format!("source/{provider_id}"),
                reason: format!("source {} not of kind {kind:?}", bad.id),
                id: bad.id,
                provider_id,
            };
            tracing::warn!(
                source = %iso.id,
                provider = %iso.provider_id,
                point = %iso.point,
                reason = %iso.reason,
                "isolated invalid runtime source"
            );
            self.record_isolated_source(iso.clone());
            isolated.push(iso);
        }
        isolated.extend(self.upsert_sources_isolating(matching));
        isolated
    }
    /// Remove isolated bundle IDs from this candidate's `AgentCatalog` / `BundleCatalog`
    /// so their static entries and agents are excluded alongside their runtime source.
    pub fn prune_isolated_bundles(&mut self, isolated_bundle_ids: &BTreeSet<String>) {
        if isolated_bundle_ids.is_empty() {
            return;
        }
        let entries: Vec<_> = self
            .catalog
            .bundles()
            .entries()
            .filter(|e| !isolated_bundle_ids.contains(&e.bundle().identity().id))
            .collect();
        if entries.len() == self.catalog.bundles().bundles().len() {
            return;
        }
        match BundleCatalog::from_entries(entries).and_then(|c| AgentCatalog::new(Arc::new(c))) {
            Ok(cat) => self.replace_catalog(Arc::new(cat)),
            Err(e) => {
                tracing::warn!(%e, "failed to prune isolated bundles from agent catalog");
            }
        }
    }
    pub fn remove_sources(&mut self, removed: &BTreeSet<RuntimeSourceId>) {
        for id in removed {
            if let Some(s) = self.sources.remove(id) {
                s.exports.iter().for_each(|e| {
                    self.tools.remove(&e.canonical_name);
                });
            }
            self.isolated_sources.retain(|e| &e.id != id);
        }
        self.schemes = self.adjudicate_schemes(&[]).1;
    }
    fn unavailable(&self) -> BTreeSet<RuntimeSourceId> {
        let sources = self.sources.values();
        let gone = sources.filter(|s| !s.available.load(Ordering::Acquire));
        gone.map(|s| s.id.clone()).collect()
    }
    fn logically_matches(&self, s: &RuntimeSnapshot) -> bool {
        self.catalog.bundles().bundles() == s.catalog.bundles().bundles()
            && self.tools.logically_matches(&s.source_tools)
            && self.skills == s.skills
            && self.tool_priority == *s.tool_priority
            && self.scope_priority == *s.mount_table.scope_priority()
            && self.unavailable() == *s.unavailable
            && self.isolated_sources == *s.isolated_sources
            && self.sources.len() == s.sources.len()
            && self.sources.iter().all(|(id, a)| {
                s.sources.get(id).is_some_and(|b| {
                    a.declaration_digest == b.declaration_digest
                        && a.bus_instance == b.bus_instance
                        && a.same_bus(b)
                        && a.scope_tier == b.scope_tier
                        && a.installed_at == b.installed_at
                        && a.mount_nodes == b.mount_nodes
                        && a.explicit_mounts == b.explicit_mounts
                        && a.stateful == b.stateful
                        && a.commands == b.commands
                        && Arc::ptr_eq(&a.owner, &b.owner)
                        && a.resources == b.resources
                        && a.permission_modes == b.permission_modes
                        && a.schemas == b.schemas
                        && a.skills == b.skills
                        && a.hooks.len() == b.hooks.len()
                        && a.hooks
                            .iter()
                            .zip(b.hooks.iter())
                            .all(|(x, y)| Arc::ptr_eq(x.hook(), y.hook()))
                        && match (&a.apis, &b.apis) {
                            (Some(x), Some(y)) => {
                                x.apis == y.apis && Arc::ptr_eq(&x.provider, &y.provider)
                            }
                            (None, None) => true,
                            _ => false,
                        }
                        && a.exports.len() == b.exports.len()
                        && a.exports.iter().zip(&b.exports).all(|(x, y)| x.matches(y))
                })
            })
    }
    fn into_snapshot(
        self,
        generation: ConfigGeneration,
        base_tools: ToolRegistrySnapshot,
    ) -> RefRes<RuntimeSnapshot> {
        // Read once: a provider can become unavailable at any time.
        let unavailable = self.unavailable();
        let Self {
            catalog,
            tools,
            skills,
            configure_tools,
            mut sources,
            isolated_sources,
            schemes,
            tool_priority,
            scope_priority,
            ..
        } = self;
        let (source_tools, same) = (tools.snapshot(), tools.logically_matches(&base_tools));
        let basic = ToolRegistry::from_snapshot(&base_tools);
        let agentless: HashSet<&str> = catalog
            .bundles()
            .bundles()
            .iter()
            .filter(|b| b.agents().is_empty())
            .map(|b| b.identity().id.as_str())
            .collect();
        // The table, the name masks and the registered tools all follow from
        // these nodes, so they agree on who serves a name.
        let mut nodes = tool_nodes(&source_tools, &sources, &agentless);
        for src in unavailable.iter().filter_map(|id| sources.get(id)) {
            let label = src.provider_label();
            let own = nodes.iter_mut().filter(|n| n.provider_id == label);
            own.for_each(|node| node.available = false);
        }
        let extra_diags: Vec<MountDiagnostic> = isolated_sources
            .iter()
            .map(IsolatedSource::to_diagnostic)
            .collect();
        let mount_table = if scope_priority.is_empty() {
            build_mount_table(nodes, &sources, &tool_priority)
        } else {
            let order = layered_priority(&scope_priority, &tool_priority);
            build_mount_table(nodes, &sources, &order).with_scope_priority(scope_priority)
        }
        .with_extra_diagnostics(extra_diags);
        let mount_table = Arc::new(mount_table);
        let gen_num = generation.get();
        for src in sources.values_mut() {
            let ctx = crate::hooks::HookMountContext {
                provider_id: Arc::from(src.provider_label()),
                mount_table: Arc::clone(&mount_table),
                generation: gen_num,
                explicit_mounts: src.explicit_mounts,
            };
            if !src.hooks.is_empty() {
                src.hooks = src
                    .hooks
                    .iter()
                    .cloned()
                    .map(|e| e.with_mount_context(ctx.clone()))
                    .collect();
            }
            if !src.native_hooks.is_empty() {
                src.native_hooks = src
                    .native_hooks
                    .iter()
                    .cloned()
                    .map(|e| e.with_mount_context(ctx.clone()))
                    .collect();
            }
        }
        let directory = SnapshotDirectory::build(
            &catalog,
            sources.values().filter_map(RuntimeSource::directory_slot),
        );
        let masks = tool_masks(&mount_table);
        let sources_by_label: HashMap<String, &RuntimeSource> = sources
            .values()
            .map(|src| (src.provider_label(), src))
            .collect();
        let mut hooks = Vec::new();
        let mut shooks = Vec::new();
        for src in sources.values() {
            hooks.extend(src.native_hooks.iter().cloned());
            if src.stateful {
                shooks.extend(src.native_hooks.iter().cloned());
            }
        }
        let mut rewriters = Vec::new();
        for (point, resolved) in mount_table.entries() {
            let Some(name) = point.strip_prefix("hya.rewriter/") else {
                continue;
            };
            let ResolvedMount::Pipeline(pipeline) = resolved else {
                continue;
            };
            for node in &pipeline.chain {
                if let Some(src) = sources_by_label.get(&node.provider_id) {
                    for (rw_name, rw) in &src.rewriters {
                        if rw_name == name {
                            rewriters.push(Arc::clone(rw));
                        }
                    }
                }
            }
        }
        let mut norms = Vec::new();
        for (point, resolved) in mount_table.entries() {
            let Some(name) = point.strip_prefix("hya.post_write/") else {
                continue;
            };
            let ResolvedMount::Pipeline(pipeline) = resolved else {
                continue;
            };
            for node in &pipeline.chain {
                if let Some(src) = sources_by_label.get(&node.provider_id) {
                    for (norm_name, norm) in &src.normalizers {
                        if norm_name == name {
                            norms.push(Arc::clone(norm));
                        }
                    }
                }
            }
        }
        type UriCandidate<'a> = (&'a RuntimeSource, &'a (String, Arc<dyn DynamicUriHandler>));
        let (mut uri_schemes, mut uri_plane) = (BTreeMap::new(), UriSchemaPlane::default());
        let mut uri_by_scheme: BTreeMap<String, Vec<UriCandidate<'_>>> = BTreeMap::new();
        for src in sources.values() {
            for entry in &src.uri_handlers {
                uri_by_scheme
                    .entry(entry.1.scheme().to_owned())
                    .or_default()
                    .push((src, entry));
            }
        }
        for (scheme, candidates) in uri_by_scheme {
            let point = format!("hya.uri/{scheme}");
            let chosen = mount_table
                .exclusive(&point)
                .and_then(|stack| stack.active())
                .and_then(|winner| {
                    candidates
                        .iter()
                        .find(|(src, _)| src.provider_label() == winner.provider_id)
                });
            if let Some((_, (desc, h))) = chosen {
                uri_schemes.insert(h.scheme().to_owned(), desc.clone());
                uri_plane = uri_plane
                    .with_uri_handler(Arc::clone(h))
                    .map_err(|e| inv(e.to_string()))?;
            }
        }
        // Tools registered under their own name: native ones and builtins. The
        // highest of them has the name in the registry, even if an exported
        // tool with a longer name serves it.
        let serves = |label: &str, name: &str| {
            let Some(stack) = mount_table.exclusive(&format!("hya.tool/{name}")) else {
                return false;
            };
            let own_name = |node: &&MountNode| node.canonical_name.as_deref() == Some(name);
            let mut layers = stack.candidates().map(|(_, node)| node);
            let first = layers.find(own_name).or(stack.stack.iter().find(own_name));
            first.is_some_and(|node| node.provider_id == label)
        };
        // Higher providers first, since a free alias goes to the first one.
        let mut ordered: Vec<_> = sources.values().collect();
        ordered.sort_by_key(|s| std::cmp::Reverse((s.scope_tier, s.installed_at)));
        let apply = |reg: &ToolRegistry| -> RefRes<()> {
            for src in &ordered {
                let label = src.provider_label();
                src.owner
                    .register_native_tools(reg, &|name| serves(&label, name))
                    .map_err(inv)?;
            }
            for (src, ex) in ordered
                .iter()
                .flat_map(|s| s.exports.iter().map(move |ex| (s, ex)))
            {
                for alias in &ex.aliases {
                    // A private tool never takes a name from a public one.
                    let taken = is_private(src, &agentless) && reg.resolve(alias).is_some();
                    if !masks.contains_key(alias) && !taken {
                        reg.set_alias(alias, &ex.canonical_name);
                    }
                }
            }
            if let Some(cfg) = &configure_tools {
                cfg(reg)?;
            }
            Ok(())
        };
        apply(&tools)?;
        if !same {
            apply(&basic)?;
        }
        let tools = tools.snapshot();
        let basic_tools = if same {
            tools.clone()
        } else {
            basic.snapshot()
        };
        Ok(RuntimeSnapshot {
            directory: Arc::new(directory),
            mount_table,
            tool_priority: Arc::new(tool_priority),
            unavailable: Arc::new(unavailable),
            generation,
            catalog,
            base_tools,
            basic_tools,
            configure_tools,
            source_tools,
            tools,
            skills,
            sources,
            isolated_sources: Arc::new(isolated_sources),
            global_plugin_hooks: None,
            masks: Arc::new(masks),
            schemes: Arc::new(schemes),
            rewriters,
            post_write: PostWritePlane::new(norms),
            uri_plane,
            uri_schemes: Arc::new(uri_schemes),
            native_hooks: (!hooks.is_empty()).then(|| Arc::new(HookChain::new(hooks))),
            stateful_hooks: (!shooks.is_empty()).then(|| Arc::new(HookChain::new(shooks))),
        })
    }
    pub fn upsert_sources(&mut self, sources: Vec<RuntimeSource>) -> RefRes<()> {
        let mut ids = BTreeSet::new();
        for s in &sources {
            s.validate_bus()?;
            if let Err((_, reason)) = s.validate_explicit_mounts() {
                return Err(inv(reason));
            }
            if !ids.insert(&s.id) {
                return Err(inv(format!("duplicate runtime source {}", s.id)));
            }
        }
        let (nc, (sc, schemes)) = (
            self.check_names(&sources),
            self.adjudicate_schemes(&sources),
        );
        if !nc.is_empty() {
            return Err(RRE::NamingConflicts(nc.join("\n")));
        }
        if !sc.is_empty() {
            return Err(RRE::SchemaConflicts(sc.join("\n")));
        }
        self.schemes = schemes;
        for s in &sources {
            if let Some(prev) = self.sources.remove(&s.id) {
                prev.exports.iter().for_each(|e| {
                    self.tools.remove(&e.canonical_name);
                });
            }
            self.isolated_sources.retain(|e| e.id != s.id);
        }
        for s in sources {
            let (mut decl, mut sks) = (BTreeSet::new(), BTreeSet::new());
            for ex in &s.exports {
                if !decl.insert(ex.declared_id.as_str()) {
                    return Err(inv(format!(
                        "duplicate export {} for source {}",
                        ex.declared_id, s.id
                    )));
                }
                if ex.tool.name() != ex.canonical_name {
                    return Err(inv(format!(
                        "export {} canonical {} != tool {}",
                        ex.declared_id,
                        ex.canonical_name,
                        ex.tool.name()
                    )));
                }
                // Its aliases depend on the other providers, see `into_snapshot`.
                self.tools
                    .register_resolved(ex.resolved_tool(), &[], Some(dispatch_id(&s, ex)))?;
            }
            for sk in &s.skills {
                if !sks.insert(sk.stable_id.as_str()) {
                    return Err(inv(format!(
                        "duplicate Skill {} for source {}",
                        sk.stable_id, s.id
                    )));
                }
                if sk.local_id.is_empty() || sk.entry.name != sk.local_id {
                    return Err(inv(format!(
                        "Skill {} local id mismatch for {}",
                        sk.stable_id, s.id
                    )));
                }
                let owned = match s.id.kind {
                    RuntimeSourceKind::Bundle => {
                        sk.stable_id
                            == format!("bundle:{}/skill/{}", s.id.configured_id, sk.local_id)
                    }
                    _ => !sk.stable_id.starts_with("bundle:"),
                };
                if !owned {
                    return Err(inv(format!(
                        "Skill {} ownership mismatch for {}",
                        sk.stable_id, s.id
                    )));
                }
            }
            self.sources.insert(s.id.clone(), s);
        }
        Ok(())
    }
    /// Upsert `sources` with whole-source fault isolation.
    ///
    /// Sources are admitted in priority order (`ScopeTier` descending, then
    /// `installed_at` descending, then `RuntimeSourceId` ascending). Existing
    /// valid sources remain active; any offending source is excluded as a whole,
    /// logged with `tracing::warn!`, and recorded as an [`IsolatedSource`]
    /// diagnostic on this candidate's mount table.
    pub fn upsert_sources_isolating(
        &mut self,
        mut sources: Vec<RuntimeSource>,
    ) -> Vec<IsolatedSource> {
        sources.sort_by(|a, b| {
            b.scope_tier
                .cmp(&a.scope_tier)
                .then_with(|| b.installed_at.cmp(&a.installed_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        let mut seen_ids = BTreeSet::new();
        let mut isolated = Vec::new();
        for src in sources {
            let id = src.id.clone();
            let provider_id = src.provider_label();
            let failure = if !seen_ids.insert(id.clone()) {
                Some((
                    format!("source/{provider_id}"),
                    format!("duplicate runtime source {id}"),
                ))
            } else {
                self.validate_single_source(&src).err()
            };
            if let Some((point, reason)) = failure {
                let iso = IsolatedSource {
                    id,
                    provider_id,
                    point,
                    reason,
                };
                tracing::warn!(
                    source = %iso.id,
                    provider = %iso.provider_id,
                    point = %iso.point,
                    reason = %iso.reason,
                    "isolated invalid runtime source"
                );
                self.record_isolated_source(iso.clone());
                isolated.push(iso);
                continue;
            }
            let prev = self.sources.remove(&id);
            if let Some(old) = &prev {
                for ex in &old.exports {
                    self.tools.remove(&ex.canonical_name);
                }
            }
            let mut registered = Vec::with_capacity(src.exports.len());
            let mut reg_err = None;
            for ex in &src.exports {
                match self.tools.register_resolved(
                    ex.resolved_tool(),
                    &[],
                    Some(dispatch_id(&src, ex)),
                ) {
                    Ok(()) => registered.push(ex.canonical_name.clone()),
                    Err(e) => {
                        reg_err = Some((format!("hya.tool/{}", ex.canonical_name), e.to_string()));
                        break;
                    }
                }
            }
            if let Some((point, reason)) = reg_err {
                for name in registered {
                    self.tools.remove(&name);
                }
                if let Some(old) = prev {
                    for ex in &old.exports {
                        let _ = self.tools.register_resolved(
                            ex.resolved_tool(),
                            &[],
                            Some(dispatch_id(&old, ex)),
                        );
                    }
                    self.sources.insert(old.id.clone(), old);
                }
                let iso = IsolatedSource {
                    id,
                    provider_id,
                    point,
                    reason,
                };
                tracing::warn!(
                    source = %iso.id,
                    provider = %iso.provider_id,
                    point = %iso.point,
                    reason = %iso.reason,
                    "isolated invalid runtime source"
                );
                self.record_isolated_source(iso.clone());
                isolated.push(iso);
                continue;
            }
            self.isolated_sources.retain(|e| e.id != id);
            self.sources.insert(id, src);
        }
        self.schemes = self.adjudicate_schemes(&[]).1;
        isolated
    }
    fn validate_single_source(&self, src: &RuntimeSource) -> Result<(), (String, String)> {
        let default_point = || format!("source/{}", src.provider_label());
        src.validate_bus()
            .map_err(|e| (default_point(), e.to_string()))?;
        src.validate_explicit_mounts()?;
        let (mut decl, mut sks) = (BTreeSet::new(), BTreeSet::new());
        for ex in &src.exports {
            if !decl.insert(ex.declared_id.as_str()) {
                return Err((
                    format!("hya.tool/{}", ex.declared_id),
                    format!("duplicate export {} for source {}", ex.declared_id, src.id),
                ));
            }
            if ex.tool.name() != ex.canonical_name {
                return Err((
                    format!("hya.tool/{}", ex.canonical_name),
                    format!(
                        "export {} canonical {} != tool {}",
                        ex.declared_id,
                        ex.canonical_name,
                        ex.tool.name()
                    ),
                ));
            }
        }
        for sk in &src.skills {
            if !sks.insert(sk.stable_id.as_str()) {
                return Err((
                    format!("hya.skill/{}", sk.local_id),
                    format!("duplicate Skill {} for source {}", sk.stable_id, src.id),
                ));
            }
            if sk.local_id.is_empty() || sk.entry.name != sk.local_id {
                return Err((
                    format!("hya.skill/{}", sk.local_id),
                    format!("Skill {} local id mismatch for {}", sk.stable_id, src.id),
                ));
            }
            let owned = match src.id.kind {
                RuntimeSourceKind::Bundle => {
                    sk.stable_id == format!("bundle:{}/skill/{}", src.id.configured_id, sk.local_id)
                }
                _ => !sk.stable_id.starts_with("bundle:"),
            };
            if !owned {
                return Err((
                    format!("hya.skill/{}", sk.local_id),
                    format!("Skill {} ownership mismatch for {}", sk.stable_id, src.id),
                ));
            }
        }
        if let Some((point, err)) = self
            .check_names_detailed(std::slice::from_ref(src))
            .into_iter()
            .next()
        {
            return Err((point, err));
        }
        let mut seen_schemes = BTreeSet::new();
        for sc in &src.schemas {
            let s = sc.scheme.as_str();
            let point = format!("hya.uri/{s}");
            if SchemeRegistry::is_internal_scheme(s) {
                return Err((
                    point,
                    format!("source {}: internal scheme `{s}` reserved", src.id),
                ));
            }
            if !SchemeRegistry::is_valid_scheme_token(s) {
                return Err((point, format!("source {}: invalid scheme `{s}`", src.id)));
            }
            if src.id.kind != RuntimeSourceKind::Bundle
                && src
                    .exports
                    .iter()
                    .all(|e| e.canonical_name != sc.canonical_tool)
            {
                return Err((
                    point,
                    format!(
                        "source {}: schema `{s}` claims unexported tool `{}`",
                        src.id, sc.canonical_tool
                    ),
                ));
            }
            if !seen_schemes.insert(s) {
                return Err((point, format!("source {}: duplicate scheme `{s}`", src.id)));
            }
        }
        Ok(())
    }
    /// Problems in the names that `incoming` declares. Two providers of the
    /// same tool name are none.
    fn check_names(&self, incoming: &[RuntimeSource]) -> Vec<String> {
        self.check_names_detailed(incoming)
            .into_iter()
            .map(|(_, msg)| msg)
            .collect()
    }
    fn check_names_detailed(&self, incoming: &[RuntimeSource]) -> Vec<(String, String)> {
        const RESERVED: [&str; 3] = ["mcp", "harness", "builtin"];
        let valid = |t: &str| {
            !t.is_empty()
                && t.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        };
        let tools = self.tools.snapshot();
        let replaced: BTreeSet<_> = incoming.iter().map(|s| &s.id).collect();
        let (mut errs, mut owners) = (Vec::new(), SMap::new());
        for (_, src) in self.sources.iter().filter(|(id, _)| !replaced.contains(id)) {
            let label = src.provider_label();
            let names = src.exports.iter().map(|e| e.canonical_name.clone());
            owners.extend(names.map(|name| (name, label.clone())));
        }
        let is_protected = |name: &str| {
            tools.is_protected(name)
                || self
                    .sources
                    .iter()
                    .filter(|(id, _)| !replaced.contains(id))
                    .any(|(_, s)| {
                        s.owner
                            .native_tools()
                            .is_some_and(|nt| nt.is_protected(name))
                    })
                || incoming.iter().any(|s| {
                    s.owner
                        .native_tools()
                        .is_some_and(|nt| nt.is_protected(name))
                })
        };
        for src in incoming {
            let (lbl, mut aliases) = (src.provider_label(), BTreeSet::new());
            for ex in &src.exports {
                let (n, segs) = (
                    ex.canonical_name.as_str(),
                    ex.canonical_name.split("__").collect::<Vec<_>>(),
                );
                let ok = match src.id.kind {
                    RuntimeSourceKind::Mcp => {
                        segs.len() == 3 && segs[0] == "mcp" && valid(segs[1]) && valid(segs[2])
                    }
                    _ => {
                        segs.len() >= 2
                            && segs.iter().all(|s| valid(s))
                            && !RESERVED.contains(&segs[0])
                    }
                };
                if !ok {
                    let msg = if src.id.kind == RuntimeSourceKind::Mcp {
                        format!(
                            "source {}: MCP tool name `{n}` must be `mcp__<server>__<local>` with valid tokens",
                            src.id
                        )
                    } else {
                        format!(
                            "source {}: tool name `{n}` must be qualified as `namespace__local` with a non-reserved namespace token",
                            src.id
                        )
                    };
                    errs.push((format!("hya.tool/{n}"), msg));
                    continue;
                }
                if let Some(o) = owners.get(n) {
                    errs.push((
                        format!("hya.tool/{n}"),
                        format!("source {}: canonical `{n}` already provided by {o}", src.id),
                    ));
                    continue;
                }
                owners.insert(n.into(), lbl.clone());
                for a in &ex.aliases {
                    if is_protected(a) {
                        errs.push((
                            format!("hya.tool/{a}"),
                            format!("source {}: protected tool `{a}` cannot be masked", src.id),
                        ));
                    } else if owners.get(a).is_some_and(|o| o == &lbl) {
                        errs.push((
                            format!("hya.tool/{a}"),
                            format!("source {}: alias `{a}` collides with own canonical", src.id),
                        ));
                    } else if !aliases.insert(a) {
                        errs.push((
                            format!("hya.tool/{a}"),
                            format!("source {}: duplicate alias `{a}`", src.id),
                        ));
                    }
                }
            }
            if let Some(native) = src.owner.native_tools() {
                for (canon, _) in native.canonical_tools() {
                    for a in native.aliases_for_canonical(&canon) {
                        if is_protected(&a) {
                            errs.push((
                                format!("hya.tool/{a}"),
                                format!("source {}: protected tool `{a}` cannot be masked", src.id),
                            ));
                        }
                    }
                }
            }
        }
        errs
    }
    fn adjudicate_schemes(
        &self,
        incoming: &[RuntimeSource],
    ) -> (Vec<String>, BTreeMap<String, SchemeBinding>) {
        let rep: BTreeSet<_> = incoming.iter().map(|s| &s.id).collect();
        let (mut errs, mut claims) = (
            Vec::new(),
            BTreeMap::<String, Vec<(MountNode, SchemeBinding)>>::new(),
        );
        let live = self
            .sources
            .iter()
            .filter(|(id, _)| !rep.contains(*id))
            .map(|(_, s)| s)
            .chain(incoming);
        for src in live {
            let (lbl, provider, mut seen) =
                (src.id.to_string(), src.provider_label(), BTreeSet::new());
            for sc in &src.schemas {
                let s = sc.scheme.as_str();
                if SchemeRegistry::is_internal_scheme(s) {
                    errs.push(format!("source {lbl}: internal scheme `{s}` reserved"));
                } else if !SchemeRegistry::is_valid_scheme_token(s) {
                    errs.push(format!("source {lbl}: invalid scheme `{s}`"));
                } else if src.id.kind != RuntimeSourceKind::Bundle
                    && src
                        .exports
                        .iter()
                        .all(|e| e.canonical_name != sc.canonical_tool)
                {
                    errs.push(format!(
                        "source {lbl}: schema `{s}` claims unexported tool `{}`",
                        sc.canonical_tool
                    ));
                } else if !seen.insert(s) {
                    errs.push(format!("source {lbl}: duplicate scheme `{s}`"));
                } else {
                    let point = format!("hya.uri/{s}");
                    let mut node = MountNode::new(
                        point.clone(),
                        provider.clone(),
                        MountTopology::ExclusiveStack,
                        ExecutionMode::Scoped,
                        src.scope_tier,
                    );
                    node.instance_id = src.bus_instance;
                    node.canonical_name = Some(sc.canonical_tool.clone());
                    if let Some(decl) = src.mount_nodes.iter().find(|m| m.point == point) {
                        node.replaces = decl.replaces.clone();
                    }
                    claims.entry(s.into()).or_default().push((
                        node,
                        SchemeBinding::new(lbl.clone(), sc.canonical_tool.clone(), sc.writable),
                    ));
                }
            }
        }
        let mut schemes = BTreeMap::new();
        for (scheme, candidates) in claims {
            let point = format!("hya.uri/{scheme}");
            let nodes: Vec<MountNode> = candidates.iter().map(|(n, _)| n.clone()).collect();
            let table = BusMountTable::build(nodes, &ToolPriority::new());
            if let Some(winner) = table.exclusive(&point).and_then(|s| s.active())
                && let Some((_, binding)) = candidates
                    .into_iter()
                    .find(|(n, _)| n.provider_id == winner.provider_id)
            {
                schemes.insert(scheme, binding);
            }
        }
        (errs, schemes)
    }
}

impl SessionSourceCache {
    fn unlink(&mut self, scope: &ScopeKey, s: SessionId) {
        if let Some(set) = self.by_scope.get_mut(scope) {
            set.remove(&s);
            if set.is_empty() {
                self.by_scope.remove(scope);
            }
        }
    }
}

impl RuntimeRegistry {
    pub fn new(tools: ToolRegistry, catalog: Arc<AgentCatalog>) -> Self {
        Self::from_snapshot(tools.snapshot(), catalog)
    }
    /// Preserve the caller's tool selection. Hosts install any defaults before binding.
    pub fn from_snapshot(tools: ToolRegistrySnapshot, catalog: Arc<AgentCatalog>) -> Self {
        Self::with_publisher(ArcSwap::from_pointee(RuntimeSnapshot::initial(
            tools, catalog,
        )))
    }

    pub fn with_publisher(publisher: impl CatalogPublisher + 'static) -> Self {
        let initial = publisher.load();
        let generation = initial.generation;
        let registry = Self {
            publication: Mutex::new(generation),
            binding_revision: AtomicU64::new(0),
            plugin_hook_generation: AtomicU64::new(generation.get()),
            scopes: Mutex::default(),
            scope_cache: Arc::default(),
            publisher: Box::new(publisher),
            publish_observers: Mutex::default(),
            agent_model_preferences: watch::Sender::new(Arc::default()),
            agent_model_configuration: watch::Sender::new(Arc::default()),
            agent_effort_configuration: watch::Sender::new(Arc::default()),
            pure_skills: false,
            discover_skills: Arc::new(|_, _| SkillDiscovery::default()),
            builtin_skills: Arc::new(Vec::new),
            session_sources: Mutex::default(),
            source_owners: Mutex::default(),
            known_bundle_tools: ArcSwap::from_pointee(BTreeSet::new()),
            full_plane_grants: ArcSwap::from_pointee(BTreeSet::new()),
        };
        registry.remember_owners(initial.sources.values());
        registry
    }
    // Holding a registry must never extend the lifetime of a detached engine.
    pub fn observe_publications(
        &self,
        initial: &Arc<RuntimeSnapshot>,
        observer: impl Fn(&Self) + Send + Sync + 'static,
    ) -> Arc<SnapshotObserver> {
        let observer: Arc<SnapshotObserver> = Arc::new(observer);
        {
            let mut listeners = lock(&self.publish_observers);
            listeners.retain(|w| w.strong_count() != 0);
            listeners.push(Arc::downgrade(&observer));
        }
        // Close the gap between constructing the first generation and subscribing.
        if !Arc::ptr_eq(initial, &self.active_snapshot()) {
            observer(self);
        }
        observer
    }
    fn notify_publish_observers(&self) {
        let observers: Vec<_> = lock(&self.publish_observers)
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        for observer in observers {
            observer(self);
        }
    }
    pub fn active_snapshot(&self) -> Arc<RuntimeSnapshot> {
        self.publisher.load()
    }
    /// Whether the active global `provider` handles bus calls to a system mount.
    pub fn handles_mount(&self, provider: &str, point: &str) -> bool {
        self.active().directory.handler(provider, point).is_some()
    }
    pub fn mount_table(&self) -> Arc<BusMountTable> {
        Arc::clone(&self.active().mount_table)
    }
    pub fn publish_tool_priority(&self, priority: ToolPriority) -> RefRes<ConfigGeneration> {
        self.refresh(|cand| {
            cand.replace_tool_priority(priority);
            Ok(())
        })
    }
    /// Whether calls to the tools of `provider` are worth a try. This is live,
    /// unlike the pinned `binding`.
    pub fn is_provider_available(&self, binding: &TurnBinding, provider: &str) -> bool {
        let source = binding.snapshot.provider(provider);
        source.is_none_or(|s| s.available.load(Ordering::Acquire))
    }
    /// Let the next provider serve the tools of one that could not be called,
    /// from the next binding on.
    pub fn mark_provider_unavailable(&self, binding: &TurnBinding, provider: &str) {
        if let Some(source) = binding.snapshot.provider(provider)
            && source.available.swap(false, Ordering::AcqRel)
        {
            self.republish();
        }
    }
    /// Give every unavailable provider its place back. A call that finds one
    /// still broken takes it away again. Returns whether there was any.
    pub fn retry_unavailable_providers(&self) -> bool {
        let mut sources: Vec<_> = self.active().sources.values().cloned().collect();
        for scope in lock(&self.scopes).values() {
            sources.extend(scope.overlay.bundle_sources.iter().cloned());
            sources.extend(scope.overlay.plugin_sources.iter().cloned());
        }
        for session in lock(&self.session_sources).entries.values() {
            sources.extend(session.sources.iter().cloned());
        }
        let retried = sources
            .iter()
            .filter(|s| !s.available.swap(true, Ordering::AcqRel))
            .count();
        if retried > 0 {
            self.republish();
        }
        retried > 0
    }
    /// Rebuild the views that a changed availability affects.
    fn republish(&self) {
        if let Err(e) = self.refresh(|_| Ok(())) {
            tracing::warn!(%e, "could not publish the availability of a provider");
        }
        // The provider may belong to a scope or a session only.
        let publication = lock(&self.publication);
        let scopes: Vec<_> = lock(&self.scopes)
            .values_mut()
            .filter_map(|e| e.snapshot.take())
            .collect();
        let mut cache = lock(&self.session_sources);
        cache.by_scope.clear();
        let sessions: Vec<_> = cache
            .entries
            .values_mut()
            .filter_map(|e| e.composed.take())
            .collect();
        self.invalidate_bindings();
        drop((cache, publication, scopes, sessions));
    }
    pub fn known_bundle_tools_snapshot(&self) -> Arc<BTreeSet<String>> {
        self.known_bundle_tools.load_full()
    }
    pub fn with_pure_skills(mut self, pure: bool) -> Self {
        self.pure_skills = pure;
        self
    }
    pub fn with_skill_discovery(
        mut self,
        discover: fn(Option<&Path>, &[PathBuf]) -> SkillDiscovery,
        builtin: fn() -> Vec<SkillCatalogEntry>,
    ) -> Self {
        (self.discover_skills, self.builtin_skills) = (Arc::new(discover), Arc::new(builtin));
        self
    }
    pub fn with_tool_configuration(
        self,
        configure: impl Fn(&ToolRegistry) -> RefRes<()> + Send + Sync + 'static,
    ) -> RefRes<Self> {
        let mut snap = self.active().as_ref().clone();
        let tools = ToolRegistry::from_snapshot(&snap.base_tools);
        configure(&tools)?;
        snap.tools = tools.snapshot();
        snap.basic_tools = snap.tools.clone();
        snap.configure_tools = Some(Arc::new(configure));
        self.publisher.validate(&snap)?;
        self.publisher.publish(Arc::new(snap));
        Ok(self)
    }
    pub fn discover_skills(&self, w: Option<&Path>, rs: &[PathBuf]) -> SkillDiscovery {
        (self.discover_skills)(w, rs)
    }
    pub fn bind_turn(&self, w: &Path) -> RefRes<TurnBinding> {
        self.bind_unmanaged(CatalogScope::Directory(w.to_path_buf()), w)
    }
    pub fn bind_scoped(&self, s: &CatalogScope, w: &Path) -> RefRes<TurnBinding> {
        self.bind_unmanaged(s.clone(), w)
    }
    fn bind_unmanaged(&self, scope: CatalogScope, w: &Path) -> RefRes<TurnBinding> {
        let pin = self.pin_catalog_scope(scope.key());
        self.bind_inner(
            scope,
            w,
            false,
            true,
            None::<fn() -> Vec<SkillCatalogEntry>>,
            pin,
        )
    }
    pub fn bind_scoped_with_skills(
        &self,
        s: &CatalogScope,
        w: &Path,
        d: impl FnOnce() -> Vec<SkillCatalogEntry>,
    ) -> RefRes<TurnBinding> {
        self.bind_inner(
            s.clone(),
            w,
            false,
            true,
            Some(d),
            self.pin_catalog_scope(s.key()),
        )
    }
    pub fn bind_for_engine(
        &self,
        s: &CatalogScope,
        w: &Path,
        managed: bool,
        pin: Option<ScopePin>,
        skills: bool,
    ) -> RefRes<TurnBinding> {
        self.bind_inner(
            s.clone(),
            w,
            managed,
            skills,
            None::<fn() -> Vec<SkillCatalogEntry>>,
            pin,
        )
    }
    pub fn publish_scope(&self, k: ScopeKey, o: ScopeOverlay) -> RefRes<ConfigGeneration> {
        self.publish_scope_inner(k, o, false)
    }
    pub fn publish_scope_inheriting_base(
        &self,
        k: ScopeKey,
        o: ScopeOverlay,
    ) -> RefRes<ConfigGeneration> {
        self.publish_scope_inner(k, o, true)
    }
    pub fn drop_scope(&self, k: &ScopeKey) {
        drop(self.detach_scope(k));
    }
    pub fn scope_overlay(&self, k: &ScopeKey) -> Option<Arc<ScopeOverlay>> {
        lock(&self.scopes).get(k).map(|e| Arc::clone(&e.overlay))
    }
    pub fn set_catalog_scope_cache_config(
        &self,
        config: crate::catalog_scope::CatalogScopeCacheConfig,
    ) {
        self.scope_cache.set_config(config);
    }
    pub fn scope_cache(&self) -> &Arc<ScopeCache> {
        &self.scope_cache
    }
    pub fn pin_catalog_scope(&self, k: ScopeKey) -> Option<ScopePin> {
        (k != ScopeKey::Global)
            .then(|| self.scope_cache.pin(k, &self.scope_cache.admit()))
            .flatten()
    }
    pub fn publish_agent_effort_configuration(&self, e: BTreeMap<String, ReasoningEffort>) {
        self.agent_effort_configuration.send_replace(Arc::new(e));
    }
    pub fn agent_effort_configuration(&self) -> Arc<BTreeMap<String, ReasoningEffort>> {
        Arc::clone(&self.agent_effort_configuration.borrow())
    }
    pub fn tool_schemas(&self) -> Vec<ToolSchema> {
        self.active().tools.schemas()
    }
    pub fn set_known_bundle_tools(&self, ts: BTreeSet<String>) {
        self.known_bundle_tools.store(Arc::new(ts));
    }
    /// Give the agents of these installed bundles the full tool plane from the next binding on.
    pub fn set_full_plane_grants(&self, ids: BTreeSet<String>) {
        if *self.full_plane_grants.swap(Arc::new(ids.clone())) != ids {
            // Compiled agent views are cached by this revision.
            self.invalidate_bindings();
        }
    }
    pub fn bundle_apis(&self, bid: &str) -> Option<SourceApis> {
        snap_bundle_apis(&self.active(), bid)
    }
    pub fn published_bundle_apis(&self) -> Vec<PublishedBundleApis> {
        snap_published_apis(&self.active())
    }
    pub fn published_permission_modes(&self) -> Vec<PublishedPermissionMode> {
        snap_permission_modes(&self.active())
    }
    pub fn publication_generation(&self) -> ConfigGeneration {
        *lock(&self.publication)
    }
    pub fn base_catalog(&self) -> Arc<AgentCatalog> {
        Arc::clone(&self.active().catalog)
    }
    pub fn global_plugin_hooks(&self) -> Vec<HookEntry> {
        self.global_plugin_chain()
            .map_or_else(Vec::new, |h| h.entries().to_vec())
    }
    pub fn native_hook_chain(&self, stateful: bool) -> Option<Arc<HookChain>> {
        let a = self.active();
        if stateful {
            a.stateful_hooks.clone()
        } else {
            a.native_hooks.clone()
        }
    }
    #[allow(dead_code)]
    pub fn push_services(&self) -> Vec<Arc<dyn crate::PushService>> {
        self.active()
            .sources
            .values()
            .flat_map(|s| s.owner.push_services())
            .collect()
    }
    pub fn plugin_hook_generation(&self) -> u64 {
        self.plugin_hook_generation.load(Ordering::Acquire)
    }
    fn active(&self) -> Arc<RuntimeSnapshot> {
        self.publisher.load()
    }
    pub fn scheme_chain(&self, sc: &str) -> Vec<(String, String)> {
        snap_scheme_chain(&self.active(), sc)
    }
    pub fn binding_revision(&self) -> u64 {
        self.binding_revision.load(Ordering::Acquire)
    }
    pub(crate) fn invalidate_bindings(&self) {
        self.binding_revision.fetch_add(1, Ordering::Release);
    }
    pub fn scope_keys(&self) -> Vec<ScopeKey> {
        let mut ks: Vec<_> = lock(&self.scopes).keys().cloned().collect();
        ks.sort_unstable();
        ks
    }
    pub fn publish_agent_model_preferences(&self, p: BTreeMap<String, ModelRef>) {
        let _p = lock(&self.publication);
        self.agent_model_preferences.send_replace(Arc::new(p));
        self.invalidate_bindings();
    }
    pub fn publish_agent_model_configuration(&self, c: AgentModelConfiguration) {
        let _p = lock(&self.publication);
        self.agent_model_configuration.send_replace(Arc::new(c));
        self.invalidate_bindings();
    }
    pub fn refresh(
        &self,
        build: impl FnOnce(&mut RuntimeCandidate) -> RefRes<()>,
    ) -> RefRes<ConfigGeneration> {
        self.refresh_prepared(build, || Ok(()))
    }
    pub fn published_bundle_sources(&self) -> Vec<RuntimeSource> {
        self.active()
            .sources
            .values()
            .filter(|s| s.id.kind == RuntimeSourceKind::Bundle)
            .cloned()
            .collect()
    }
    pub fn declares_native_hook(&self, point: &str) -> bool {
        self.active()
            .sources
            .values()
            .flat_map(|s| s.native_hooks.iter())
            .any(|e| e.hook().declared_points().iter().any(|p| p == point))
    }
    pub fn effective_schemes(&self) -> RuntimeEffectiveSchemes {
        let a = self.active();
        RuntimeEffectiveSchemes {
            generation: a.generation,
            schemes: a.schemes.as_ref().clone(),
        }
    }
    pub fn set_session_sources(&self, session: SessionId, sources: Vec<RuntimeSource>) {
        self.replace_session_sources(session, SessionEntry::new(sources, None), None);
    }
    pub fn lease_session_sources(
        self: &Arc<Self>,
        session: SessionId,
        sources: Vec<RuntimeSource>,
    ) -> SessionSourceLease {
        let token = Arc::new(());
        self.replace_session_sources(
            session,
            SessionEntry::new(sources, Some(token.clone())),
            None,
        );
        SessionSourceLease {
            registry: Arc::downgrade(self),
            session,
            token,
        }
    }
    fn replace_session_sources(
        &self,
        session: SessionId,
        next: Option<SessionEntry>,
        expected: Option<&Arc<()>>,
    ) {
        let mut cache = lock(&self.session_sources);
        if let Some(token) = expected
            && !cache
                .entries
                .get(&session)
                .and_then(|e| e.lease.as_ref())
                .is_some_and(|owner| Arc::ptr_eq(owner, token))
        {
            return;
        }
        let old = cache.entries.remove(&session);
        if let Some((_, scope, _)) = old.as_ref().and_then(|e| e.composed.as_ref()) {
            cache.unlink(scope, session);
        }
        if let Some(entry) = next {
            cache.entries.insert(session, entry);
        } else if old.is_none() {
            return;
        }
        self.invalidate_bindings();
        // Dropping a source may invoke a peer's shutdown code.
        drop(cache);
        drop(old);
    }
    fn remember_owners<'a>(&self, sources: impl Iterator<Item = &'a RuntimeSource>) {
        let mut os = lock(&self.source_owners);
        os.retain(|o| o.strong_count() > 0);
        // Keep the first registration order for shutdown. A live weak
        // reference keeps its allocation address unique for this pass.
        let mut seen: HashSet<_> = os.iter().map(|w| w.as_ptr().cast::<()>()).collect();
        for source in sources {
            if seen.insert(Arc::as_ptr(&source.owner).cast::<()>()) {
                os.push(Arc::downgrade(&source.owner));
            }
        }
    }
    pub async fn shutdown_sources(&self) {
        let os: Vec<_> = lock(&self.source_owners)
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        for o in os {
            o.shutdown().await;
        }
    }
    pub fn detach_scope(&self, key: &ScopeKey) -> impl Send + use<> {
        let removed = {
            let _p = lock(&self.publication);
            let r = lock(&self.scopes).remove(key);
            if r.is_some() {
                self.invalidate_bindings();
            }
            r
        };
        let mut c = lock(&self.session_sources);
        let ret: Vec<_> = c
            .by_scope
            .remove(key)
            .into_iter()
            .flatten()
            .filter_map(|s| c.entries.get_mut(&s)?.composed.take())
            .collect();
        (removed, ret)
    }
    pub fn refresh_prepared(
        &self,
        build: impl FnOnce(&mut RuntimeCandidate) -> RefRes<()>,
        before_pub: impl FnOnce() -> RefRes<()>,
    ) -> RefRes<ConfigGeneration> {
        let (mut g, cur) = (lock(&self.publication), self.active());
        let mut cand = RuntimeCandidate::from_snapshot(&cur);
        if !self.pure_skills {
            cand.discover_skills = Some(Arc::clone(&self.discover_skills));
        }
        build(&mut cand)?;
        if cand.logically_matches(&cur) {
            return Ok(cur.generation);
        }
        let mut retired = Vec::new();
        let snap = self.publish_candidate(&mut g, &cur, cand, &mut retired, before_pub)?;
        drop((g, retired));
        Ok(snap.generation)
    }
    pub fn publish_catalog(&self, catalog: Arc<AgentCatalog>) -> RefRes<ConfigGeneration> {
        let (mut g, cur) = (lock(&self.publication), self.active());
        if cur.catalog.bundles().bundles() == catalog.bundles().bundles() {
            return Ok(cur.generation);
        }
        let next = g.checked_next().ok_or(RRE::GenerationExhausted)?;
        let mut snap = (*cur).clone();
        (snap.generation, snap.catalog) = (next, catalog);
        snap.directory = Arc::new(SnapshotDirectory::build(
            &snap.catalog,
            snap.sources
                .values()
                .filter_map(RuntimeSource::directory_slot),
        ));
        self.publisher.validate(&snap)?;
        let snap = Arc::new(snap);
        *g = next;
        self.publisher.publish(Arc::clone(&snap));
        let retired: Vec<_> = lock(&self.scopes)
            .values_mut()
            .filter_map(|e| e.snapshot.take())
            .collect();
        self.invalidate_bindings();
        drop((g, retired));
        self.notify_publish_observers();
        Ok(next)
    }
    pub fn bind_session_sources(&self, s: SessionId, mut b: TurnBinding) -> RefRes<TurnBinding> {
        let (mut last_gen, mut c) = (lock(&self.publication), lock(&self.session_sources));
        let Some(SessionEntry {
            sources, composed, ..
        }) = c.entries.get_mut(&s)
        else {
            return Ok(b);
        };
        let (base, scope) = (b.snapshot.generation, b.scope().key());
        if let Some((g, sc, snap)) = composed
            && *g == base
            && *sc == scope
        {
            b.snapshot = Arc::clone(snap);
            return Ok(b);
        }
        let mut cand = RuntimeCandidate::from_snapshot(&b.snapshot);
        cand.upsert_sources(sources.clone())?;
        compose_binding(&mut b, cand, next_gen(&mut last_gen)?)?;
        let prev = composed.replace((base, scope.clone(), Arc::clone(&b.snapshot)));
        if let Some((_, ps, _)) = &prev
            && *ps != scope
        {
            c.unlink(ps, s);
        }
        c.by_scope.entry(scope).or_default().insert(s);
        drop((c, last_gen, prev));
        Ok(b)
    }
    fn bind_inner(
        &self,
        scope: CatalogScope,
        w: &Path,
        managed: bool,
        skills: bool,
        discover: Option<impl FnOnce() -> Vec<SkillCatalogEntry>>,
        pin: Option<ScopePin>,
    ) -> RefRes<TurnBinding> {
        let supplied = if skills && self.pure_skills {
            Some((self.builtin_skills)())
        } else {
            discover.map(|f| f())
        };
        let fallback;
        let key = match pin.as_ref() {
            Some(pin) if scope.matches_key(pin.key()) => pin.key(),
            _ => {
                fallback = scope.key();
                &fallback
            }
        };
        let (mut last_gen, overlay, discovered) = loop {
            let before = self.scope_overlay(key);
            let br = before
                .as_ref()
                .and_then(|o| o.trusted_skill_roots.as_deref());
            if managed && scope.roots().iter().any(|r| !r.as_os_str().is_empty()) && br.is_none() {
                return Err(inv(format!(
                    "catalog scope {key} has no active authorization overlay"
                )));
            }
            let disc = (skills && supplied.is_none()).then(|| {
                let dir = (!w.as_os_str().is_empty()).then_some(w);
                let (dir, rs) = match br {
                    Some(rs) => (
                        dir.filter(|d| crate::catalog_scope::trusted_workdir(d, scope.roots(), rs))
                            .or_else(|| rs.first().map(PathBuf::as_path)),
                        rs,
                    ),
                    None if managed => (None, &[] as &[PathBuf]),
                    None => (dir, scope.project_roots()),
                };
                self.discover_skills(dir, rs).skills
            });
            let (g, cur) = (lock(&self.publication), self.scope_overlay(key));
            let cr = cur.as_ref().and_then(|o| o.trusted_skill_roots.as_deref());
            if br.is_some() && cr.is_none() {
                return Err(inv(format!(
                    "catalog scope {key} was invalidated during binding"
                )));
            }
            if !skills || supplied.is_some() || br == cr {
                break (g, cur, supplied.or(disc).unwrap_or_default());
            }
        };
        let (mut base, prefs, mut cfg, mut retired) = (
            self.active(),
            self.agent_model_preferences.borrow().clone(),
            self.agent_model_configuration.borrow().clone(),
            Vec::new(),
        );
        // A skill-less bind must not overwrite the shared workdir skill list.
        if skills && base.skills.get(w).map_or(&[][..], |s| s.as_slice()) != discovered {
            let mut cand = RuntimeCandidate::from_snapshot(&base);
            cand.replace_skills(w, discovered);
            base = self.publish_candidate(&mut last_gen, &base, cand, &mut retired, || Ok(()))?;
        }
        let (mut scopes, mut replaced) = (lock(&self.scopes), None);
        let (snap, bundles) = match scopes.get_mut(key) {
            None => (base, None),
            Some(e) => {
                let s = match &e.snapshot {
                    Some(s) if e.base_generation == base.generation => Arc::clone(s),
                    _ => {
                        let c = compose_scope(
                            &mut last_gen,
                            &base,
                            &e.overlay,
                            e.inherits_base_catalog,
                            key,
                        )?;
                        replaced = e.snapshot.replace(Arc::clone(&c));
                        e.base_generation = base.generation;
                        c
                    }
                };
                cfg = overlay_model_cfg(cfg, &e.overlay);
                (s, Some(Arc::clone(&e.bundles)))
            }
        };
        let rev = self.binding_revision();
        drop((scopes, last_gen, retired, replaced));
        Ok(TurnBinding {
            snapshot: snap,
            agent_model_preferences: prefs,
            agent_model_configuration: cfg,
            session_agent_models: None,
            place: Arc::new(Place {
                binding_revision: rev,
                workdir: w.to_path_buf(),
                permission: overlay.as_ref().and_then(|o| o.permission.clone()),
                trusted_skill_roots: overlay
                    .and_then(|o| o.trusted_skill_roots.clone())
                    .or_else(|| managed.then(Vec::new)),
                scope,
                bundles,
                known_bundle_tools: self.known_bundle_tools.load_full(),
                full_plane_grants: self.full_plane_grants.load_full(),
                selections: Mutex::default(),
                scope_pin: pin,
                skills_suppressed: !skills,
            }),
        })
    }
    fn publish_scope_inner(
        &self,
        key: ScopeKey,
        overlay: ScopeOverlay,
        inherits: bool,
    ) -> RefRes<ConfigGeneration> {
        let (mut g, base) = (lock(&self.publication), self.active());
        let snap = compose_scope(&mut g, &base, &overlay, inherits, &key)?;
        self.remember_owners(snap.sources.values());
        let out = snap.generation;
        let entry = ScopeEntry {
            bundles: Arc::new(ScopedBundles {
                dirs: overlay.project_bundle_dirs.clone(),
                efforts: overlay.bundle_efforts.clone(),
            }),
            overlay: Arc::new(overlay),
            inherits_base_catalog: inherits,
            base_generation: base.generation,
            snapshot: Some(snap),
        };
        let prev = lock(&self.scopes).insert(key, entry);
        self.invalidate_bindings();
        drop((g, prev));
        self.notify_publish_observers();
        Ok(out)
    }
    pub fn effective_manifest(&self) -> RuntimeEffectiveManifest {
        let a = self.active();
        let mut sources = BTreeMap::new();
        for (id, s) in &a.sources {
            let mut exports: Vec<_> = s.exports.iter().map(|e| e.canonical_name.clone()).collect();
            if let Some(nt) = s.owner.native_tools() {
                exports.extend(nt.canonical_tools().into_iter().map(|(n, _)| n));
            }
            sources.insert(
                id.clone(),
                RuntimeSourceManifest {
                    id: id.clone(),
                    declaration_digest: s.declaration_digest,
                    exports,
                    skills: s.skills.iter().map(|k| k.stable_id.clone()).collect(),
                    skill_entries: s.skills.iter().map(|k| k.entry.clone()).collect(),
                    resources: Arc::clone(&s.resources),
                },
            );
        }
        RuntimeEffectiveManifest {
            generation: a.generation,
            sources,
        }
    }
    pub fn native_driver(&self, qualified: &str) -> Option<Arc<dyn NativeDriver>> {
        let ((bundle, name), a) = (qualified.split_once(':')?, self.active());
        let owner = &a.sources.get(&RuntimeSourceId::bundle(bundle))?.owner;
        let d = Arc::clone(owner.drivers().iter().find(|d| d.name() == name)?);
        struct Bound {
            d: Arc<dyn NativeDriver>,
            _o: Arc<dyn RuntimeSourceOwner>,
        }
        impl NativeDriver for Bound {
            fn name(&self) -> &str {
                self.d.name()
            }
            fn run<'a>(
                &'a self,
                r: DriverRequest,
                c: tokio_util::sync::CancellationToken,
            ) -> BoxFuture<'a, Result<DriverReport, HostError>> {
                Box::pin(async move { self.d.run(r, c).await })
            }
            fn run_binary(
                &self,
                request: BinaryDriverRequest,
                cancel: tokio_util::sync::CancellationToken,
            ) -> BoxFuture<'_, Result<BinaryDriverReport, HostError>> {
                self.d.run_binary(request, cancel)
            }
        }
        Some(Arc::new(Bound {
            d,
            _o: Arc::clone(owner),
        }))
    }
    fn publish_candidate(
        &self,
        last_gen: &mut ConfigGeneration,
        cur: &RuntimeSnapshot,
        cand: RuntimeCandidate,
        retired: &mut Vec<Arc<RuntimeSnapshot>>,
        before_pub: impl FnOnce() -> RefRes<()>,
    ) -> RefRes<Arc<RuntimeSnapshot>> {
        let next = last_gen.checked_next().ok_or(RRE::GenerationExhausted)?;
        let mut snap = cand.into_snapshot(next, cur.base_tools.clone())?;
        let ghooks: Vec<_> = snap
            .sources
            .values()
            .filter(|s| s.id.kind == RuntimeSourceKind::Plugin)
            .flat_map(|s| s.hooks.iter().cloned())
            .collect();
        snap.global_plugin_hooks = (!ghooks.is_empty()).then(|| Arc::new(HookChain::new(ghooks)));
        let snap = Arc::new(snap);
        {
            self.publisher.validate(&snap)?;
            before_pub()?;
            *last_gen = next;
            self.publisher.publish(Arc::clone(&snap));
            self.plugin_hook_generation
                .store(snap.generation.get(), Ordering::Release);
        }
        self.remember_owners(snap.sources.values());
        retired.extend(
            lock(&self.scopes)
                .values_mut()
                .filter_map(|e| e.snapshot.take()),
        );
        self.invalidate_bindings();
        self.notify_publish_observers();
        Ok(snap)
    }
    pub fn bundles_outdated(&self, key: &ScopeKey, pin: &BundleSelection) -> bool {
        let (_p, scopes) = (lock(&self.publication), lock(&self.scopes));
        if let Some(e) = scopes.get(key).filter(|e| !e.inherits_base_catalog) {
            !pin.matches(
                e.overlay.catalog.bundles(),
                |id| {
                    e.overlay
                        .bundle_sources
                        .iter()
                        .find(|s| s.id.configured_id == id)
                },
                false,
            )
        } else {
            let base = self.active();
            !pin.matches(
                base.catalog.bundles(),
                |id| base.sources.get(&RuntimeSourceId::bundle(id)),
                false,
            )
        }
    }
    pub fn bind_bundle_selection(
        &self,
        mut b: TurnBinding,
        sel: &BundleSelection,
        sl: bool,
    ) -> RefRes<TurnBinding> {
        let cur = &b.snapshot;
        let src = |id: &str| b.snapshot.sources.get(&RuntimeSourceId::bundle(id));
        let keep = |id: &str| sl && src(id).is_some_and(RuntimeSource::is_stateful);
        let unchanged = sel.matches(cur.catalog.bundles(), src, sl)
            && sel.0.iter().all(|(id, e)| {
                e.allowed_in(&b)
                    && (keep(id)
                        || e.1.as_ref().is_none_or(|r| {
                            src(id).is_some_and(|n| Arc::ptr_eq(&r.owner, &n.owner))
                        }))
            });
        if unchanged {
            return Ok(b);
        }
        let chosen: BTreeMap<&str, &SelectedBundle> = sel
            .0
            .iter()
            .filter(|(id, e)| !keep(id) && e.allowed_in(&b))
            .map(|(id, e)| (id.as_str(), e))
            .collect();
        let (mut entries, mut seen) = (Vec::new(), BTreeSet::new());
        for entry in cur.catalog.bundles().entries() {
            let id = &entry.bundle().identity().id;
            if keep(id) {
                entries.push(entry);
            } else if let Some((id, ret)) = chosen.get_key_value(id.as_str()) {
                let pick = if ret.matches(src(id), entry.bundle().digest()) {
                    entry
                } else {
                    ret.0.clone().restrict_trust(&entry)
                };
                entries.push(pick);
                seen.insert(*id);
            }
        }
        entries.extend(
            chosen
                .iter()
                .filter(|(id, _)| !seen.contains(*id))
                .map(|(_, e)| e.0.clone()),
        );
        let cat = BundleCatalog::from_entries(entries)
            .and_then(|c| AgentCatalog::new(Arc::new(c)))
            .map_err(|e| inv(format!("selected session bundles: {e}")))?;
        let mut cand = RuntimeCandidate::from_snapshot(cur);
        cand.replace_catalog(Arc::new(cat));
        let rem: BTreeSet<_> = cur
            .sources
            .keys()
            .filter(|id| id.kind == RuntimeSourceKind::Bundle && !keep(&id.configured_id))
            .cloned()
            .collect();
        cand.remove_sources(&rem);
        cand.upsert_sources(chosen.values().filter_map(|e| e.1.clone()).collect())?;
        let generation = next_gen(&mut lock(&self.publication))?;
        compose_binding(&mut b, cand, generation)?;
        Ok(b)
    }
    pub fn global_plugin_chain(&self) -> Option<Arc<HookChain>> {
        #[cfg(test)]
        crate::hooks::publish_counts::PLUGIN_LOCKS.with(|n| n.set(n.get() + 1));
        self.active().global_plugin_hooks.clone()
    }
}

impl AgentToolPlane {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::InternalPublic => "internal-public",
        }
    }
}
impl AgentResourcePolicy {
    getters! {
        pub selected_bundle_tool_ids -> &[String] : selected_bundle_tool_ids;
        pub selected_bundle_skill_ids -> &[String] : selected_bundle_skill_ids;
        pub canonical_hook_ids -> &[String] : canonical_hook_ids;
    }
    getters!(deref pub bundle_id -> Option<&str> : bundle_id;);
    fn namespace(&self) -> &str {
        self.resource_view
            .namespace
            .as_deref()
            .or(self.bundle_id.as_deref())
            .unwrap_or("harness")
    }
    fn scope_label(&self) -> &str {
        self.bundle_id.as_deref().unwrap_or("builtin")
    }
    /// Refuse this agent the tools its spawning sessions were refused. An
    /// empty set leaves the policy as it is.
    #[must_use]
    pub fn with_inherited_denials(mut self, denials: BTreeSet<String>) -> Self {
        if !denials.is_empty() {
            match &mut self.inherited_denials {
                Some(existing) => Arc::make_mut(existing).extend(denials),
                None => self.inherited_denials = Some(Arc::new(denials)),
            }
        }
        self
    }
    pub fn has_inherited_denials(&self) -> bool {
        self.inherited_denials.is_some()
    }
    /// Enforce an explicit static [`EffectClass`] ceiling for shadowed tools.
    #[must_use]
    pub fn with_effect_ceiling(mut self, ceiling: EffectClass) -> Self {
        self.effect_ceiling = Some(ceiling);
        self
    }
    /// Return the explicit [`EffectClass`] ceiling, if configured.
    #[must_use]
    pub const fn effect_ceiling(&self) -> Option<EffectClass> {
        self.effect_ceiling
    }
}
#[derive(Default)]
pub struct BundleSelection(BTreeMap<String, SelectedBundle>);
struct SelectedBundle(BundleCatalogEntry, Option<RuntimeSource>, Option<PathBuf>);
impl SelectedBundle {
    fn matches(&self, src: Option<&RuntimeSource>, digest: &str) -> bool {
        match (&self.1, src) {
            (Some(a), Some(b)) => a.declaration_digest == b.declaration_digest,
            (None, None) => self.0.bundle().digest() == digest,
            _ => false,
        }
    }
    fn allowed_in(&self, b: &TurnBinding) -> bool {
        self.2.as_ref().is_none_or(|d| b.allows_bundle_dir(d))
    }
}
impl BundleSelection {
    pub fn retains_hook(&self, hook: &Arc<dyn NativeHook>) -> bool {
        self.0
            .values()
            .filter_map(|b| b.1.as_ref())
            .any(|s| s.hooks.iter().any(|e| Arc::ptr_eq(e.hook(), hook)))
    }
    fn matches<'a>(
        &self,
        cat: &BundleCatalog,
        src: impl Fn(&str) -> Option<&'a RuntimeSource>,
        sl: bool,
    ) -> bool {
        let mut rem = self.0.len();
        for b in cat.bundles() {
            let (id, s) = (&b.identity().id, src(&b.identity().id));
            if sl && s.is_some_and(RuntimeSource::is_stateful) {
                rem -= usize::from(self.0.contains_key(id));
                continue;
            }
            if !self.0.get(id).is_some_and(|e| e.matches(s, b.digest())) {
                return false;
            }
            rem -= 1;
        }
        rem == 0
    }
}

impl TurnBinding {
    fn allows_bundle_dir(&self, dir: &Path) -> bool {
        self.scope()
            .project_roots()
            .iter()
            .any(|root| dir.starts_with(root))
            && self
                .trusted_skill_roots()
                .is_none_or(|roots| roots.iter().any(|root| dir.starts_with(root)))
    }

    pub fn drivers_named<'a>(
        &'a self,
        name: &'a str,
    ) -> impl Iterator<Item = (&'a str, &'a dyn NativeDriver)> {
        self.snapshot
            .sources
            .iter()
            .filter_map(move |(id, source)| {
                let driver = source.owner.drivers().iter().find(|d| d.name() == name)?;
                Some((id.configured_id.as_str(), driver.as_ref()))
            })
    }

    getters! {
        pub rewriters -> &[Arc<dyn Rewriter>] : snapshot.rewriters;
        pub post_write -> &PostWritePlane : snapshot.post_write;
        pub uri_plane -> &UriSchemaPlane : snapshot.uri_plane;
        pub workdir -> &Path : place.workdir;
        pub scope -> &CatalogScope : place.scope;
        pub agent_catalog -> &AgentCatalog : snapshot.catalog;
        pub mount_table -> &BusMountTable : snapshot.mount_table;
        pub masks -> &SMap : snapshot.masks;
        pub schemes -> &BTreeMap<String, SchemeBinding> : snapshot.schemes;
        pub tools -> &ToolRegistrySnapshot : snapshot.tools;
    }
    getters!(val
        pub binding_revision -> u64 : place.binding_revision;
        pub generation -> ConfigGeneration : snapshot.generation;
    );
    getters!(deref pub trusted_skill_roots -> Option<&[PathBuf]> : place.trusted_skill_roots;);
    #[allow(dead_code)]
    pub(crate) fn snapshot_arc(&self) -> Arc<RuntimeSnapshot> {
        Arc::clone(&self.snapshot)
    }
    pub fn project_bundle_dirs(&self) -> &BTreeMap<String, PathBuf> {
        static EMPTY: BTreeMap<String, PathBuf> = BTreeMap::new();
        self.place.bundles.as_ref().map_or(&EMPTY, |b| &b.dirs)
    }
    pub fn with_workdir(&self, workdir: PathBuf) -> Self {
        if self.place.workdir == workdir {
            return self.clone();
        }
        Self {
            snapshot: Arc::clone(&self.snapshot),
            agent_model_preferences: Arc::clone(&self.agent_model_preferences),
            agent_model_configuration: Arc::clone(&self.agent_model_configuration),
            session_agent_models: self.session_agent_models.clone(),
            place: Arc::new(Place {
                binding_revision: self.place.binding_revision,
                workdir,
                permission: self.place.permission.clone(),
                trusted_skill_roots: self.place.trusted_skill_roots.clone(),
                scope: self.place.scope.clone(),
                bundles: self.place.bundles.clone(),
                known_bundle_tools: Arc::clone(&self.place.known_bundle_tools),
                full_plane_grants: Arc::clone(&self.place.full_plane_grants),
                selections: Mutex::default(),
                scope_pin: self.place.scope_pin.clone(),
                skills_suppressed: self.place.skills_suppressed,
            }),
        }
    }
    pub fn scope_pin(&self) -> Option<ScopePin> {
        self.place.scope_pin.clone()
    }
    pub fn scoped_permission(&self) -> Option<&PermissionPlane> {
        self.place.permission.as_ref()
    }
    pub fn agent_model_preference(&self, id: &str) -> Option<&ModelRef> {
        self.agent_model_preferences.get(id)
    }
    pub fn session_agent_model(&self, id: &str) -> Option<&ModelRef> {
        self.session_agent_models.as_ref()?.get(id)
    }
    pub fn bundle_catalog(&self) -> &BundleCatalog {
        self.snapshot.catalog.bundles()
    }
    pub fn scheme_chain(&self, sc: &str) -> Vec<(String, String)> {
        snap_scheme_chain(&self.snapshot, sc)
    }
    pub fn tool_schemas(&self) -> Vec<ToolSchema> {
        self.snapshot.tools.schemas()
    }
    pub fn resolve_tool(&self, n: &str) -> Option<ResolvedTool> {
        self.snapshot.tools.resolve(n)
    }
    pub fn bundle_apis(&self, bid: &str) -> Option<SourceApis> {
        snap_bundle_apis(&self.snapshot, bid)
    }
    pub fn published_bundle_apis(&self) -> Vec<PublishedBundleApis> {
        snap_published_apis(&self.snapshot)
    }
    pub fn published_permission_modes(&self) -> Vec<PublishedPermissionMode> {
        snap_permission_modes(&self.snapshot)
    }
    pub fn bundle_hooks(&self, bid: &str) -> Option<HookEntry> {
        self.bundle_hook_entries(bid).first().cloned()
    }
    pub fn with_session_agent_models(mut self, m: BTreeMap<String, ModelRef>) -> Self {
        self.session_agent_models = (!m.is_empty()).then(|| Arc::new(m));
        self
    }
    pub fn with_agent_model_configuration(mut self, c: AgentModelConfiguration) -> Self {
        self.agent_model_configuration = Arc::new(c);
        self
    }
    pub fn bundle_commands(&self) -> Vec<BundleCommandTemplate> {
        self.snapshot
            .sources
            .values()
            .flat_map(|s| s.commands.iter().cloned())
            .collect()
    }
    pub fn resolve_agent(&self, id: &str) -> Option<AgentDefinition<'_>> {
        self.snapshot
            .catalog
            .resolve(id)
            .map(|d| self.overlay_model(d))
    }
    pub fn resolve_spawn(&self, c: &str, r: &str) -> BRes<AgentDefinition<'_>> {
        Ok(self.overlay_model(self.snapshot.catalog.resolve_spawn(c, r)?))
    }
    pub fn resolve_agent_run(&self, c: &str, r: &str) -> BRes<AgentDefinition<'_>> {
        Ok(self.overlay_model(self.snapshot.catalog.resolve_agent_run(c, r)?))
    }
    pub fn spawnable_agents(&self, c: &str) -> BRes<Vec<AgentDefinition<'_>>> {
        Ok(self
            .snapshot
            .catalog
            .spawnable(c)?
            .into_iter()
            .map(|d| self.overlay_model(d))
            .collect())
    }
    pub fn skills(&self) -> &[SkillCatalogEntry] {
        if self.place.skills_suppressed {
            return &[];
        }
        self.snapshot
            .skills
            .get(&self.place.workdir)
            .map_or(&[], |s| s.as_slice())
    }
    pub fn bundle_hooks_for_agent(&self, id: &str) -> Vec<HookEntry> {
        self.bound_hooks_for_agent(id)
            .into_iter()
            .map(|h| h.dispatcher)
            .collect()
    }
    pub fn compile_agent_resources(
        &self,
        p: &AgentResourcePolicy,
    ) -> BRes<Arc<CompiledResourceView>> {
        self.compile_agent_resources_with_sidecar_tools(p, &[])
    }
    pub fn native_hooks(&self) -> impl Iterator<Item = &HookEntry> {
        self.snapshot
            .sources
            .values()
            .flat_map(|s| s.native_hooks.iter())
    }
    pub fn global_plugin_hooks(&self) -> Vec<HookEntry> {
        self.snapshot
            .sources
            .values()
            .filter(|s| s.id.kind == RuntimeSourceKind::Plugin && !s.project_plugin)
            .flat_map(|s| s.hooks.iter().cloned())
            .collect()
    }
    pub fn bundle_skill_content(&self, bid: &str, local: &str) -> Option<&str> {
        let b = self
            .bundle_catalog()
            .bundles()
            .iter()
            .find(|b| b.identity().id == bid)?;
        b.skills()
            .iter()
            .find(|s| s.local_id == local)
            .map(|s| s.content.as_str())
    }
    pub fn sidecar_hook_view(
        &self,
        id: &str,
        hook: Arc<dyn NativeHook>,
    ) -> BRes<Option<HookEntry>> {
        let p = self.agent_resource_policy(id)?;
        Ok((!p.canonical_hook_ids.is_empty())
            .then(|| HookEntry::scoped(hook, &p.canonical_hook_ids).with_live_events()))
    }
    pub fn agent_model_file_origin(&self, id: &str) -> Option<AgentOrigin<'_>> {
        let d = self.snapshot.catalog.resolve(id)?;
        Some(
            if self
                .agent_model_configuration
                .builtin
                .contains_key(d.stable_id)
            {
                AgentOrigin::Builtin
            } else {
                d.origin
            },
        )
    }
    pub fn project_agent_effort(&self, id: &str) -> Option<Option<ReasoningEffort>> {
        let def = self.agent_catalog().resolve(id)?;
        let bid = def.origin.bundle_id()?;
        let bundles = self.place.bundles.as_ref()?;
        bundles
            .dirs
            .contains_key(bid)
            .then(|| bundles.efforts.get(bid).and_then(|m| m.get(id)).copied())
    }
    fn is_native_bundle(&self, bid: &str) -> bool {
        self.bundle_catalog().bundles().iter().any(|b| {
            b.identity().id == bid
                && b.runtime()
                    .is_some_and(|r| r.kind == PreparedRuntimeKind::Native)
        })
    }
    fn is_agentless_bundle(&self, bid: &str) -> bool {
        self.snapshot.directory.agentless(bid)
    }
    fn installed_stateful_hooks(&self) -> impl Iterator<Item = &HookEntry> {
        let pdirs = self.project_bundle_dirs();
        self.snapshot
            .sources
            .values()
            .filter(|s| s.stateful && !pdirs.contains_key(&s.id.configured_id))
            .flat_map(|s| s.native_hooks.iter())
    }
    pub fn stateful_native_hook_chain(&self) -> Option<Arc<HookChain>> {
        if self.project_bundle_dirs().is_empty() {
            return self.snapshot.stateful_hooks.clone();
        }
        let hs: Vec<_> = self.installed_stateful_hooks().cloned().collect();
        (!hs.is_empty()).then(|| Arc::new(HookChain::new(hs)))
    }
    pub fn configured_agent_model(&self, id: &str) -> Option<&ModelRef> {
        let (def, cfg) = (
            self.snapshot.catalog.resolve(id)?,
            &self.agent_model_configuration,
        );
        match self.agent_model_file_origin(id)? {
            AgentOrigin::Builtin => cfg.builtin.get(def.stable_id),
            AgentOrigin::Bundle { bundle_id } => cfg.bundles.get(bundle_id)?.get(def.stable_id),
        }
    }
    pub fn bundle_hook_entries(&self, bid: &str) -> &[HookEntry] {
        self.snapshot.directory.hooks(bid)
    }
    pub fn scope_hooks_for_agent(&self, agent: &str) -> Vec<BoundAgentHook> {
        let excluded: HashSet<_> = self
            .global_plugin_hooks()
            .iter()
            .chain(self.installed_stateful_hooks())
            .map(HookEntry::identity)
            .collect();
        let mut out = self.bound_hooks_for_agent(agent);
        out.retain(|h| !excluded.contains(&Arc::as_ptr(&h.source).cast::<()>()));
        out
    }
    pub fn has_selected_bundle_sidecar_capability(&self, sid: &str) -> BRes<bool> {
        let p = self.agent_resource_policy(sid)?;
        Ok(p.bundle_id.as_deref().is_some_and(|id| {
            !self.is_native_bundle(id)
                && self.bundle_hook_entries(id).is_empty()
                && (!p.selected_bundle_tool_ids.is_empty() || !p.canonical_hook_ids.is_empty())
        }))
    }
    fn overlay_model<'a>(&self, d: AgentDefinition<'a>) -> AgentDefinition<'a> {
        let Some(m) = self
            .session_agent_model(d.stable_id)
            .or_else(|| self.configured_agent_model(d.stable_id))
        else {
            return d;
        };
        let mut p = d.model_policy.into_owned();
        p.model = Some(m.as_str().into());
        AgentDefinition {
            model_policy: std::borrow::Cow::Owned(p),
            ..d
        }
    }
    pub fn permission_mode_hooks(&self, bid: &str, mode: &str) -> Option<Arc<HookChain>> {
        let src = self.snapshot.sources.get(&RuntimeSourceId::bundle(bid))?;
        if !src.permission_modes.iter().any(|m| m.id == mode) {
            return None;
        }
        let hs = if src.native_hooks.is_empty() {
            src.hooks.to_vec()
        } else {
            let p = [format!("{bid}/hook/permission.approve")];
            src.native_hooks
                .iter()
                .cloned()
                .map(|e| e.restrict(&p))
                .collect()
        };
        (!hs.is_empty()).then(|| Arc::new(HookChain::new(hs)))
    }
    pub fn bundle_selection(&self, stateless: bool) -> BundleSelection {
        let mut map = BTreeMap::new();
        for entry in self.bundle_catalog().entries() {
            let id = entry.bundle().identity().id.clone();
            let src = self.snapshot.sources.get(&RuntimeSourceId::bundle(&id));
            if stateless && src.is_some_and(RuntimeSource::is_stateful) {
                continue;
            }
            map.insert(
                id.clone(),
                SelectedBundle(
                    entry,
                    src.cloned(),
                    self.project_bundle_dirs().get(&id).cloned(),
                ),
            );
        }
        BundleSelection(map)
    }
    pub fn sidecar_source_identity(&self, agent: &str) -> Option<(String, BundleSourceIdentity)> {
        let def = self.resolve_agent(agent)?;
        let id = def.origin.bundle_id()?;
        let ident = match self.snapshot.sources.get(&RuntimeSourceId::bundle(id)) {
            Some(s) => BundleSourceIdentity::Runtime(s.declaration_digest),
            None => {
                let b = self
                    .bundle_catalog()
                    .bundles()
                    .iter()
                    .find(|b| b.identity().id == id)?;
                BundleSourceIdentity::Prepared(b.digest().to_owned())
            }
        };
        Some((id.to_owned(), ident))
    }
    fn scheme_dispatch(&self, tools: &BTreeMap<String, ResolvedTool>) -> Option<SchemeDispatch> {
        let handlers: BTreeMap<_, _> = self
            .snapshot
            .schemes
            .iter()
            .filter_map(|(scheme, b)| {
                let r = tools
                    .values()
                    .find(|r| r.tool.name() == b.canonical_tool())?;
                let handler = SchemeHandler::new(b.clone(), Arc::clone(&r.tool));
                Some((scheme.clone(), handler))
            })
            .collect();
        (!handlers.is_empty()).then(|| SchemeDispatch::new(handlers))
    }
    pub(crate) fn bound_hooks_for_agent(&self, id: &str) -> Vec<BoundAgentHook> {
        let Some(agent) = self.resolve_agent(id) else {
            return Vec::new();
        };
        let owner = agent.origin.bundle_id();
        let sources = self.snapshot.sources.values();
        let plugins = |project| {
            sources.clone().filter(move |s| {
                s.id.kind == RuntimeSourceKind::Plugin && s.project_plugin == project
            })
        };
        let global: HashSet<_> = plugins(false)
            .flat_map(|s| s.hooks.iter().map(HookEntry::identity))
            .collect();
        let bundles = sources.clone().filter(|s| {
            s.id.kind == RuntimeSourceKind::Bundle
                && owner != Some(s.id.configured_id())
                && self.is_agentless_bundle(s.id.configured_id())
        });
        let ph = plugins(false)
            .chain(bundles)
            .chain(plugins(true))
            .flat_map(|s| s.hooks.iter().cloned());
        let mut hooks: Vec<_> = self
            .native_hooks()
            .cloned()
            .chain(ph)
            .map(|e| {
                let source = Arc::clone(e.hook());
                let dispatcher = if global.contains(&e.identity()) {
                    e.without_events()
                } else {
                    e
                };
                BoundAgentHook {
                    dispatcher,
                    source,
                    hook_ids: None,
                }
            })
            .collect();
        if let Some(bid) = owner
            && let Ok(p) = self.agent_resource_policy(id)
            && !p.canonical_hook_ids.is_empty()
            && let Some(src) = self.snapshot.sources.get(&RuntimeSourceId::bundle(bid))
        {
            for e in src.hooks.iter() {
                let ids = Arc::clone(&p.canonical_hook_ids);
                hooks.push(BoundAgentHook {
                    source: Arc::clone(e.hook()),
                    dispatcher: e.clone().restrict(&ids),
                    hook_ids: Some(ids),
                });
            }
        }
        hooks
    }
    pub fn agent_resource_policy(&self, sid: &str) -> BRes<AgentResourcePolicy> {
        let mut cache = lock(&self.place.selections);
        if let Some(s) = cache.get(sid) {
            return Ok(s.0.clone());
        }
        let (def, bc) = (self.snapshot.catalog.require(sid)?, self.bundle_catalog());
        let bundle_id = def.origin.bundle_id().map(str::to_string);
        let (plane, view, hooks, adv) = match bundle_id.as_deref() {
            None => (
                AgentToolPlane::Full,
                ResourceView::default(),
                Vec::new(),
                Vec::new(),
            ),
            Some(id) => {
                let (bid, a) = bc
                    .resolve_agent_entry(sid)
                    .ok_or_else(|| BE::UnknownAgentId {
                        agent_id: format!("{id}/{sid}"),
                    })?;
                // The user names an installed bundle. A checkout must not claim its id.
                let granted = self.place.full_plane_grants.contains(bid)
                    && !self.project_bundle_dirs().contains_key(bid);
                let plane = if granted || bc.grants_full_tool_plane(bid) {
                    AgentToolPlane::Full
                } else {
                    AgentToolPlane::InternalPublic
                };
                (
                    plane,
                    a.resource_view.clone(),
                    a.hook_refs.clone(),
                    a.advertise.clone(),
                )
            }
        };
        let mut policy = AgentResourcePolicy {
            agent_id: sid.into(),
            bundle_id,
            plane,
            resource_view: Arc::new(view),
            advertise: adv.into_iter().collect(),
            spawn_rights: self
                .snapshot
                .catalog
                .spawnable(sid)
                .is_ok_and(|a| !a.is_empty()),
            selected_bundle_tool_ids: Arc::default(),
            selected_bundle_skill_ids: Arc::default(),
            canonical_hook_ids: Arc::from(hooks),
            inherited_denials: None,
            effect_ceiling: None,
        };
        let (by_kind, ids) = self.select_resources(&policy)?;
        let loc = |k: usize| {
            Arc::new(
                ids[k]
                    .iter()
                    .filter(|id| by_kind[k].get(*id).is_some_and(|c| c.local))
                    .cloned()
                    .collect(),
            )
        };
        (
            policy.selected_bundle_tool_ids,
            policy.selected_bundle_skill_ids,
        ) = (loc(0), loc(1));
        cache.insert(sid.into(), Arc::new((policy.clone(), by_kind, ids)));
        Ok(policy)
    }
    pub fn compile_agent_resources_with_sidecar_tools(
        &self,
        policy: &AgentResourcePolicy,
        sidecar_tools: &[ResolvedTool],
    ) -> BRes<Arc<CompiledResourceView>> {
        let (bid, ns, mut sidecars) = (policy.scope_label(), policy.namespace(), BTreeMap::new());
        for r in sidecar_tools {
            let n = r.tool.name().to_string();
            if sidecars.insert(n.clone(), r.clone()).is_some() {
                return Err(coll(bid, n));
            }
        }
        let cached = lock(&self.place.selections)
            .get(&policy.agent_id)
            .filter(|s| Arc::ptr_eq(&s.0.resource_view, &policy.resource_view))
            .cloned();
        let fresh;
        let (by_kind, ids) = match cached.as_deref() {
            Some(s) => (&s.1, &s.2),
            None => {
                fresh = self.select_resources(policy)?;
                (&fresh.0, &fresh.1)
            }
        };
        // 1. The agent's own view, as if nothing were inherited: every error
        // of its own manifest surfaces here, whoever spawned it.
        let mut valias: [AliasMap; 3] = Default::default();
        for (alias, target) in &policy.resource_view.aliases {
            let (k, canon) = resolve_ref(policy, target, by_kind)?;
            if !ids[k].contains(&canon) {
                return Err(unknown_ref(bid, KIND[k], target));
            }
            valias[k].insert(alias.clone(), (canon, ref_slot(target).to_owned()));
        }
        let (mut pm0, mut mtools) = assign_kind(bid, ns, 0, by_kind, &ids[0], &valias[0], Some(2))?;
        let (pm1, _) = assign_kind(bid, ns, 1, by_kind, &ids[1], &valias[1], None)?;
        let (mut pm2, mut mmcps) = assign_kind(bid, ns, 2, by_kind, &ids[2], &valias[2], Some(0))?;
        if let Some(dup) = pm0.keys().find(|n| pm2.contains_key(*n)) {
            return Err(coll(bid, dup.clone()));
        }
        // The name behind a public one, which decides who else may serve it.
        let slot = |k: usize, name: &str| match valias[k].get(name) {
            Some((_, slot)) => slot.clone(),
            None => ref_slot(name).to_owned(),
        };
        let mut skill_facade = ids[0].contains("harness:tool/skill");
        if !skill_facade
            && pm1
                .values()
                .any(|id| by_kind[1].get(id).is_some_and(|c| !c.local))
        {
            return Err(invalid(
                bid,
                "selected harness skills require the skill tool facade",
            ));
        }
        let (srcs, mut tools, mut undeniable, mut mcp_exp) = (
            &self.snapshot.sources,
            BTreeMap::new(),
            BTreeSet::new(),
            BTreeMap::new(),
        );
        for (k, pmap) in [(0, &pm0), (2, &pm2)] {
            for (pname, cid) in pmap {
                let c = by_kind[k]
                    .get(cid)
                    .ok_or_else(|| unknown_ref(bid, KIND[k], cid))?;
                match &c.kind {
                    CandKind::Local if k == 0 => {
                        let proc_t = self.bundle_local_tool(cid).map(|(_, mut r)| {
                            r.tool = Arc::new(NamedTool::new(cid.clone(), r.tool));
                            r
                        });
                        let resolved = sidecars.get(cid).cloned().or(proc_t).ok_or_else(|| {
                            BE::UnsupportedBundleFeature {
                                bundle_id: bid.into(),
                                feature: "resources.tools".into(),
                            }
                        })?;
                        tools.insert(pname.clone(), resolved);
                    }
                    CandKind::Local => {
                        let (o, srv) = cid
                            .strip_prefix("bundle:")
                            .and_then(|s| s.split_once("/mcp/"))
                            .ok_or_else(|| unknown_ref(bid, "mcp", cid))?;
                        let src = srcs.get(&RuntimeSourceId::bundle(o)).ok_or_else(|| {
                            BE::UnsupportedBundleFeature {
                                bundle_id: bid.into(),
                                feature: "resources.mcp".into(),
                            }
                        })?;
                        let (pfx, mut exp) = (format!("mcp/{srv}/"), BTreeSet::new());
                        for ex in src
                            .exports
                            .iter()
                            .filter(|e| e.permission == ToolPermission::Mcp)
                        {
                            let Some(local) = ex.declared_id.strip_prefix(&pfx) else {
                                continue;
                            };
                            let name = format!("{pname}__{local}");
                            if tools.contains_key(&name) {
                                return Err(coll(bid, name));
                            }
                            tools.insert(name.clone(), ex.resolved_tool());
                            exp.insert(name);
                        }
                        mcp_exp.insert(pname.clone(), exp);
                    }
                    CandKind::Tool(res, view) => {
                        if view.undeniable {
                            undeniable.insert(pname.clone());
                        }
                        tools.insert(pname.clone(), c.named(res, &slot(k, pname)));
                    }
                    CandKind::Mcp(res) => {
                        if tools.contains_key(pname) {
                            return Err(coll(bid, pname.clone()));
                        }
                        tools.insert(pname.clone(), c.named(res, &slot(k, pname)));
                    }
                    CandKind::Skill(_) => return Err(unknown_ref(bid, KIND[k], cid)),
                }
            }
        }
        for (srv, exp) in &mcp_exp {
            if mmcps.remove(srv) {
                for n in exp {
                    if !is_model_name(n) {
                        return Err(invalid(
                            bid,
                            format!("expanded MCP tool `{n}` needs a shorter alias"),
                        ));
                    }
                    mmcps.insert(n.clone());
                }
            }
        }
        let mut skills = Vec::new();
        for (pname, cid) in &pm1 {
            let Some(Cand {
                kind: CandKind::Skill(entry),
                ..
            }) = by_kind[1].get(cid)
            else {
                return Err(unknown_ref(bid, "skill", cid));
            };
            let mut e = entry.clone();
            e.name = pname.clone();
            skills.push(e);
        }
        // A view without file read gets a `read` that serves only the
        // registered URI schemes.
        let uri_read = |pm0: &SMap, tools: &BTreeMap<String, ResolvedTool>| match by_kind[0]
            .get("harness:tool/read")
        {
            Some(Cand {
                kind: CandKind::Tool(res, _),
                ..
            }) if !self.snapshot.uri_schemes.is_empty()
                && !pm0.values().any(|id| id == "harness:tool/read")
                && !tools.contains_key("read") =>
            {
                Some(res)
            }
            _ => None,
        };
        let own_uri_read = uri_read(&pm0, &tools).is_some();
        if let Some(n) = policy
            .advertise
            .iter()
            .find(|n| !tools.contains_key(*n) && !(own_uri_read && *n == "read"))
        {
            return Err(invalid(
                bid,
                format!(
                    "agent `{}` advertise: tool `{n}` not in view",
                    policy.agent_id
                ),
            ));
        }
        // 2. Take away what the sessions above refused, which cannot fail: a
        // tool matched by every key a spawner may have refused it under, with
        // all its public spellings; one shared name of a tool that has
        // others; an MCP server by its id, with the tools it expands to. The
        // advertise list stays: a name not in the view filters nothing.
        if let Some(denied) = policy.inherited_denials.as_deref() {
            // What is left of each candidate, if anything.
            let rest = |k: usize, id: &String, renamed: bool| {
                let c = &by_kind[k][id];
                if c.view().undeniable {
                    return Some(c.clone());
                }
                let shared = harness_name(id).map(|n| self.shared_names(n));
                let shared = shared.unwrap_or_default();
                let keys = match k {
                    0 => self.refusal_keys(id, c, true),
                    _ => vec![id.clone()],
                };
                let whole = |key: &String| denied.contains(key) && !shared.contains(key);
                if k == 0 && renamed || keys.iter().any(whole) {
                    return None;
                }
                if c.local {
                    return Some(c.clone());
                }
                self.without_names(&policy.resource_view, denied, id, c)
            };
            let mut refused = BTreeSet::new();
            for (k, pm, listed) in [(0, &mut pm0, &mut mtools), (2, &mut pm2, &mut mmcps)] {
                // The agent's own name for a tool also refuses it.
                let renamed: BTreeSet<_> = pm
                    .iter()
                    .filter(|(name, id)| {
                        denied.contains(*name)
                            && (by_kind[k][id.as_str()].local || valias[k].contains_key(*name))
                    })
                    .map(|(_, id)| id.clone())
                    .collect();
                let ids: BTreeSet<_> = pm.values().cloned().collect();
                for id in ids {
                    let Some(c) = rest(k, &id, renamed.contains(&id)) else {
                        pm.retain(|name, of| {
                            if *of != id {
                                return true;
                            }
                            for n in mcp_exp.remove(name).iter().flatten().chain([name]) {
                                tools.remove(n);
                                listed.remove(n);
                            }
                            false
                        });
                        refused.insert(id);
                        continue;
                    };
                    let (CandKind::Tool(res, _) | CandKind::Mcp(res)) = &c.kind else {
                        continue;
                    };
                    let had = &by_kind[k][&id];
                    let kept = c.names().chain(&c.aliases).count();
                    if kept == had.names().chain(&had.aliases).count() && c.short == had.short {
                        continue;
                    }
                    pm.retain(|name, of| {
                        let slot = slot(k, name);
                        if *of != id {
                            return true;
                        }
                        if denied.contains(&slot) {
                            tools.remove(name);
                            listed.remove(name);
                            return false;
                        }
                        tools.insert(name.clone(), c.named(res, &slot));
                        true
                    });
                    // Its own name replaces the last one.
                    let unlisted = !pm.iter().any(|(n, of)| *of == id && listed.contains(n));
                    if unlisted
                        && c.names().next().is_some()
                        && is_model_name(&c.short)
                        && !tools.contains_key(&c.short)
                    {
                        tools.insert(c.short.clone(), c.named(res, &c.short));
                        listed.insert(c.short.clone());
                        pm.insert(c.short.clone(), id);
                    }
                }
            }
            if refused.contains("harness:tool/skill") {
                skill_facade = false;
                skills.retain(|e| by_kind[1][&pm1[&e.name]].local);
            }
        }
        // 2b. Apply `EffectCeilingGuard` for read-only or restricted agents so
        // over-privileged shadowed tools fall back to compliant stack layers.
        let mut mount_diagnostics = Vec::new();
        let mut within_ceiling = BTreeMap::new();
        let implicit_readonly = policy.effect_ceiling.is_none()
            && (!policy.resource_view.allow.is_empty() || policy.inherited_denials.is_some())
            && !tools.is_empty()
            && tools.iter().all(|(name, res)| {
                self.snapshot
                    .base_tools
                    .resolve(name)
                    .map(|base| base.permission == ToolPermission::ReadOnly)
                    .unwrap_or(res.permission == ToolPermission::ReadOnly)
            });
        let effect_ceiling = policy
            .effect_ceiling
            .or_else(|| implicit_readonly.then_some(EffectClass::ReadOnly));
        if let Some(ceiling) = effect_ceiling {
            let tool_names: Vec<String> = tools.keys().cloned().collect();
            for name in tool_names {
                let Some(selection) = self.snapshot.mount_table.resolve_tool_with_ceiling(
                    &name,
                    &policy.agent_id,
                    ceiling,
                ) else {
                    continue;
                };
                if selection.diagnostics.is_empty() {
                    continue;
                }
                mount_diagnostics.extend(selection.diagnostics);
                let cid = pm0.get(&name).or_else(|| pm2.get(&name));
                match selection
                    .selected
                    .filter(|(_, node)| cid.is_none_or(|c| self.may_serve(policy, c, &name, node)))
                    .and_then(|(cursor, node)| Some((cursor, self.mount_layer_tool(&name, node)?)))
                {
                    Some((cursor, fallback)) => {
                        within_ceiling.insert(name.clone(), cursor);
                        tools.insert(name, fallback);
                    }
                    None => {
                        tools.remove(&name);
                        mtools.remove(&name);
                    }
                }
            }
        }
        // 3. What depends on the whole view follows from what is left.
        let mut schemas = Vec::new();
        for n in mtools.iter().chain(&mmcps) {
            let mut s = tools
                .get(n)
                .ok_or_else(|| unknown_ref(bid, "tool", n))?
                .tool
                .schema();
            s.name = ToolName::new(n.clone());
            schemas.push(s);
        }
        let schemes = self.scheme_dispatch(&tools);
        let wrap = |r: &mut ResolvedTool| {
            if let Some(d) = &schemes {
                r.tool = match r.tool.name() {
                    "read" => Arc::new(SchemeReadTool::new(Arc::clone(&r.tool), d.clone())),
                    "write" => Arc::new(SchemeWriteTool::new(Arc::clone(&r.tool), d.clone())),
                    _ => return,
                };
            }
        };
        tools.values_mut().for_each(wrap);
        let mut layers = BTreeMap::new();
        for (k, names) in [(0, &pm0), (2, &pm2)] {
            for (name, cid) in names {
                let Some(tool) = tools.get(name) else {
                    continue;
                };
                let cursor = within_ceiling.get(name).copied();
                let mut below =
                    self.tool_layers_below(policy, cid, &slot(k, name), cursor, effect_ceiling);
                if let Some((provider, rest)) = below.as_mut().filter(|(_, rest)| !rest.is_empty())
                {
                    rest.iter_mut().for_each(|layer| wrap(&mut layer.tool));
                    let top = ToolLayer {
                        provider: std::mem::take(provider),
                        tool: tool.clone(),
                    };
                    rest.insert(0, top);
                    layers.insert(name.clone(), std::mem::take(rest));
                }
            }
        }
        if let Some(res) = uri_read(&pm0, &tools) {
            let ur: Arc<dyn Tool> = Arc::new(UriReadTool(
                Arc::clone(&res.tool),
                Arc::clone(&self.snapshot.uri_schemes),
            ));
            schemas.push(ur.schema());
            let mut r = res.clone();
            r.tool = ur;
            tools.insert("read".into(), r);
        }
        Ok(Arc::new(CompiledResourceView {
            tools,
            schemas,
            advertise: policy.advertise.clone(),
            undeniable,
            skills: Arc::new(skills),
            skill_facade_selected: skill_facade,
            mount_diagnostics,
            effect_ceiling,
            layers,
        }))
    }
    /// The provider that serves the candidate `cid` under the name `slot`, and
    /// the layers below it that may replace it.
    fn tool_layers_below(
        &self,
        policy: &AgentResourcePolicy,
        cid: &str,
        slot: &str,
        cursor: Option<usize>,
        ceiling: Option<EffectClass>,
    ) -> Option<(String, Vec<ToolLayer>)> {
        let canonical = harness_name(cid)?;
        let stack = self
            .snapshot
            .mount_table
            .exclusive(&format!("hya.tool/{slot}"))?;
        let is_own = |node: &MountNode| node.canonical_name.as_deref() == Some(canonical);
        let cursor = cursor.or_else(|| {
            let mut layers = stack.candidates();
            layers.find(|(_, n)| is_own(n)).map(|(cursor, _)| cursor)
        })?;
        let below = stack
            .below(cursor)
            .map(|(_, node)| node)
            .filter(|node| self.may_serve(policy, cid, slot, node))
            .filter(|node| {
                let effect = node.effect_class.unwrap_or(EffectClass::ProcessExec);
                ceiling.is_none_or(|ceiling| effect_allowed(effect, ceiling))
            })
            .filter_map(|node| {
                Some(ToolLayer {
                    provider: node.provider_id.clone(),
                    tool: self.mount_layer_tool(slot, node)?,
                })
            })
            .collect();
        Some((stack.stack[cursor].provider_id.clone(), below))
    }
    /// The tool that one layer of `hya.tool/<slot_name>` runs.
    pub fn mount_layer_tool(&self, slot_name: &str, node: &MountNode) -> Option<ResolvedTool> {
        if node.provider_id == "builtin" {
            return self.snapshot.source_tools.resolve(slot_name);
        }
        let src = self.snapshot.provider(&node.provider_id)?;
        let mut resolved = src.mounted_tool(slot_name)?;
        if resolved.tool.name() != slot_name {
            resolved.tool = Arc::new(NamedTool::new(slot_name.to_owned(), resolved.tool));
        }
        Some(resolved)
    }
    /// The tools and MCP servers an agent spawned as `child` by this
    /// agent is refused: those withheld from the sessions that spawned this
    /// agent, those its `deny` names, and, unless its `can_spawn` names
    /// `child`, every other one it could have been given and was not.
    /// Naming an agent in `can_spawn` hands it the view of its own policy.
    /// Tools the harness injects for coordination are governed by spawn
    /// rights and count only when `deny` names them. Anything this agent
    /// could not have been offered at all, such as a tool private to the
    /// child's own bundle, never counts.
    ///
    /// The set holds keys that do not depend on this agent's plane: each
    /// tool's id and the harness id of the tool it runs, and the names that
    /// `deny` refuses. The child's compile refuses every tool of its own
    /// that matches a key, and every refused name of its other tools.
    pub fn withheld_tools(
        &self,
        policy: &AgentResourcePolicy,
        child: &str,
    ) -> BRes<BTreeSet<String>> {
        let cached = lock(&self.place.selections)
            .get(&policy.agent_id)
            .filter(|s| Arc::ptr_eq(&s.0.resource_view, &policy.resource_view))
            .cloned();
        let fresh;
        let (by_kind, ids) = match cached.as_deref() {
            Some(s) => (&s.1, &s.2),
            None => {
                fresh = self.select_resources(policy)?;
                (&fresh.0, &fresh.1)
            }
        };
        let mut withheld: BTreeSet<String> = policy
            .inherited_denials
            .as_deref()
            .cloned()
            .unwrap_or_default();
        // The selection accepted every `deny` entry, so one that does not
        // resolve names a bundle-declared harness tool outside this agent's
        // plane: withhold its name.
        let mut names = BTreeSet::new();
        for r in &policy.resource_view.deny {
            match resolve_ref(policy, r, by_kind) {
                Ok((1, _)) => {}
                Ok((0, id)) if by_kind[0][&id].local => {
                    withheld.extend(self.refusal_keys(&id, &by_kind[0][&id], true));
                }
                // An MCP server or tool that is named itself, by its id only.
                Ok((2, id)) if harness_name(&id).is_none_or(|n| n == ref_slot(r)) => {
                    let c = &by_kind[2][&id];
                    if !c.local {
                        let lost = c.names().chain(&c.aliases);
                        withheld.extend(lost.map(|n| format!("harness:tool/{n}")));
                    }
                    withheld.insert(id);
                }
                _ => names.extend(self.refused_names(r)),
            }
        }
        for (id, c) in [0, 2].into_iter().flat_map(|k| &by_kind[k]) {
            if self.refuses_tool(&names, id) {
                let itself = harness_name(id).is_some_and(|n| names.contains(n));
                let own = |k: &String| !c.names().chain(&c.aliases).any(|n| n == k);
                withheld.extend(self.refusal_keys(id, c, itself).into_iter().filter(own));
                // This agent has lost its names, whoever serves them below.
                let lost = c.names().chain(&c.aliases);
                withheld.extend(lost.map(|n| format!("harness:tool/{n}")));
            }
        }
        withheld.extend(names);
        if self
            .snapshot
            .catalog
            .names_in_can_spawn(&policy.agent_id, child)
        {
            return Ok(withheld);
        }
        // One executable can have several ids: leaving one out refuses
        // nothing when this agent holds the tool under another.
        let held: BTreeSet<String> = ids[0]
            .iter()
            .flat_map(|id| self.refusal_keys(id, &by_kind[0][id], false))
            .collect();
        for (id, c) in &by_kind[0] {
            if !ids[0].contains(id) && c.view().inject.is_none() {
                let keys = self.refusal_keys(id, c, false);
                if !keys.iter().any(|k| held.contains(k)) {
                    withheld.extend(keys);
                }
            }
        }
        // This agent has the tool, but not under every name that it serves.
        for (id, c) in [0, 2]
            .into_iter()
            .flat_map(|k| ids[k].iter().map(move |id| (id, &by_kind[k][id])))
        {
            let names = self.snapshot.masks.iter();
            let served = names.filter(|(_, tool)| harness_name(id) == Some(tool.as_str()));
            let lacks = |n: &&String| !c.names().chain(&c.aliases).any(|own| own == *n);
            withheld.extend(
                served
                    .map(|(name, _)| name)
                    .filter(lacks)
                    .map(|n| format!("harness:tool/{n}")),
            );
        }
        withheld.extend(
            by_kind[2]
                .keys()
                .filter(|id| !ids[2].contains(*id))
                .cloned(),
        );
        Ok(withheld)
    }
    /// The shared names that refusing `r` refuses. A builtin and its aliases
    /// are one tool, so that an install which takes over one of these names
    /// gives none of them back.
    fn refused_names(&self, r: &str) -> BTreeSet<String> {
        let (name, builtins) = (ref_slot(r), &self.snapshot.source_tools);
        let mut names = BTreeSet::from([name.to_owned()]);
        if let Some(builtin) = builtins.resolve(name) {
            names.extend(builtins.aliases_for_canonical(builtin.tool.name()));
            names.insert(builtin.tool.name().to_owned());
        }
        names
    }
    /// The names other than its own that a tool may serve, also those that
    /// another provider serves now.
    fn shared_names(&self, canonical: &str) -> BTreeSet<String> {
        let mounts = self.snapshot.mount_table.entries().iter();
        let mut names: BTreeSet<String> = mounts
            .filter_map(|(point, mount)| {
                let name = point.strip_prefix("hya.tool/")?;
                let mut layers = mount.exclusive()?.stack.iter();
                layers
                    .any(|n| n.canonical_name.as_deref() == Some(canonical))
                    .then(|| name.to_owned())
            })
            .collect();
        names.extend(self.snapshot.tools.aliases_for_canonical(canonical));
        names.remove(canonical);
        names
    }
    /// Whether refusing `names` refuses all of the shared tool `id`: its own
    /// name, or every other name it has.
    fn refuses_tool(&self, names: &BTreeSet<String>, id: &str) -> bool {
        harness_name(id).is_some_and(|canonical| {
            let shared = || self.shared_names(canonical);
            names.contains(canonical)
                || !names.is_empty() && !shared().is_empty() && shared().is_subset(names)
        })
    }
    /// The shared tool `c` without the names in `refused`, if the agent has it
    /// under another one. It goes by its own name if no shared name is left.
    fn without_names(
        &self,
        view: &ResourceView,
        refused: &BTreeSet<String>,
        id: &str,
        c: &Cand,
    ) -> Option<Cand> {
        let own = harness_name(id).filter(|_| !self.refuses_tool(refused, id))?;
        let mut c = c.clone();
        if !c.names().chain(&c.aliases).any(|n| refused.contains(n)) {
            return Some(c);
        }
        let shared = self.shared_names(own);
        let left = |r: &String| {
            let name = ref_slot(r);
            !refused.contains(name) && (name == own || shared.contains(name))
        };
        if !view.allow.is_empty() && !view.allow.iter().any(left) {
            return None;
        }
        let mut names: Vec<_> = c.names().cloned().collect();
        names.retain(|n| !refused.contains(n));
        c.short = names.pop().unwrap_or_else(|| own.to_owned());
        c.more = names;
        c.aliases.retain(|n| !refused.contains(n));
        Some(c)
    }
    /// Whether the layer `node` of `hya.tool/<slot>` may serve an agent that
    /// selected `cid`. Another provider may only if the agent chose the name and
    /// not a provider, and was not refused that provider.
    fn may_serve(
        &self,
        policy: &AgentResourcePolicy,
        cid: &str,
        slot: &str,
        node: &MountNode,
    ) -> bool {
        let (Some(own), Some(name)) = (harness_name(cid), node.canonical_name.as_deref()) else {
            return true;
        };
        if name == own {
            return true;
        }
        let view = &policy.resource_view;
        let by_name = own == slot || view.allow.is_empty();
        if !by_name && !view.allow.iter().any(|r| ref_slot(r) == slot) {
            return false;
        }
        // Only the full plane has tools that other sources export.
        let exported = node.provider_id != "builtin" && name != slot;
        if exported && policy.plane == AgentToolPlane::InternalPublic {
            return false;
        }
        let mut inherited = policy.inherited_denials.iter().flat_map(|keys| keys.iter());
        !view
            .deny
            .iter()
            .any(|r| self.refused_names(r).contains(name))
            && !inherited.any(|r| ref_slot(r) == name)
    }
    /// The keys a tool candidate is refused under: its id and the harness id
    /// of the tool it runs, which a bundle-local id shares with the harness
    /// id of the same tool, and with `names` every name it is selected by,
    /// including the local id its bundle declares.
    fn refusal_keys(&self, id: &str, c: &Cand, names: bool) -> Vec<String> {
        let canon = match c.kind {
            CandKind::Local => self.bundle_local_tool(id).map(|(n, _)| n),
            _ => id.strip_prefix("harness:tool/").map(str::to_owned),
        };
        let mut keys = vec![id.to_owned()];
        if names {
            keys.extend(c.names().cloned());
            keys.extend(c.aliases.iter().cloned());
            keys.extend(
                self.snapshot
                    .sources
                    .values()
                    .flat_map(|s| &s.exports)
                    .filter(|e| {
                        canon.as_deref() == Some(e.canonical_name.as_str())
                            && e.permission != ToolPermission::Mcp
                    })
                    .map(|e| e.declared_id.clone()),
            );
        }
        keys.extend(canon.map(|n| format!("harness:tool/{n}")));
        keys
    }
    /// The tool a bundle-local id `bundle:<owner>/tool/<local>` runs, with
    /// the name the harness registers it under.
    fn bundle_local_tool(&self, cid: &str) -> Option<(String, ResolvedTool)> {
        let (o, l) = cid.strip_prefix("bundle:")?.split_once("/tool/")?;
        let s = self.snapshot.sources.get(&RuntimeSourceId::bundle(o))?;
        match s
            .exports
            .iter()
            .find(|e| e.declared_id == l && e.permission != ToolPermission::Mcp)
        {
            Some(e) => Some((e.canonical_name.clone(), e.resolved_tool())),
            None => {
                let r = s.owner.native_tools()?.resolve(l)?;
                Some((r.tool.name().to_owned(), r))
            }
        }
    }
    fn select_resources(
        &self,
        policy: &AgentResourcePolicy,
    ) -> BRes<([CMap; 3], [BTreeSet<String>; 3])> {
        let (bundles, srcs, masks) = (
            self.bundle_catalog(),
            &self.snapshot.sources,
            &self.snapshot.masks,
        );
        let mut by_kind: [CMap; 3] = Default::default();
        if let Some(bid) = policy.bundle_id.as_deref() {
            let bres = |k| {
                bundles
                    .bundle_resources(bid, k)
                    .ok_or_else(|| unknown_ref(bid, "bundle namespace", bid))
            };
            if !self.is_native_bundle(bid) {
                for r in bres(ExportKind::Tool)? {
                    Cand::insert_local(&mut by_kind[0], r);
                }
            }
            for r in &policy.resource_view.allow {
                if r.starts_with("bundle:") && ref_kind(r) == Some(0) && !by_kind[0].contains_key(r)
                {
                    let (owner, res) = bundles.resolve_resource_entry(bid, ExportKind::Tool, r)?;
                    if owner != bid {
                        return Err(BE::ResourceNotInPlane {
                            bundle_id: bid.into(),
                            reference: r.clone(),
                            plane: policy.plane.as_str().into(),
                        });
                    }
                    Cand::insert_local(&mut by_kind[0], res);
                }
            }
            let sk_res = bres(ExportKind::Skill)?;
            if !sk_res.is_empty() {
                let src = srcs.get(&RuntimeSourceId::bundle(bid)).ok_or_else(|| {
                    invalid(bid, "prepared Skill contributions were not published")
                })?;
                let prep: BTreeMap<_, _> =
                    sk_res.iter().map(|r| (r.stable_id.as_str(), r)).collect();
                if prep.len() != src.skills.len() {
                    return Err(invalid(
                        bid,
                        "published Skill contributions do not match prepared resources",
                    ));
                }
                for sk in &src.skills {
                    let r = prep.get(sk.stable_id.as_str()).ok_or_else(|| {
                        invalid(
                            bid,
                            format!("published Skill `{}` not prepared", sk.stable_id),
                        )
                    })?;
                    if (r.local_id.as_str(), r.digest.as_str(), &r.aliases)
                        != (sk.local_id.as_str(), sk.digest.as_str(), &sk.aliases)
                    {
                        return Err(invalid(
                            bid,
                            format!(
                                "published Skill `{}` differs from prepared bytes",
                                sk.stable_id
                            ),
                        ));
                    }
                    Cand::insert(
                        &mut by_kind[1],
                        sk.local_id.clone(),
                        sk.stable_id.clone(),
                        sk.aliases.clone(),
                        true,
                        CandKind::Skill(sk.entry.clone()),
                    );
                }
            }
            for r in bres(ExportKind::Mcp)? {
                Cand::insert_local(&mut by_kind[2], r);
            }
        }
        let hsrc = |s: &RuntimeSource| {
            s.id.kind != RuntimeSourceKind::Bundle || self.is_agentless_bundle(&s.id.configured_id)
        };
        let snap = match policy.plane {
            AgentToolPlane::InternalPublic => &self.snapshot.basic_tools,
            AgentToolPlane::Full => &self.snapshot.tools,
        };
        // The shared names each tool serves. A builtin keeps its own name, and
        // its hidden aliases stay hidden.
        let hidden = |name: &str, tool: &str| {
            let builtin = self.snapshot.source_tools.resolve(name);
            builtin.is_some_and(|r| r.tool.name() == tool)
        };
        let mut winners: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for (name, tool) in masks.iter().filter(|(n, t)| !hidden(n, t)) {
            winners.entry(tool).or_default().push(name.clone());
        }
        let names = |canonical: &str| {
            let mut more = winners.get(canonical).cloned().unwrap_or_default();
            let short = more.pop().unwrap_or_else(|| canonical.to_owned());
            (short, more)
        };
        let mut excl = BTreeSet::new();
        for s in srcs.values() {
            let h = hsrc(s);
            for e in &s.exports {
                if e.permission == ToolPermission::Mcp || !h {
                    excl.insert(e.canonical_name.as_str());
                }
            }
        }
        let ents = snap.canonical_tools();
        let pool: BTreeSet<_> = ents.iter().map(|(n, _)| n.clone()).collect();
        for (name, res) in ents {
            if excl.contains(name.as_str()) {
                continue;
            }
            let server = masks.get(name.as_str());
            let masked = server.is_some_and(|w| w != &name && pool.contains(w));
            let (short, more) = names(&name);
            let mut aliases = snap.aliases_for_canonical(&name);
            aliases.extend(self.snapshot.source_tools.aliases_for_canonical(&name));
            aliases.retain(|a| {
                let server = masks.get(a);
                server.is_none_or(|tool| tool == &name || !pool.contains(tool))
            });
            aliases.sort_unstable();
            aliases.dedup();
            // It has nothing left to serve.
            if masked && short == name && aliases.is_empty() {
                continue;
            }
            let kind = CandKind::Tool(res, snap.view_flags(&name));
            let id = format!("harness:tool/{name}");
            Cand::insert(&mut by_kind[0], short, id.clone(), aliases, false, kind);
            by_kind[0]
                .entry(id)
                .and_modify(|c| (c.more, c.masked) = (more, masked));
        }
        if policy.plane == AgentToolPlane::Full {
            for e in self.skills() {
                Cand::insert(
                    &mut by_kind[1],
                    e.name.clone(),
                    format!("harness:skill/{}", e.name),
                    Vec::new(),
                    false,
                    CandKind::Skill(e.clone()),
                );
            }
            for s in srcs.values() {
                let al = s.id.kind == RuntimeSourceKind::Bundle
                    && self.is_agentless_bundle(&s.id.configured_id);
                if s.id.kind == RuntimeSourceKind::Plugin || al {
                    for sk in s
                        .skills
                        .iter()
                        .filter(|sk| al || !sk.stable_id.starts_with("bundle:"))
                    {
                        Cand::insert(
                            &mut by_kind[1],
                            sk.local_id.clone(),
                            sk.stable_id.clone(),
                            sk.aliases.clone(),
                            false,
                            CandKind::Skill(sk.entry.clone()),
                        );
                    }
                }
            }
            for ex in srcs
                .values()
                .filter(|s| hsrc(s))
                .flat_map(|s| &s.exports)
                .filter(|e| e.permission == ToolPermission::Mcp)
            {
                let free = |a: &&String| !masks.contains_key(a.as_str());
                let aliases = ex.aliases.iter().filter(free).cloned().collect();
                let (short, more) = names(&ex.canonical_name);
                let kind = CandKind::Mcp(ex.resolved_tool());
                let id = format!("harness:mcp/{}", ex.canonical_name);
                Cand::insert(&mut by_kind[2], short, id.clone(), aliases, false, kind);
                by_kind[2].entry(id).and_modify(|c| c.more = more);
            }
        }
        let (bid, view) = (policy.scope_label(), &policy.resource_view);
        // Harness skills that only `harness:skill/*` selects.
        let mut wildcard_harness_skills = BTreeSet::new();
        let mut sel: [BTreeSet<String>; 3] = if view.allow.is_empty() {
            std::array::from_fn(|k| by_kind[k].keys().cloned().collect())
        } else {
            let mut allow: [BTreeSet<String>; 3] = Default::default();
            let mut all_skills = false;
            for r in &view.allow {
                if r == ALL_SKILLS {
                    all_skills = true;
                    continue;
                }
                let (k, c) = match resolve_ref(policy, r, &by_kind) {
                    Ok(h) => h,
                    // No such tool here, for one because the bundle that
                    // provides it is not installed: there is nothing to
                    // allow. Unlike a `deny`, skipping it grants nothing.
                    Err(BE::UnknownResourceReference { .. }) if r.starts_with("harness:tool/") => {
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                allow[k].insert(c);
            }
            if all_skills {
                wildcard_harness_skills = by_kind[1]
                    .iter()
                    .filter(|(id, c)| !c.local && !allow[1].contains(*id))
                    .map(|(id, _)| id.clone())
                    .collect();
                allow[1].extend(by_kind[1].keys().cloned());
            }
            // Allowing a shared name does not allow the others of its tool.
            let allows = |name: &str| view.allow.iter().any(|r| ref_slot(r) == name);
            for k in [0, 2] {
                for (id, c) in &mut by_kind[k] {
                    if c.local || !allow[k].contains(id) || allows(ref_slot(id)) {
                        continue;
                    }
                    let mut more: Vec<_> = c.names().filter(|n| allows(n)).cloned().collect();
                    c.short = more.pop().unwrap_or_else(|| ref_slot(id).to_owned());
                    c.more = more;
                }
            }
            allow
        };
        let mut inj = Vec::new();
        for (id, c) in &by_kind[0] {
            let want = !sel[0].contains(id)
                && match c.view().inject {
                    Some(ToolViewInject::Always) => true,
                    Some(ToolViewInject::SpawnRights) => policy.spawn_rights,
                    None => false,
                };
            if !want || view.aliases.contains_key(c.short.as_str()) {
                continue;
            }
            let claimed = [0, 2].into_iter().any(|k| {
                sel[k].iter().filter_map(|x| by_kind[k].get(x)).any(|x| {
                    x.names().any(|n| n == &c.short) || x.aliases.iter().any(|a| a == &c.short)
                })
            });
            if !claimed {
                inj.push(id.clone());
            }
        }
        sel[0].extend(inj);
        // A denied name refuses that name of every tool that has it, and a
        // tool whose own name, or last name, it is.
        let mut refused = BTreeSet::new();
        for r in &view.deny {
            match resolve_ref(policy, r, &by_kind) {
                Ok((k, c)) if k == 1 || by_kind[k][&c].local => {
                    sel[k].remove(&c);
                    continue;
                }
                Ok((k, c)) if by_kind[k][&c].view().undeniable => {
                    return Err(undeniable(bid, r, &by_kind[k][&c]));
                }
                Ok(_) => {}
                Err(BE::UnknownResourceReference { .. })
                    if r.strip_prefix("harness:tool/").is_some_and(|n| {
                        self.place.known_bundle_tools.contains(n)
                            || bundles
                                .bundles()
                                .iter()
                                .any(|b| b.tools().iter().any(|t| t.local_id == n))
                            || [0, 2]
                                .into_iter()
                                .flat_map(|k| by_kind[k].keys())
                                .any(|id| {
                                    harness_name(id)
                                        .is_some_and(|c| self.shared_names(c).contains(n))
                                })
                    }) => {}
                Err(e) => return Err(e),
            }
            let names = self.refused_names(r);
            let kept = |(id, c): &(&String, &Cand)| {
                c.view().undeniable && harness_name(id).is_some_and(|n| names.contains(n))
            };
            if let Some((_, c)) = by_kind[0].iter().find(kept) {
                return Err(undeniable(bid, r, c));
            }
            refused.extend(names);
        }
        for k in [0, 2] {
            for (id, c) in &mut by_kind[k] {
                if c.view().undeniable || harness_name(id).is_none() {
                    continue;
                }
                match self.without_names(view, &refused, id, c) {
                    Some(rest) => *c = rest,
                    None => {
                        sel[k].remove(id);
                    }
                }
            }
        }
        // Harness skills are served by the skill tool. Without it the
        // wildcard selects only the agent's own skills.
        if !sel[0].contains("harness:tool/skill") {
            sel[1].retain(|id| !wildcard_harness_skills.contains(id));
        }
        if !policy.spawn_rights {
            sel[0].retain(|id| {
                by_kind[0]
                    .get(id)
                    .is_none_or(|c| c.view().inject != Some(ToolViewInject::SpawnRights))
            });
        }
        Ok((by_kind, sel))
    }
    pub fn semantic_fingerprint_v1(&self, permission: &PermissionPlane) -> Option<[u8; 32]> {
        let cat = self.snapshot.catalog.semantic_identity_v1()?;
        let perm = permission.semantic_identity_v1()?;
        let mut e = Enc::new(b"hya.core.runtime-semantic-fingerprint/v2");
        enc!(e; 1 => bytes(&cat), 2 => count(0));
        e.tag(3);
        e.tools(&self.snapshot.basic_tools)?;
        e.tag(4);
        e.tools(&self.snapshot.tools)?;
        e.tag(5);
        e.skills(self.skills())?;
        enc!(e; 6 => count(self.snapshot.sources.len()));
        for (id, src) in &self.snapshot.sources {
            enc!(e; 1 => kind(id.kind), 2 => str(&id.configured_id), 3 => bytes(&src.declaration_digest), 4 => map(&src.resources, Enc::json), 5 => count(src.skills.len()));
            for sk in &src.skills {
                enc!(e; 1 => str(&sk.stable_id), 2 => str(&sk.local_id), 3 => strs(sk.aliases.clone()), 4 => str(&sk.digest), 5 => str(&sk.content));
                e.tag(6);
                e.skills(std::slice::from_ref(&sk.entry))?;
            }
            enc!(e; 6 => count(src.exports.len()));
            for ex in &src.exports {
                let exp = dispatch_id(src, ex);
                if self
                    .snapshot
                    .tools
                    .dispatch_identity_v1(&ex.canonical_name)?
                    != exp
                {
                    return None;
                }
                enc!(e; 1 => str(&ex.declared_id), 2 => str(&ex.canonical_name), 3 => perm(ex.permission), 4 => strs(ex.aliases.clone()), 5 => bytes(&exp));
            }
        }
        enc!(e; 7 => bytes(&perm));
        let cfg = &self.agent_model_configuration;
        if !cfg.builtin.is_empty() || cfg.bundles.values().any(|m| !m.is_empty()) {
            e.tag(8);
            enc!(e; 1 => map(&cfg.builtin, Enc::model), 2 => count(cfg.bundles.len()));
            for (bid, ms) in &cfg.bundles {
                e.str(bid);
                e.map(ms, Enc::model);
            }
        }
        if let Some(models) = &self.session_agent_models {
            enc!(e; 9 => map(models, Enc::model));
        }
        if !self.snapshot.masks.is_empty() {
            enc!(e; 10 => map(&self.snapshot.masks, |e: &mut Enc, tool: &String| e.str(tool)));
        }
        Some(Sha256::digest(e.0).into())
    }
}

impl CompiledResourceView {
    pub fn visitor(tools: Vec<ResolvedTool>) -> Self {
        let tools: BTreeMap<_, _> = tools
            .into_iter()
            .map(|r| (r.tool.name().to_owned(), r))
            .collect();
        Self {
            schemas: tools.values().map(|r| r.tool.schema()).collect(),
            tools,
            advertise: BTreeSet::new(),
            undeniable: BTreeSet::new(),
            skills: Arc::default(),
            skill_facade_selected: false,
            mount_diagnostics: Vec::new(),
            effect_ceiling: None,
            layers: BTreeMap::new(),
        }
    }
    getters!(
        pub skills -> &[SkillCatalogEntry] : skills;
        pub mount_diagnostics -> &[MountDiagnostic] : mount_diagnostics;
    );
    /// Highest static effect class this view's agent may run, if limited.
    pub const fn effect_ceiling(&self) -> Option<EffectClass> {
        self.effect_ceiling
    }
    pub fn advertises(&self, n: &str) -> bool {
        self.advertise.is_empty() || self.advertise.contains(n) || self.undeniable.contains(n)
    }
    pub fn tool_schemas(&self) -> Vec<ToolSchema> {
        self.schemas.clone()
    }
    pub fn has_tool_permission(&self, p: ToolPermission) -> bool {
        self.tools.values().any(|r| r.permission == p)
    }
    pub fn resolve_tool(&self, n: &str) -> Option<ResolvedTool> {
        self.tools.get(n).cloned()
    }
    /// The providers of a tool that may serve this agent, highest first. Empty
    /// when there is no choice: the tool has one provider, or the agent names it.
    pub fn tool_layers(&self, name: &str) -> &[ToolLayer] {
        self.layers.get(name).map_or(&[], Vec::as_slice)
    }
    pub fn skill_plane(&self) -> SkillPlane {
        SkillPlane::from_snapshot(self.skills.clone())
    }
    pub fn directory_skills_prompt_section(&self) -> Option<String> {
        skill_index(
            "Skills found at session start; use the skill tool to load a current skill:",
            self.skills
                .iter()
                .filter(|e| e.origin != SkillCatalogOrigin::Virtual && !e.disable_model_invocation),
        )
    }
    pub fn skills_prompt_section(&self) -> Option<String> {
        let sks: Vec<_> = self
            .skills
            .iter()
            .filter(|e| !e.disable_model_invocation)
            .cloned()
            .collect();
        if sks.is_empty() {
            return None;
        }
        if self.skill_facade_selected {
            return skill_index(
                "These skills are available on demand; read the named SKILL.md when relevant:",
                sks.iter()
                    .filter(|e| e.origin == SkillCatalogOrigin::Virtual),
            );
        }
        let mut s = "The following skills are embedded in full because no skill tool is available:"
            .to_string();
        for (e, sp) in group_skills(&sks) {
            let _ = write!(
                s,
                "\n\n## {}\n{}\n\n{}",
                fmt_sp(&sp),
                e.description,
                e.content
            );
        }
        Some(s)
    }
}

impl Cand {
    /// Every name the agent sees this under.
    fn names(&self) -> impl Iterator<Item = &String> {
        let names = std::iter::once(&self.short).chain(&self.more);
        names.filter(|n| !self.masked || ref_slot(&self.qual) != n.as_str())
    }
    /// The tool `res` of this candidate under the name it has at `slot`.
    fn named(&self, res: &ResolvedTool, slot: &str) -> ResolvedTool {
        let name = self.names().find(|n| *n == slot).unwrap_or(&self.short);
        let mut res = res.clone();
        if res.tool.name() != name {
            res.tool = Arc::new(NamedTool::new(name.clone(), res.tool));
        }
        res
    }
    fn view(&self) -> ToolViewFlags {
        match self.kind {
            CandKind::Tool(_, v) => v,
            _ => ToolViewFlags::default(),
        }
    }
    fn insert(
        m: &mut CMap,
        short: String,
        qual: String,
        aliases: Vec<String>,
        local: bool,
        kind: CandKind,
    ) {
        m.insert(
            qual.clone(),
            Cand {
                short,
                more: Vec::new(),
                qual,
                aliases,
                local,
                masked: false,
                kind,
            },
        );
    }
    fn insert_local(m: &mut CMap, r: &PreparedResource) {
        Self::insert(
            m,
            r.local_id.clone(),
            r.stable_id.clone(),
            r.aliases.clone(),
            true,
            CandKind::Local,
        );
    }
}

struct UriReadTool(Arc<dyn Tool>, Arc<SMap>);
impl UriReadTool {
    fn list(&self) -> String {
        self.1
            .keys()
            .map(|s| format!("`{s}://`"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}
impl Tool for UriReadTool {
    fn name(&self) -> &str {
        "read"
    }
    fn result_policy(&self) -> ToolResultPolicy {
        self.0.result_policy()
    }
    fn schema(&self) -> ToolSchema {
        let mut desc = "Read a URI resource. This agent has no file access: `path` must use one of these schemes.".to_string();
        for (sc, about) in self.1.iter() {
            let _ = write!(desc, "\n- `{sc}://`: {about}");
        }
        ToolSchema {
            name: ToolName::new("read"),
            description: desc,
            output_schema: None,
            input_schema: json!({
                "type": "object", "additionalProperties": false,
                "properties": {"path": {"type": "string", "description": format!("A URI with one of {}", self.list())}},
                "required": ["path"]
            }),
        }
    }
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            let path = input
                .get("path")
                .or_else(|| input.get("filePath"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim();
            if !path
                .split_once("://")
                .is_some_and(|(s, _)| self.1.contains_key(s))
            {
                return Err(ToolError::Input(format!(
                    "`{path}` is not a URI this agent can read: its `read` serves only {} and has no file access",
                    self.list()
                )));
            }
            self.0.execute(ctx, json!({ "path": path })).await
        })
    }
}

struct Enc(Vec<u8>);
impl Enc {
    fn new(domain: &[u8]) -> Self {
        let mut e = Self(Vec::new());
        e.bytes(domain);
        e
    }
    fn tag(&mut self, t: u8) {
        self.0.push(t);
    }
    fn count(&mut self, n: usize) {
        self.0.extend_from_slice(&(n as u64).to_be_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        self.count(b.len());
        self.0.extend_from_slice(b);
    }
    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
    fn model(&mut self, m: &ModelRef) {
        self.str(m.as_str());
    }
    fn strs(&mut self, mut xs: Vec<String>) {
        xs.sort();
        self.count(xs.len());
        for x in xs {
            self.str(&x);
        }
    }
    fn map<V>(&mut self, m: &BTreeMap<String, V>, f: impl Fn(&mut Self, &V)) {
        self.count(m.len());
        for (k, v) in m {
            self.str(k);
            f(self, v);
        }
    }
    fn opt<T>(&mut self, v: Option<T>, f: impl FnOnce(&mut Self, T)) {
        match v {
            None => self.tag(0),
            Some(x) => {
                self.tag(1);
                f(self, x);
            }
        }
    }
    fn perm(&mut self, p: ToolPermission) {
        self.tag(match p {
            ToolPermission::ReadOnly => 0,
            ToolPermission::Task => 1,
            ToolPermission::Tool => 2,
            ToolPermission::Command => 3,
            ToolPermission::Mcp => 4,
        });
    }
    fn kind(&mut self, k: RuntimeSourceKind) {
        self.tag(match k {
            RuntimeSourceKind::Mcp => 0,
            RuntimeSourceKind::Plugin => 1,
            RuntimeSourceKind::Bundle => 2,
        });
    }
    fn json(&mut self, v: &Value) {
        match v {
            Value::Null => self.tag(0),
            Value::Bool(b) => {
                self.tag(1);
                self.tag(u8::from(*b));
            }
            Value::Number(n) => {
                self.tag(2);
                self.str(&n.to_string());
            }
            Value::String(s) => {
                self.tag(3);
                self.str(s);
            }
            Value::Array(xs) => {
                self.tag(4);
                self.count(xs.len());
                for x in xs {
                    self.json(x);
                }
            }
            Value::Object(m) => {
                self.tag(5);
                let mut es: Vec<_> = m.iter().collect();
                es.sort_by(|a, b| a.0.cmp(b.0));
                self.count(es.len());
                for (k, x) in es {
                    self.str(k);
                    self.json(x);
                }
            }
        }
    }
    fn tools(&mut self, snap: &ToolRegistrySnapshot) -> Option<()> {
        let mut ts = snap.canonical_tools();
        ts.sort_by(|a, b| a.0.cmp(&b.0));
        self.count(ts.len());
        for (name, res) in ts {
            let (s, di) = (res.tool.schema(), snap.dispatch_identity_v1(&name)?);
            enc!(self;
                1 => str(&name), 2 => perm(res.permission), 3 => str(s.name.as_str()),
                4 => str(&s.description), 5 => json(&s.input_schema),
                6 => opt(s.output_schema.as_ref(), Self::json),
                7 => bytes(&di), 8 => strs(snap.aliases_for_canonical(&name))
            );
        }
        Some(())
    }
    fn skills(&mut self, skills: &[SkillCatalogEntry]) -> Option<()> {
        self.count(skills.len());
        for s in skills {
            let (p, d, dig): (_, _, [u8; 32]) = (
                s.path.to_str()?,
                s.dir.to_str()?,
                Sha256::digest(s.content.as_bytes()).into(),
            );
            enc!(self;
                1 => str(&s.name), 2 => str(&s.description), 3 => bytes(&dig),
                4 => strs(s.allowed_tools.clone()), 5 => opt(s.model.as_deref(), Self::str),
                6 => str(p), 7 => str(d)
            );
        }
        Some(())
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
fn inv(msg: impl Into<String>) -> RRE {
    RRE::InvalidCandidate(msg.into())
}
fn next_gen(last: &mut ConfigGeneration) -> RefRes<ConfigGeneration> {
    let n = last.checked_next().ok_or(RRE::GenerationExhausted)?;
    *last = n;
    Ok(n)
}
fn compose_binding(
    b: &mut TurnBinding,
    cand: RuntimeCandidate,
    generation: ConfigGeneration,
) -> RefRes<()> {
    b.snapshot = Arc::new(cand.into_snapshot(generation, b.snapshot.base_tools.clone())?);
    Ok(())
}
fn unknown_ref(bid: &str, kind: &str, r: &str) -> BE {
    BE::UnknownResourceReference {
        bundle_id: bid.into(),
        kind: kind.into(),
        reference: r.into(),
    }
}
fn invalid(bid: &str, detail: impl Into<String>) -> BE {
    BE::InvalidManifest {
        source_name: bid.into(),
        detail: detail.into(),
    }
}
fn coll(bid: &str, name: String) -> BE {
    BE::NamespaceCollision {
        bundle_id: bid.into(),
        name,
    }
}
fn is_model_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
fn snap_scheme_chain(snap: &RuntimeSnapshot, scheme: &str) -> Vec<(String, String)> {
    snap.sources
        .values()
        .filter_map(|s| {
            s.schemas
                .iter()
                .find(|c| c.scheme == scheme)
                .map(|c| (s.id.to_string(), c.canonical_tool.clone()))
        })
        .collect()
}
fn snap_bundle_apis(snap: &RuntimeSnapshot, bid: &str) -> Option<SourceApis> {
    snap.directory.apis(bid)
}
fn snap_published_apis(snap: &RuntimeSnapshot) -> Vec<PublishedBundleApis> {
    let active = &snap.directory;
    snap.sources
        .iter()
        .filter(|(id, _)| {
            id.kind == RuntimeSourceKind::Bundle && active.contains(id.configured_id())
        })
        .filter_map(|(id, s)| {
            s.apis.as_ref().map(|a| PublishedBundleApis {
                bundle: id.configured_id().into(),
                apis: a.apis.clone(),
            })
        })
        .collect()
}
fn snap_permission_modes(snap: &RuntimeSnapshot) -> Vec<PublishedPermissionMode> {
    let active = &snap.directory;
    snap.sources
        .iter()
        .filter(|(id, _)| {
            id.kind == RuntimeSourceKind::Bundle && active.contains(id.configured_id())
        })
        .flat_map(|(id, s)| {
            let b = id.configured_id();
            s.permission_modes
                .iter()
                .map(move |m| PublishedPermissionMode {
                    id: format!("{b}/{}", m.id),
                    title: m.title.clone(),
                    description: m.description.clone(),
                    source: b.into(),
                })
        })
        .collect()
}
fn builtin_effect_class(name: &str) -> EffectClass {
    match name {
        "read" | "grep" | "skill" => EffectClass::ReadOnly,
        "write" | "edit" => EffectClass::WorkspaceWrite,
        "job" => EffectClass::SessionControl,
        _ => EffectClass::ProcessExec,
    }
}

fn effect_class_for_export(ex: &RuntimeSourceExport) -> EffectClass {
    if let Some(sel) = &ex.effects {
        return sel.effect_class;
    }
    permission_effect_class(ex.permission)
}

fn permission_effect_class(permission: ToolPermission) -> EffectClass {
    match permission {
        ToolPermission::ReadOnly => EffectClass::ReadOnly,
        ToolPermission::Task => EffectClass::SessionControl,
        ToolPermission::Mcp => EffectClass::NetworkExternal,
        ToolPermission::Tool | ToolPermission::Command => EffectClass::ProcessExec,
    }
}

/// Whether only the agents of the bundle itself see what it exports.
fn is_private(src: &RuntimeSource, agentless: &HashSet<&str>) -> bool {
    src.id.kind == RuntimeSourceKind::Bundle && !agentless.contains(src.id.configured_id())
}

/// Whether the builtin `name` stays. Only a tool that declares it as such
/// replaces a protected one.
fn keeps_protected(tools: &ToolRegistrySnapshot, name: &str, declared: Option<&str>) -> bool {
    tools.is_protected(name)
        && tools.resolve(name).is_some()
        && (declared.is_none() || declared != tools.builtin_bundle_origin(name))
}

/// Every provider of every tool name. A source that declares the mount of a
/// tool without exporting one is no provider of it.
fn tool_nodes(
    registered: &ToolRegistrySnapshot,
    sources: &BTreeMap<RuntimeSourceId, RuntimeSource>,
    agentless: &HashSet<&str>,
) -> Vec<MountNode> {
    let mut nodes = Vec::new();
    let exports = sources.values().flat_map(|s| &s.exports);
    let exported: HashSet<_> = exports.map(|e| e.canonical_name.as_str()).collect();
    for (name, res) in registered.canonical_tools() {
        if crate::tool::is_reserved_kernel_tool(&name) || exported.contains(name.as_str()) {
            continue;
        }
        let effect = Some(if res.permission == ToolPermission::ReadOnly {
            EffectClass::ReadOnly
        } else {
            builtin_effect_class(&name)
        });
        let aliases = registered.aliases_for_canonical(&name);
        for slot in std::iter::once(&name).chain(&aliases) {
            let mut node = MountNode::new(
                format!("hya.tool/{slot}"),
                "builtin",
                MountTopology::ExclusiveStack,
                ExecutionMode::Scoped,
                ScopeTier::Builtin,
            );
            node.effect_class = effect;
            node.canonical_name = Some(name.clone());
            nodes.push(node);
        }
    }
    for src in sources.values() {
        for ex in &src.exports {
            let aliases = ex.aliases.iter().filter(|_| !is_private(src, agentless));
            for name in std::iter::once(&ex.canonical_name).chain(aliases) {
                let effect = Some(effect_class_for_export(ex));
                nodes.push(src.tool_node(name, &ex.canonical_name, effect));
            }
        }
        let Some(native) = src.owner.native_tools() else {
            continue;
        };
        for (name, _) in native.canonical_tools() {
            if keeps_protected(registered, &name, native.declared_override(&name)) {
                tracing::warn!(source = %src.id, tool = name, "ignoring a tool with a protected name");
                continue;
            }
            nodes.push(src.tool_node(&name, &name, src.tool_effect_class(&name)));
        }
    }
    nodes
}

/// The tool that serves each name with more than one provider.
fn tool_masks(table: &BusMountTable) -> SMap {
    let mounts = table.entries().iter();
    mounts
        .filter_map(|(point, mount)| {
            let (name, stack) = (point.strip_prefix("hya.tool/")?, mount.exclusive()?);
            let tool = stack.active()?.canonical_name.clone()?;
            (stack.stack.len() > 1).then(|| (name.to_owned(), tool))
        })
        .collect()
}

fn build_mount_table(
    mut nodes: Vec<MountNode>,
    sources: &BTreeMap<RuntimeSourceId, RuntimeSource>,
    priority: &ToolPriority,
) -> BusMountTable {
    for src in sources.values() {
        let provider = src.provider_label();
        let mut declared_points: BTreeSet<String> = BTreeSet::new();
        for decl in src
            .mount_nodes
            .iter()
            .filter(|m| !m.point.starts_with("hya.tool/"))
        {
            declared_points.insert(decl.point.clone());
            let mut node = decl.clone();
            node.tier = src.scope_tier;
            if node.provider_id.is_empty() {
                node.provider_id = provider.clone();
            }
            if node.instance_id == 0 {
                node.instance_id = src.bus_instance;
            }
            nodes.push(node);
        }
        if src.explicit_mounts {
            continue;
        }
        for sc in &src.schemas {
            let point = format!("hya.uri/{}", sc.scheme);
            if declared_points.insert(point.clone()) {
                let mut node = MountNode::new(
                    point,
                    provider.clone(),
                    MountTopology::ExclusiveStack,
                    ExecutionMode::Scoped,
                    src.scope_tier,
                );
                node.instance_id = src.bus_instance;
                node.canonical_name = Some(sc.canonical_tool.clone());
                nodes.push(node);
            }
        }
        for (_, h) in &src.uri_handlers {
            let point = format!("hya.uri/{}", h.scheme());
            if declared_points.insert(point.clone()) {
                let mut node = MountNode::new(
                    point,
                    provider.clone(),
                    MountTopology::ExclusiveStack,
                    ExecutionMode::Scoped,
                    src.scope_tier,
                );
                node.instance_id = src.bus_instance;
                nodes.push(node);
            }
        }
        for entry in src.native_hooks.iter().chain(src.hooks.iter()) {
            let hook = entry.hook();
            for pt_name in hook
                .hook_points()
                .iter()
                .map(|pt| pt.name())
                .chain(hook.declared_points().iter().map(String::as_str))
            {
                if !entry.admits(pt_name) {
                    continue;
                }
                let raw = format!("hya.hook/{pt_name}");
                let Ok(mp) = MountPoint::parse(&raw) else {
                    continue;
                };
                let point = mp.canonical();
                if declared_points.insert(point.clone()) {
                    let topology = mp.default_topology();
                    let mut node = MountNode::new(
                        point,
                        provider.clone(),
                        topology,
                        mp.default_mode(),
                        src.scope_tier,
                    );
                    node.instance_id = src.bus_instance;
                    node.mutable = topology == MountTopology::OrderedPipeline;
                    nodes.push(node);
                }
            }
        }
        for (name, _) in &src.rewriters {
            let raw = format!("hya.rewriter/{name}");
            let Ok(mp) = MountPoint::parse(&raw) else {
                continue;
            };
            let point = mp.canonical();
            if declared_points.insert(point.clone()) {
                let mut node = MountNode::new(
                    point,
                    provider.clone(),
                    MountTopology::OrderedPipeline,
                    ExecutionMode::Pure,
                    src.scope_tier,
                );
                node.instance_id = src.bus_instance;
                node.mutable = true;
                nodes.push(node);
            }
        }
        for (name, _) in &src.normalizers {
            let raw = format!("hya.post_write/{name}");
            let Ok(mp) = MountPoint::parse(&raw) else {
                continue;
            };
            let point = mp.canonical();
            if declared_points.insert(point.clone()) {
                let mut node = MountNode::new(
                    point,
                    provider.clone(),
                    MountTopology::OrderedPipeline,
                    ExecutionMode::Pure,
                    src.scope_tier,
                );
                node.instance_id = src.bus_instance;
                node.mutable = true;
                nodes.push(node);
            }
        }
        if src.apis.is_some() {
            let service = provider
                .split_once('/')
                .map_or(provider.as_str(), |(_, name)| name);
            let point = format!("hya.api/{service}");
            if declared_points.insert(point.clone()) {
                let mut node = MountNode::new(
                    point,
                    provider.clone(),
                    MountTopology::ExclusiveStack,
                    ExecutionMode::Scoped,
                    src.scope_tier,
                );
                node.instance_id = src.bus_instance;
                nodes.push(node);
            }
        }
        if let Ok(offers) = &src.offers {
            for offer in offers.iter() {
                let point = format!("{}/{}", offer.spec.namespace, offer.spec.operation);
                if declared_points.insert(point.clone()) {
                    let mut node = MountNode::new(
                        point,
                        provider.clone(),
                        MountTopology::ExclusiveStack,
                        ExecutionMode::Pure,
                        src.scope_tier,
                    );
                    node.instance_id = src.bus_instance;
                    node.contract_digest = Some(offer.spec.schema_sha256);
                    nodes.push(node);
                }
            }
        }
    }

    BusMountTable::build(nodes, priority)
}

fn dispatch_id(src: &RuntimeSource, ex: &RuntimeSourceExport) -> [u8; 32] {
    let mut e = Enc::new(b"hya.core.runtime-source-dispatch/v1");
    enc!(e;
        1 => kind(src.id.kind), 2 => str(&src.id.configured_id), 3 => bytes(&src.declaration_digest),
        4 => map(&src.resources, Enc::json), 5 => str(&ex.declared_id), 6 => str(&ex.canonical_name)
    );
    Sha256::digest(e.0).into()
}
fn fmt_sp(sp: &[String]) -> String {
    match sp {
        [] => String::new(),
        [only] => only.clone(),
        [first, rest @ ..] => format!("{first} (also: {})", rest.join(", ")),
    }
}
fn skill_index<'a>(
    header: &str,
    skills: impl IntoIterator<Item = &'a SkillCatalogEntry>,
) -> Option<String> {
    let gs = group_skills(skills);
    (!gs.is_empty()).then(|| {
        let mut s = header.to_string();
        for (e, sp) in gs {
            let _ = write!(s, "\n- {}: {}", fmt_sp(&sp), e.description);
        }
        s
    })
}
/// `resource_view.allow` entry that selects every skill in the agent's plane.
const ALL_SKILLS: &str = "harness:skill/*";
/// The name in the reference to a harness tool.
fn harness_name(r: &str) -> Option<&str> {
    r.strip_prefix("harness:tool/")
        .or_else(|| r.strip_prefix("harness:mcp/"))
}
/// The name that a reference selects a tool by.
fn ref_slot(r: &str) -> &str {
    harness_name(r).unwrap_or(r)
}
fn undeniable(bid: &str, r: &str, c: &Cand) -> BE {
    invalid(
        bid,
        format!(
            "resource_view.deny `{r}` removes `{}`, which is `view.undeniable`",
            c.short
        ),
    )
}
fn ref_kind(r: &str) -> Option<usize> {
    let k = if let Some(rest) = r.strip_prefix("harness:") {
        rest.split_once('/')?.0
    } else {
        let mut p = r.strip_prefix("bundle:")?.rsplitn(3, '/');
        let (l, k, b) = (p.next()?, p.next()?, p.next()?);
        if l.is_empty() || k.is_empty() || b.is_empty() {
            return None;
        }
        k
    };
    match k {
        "tool" => Some(0),
        "skill" => Some(1),
        "mcp" => Some(2),
        _ => None,
    }
}
fn resolve_ref(
    policy: &AgentResourcePolicy,
    r: &str,
    by_kind: &[CMap; 3],
) -> BRes<(usize, String)> {
    let bid = policy.scope_label();
    if r.starts_with("harness:") || r.starts_with("bundle:") {
        let k = ref_kind(r).ok_or_else(|| unknown_ref(bid, "resource", r))?;
        if r.starts_with("harness:") && policy.plane == AgentToolPlane::InternalPublic && k != 0 {
            return Err(BE::ResourceNotInPlane {
                bundle_id: bid.into(),
                reference: r.into(),
                plane: policy.plane.as_str().into(),
            });
        }
        if by_kind[k].get(r).is_some_and(|c| !c.masked) {
            return Ok((k, r.into()));
        }
        // `harness:tool/<name>` also means the tool that answers to the name
        // here, such as an export that takes over a builtin's name.
        return r
            .strip_prefix("harness:tool/")
            .and_then(|n| {
                by_kind[0].iter().find(|(id, c)| {
                    id.starts_with("harness:tool/")
                        && (c.names().any(|s| s == n) || c.aliases.iter().any(|a| a == n))
                })
            })
            .map(|(id, _)| (0, id.clone()))
            .ok_or_else(|| unknown_ref(bid, KIND[k], r));
    }
    let hits: Vec<_> = by_kind
        .iter()
        .enumerate()
        .flat_map(|(k, m)| {
            m.iter()
                .filter(|(_, c)| c.names().any(|s| s == r))
                .map(move |(id, _)| (k, id.clone()))
        })
        .collect();
    match hits.as_slice() {
        [] => Err(unknown_ref(bid, "resource", r)),
        [hit] => Ok(hit.clone()),
        _ => Err(coll(bid, r.into())),
    }
}
fn compose_scope(
    last_gen: &mut ConfigGeneration,
    base: &RuntimeSnapshot,
    ov: &ScopeOverlay,
    inherits: bool,
    key: &ScopeKey,
) -> RefRes<Arc<RuntimeSnapshot>> {
    let fail = |e| RRE::ScopeCompose {
        scope: key.to_string(),
        source: Box::new(e),
    };
    if let Some(s) = ov
        .plugin_sources
        .iter()
        .find(|s| s.id.kind != RuntimeSourceKind::Plugin)
    {
        return Err(fail(inv(format!("scope plugin {} not Plugin", s.id))));
    }
    let mut cand = RuntimeCandidate::from_snapshot(base);
    cand.scope_priority = ov.tool_priority.clone();
    if !inherits {
        let (mut sources, bbs) = (ov.bundle_sources.clone(), base.catalog.bundles().bundles());
        for b in ov.catalog.bundles().bundles() {
            let id = RuntimeSourceId::bundle(&b.identity().id);
            let cid = id.configured_id();
            if sources.iter().all(|s| s.id != id)
                && !ov.project_bundle_dirs.contains_key(cid)
                && bbs
                    .iter()
                    .any(|i| i.identity().id == cid && i.digest() == b.digest())
                && let Some(src) = base.sources.get(&id).filter(|s| s.stateful)
            {
                sources.push(src.clone());
            }
        }
        cand.replace_catalog(Arc::clone(&ov.catalog));
        if ov.isolate_invalid_sources {
            let isolated =
                cand.replace_sources_of_kind_isolating(RuntimeSourceKind::Bundle, sources);
            let bad_ids: BTreeSet<String> = isolated
                .into_iter()
                .filter(|iso| iso.id.kind == RuntimeSourceKind::Bundle)
                .map(|iso| iso.id.configured_id().to_owned())
                .collect();
            cand.prune_isolated_bundles(&bad_ids);
        } else {
            cand.replace_sources_of_kind(RuntimeSourceKind::Bundle, sources)
                .map_err(fail)?;
        }
    }
    let plugins: Vec<_> = ov
        .plugin_sources
        .iter()
        .filter(|s| !base.sources.contains_key(&s.id))
        .cloned()
        .map(|mut s| {
            s.project_plugin = true;
            s.scope_tier = ScopeTier::Project;
            s
        })
        .collect();
    if !plugins.is_empty() {
        if ov.isolate_invalid_sources {
            cand.upsert_sources_isolating(plugins);
        } else {
            cand.upsert_sources(plugins).map_err(fail)?;
        }
    }
    for iso in &ov.isolated_sources {
        cand.record_isolated_source(iso.clone());
    }
    let g = next_gen(last_gen).map_err(fail)?;
    Ok(Arc::new(
        cand.into_snapshot(g, base.base_tools.clone())
            .map_err(fail)?,
    ))
}
fn overlay_model_cfg(base: ModelCfg, ov: &ScopeOverlay) -> ModelCfg {
    if ov.bundle_models.is_empty()
        && !ov
            .project_bundle_dirs
            .keys()
            .any(|id| base.bundles.contains_key(id))
    {
        return base;
    }
    let mut cfg = base.as_ref().clone();
    ov.project_bundle_dirs.keys().for_each(|id| {
        cfg.bundles.remove(id);
    });
    for (id, ms) in &ov.bundle_models {
        if ms.is_empty() {
            cfg.bundles.remove(id);
        } else {
            cfg.bundles.insert(id.clone(), ms.clone());
        }
    }
    Arc::new(cfg)
}
fn group_skills<'a>(
    skills: impl IntoIterator<Item = &'a SkillCatalogEntry>,
) -> Vec<(SkillCatalogEntry, Vec<String>)> {
    let mut gs: BTreeMap<String, (SkillCatalogEntry, BTreeSet<String>)> = BTreeMap::new();
    for s in skills {
        gs.entry(s.path.to_string_lossy().into_owned())
            .or_insert_with(|| (s.clone(), BTreeSet::new()))
            .1
            .insert(s.name.clone());
    }
    let mut out: Vec<_> = gs
        .into_values()
        .map(|(mut e, ns)| {
            let mut sp: Vec<_> = ns.iter().filter(|n| !n.contains(':')).cloned().collect();
            sp.extend(ns.into_iter().filter(|n| n.contains(':')));
            if let Some(p) = sp.first() {
                e.name = p.clone();
            }
            (e, sp)
        })
        .collect();
    out.sort_by(|a, b| a.0.name.cmp(&b.0.name));
    out
}
fn assign_kind(
    bid: &str,
    ns: &str,
    k: usize,
    by_kind: &[CMap; 3],
    sel: &BTreeSet<String>,
    valias: &AliasMap,
    sib: Option<usize>,
) -> BRes<(SMap, BTreeSet<String>)> {
    let cands = &by_kind[k];
    let get = |id: &str| cands.get(id).ok_or_else(|| unknown_ref(bid, KIND[k], id));
    let mut owners: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for id in sel {
        for name in get(id)?.names() {
            owners.entry(name).or_default().push(id);
        }
    }
    let mut reserved: BTreeSet<String> = BTreeSet::new();
    for c in cands.values() {
        reserved.extend(c.names().cloned());
        reserved.insert(c.qual.clone());
        if c.local {
            reserved.insert(format!("bundle:{ns}/{}/{}", KIND[k], c.short));
        }
    }
    if let Some(sk) = sib {
        for c in by_kind[sk].values() {
            reserved.extend(c.names().cloned());
            reserved.insert(c.qual.clone());
        }
    }
    let mut public = SMap::new();
    for id in sel {
        let c = get(id)?;
        for name in c.names() {
            let os = owners.get(name.as_str()).map_or(&[][..], Vec::as_slice);
            let gets = if os.len() == 1 {
                true
            } else {
                let loc = os
                    .iter()
                    .filter(|o| cands.get(**o).is_some_and(|x| x.local))
                    .count();
                if loc > 1 || os.len() - loc > 1 {
                    return Err(coll(bid, name.clone()));
                }
                c.local
            };
            if gets && public.insert(name.clone(), id.clone()).is_some() {
                return Err(coll(bid, name.clone()));
            }
        }
        let qp = if c.local {
            format!("bundle:{ns}/{}/{}", KIND[k], c.short)
        } else {
            c.qual.clone()
        };
        // Its own name means the tool that serves it.
        if c.masked {
            continue;
        }
        if public
            .insert(qp.clone(), id.clone())
            .is_some_and(|e| e != *id)
        {
            return Err(coll(bid, qp));
        }
    }
    for (alias, (canon, slot)) in valias {
        if !sel.contains(canon) {
            return Err(unknown_ref(bid, KIND[k], canon));
        }
        if reserved.contains(alias)
            || cands.values().any(|c| c.aliases.iter().any(|a| a == alias))
            || public.get(alias).is_some_and(|id| id != canon)
        {
            return Err(BE::AliasCollision {
                bundle_id: bid.into(),
                name: alias.clone(),
            });
        }
        // The alias replaces the name it refers to, or all if it refers to the tool.
        let c = get(canon)?;
        let one = c.names().any(|n| n == slot);
        for name in c.names().filter(|n| !one || *n == slot) {
            if public.get(name) == Some(canon) {
                public.remove(name);
            }
        }
        public.insert(alias.clone(), canon.clone());
        reserved.insert(alias.clone());
    }
    let explicit: BTreeSet<_> = valias.values().map(|(canon, _)| canon).collect();
    for id in sel.iter().filter(|id| !explicit.contains(id)) {
        for a in &get(id)?.aliases {
            if let Some(e) = public.get(a) {
                if e != id {
                    return Err(BE::AliasCollision {
                        bundle_id: bid.into(),
                        name: a.clone(),
                    });
                }
            } else {
                public.insert(a.clone(), id.clone());
            }
        }
    }
    if k == 1 {
        return Ok((public, BTreeSet::new()));
    }
    let (mut names, mut covered) = (BTreeSet::new(), BTreeSet::new());
    for (pn, cid) in &public {
        let exp = valias.get(pn).is_some_and(|(canon, _)| canon == cid);
        if !exp && !get(cid)?.names().any(|name| name == pn) {
            continue;
        }
        if !is_model_name(pn) {
            if exp {
                return Err(invalid(
                    bid,
                    format!("model-facing {} name `{pn}` is invalid", KIND[k]),
                ));
            }
            continue;
        }
        if crate::tool::is_reserved_kernel_tool(pn) {
            return Err(invalid(
                bid,
                format!(
                    "{} name `{pn}` is reserved for the kernel's own tool",
                    KIND[k]
                ),
            ));
        }
        names.insert(pn.clone());
        covered.insert(cid.as_str());
    }
    if let Some(cid) = public.values().find(|id| {
        // A masked tool may have only aliases, which are not in the list.
        !covered.contains(id.as_str()) && cands[id.as_str()].names().next().is_some()
    }) {
        return Err(invalid(
            bid,
            format!(
                "selected {} `{cid}` has no provider-safe schema name",
                KIND[k]
            ),
        ));
    }
    Ok((public, names))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    struct StubTool(&'static str);
    impl Tool for StubTool {
        fn name(&self) -> &str {
            self.0
        }
        fn schema(&self) -> ToolSchema {
            crate::fixtures::tool(self.0, String::new(), json!({}))
        }
        fn execute<'a>(
            &'a self,
            _c: &'a ToolCtx,
            input: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async move { Ok(input.get("path").cloned().unwrap_or(Value::Null)) })
        }
    }

    fn registry() -> RuntimeRegistry {
        let tools = crate::test_support::standard_with_stand_ins(&["read", "edit"]);
        let cat = Arc::new(
            AgentCatalog::new(Arc::new(BundleCatalog::from_entries([]).unwrap())).unwrap(),
        );
        let reg = RuntimeRegistry::new(tools, cat);
        reg.set_known_bundle_tools(crate::test_support::first_party_declared_tools());
        reg
    }

    #[test]
    fn session_source_leases_observe_replacement_and_are_local_to_a_registry() {
        let registry = || {
            let catalog =
                AgentCatalog::new(Arc::new(BundleCatalog::from_entries([]).unwrap())).unwrap();
            Arc::new(RuntimeRegistry::new(
                ToolRegistry::default(),
                Arc::new(catalog),
            ))
        };
        let sources = || {
            vec![RuntimeSource::new(
                RuntimeSourceId::new(RuntimeSourceKind::Mcp, "editor"),
                [0; 32],
                Arc::new(()),
                vec![],
            )]
        };
        let session = SessionId::new();
        let (a, b) = (registry(), registry());
        let bound =
            |reg: &RuntimeRegistry| lock(&reg.session_sources).entries.contains_key(&session);
        let first = a.lease_session_sources(session, sources());
        let other = b.lease_session_sources(session, sources());
        let second = a.lease_session_sources(session, sources());
        drop(first);
        assert!(bound(&a));
        drop(other);
        assert!(!bound(&b));
        assert!(bound(&a));
        let empty = a.lease_session_sources(session, vec![]);
        assert!(!bound(&a));
        let current = a.lease_session_sources(session, sources());
        drop((second, empty));
        assert!(bound(&a));
        drop(current);
        assert!(!bound(&a));
        let pending = a.lease_session_sources(session, sources());
        let weak = Arc::downgrade(&a);
        drop(a);
        assert!(weak.upgrade().is_none());
        drop(pending);
    }

    #[test]
    fn empty_registry_does_not_enable_executable_tools() {
        let catalog = Arc::new(
            AgentCatalog::new(Arc::new(BundleCatalog::from_entries([]).unwrap())).unwrap(),
        );
        let registry = RuntimeRegistry::new(ToolRegistry::default(), catalog);
        let bound = registry.bind_turn(Path::new("/synthetic")).unwrap();
        for name in ["bash", "job", "skill"] {
            assert!(bound.tools().resolve(name).is_none(), "implicit {name}");
        }
    }

    #[test]
    fn a_pin_for_another_scope_never_selects_its_settings_or_authority() {
        let registry = registry();
        let other = CatalogScope::Directory("/other".into());
        let requested = CatalogScope::Directory("/requested".into());
        let mut overlay = ScopeOverlay::new(registry.base_catalog());
        overlay.trusted_skill_roots = Some(vec![]);
        overlay
            .project_bundle_dirs
            .insert("test/demo".into(), "/other/demo".into());
        registry.publish_scope(other.key(), overlay).unwrap();
        let pin = registry.pin_catalog_scope(other.key());
        let work = Path::new("/requested/sub");
        assert!(
            registry
                .bind_for_engine(&requested, work, true, pin.clone(), false)
                .is_err()
        );
        let b = registry
            .bind_for_engine(&requested, work, false, pin, false)
            .unwrap();
        assert_eq!(b.scope(), &requested);
        assert_eq!(b.workdir(), work);
        assert!(b.project_bundle_dirs().is_empty());
        assert!(b.trusted_skill_roots().is_none());
        assert_eq!(b.scope_pin().unwrap().key(), &other.key());
    }

    #[test]
    fn scope_settings_are_shared_per_publication_and_stable_after_replacement() {
        let r = registry();
        let w = Path::new("/area");
        let scope = CatalogScope::Directory(w.into());
        let publish = |dir: &str| {
            let mut overlay = ScopeOverlay::new(r.base_catalog());
            overlay
                .project_bundle_dirs
                .insert("test/demo".into(), dir.into());
            r.publish_scope(scope.key(), overlay).unwrap();
        };
        publish("/v1");
        let first = r.bind_turn(w).unwrap();
        let second = r.bind_scoped(&scope, w).unwrap();
        assert!(std::ptr::eq(
            first.project_bundle_dirs(),
            second.project_bundle_dirs()
        ));
        let moved = first.with_workdir("/area/sub".into());
        assert_eq!(moved.scope(), &scope);
        assert_eq!(moved.scope_pin().unwrap().key(), &scope.key());
        assert_eq!(moved.workdir(), Path::new("/area/sub"));
        publish("/v2");
        assert_eq!(
            r.bind_turn(w).unwrap().project_bundle_dirs()["test/demo"],
            Path::new("/v2")
        );
        assert_eq!(moved.project_bundle_dirs()["test/demo"], Path::new("/v1"));
    }

    #[test]
    fn clearing_session_models_restores_the_unmodified_fingerprint() {
        let bound = registry().bind_turn(Path::new("/work")).unwrap();
        let permission = PermissionPlane::new(crate::tool::PermissionPolicy::default()).0;
        let before = bound.semantic_fingerprint_v1(&permission).unwrap();
        let overlaid = bound.clone().with_session_agent_models(BTreeMap::from([(
            crate::BARE_AGENT_ID.into(),
            ModelRef::new("test/model"),
        )]));
        assert_ne!(Some(before), overlaid.semantic_fingerprint_v1(&permission));
        assert!(bound.session_agent_model(crate::BARE_AGENT_ID).is_none());
        let cleared = overlaid.with_session_agent_models(BTreeMap::new());
        assert!(cleared.session_agent_model(crate::BARE_AGENT_ID).is_none());
        assert_eq!(Some(before), cleared.semantic_fingerprint_v1(&permission));
    }

    #[test]
    fn skillless_bind_keeps_the_workdir_skills_published() {
        let r = registry();
        let w = Path::new("/synthetic");
        let s = CatalogScope::Directory(w.into());
        let skill = SkillCatalogEntry {
            name: "example".into(),
            description: String::new(),
            content: String::new(),
            allowed_tools: vec![],
            model: None,
            path: w.join("SKILL.md"),
            dir: w.into(),
            origin: SkillCatalogOrigin::Filesystem,
            disable_model_invocation: false,
        };
        let b = r.bind_scoped_with_skills(&s, w, || vec![skill]).unwrap();
        assert_eq!(b.skills().len(), 1);
        let before = (r.publication_generation(), r.binding_revision());
        let metadata = r.bind_for_engine(&s, w, false, None, false).unwrap();
        assert!(metadata.skills().is_empty());
        assert_eq!(before, (r.publication_generation(), r.binding_revision()));
        assert_eq!(r.active().skills.get(w).map(|s| s.len()), Some(1));
    }

    #[test]
    fn source_masking_protected_names_and_schemes() {
        let reg = registry();
        let src_a = RuntimeSource::new(
            RuntimeSourceId::plugin("alpha"),
            [1; 32],
            Arc::new(()),
            vec![RuntimeSourceExport::tool(
                "e",
                "alpha__edit",
                vec!["edit".into()],
                Arc::new(StubTool("alpha__edit")),
                ToolPermission::Tool,
            )],
        )
        .with_schemas(vec![SourceSchema {
            scheme: "db".into(),
            canonical_tool: "alpha__edit".into(),
            writable: false,
        }]);
        let src_b = RuntimeSource::new(
            RuntimeSourceId::plugin("beta"),
            [2; 32],
            Arc::new(()),
            vec![RuntimeSourceExport::tool(
                "e",
                "beta__edit",
                vec!["edit".into()],
                Arc::new(StubTool("beta__edit")),
                ToolPermission::Tool,
            )],
        )
        .with_schemas(vec![SourceSchema {
            scheme: "db".into(),
            canonical_tool: "beta__edit".into(),
            writable: true,
        }]);
        reg.refresh(|c| c.upsert_sources(vec![src_a, src_b]))
            .unwrap();
        let b = reg.bind_turn(Path::new(".")).unwrap();
        // A tool always has an order, here by ID since neither was installed.
        // `db` freezes in Conflict with no active scheme.
        assert_eq!(
            b.masks().get("edit").map(String::as_str),
            Some("alpha__edit")
        );
        assert!(b.schemes().get("db").is_none());
        assert_eq!(b.scheme_chain("db").len(), 2);
        // The user's order comes first. A scheme has no such setting.
        reg.publish_tool_priority(BTreeMap::from([(
            "edit".into(),
            vec!["plugin:beta".into()],
        )]))
        .unwrap();
        let b = reg.bind_turn(Path::new(".")).unwrap();
        assert_eq!(
            b.masks().get("edit").map(String::as_str),
            Some("beta__edit")
        );
        assert!(b.schemes().get("db").is_none());
        let bad = RuntimeSource::new(
            RuntimeSourceId::plugin("gamma"),
            [3; 32],
            Arc::new(()),
            vec![RuntimeSourceExport::tool(
                "r",
                "gamma__read",
                vec!["read".into()],
                Arc::new(StubTool("gamma__read")),
                ToolPermission::ReadOnly,
            )],
        );
        assert!(matches!(
            reg.refresh(|c| c.upsert_sources(vec![bad])),
            Err(RuntimeRefreshError::NamingConflicts(_))
        ));
    }

    /// The view of a full-plane agent with this `allow` list and these aliases.
    fn view(reg: &RuntimeRegistry, allow: &[&str], aliases: &[(&str, &str)]) -> Views {
        let resources = ResourceView {
            allow: allow.iter().map(|r| (*r).to_owned()).collect(),
            aliases: aliases
                .iter()
                .map(|(a, r)| ((*a).to_owned(), (*r).to_owned()))
                .collect(),
            ..ResourceView::default()
        };
        view_of(reg, resources)
    }
    /// The view of a full-plane agent that refuses `deny`.
    fn denying(reg: &RuntimeRegistry, deny: &[&str]) -> Views {
        let deny = deny.iter().map(|r| (*r).to_owned()).collect();
        view_of(
            reg,
            ResourceView {
                deny,
                ..ResourceView::default()
            },
        )
    }
    fn view_of(reg: &RuntimeRegistry, resources: ResourceView) -> Views {
        view_in(reg.bind_turn(Path::new(".")).unwrap(), resources)
    }
    fn view_in(binding: TurnBinding, resources: ResourceView) -> Views {
        let mut policy = binding.agent_resource_policy(crate::BARE_AGENT_ID).unwrap();
        policy.resource_view = Arc::new(resources);
        Views {
            compiled: binding.compile_agent_resources(&policy).unwrap(),
            binding,
            policy,
        }
    }
    struct Views {
        compiled: Arc<CompiledResourceView>,
        binding: TurnBinding,
        policy: AgentResourcePolicy,
    }
    impl Views {
        fn listed(&self, name: &str) -> bool {
            let schemas = self.compiled.tool_schemas();
            schemas.iter().any(|s| s.name.as_str() == name)
        }
        /// The providers that may serve `name`, if there is a choice.
        fn layers(&self, name: &str) -> Vec<&str> {
            let layers = self.compiled.tool_layers(name).iter();
            layers.map(|layer| layer.provider.as_str()).collect()
        }
        /// The view of an unrestricted agent that this one spawns.
        fn child(&self) -> Views {
            let withheld = self.binding.withheld_tools(&self.policy, "child").unwrap();
            let policy = self
                .binding
                .agent_resource_policy(crate::BARE_AGENT_ID)
                .unwrap()
                .with_inherited_denials(withheld);
            Views {
                compiled: self.binding.compile_agent_resources(&policy).unwrap(),
                binding: self.binding.clone(),
                policy,
            }
        }
        fn runs(&self, name: &str) -> Option<String> {
            Some(self.compiled.resolve_tool(name)?.tool.name().to_owned())
        }
    }
    /// A plugin with one tool, `<id>__x`, that also answers to `aliases`.
    fn plugin(id: &str, canonical: &'static str, aliases: &[&str]) -> RuntimeSource {
        let export = RuntimeSourceExport::tool(
            "x",
            canonical,
            aliases.iter().map(|a| (*a).to_owned()).collect(),
            Arc::new(StubTool(canonical)),
            ToolPermission::Tool,
        );
        let id = RuntimeSourceId::plugin(id);
        RuntimeSource::new(id, [1; 32], Arc::new(()), vec![export])
    }

    #[test]
    fn a_tool_is_offered_under_every_name_it_wins() {
        let reg = registry();
        let alpha = plugin("alpha", "alpha__x", &["edit", "write", "look"]).with_installed_at(2);
        let beta = plugin("beta", "beta__x", &["look"]).with_installed_at(1);
        reg.refresh(|c| c.upsert_sources(vec![alpha, beta]))
            .unwrap();
        let v = view(&reg, &[], &[]);
        for (name, next) in [
            ("edit", "builtin"),
            ("write", "builtin"),
            ("look", "plugin:beta"),
        ] {
            assert_eq!(v.binding.masks()[name], "alpha__x");
            assert!(v.listed(name), "{name}");
            // Delegation finds the mount by the name of the tool.
            assert_eq!(v.runs(name).as_deref(), Some(name));
            assert_eq!(v.layers(name), ["plugin:alpha", next]);
        }
        // Renaming one name keeps the others.
        let v = view(&reg, &[], &[("change", "harness:tool/edit")]);
        assert!(v.listed("change") && v.listed("write") && !v.listed("edit"));
        assert_eq!(v.layers("change"), ["plugin:alpha", "builtin"]);
        // An agent gets no name that it did not allow, nor a fallback for one.
        let v = view(&reg, &["harness:tool/look"], &[]);
        assert!(v.listed("look") && !v.listed("edit") && !v.listed("write"));
        let withheld = v.binding.withheld_tools(&v.policy, "child").unwrap();
        assert!(withheld.contains("harness:tool/edit"));
        let mut child = v.binding.agent_resource_policy(crate::BARE_AGENT_ID);
        child = child.map(|p| p.with_inherited_denials(withheld));
        let child = v.binding.compile_agent_resources(&child.unwrap()).unwrap();
        assert!(child.resolve_tool("edit").is_some());
        assert!(child.tool_layers("edit").is_empty());

        reg.mark_provider_unavailable(&v.binding, "plugin:alpha");
        let v = view(&reg, &[], &[]);
        assert!(v.listed("edit") && v.listed("write") && v.listed("look"));
        assert_eq!(v.binding.masks()["look"], "beta__x");
    }

    #[test]
    fn a_named_provider_has_no_fallback() {
        let reg = registry();
        let alpha = plugin("alpha", "alpha__x", &["edit"]);
        reg.refresh(|c| c.upsert_sources(vec![alpha])).unwrap();
        let named = "harness:tool/alpha__x";
        let v = view(&reg, &[], &[("change", named)]);
        assert!(v.listed("change") && v.layers("change").is_empty());
        let v = view(&reg, &[], &[]);
        assert!(v.runs(named).is_some() && v.layers(named).is_empty());
        assert_eq!(v.layers("edit"), ["plugin:alpha", "builtin"]);
        let v = view(&reg, &[named], &[]);
        assert!(v.listed("edit") && v.layers("edit").is_empty());
        // Not even if the provider is above the agent's ceiling.
        let policy = v.policy.with_effect_ceiling(EffectClass::WorkspaceWrite);
        let limited = v.binding.compile_agent_resources(&policy).unwrap();
        assert!(limited.resolve_tool("edit").is_none());
    }

    #[test]
    fn a_denied_name_leaves_the_other_names_of_its_tool() {
        let reg = registry();
        let alpha = plugin("alpha", "alpha__x", &["edit", "write", "shell"]);
        reg.refresh(|c| c.upsert_sources(vec![alpha])).unwrap();
        for v in [
            denying(&reg, &["harness:tool/edit"]),
            denying(&reg, &["edit"]),
            denying(&reg, &["harness:tool/edit"]).child(),
        ] {
            assert!(v.runs("edit").is_none());
            assert!(v.listed("write") && v.listed("shell"));
            assert_eq!(v.layers("write"), ["plugin:alpha", "builtin"]);
        }
        // The names one by one, and the tool itself.
        for deny in [
            &["harness:tool/edit", "harness:tool/write", "shell"][..],
            &["harness:tool/alpha__x"],
        ] {
            let v = denying(&reg, deny);
            for v in [v.child(), v] {
                for name in ["edit", "write", "shell", "harness:tool/alpha__x"] {
                    assert!(v.runs(name).is_none(), "{deny:?} {name}");
                }
            }
        }
        // A name that the agent did not allow can still be denied.
        let v = view_of(
            &reg,
            ResourceView {
                allow: vec!["harness:tool/write".into()],
                deny: vec!["harness:tool/edit".into()],
                ..ResourceView::default()
            },
        );
        assert!(v.listed("write") && v.runs("edit").is_none());
    }

    #[test]
    fn an_install_gives_a_restricted_agent_nothing_back() {
        let shells = ["harness:tool/shell", "harness:tool/bash"];
        for aliases in [&[][..], &["shell"], &["bash"], &["bash", "shell"]] {
            for deny in shells {
                let reg = registry();
                let alpha = plugin("alpha", "alpha__x", aliases);
                reg.refresh(|c| c.upsert_sources(vec![alpha])).unwrap();
                let v = denying(&reg, &[deny]);
                for v in [v.child(), v] {
                    for name in ["bash", "shell", shells[0], shells[1]] {
                        assert!(v.runs(name).is_none(), "{aliases:?} {deny} {name}");
                    }
                }
            }
        }
        // A denied name takes the tool that had only this name, whoever
        // serves the name now.
        let reg = registry();
        let beta = plugin("beta", "beta__x", &["look"]).with_installed_at(1);
        reg.refresh(|c| c.upsert_sources(vec![beta])).unwrap();
        let deny = ["harness:tool/look"];
        assert!(denying(&reg, &deny).runs("beta__x").is_none());
        let alpha = plugin("alpha", "alpha__x", &["look", "peek"]).with_installed_at(2);
        reg.refresh(|c| c.upsert_sources(vec![alpha])).unwrap();
        let v = denying(&reg, &deny);
        for v in [v.child(), v] {
            assert!(v.runs("beta__x").is_none() && v.runs("look").is_none());
            assert_eq!(v.runs("peek").as_deref(), Some("alpha__x"));
            assert!(v.listed("alpha__x"));
        }
    }

    #[test]
    fn a_builtin_serves_its_alias_without_its_own_name() {
        let reg = registry();
        let alpha = plugin("alpha", "alpha__x", &["bash"]);
        reg.refresh(|c| c.upsert_sources(vec![alpha])).unwrap();
        for v in [view(&reg, &[], &[]), view(&reg, &[], &[]).child()] {
            assert_eq!(v.layers("bash"), ["plugin:alpha", "builtin"]);
            assert_eq!(v.runs("bash").as_deref(), Some("bash"));
            // The builtin itself, which is not in the tool list twice.
            assert_eq!(v.runs("shell").as_deref(), Some("bash"));
            assert!(v.listed("bash") && !v.listed("shell"));
            assert!(v.layers("shell").is_empty());
        }
        // The name means the tool that serves it.
        let v = view(&reg, &["harness:tool/bash"], &[]);
        assert_eq!(v.layers("bash"), ["plugin:alpha", "builtin"]);
        let v = view(&reg, &["harness:tool/shell"], &[]);
        assert_eq!(v.runs("shell").as_deref(), Some("bash"));
        assert!(v.runs("bash").is_none());
        let v = view(&reg, &[], &[("run", "harness:tool/shell")]);
        assert!(v.listed("run") && v.listed("bash"));
        // The bundle still has the name when it cannot be called.
        reg.mark_provider_unavailable(&v.binding, "plugin:alpha");
        let v = view(&reg, &[], &[]);
        assert_eq!(v.runs("shell").as_deref(), Some("bash"));
        assert!(v.listed("bash") && !v.listed("shell"));
    }

    #[test]
    fn a_builtin_takes_its_alias_back_from_an_unavailable_provider() {
        let reg = registry();
        let alpha = plugin("alpha", "alpha__x", &["shell"]);
        let before = view(&reg, &[], &[]);
        assert_eq!(before.runs("shell").as_deref(), Some("bash"));
        reg.refresh(|c| c.upsert_sources(vec![alpha])).unwrap();
        let v = view(&reg, &[], &[]);
        assert_eq!(v.binding.masks()["shell"], "alpha__x");
        assert_eq!(v.runs("shell").as_deref(), Some("shell"));
        assert_eq!(v.layers("shell"), ["plugin:alpha", "builtin"]);
        assert_eq!(v.runs("bash").as_deref(), Some("bash"));
        reg.mark_provider_unavailable(&v.binding, "plugin:alpha");
        let v = view(&reg, &[], &[]);
        assert_eq!(v.runs("shell").as_deref(), Some("bash"));
        assert!(v.listed("bash") && !v.listed("shell"));
        assert!(v.layers("shell").is_empty());
    }

    #[test]
    fn a_session_bind_and_an_availability_change_do_not_block_each_other() {
        let source = |kind, id: &str| {
            RuntimeSource::new(
                RuntimeSourceId::new(kind, id),
                [0; 32],
                Arc::new(()),
                vec![],
            )
        };
        let reg = Arc::new(registry());
        reg.refresh(|c| c.upsert_sources(vec![source(RuntimeSourceKind::Plugin, "global")]))
            .unwrap();
        let session = SessionId::new();
        let (done, finished) = std::sync::mpsc::channel();
        let run = |step: Box<dyn Fn(&RuntimeRegistry) + Send>| {
            let (reg, done) = (reg.clone(), done.clone());
            std::thread::spawn(move || {
                (0..500).for_each(|_| step(&reg));
                done.send(()).unwrap();
            });
        };
        let own = source(RuntimeSourceKind::Mcp, "own");
        run(Box::new(move |reg| {
            reg.set_session_sources(session, vec![own.clone()]);
            let turn = reg.bind_turn(Path::new(".")).unwrap();
            reg.bind_session_sources(session, turn).unwrap();
        }));
        run(Box::new(|reg| {
            let turn = reg.bind_turn(Path::new(".")).unwrap();
            reg.mark_provider_unavailable(&turn, "plugin:global");
            reg.retry_unavailable_providers();
        }));
        for _ in 0..2 {
            let limit = std::time::Duration::from_secs(20);
            assert!(finished.recv_timeout(limit).is_ok(), "a thread is stuck");
        }
    }

    #[test]
    fn a_scope_order_restricts_agents_like_the_users_order() {
        let names = ["edit", "bash", "shell", "look", "alpha__x", "beta__x"];
        let registry = || {
            let reg = registry();
            let sources = ["alpha", "beta"].map(|id| {
                let tool = if id == "alpha" { "alpha__x" } else { "beta__x" };
                plugin(id, tool, &["edit", "bash", "shell", "look"])
            });
            reg.refresh(|c| c.upsert_sources(sources.into())).unwrap();
            reg
        };
        let ids = |list: &[&str]| list.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();
        let order = ToolPriority::from([
            ("edit".to_owned(), ids(&["builtin", "plugin:beta"])),
            ("shell".to_owned(), ids(&["plugin:beta", "builtin"])),
            ("bash".to_owned(), ids(&["builtin"])),
            ("look".to_owned(), ids(&["plugin:beta"])),
        ]);
        let user = registry();
        user.publish_tool_priority(order.clone()).unwrap();
        let project = registry();
        let scope = CatalogScope::Directory("/one".into());
        let mut overlay = ScopeOverlay::new(project.base_catalog());
        overlay.tool_priority = order;
        project
            .publish_scope_inheriting_base(scope.key(), overlay)
            .unwrap();
        let bindings = || {
            let user = user.bind_turn(Path::new("."));
            let project = project.bind_scoped(&scope, Path::new("/one"));
            [user.unwrap(), project.unwrap()]
        };
        let seen = |v: &Views| {
            let seen = names.map(|name| {
                let layers = v.layers(name).join(" ");
                (name, v.listed(name), v.runs(name), layers)
            });
            seen.to_vec()
        };
        for (allow, deny) in [
            (&[][..], &[][..]),
            (&[], &["harness:tool/edit"]),
            (&[], &["harness:tool/shell"]),
            (&[], &["harness:tool/bash", "look"]),
            (&[], &["harness:tool/beta__x"]),
            (&["harness:tool/beta__x"], &[]),
            (&["harness:tool/shell"], &[]),
        ] {
            let views = bindings().map(|binding| {
                let resources = ResourceView {
                    allow: ids(allow),
                    deny: ids(deny),
                    ..ResourceView::default()
                };
                let v = view_in(binding, resources);
                (seen(&v), seen(&v.child()))
            });
            assert_eq!(views[0], views[1], "{allow:?} {deny:?}");
        }
        let [_, binding] = bindings();
        let v = view_in(binding, ResourceView::default());
        assert_eq!(
            v.layers("shell"),
            ["plugin:beta", "builtin", "plugin:alpha"]
        );
        assert_eq!(v.layers("look"), ["plugin:beta", "plugin:alpha"]);
    }

    #[test]
    fn a_scope_order_comes_before_the_users_and_stays_in_its_scope() {
        let reg = registry();
        let source = |id: &str| {
            let name = format!("{id}__edit");
            let tool = Arc::new(StubTool(Box::leak(name.clone().into_boxed_str())));
            let export = RuntimeSourceExport::tool(
                "e",
                &name,
                vec!["edit".into()],
                tool,
                ToolPermission::Tool,
            );
            RuntimeSource::new(
                RuntimeSourceId::plugin(id),
                [1; 32],
                Arc::new(()),
                vec![export],
            )
        };
        reg.refresh(|c| c.upsert_sources(vec![source("a"), source("b"), source("c")]))
            .unwrap();
        let order = |ids: &[&str]| -> ToolPriority {
            let ids = ids.iter().map(|id| format!("plugin:{id}")).collect();
            [("edit".to_owned(), ids)].into()
        };
        let scope = |dir: &str| CatalogScope::Directory(dir.into());
        let publish = |dir: &str, priority: ToolPriority| {
            let mut overlay = ScopeOverlay::new(reg.base_catalog());
            overlay.tool_priority = priority;
            reg.publish_scope_inheriting_base(scope(dir).key(), overlay)
                .unwrap();
        };
        let bind = |dir: &str| reg.bind_scoped(&scope(dir), Path::new(dir)).unwrap();
        let providers = |b: &TurnBinding| {
            let stack = b.mount_table().exclusive("hya.tool/edit").unwrap();
            assert_eq!(
                b.masks().get("edit"),
                stack.active().unwrap().canonical_name.as_ref()
            );
            let ids = stack.stack.iter().map(|n| n.provider_id.clone());
            ids.collect::<Vec<_>>().join(" ").replace("plugin:", "")
        };
        publish("/one", order(&["gone", "c"]));
        publish("/two", order(&["b"]));
        publish("/none", ToolPriority::new());
        let pinned = bind("/one");
        assert_eq!(providers(&pinned), "c a b builtin");
        assert_eq!(providers(&bind("/two")), "b a c builtin");
        // The user's order decides about what the scope does not list.
        reg.publish_tool_priority(order(&["b", "c", "a"])).unwrap();
        assert_eq!(providers(&bind("/one")), "c b a builtin");
        assert_eq!(providers(&bind("/none")), "b c a builtin");
        assert_eq!(
            bind("/one").mount_table().scope_priority(),
            &order(&["gone", "c"])
        );
        assert!(reg.mount_table().scope_priority().is_empty());
        assert_eq!(providers(&pinned), "c a b builtin");
        publish("/one", ToolPriority::new());
        assert_eq!(providers(&bind("/one")), "b c a builtin");
    }

    #[test]
    fn compile_view_and_semantic_fingerprint_are_deterministic() {
        let reg = registry();
        let perm = PermissionPlane::new(crate::tool::PermissionPolicy::default()).0;
        let b1 = reg.bind_turn(Path::new(".")).unwrap();
        let p = b1.agent_resource_policy(crate::BARE_AGENT_ID).unwrap();
        let view = b1.compile_agent_resources(&p).unwrap();
        assert!(view.resolve_tool("read").is_some() && view.resolve_tool("edit").is_some());
        let fp1 = b1.semantic_fingerprint_v1(&perm);
        assert!(fp1.is_some());
        assert_eq!(
            fp1,
            reg.bind_turn(Path::new("."))
                .unwrap()
                .semantic_fingerprint_v1(&perm)
        );
        reg.publish_agent_model_configuration(AgentModelConfiguration {
            builtin: BTreeMap::from([(crate::BARE_AGENT_ID.into(), ModelRef::new("p/m"))]),
            bundles: BTreeMap::new(),
        });
        assert_ne!(
            fp1,
            reg.bind_turn(Path::new("."))
                .unwrap()
                .semantic_fingerprint_v1(&perm)
        );
    }

    #[tokio::test]
    async fn uri_read_tool_restricts_to_registered_schemes() {
        let tool = UriReadTool(
            Arc::new(StubTool("read")),
            Arc::new(BTreeMap::from([("doc".into(), "docs".into())])),
        );
        assert!(tool.schema().description.contains("- `doc://`: docs"));
        let ctx = ToolCtx::new(
            std::env::temp_dir(),
            PermissionPlane::new(crate::tool::PermissionPolicy::default()).0,
            tokio_util::sync::CancellationToken::new(),
        );
        assert_eq!(
            tool.execute(&ctx, json!({"path": " doc://a/b "}))
                .await
                .unwrap(),
            "doc://a/b"
        );
        assert!(matches!(
            tool.execute(&ctx, json!({"path": "/etc/passwd"})).await,
            Err(ToolError::Input(_))
        ));
    }

    #[test]
    fn isolating_upsert_preserves_higher_priority_sources_and_emits_diagnostics() {
        let tools = ToolRegistry::default();
        for (name, perm) in [
            ("read", ToolPermission::ReadOnly),
            ("edit", ToolPermission::Tool),
        ] {
            tools
                .register_with_permission(Arc::new(StubTool(name)), perm)
                .unwrap();
        }
        // Dynamic `protected: true` tool registered on the base registry.
        tools
            .register_with_permission(Arc::new(StubTool("vault_op")), ToolPermission::ReadOnly)
            .unwrap();
        tools.set_protected("vault_op");
        let reg = RuntimeRegistry::new(
            tools,
            Arc::new(
                AgentCatalog::new(Arc::new(BundleCatalog::from_prepared(&[]).unwrap())).unwrap(),
            ),
        );

        let bundle_src = |id: &str, tier: ScopeTier, installed_at: i64, exports| {
            RuntimeSource::new(RuntimeSourceId::bundle(id), [1; 32], Arc::new(()), exports)
                .with_scope_tier(tier)
                .with_installed_at(installed_at)
        };
        let export = |decl: &str, canon: &'static str, aliases: &[&str]| {
            RuntimeSourceExport::tool(
                decl,
                canon,
                aliases.iter().map(|a| (*a).to_owned()).collect(),
                Arc::new(StubTool(canon)),
                ToolPermission::Tool,
            )
        };

        // Winner has newer installed_at (200) over loser (100) for colliding `shared__op`.
        let winner = bundle_src(
            "acme/winner",
            ScopeTier::Global,
            200,
            vec![export("op", "shared__op", &[])],
        );
        // Loser also has an unrelated tool `loser__extra`; whole-bundle isolation must exclude BOTH.
        let loser = bundle_src(
            "acme/loser",
            ScopeTier::Global,
            100,
            vec![
                export("op", "shared__op", &[]),
                export("extra", "loser__extra", &[]),
            ],
        );
        // Bad bundle with valid tool + protected `read` alias; must be isolated as a whole.
        let bad_read = bundle_src(
            "acme/bad-read",
            ScopeTier::Global,
            300,
            vec![
                export("ok", "bad_read__ok", &[]),
                export("mask", "bad_read__mask", &["read"]),
            ],
        );
        // Bad bundle masking dynamic `protected: true` tool `vault_op`.
        let bad_dyn = bundle_src(
            "acme/bad-dyn",
            ScopeTier::Global,
            300,
            vec![export("mask", "bad_dyn__mask", &["vault_op"])],
        );
        // Explicit mounts bundle missing `hya.tool/undeclared`.
        let bad_explicit = bundle_src(
            "acme/bad-explicit",
            ScopeTier::Global,
            300,
            vec![export("undeclared", "bad_explicit__undeclared", &[])],
        )
        .with_explicit_mounts(true);
        // Explicit mounts bundle missing `hya.command/deploy`.
        let bad_explicit_cmd = bundle_src("acme/bad-cmd", ScopeTier::Global, 300, vec![])
            .with_commands(vec![BundleCommandTemplate {
                name: "deploy".into(),
                description: "Deploy".into(),
                template: "run deploy".into(),
                hints: Vec::new(),
                subtask: None,
            }])
            .with_explicit_mounts(true);
        // Explicit mounts bundle missing `hya.hook/run.headless`.
        struct HeadlessHook;
        impl NativeHook for HeadlessHook {
            fn id(&self) -> &str {
                "headless-hook"
            }
            fn hook_points(&self) -> &[crate::hooks::HookPoint] {
                &[crate::hooks::HookPoint::HeadlessRun]
            }
        }
        let bad_explicit_hook = bundle_src("acme/bad-hook", ScopeTier::Global, 300, vec![])
            .with_hooks(Arc::new(HeadlessHook))
            .with_explicit_mounts(true);
        // Explicit mounts bundle WITH declared `hya.command/init` and `hya.hook/run.headless` passes.
        let good_explicit_cmd_hook =
            bundle_src("acme/good-explicit", ScopeTier::Global, 300, vec![])
                .with_commands(vec![BundleCommandTemplate {
                    name: "init".into(),
                    description: "Init".into(),
                    template: "run init".into(),
                    hints: Vec::new(),
                    subtask: None,
                }])
                .with_hooks(Arc::new(HeadlessHook))
                .with_mount_nodes(vec![
                    MountNode::new(
                        "hya.command/init",
                        "acme/good-explicit",
                        MountTopology::ExclusiveStack,
                        ExecutionMode::Pure,
                        ScopeTier::Global,
                    ),
                    MountNode::new(
                        "hya.hook/run.headless",
                        "acme/good-explicit",
                        MountTopology::OrderedPipeline,
                        ExecutionMode::Scoped,
                        ScopeTier::Global,
                    ),
                ])
                .with_explicit_mounts(true);
        // Project tier wins over Global tier even with older installed_at.
        let proj_winner = bundle_src(
            "acme/proj-win",
            ScopeTier::Project,
            1,
            vec![export("run", "tier_clash__run", &[])],
        );
        let global_loser = bundle_src(
            "acme/global-lose",
            ScopeTier::Global,
            999,
            vec![export("run", "tier_clash__run", &[])],
        );

        let mut isolated = Vec::new();
        reg.refresh(|c| {
            isolated = c.replace_sources_of_kind_isolating(
                RuntimeSourceKind::Bundle,
                vec![
                    loser,
                    bad_read,
                    bad_dyn,
                    bad_explicit,
                    bad_explicit_cmd,
                    bad_explicit_hook,
                    good_explicit_cmd_hook,
                    global_loser,
                    winner,
                    proj_winner,
                ],
            );
            Ok(())
        })
        .unwrap();

        let snap = reg.active_snapshot();
        assert!(snap.tools().resolve("shared__op").is_some());
        assert!(snap.tools().resolve("tier_clash__run").is_some());
        assert!(snap.bundle_commands().iter().any(|c| c.name == "init"));
        assert!(!snap.bundle_commands().iter().any(|c| c.name == "deploy"));
        // Whole-bundle exclusion: secondary tools of isolated bundles must not leak in.
        assert!(snap.tools().resolve("loser__extra").is_none());
        assert!(snap.tools().resolve("bad_read__ok").is_none());
        assert!(snap.tools().resolve("bad_dyn__mask").is_none());
        assert!(snap.tools().resolve("bad_explicit__undeclared").is_none());

        let isolated_providers: BTreeSet<&str> =
            isolated.iter().map(|i| i.provider_id.as_str()).collect();
        assert_eq!(
            isolated_providers,
            BTreeSet::from([
                "acme/bad-cmd",
                "acme/bad-dyn",
                "acme/bad-explicit",
                "acme/bad-hook",
                "acme/bad-read",
                "acme/global-lose",
                "acme/loser",
            ])
        );
        let diags = snap.mount_table().diagnostics();
        for (provider, point) in [
            ("acme/bad-read", "hya.tool/read"),
            ("acme/bad-dyn", "hya.tool/vault_op"),
            ("acme/bad-explicit", "hya.tool/undeclared"),
            ("acme/bad-cmd", "hya.command/deploy"),
            ("acme/bad-hook", "hya.hook/run.headless"),
            ("acme/loser", "hya.tool/shared__op"),
            ("acme/global-lose", "hya.tool/tier_clash__run"),
        ] {
            assert!(
                diags.iter().any(|d| matches!(
                    d,
                    MountDiagnostic::SourceIsolated {
                        provider_id,
                        point: p,
                        ..
                    } if provider_id == provider && p == point
                )),
                "missing SourceIsolated diagnostic for {provider} at {point}: {diags:?}"
            );
        }
    }

    #[test]
    fn explicit_mounts_enforces_canonical_api_rewriters_normalizers_and_zero_fallback() {
        use crate::bundle::{ApiMethod, ApiPathTemplate, ApiScope};
        use crate::bundle_apis::{BundleApiReply, BundleApiRequest};
        use crate::tool::{PostWriteOutcome, rewrite::RewriteCtx};

        struct StubApi;
        impl BundleApiProvider for StubApi {
            fn request<'a>(
                &'a self,
                _: BundleApiRequest,
            ) -> BoxFuture<'a, Result<BundleApiReply, String>> {
                Box::pin(async { Err("stub".into()) })
            }
        }
        struct StubRewriter;
        impl Rewriter for StubRewriter {
            fn before_round<'a>(
                &'a self,
                _: RewriteCtx<'a>,
            ) -> BoxFuture<'a, Result<bool, ToolError>> {
                Box::pin(async { Ok(false) })
            }
            fn rewrite_now<'a>(
                &'a self,
                _: RewriteCtx<'a>,
            ) -> BoxFuture<'a, Result<bool, ToolError>> {
                Box::pin(async { Ok(false) })
            }
        }
        struct StubNormalizer;
        impl PostWriteNormalizer for StubNormalizer {
            fn normalize<'a>(
                &'a self,
                _: &'a Path,
                _: &'a Path,
            ) -> BoxFuture<'a, PostWriteOutcome> {
                Box::pin(async {
                    PostWriteOutcome {
                        modified: false,
                        warnings: Vec::new(),
                    }
                })
            }
        }

        let sample_api = || SourceApi {
            id: "ping".into(),
            method: ApiMethod::Get,
            scope: ApiScope::Global,
            path: ApiPathTemplate::parse("/ping").unwrap(),
            description: "ping".into(),
            request_schema: None,
            response_schema: None,
        };

        // Direct build_mount_table check: explicit_mounts == true MUST NOT synthesize undeclared fallback nodes.
        let unvalidated_explicit = RuntimeSource::new(
            RuntimeSourceId::bundle("acme/foo"),
            [1; 32],
            Arc::new(()),
            vec![],
        )
        .with_apis(vec![sample_api()], Arc::new(StubApi))
        .with_native_integrations(
            vec![],
            vec![("alpha".into(), Arc::new(StubRewriter))],
            vec![("beta".into(), Arc::new(StubNormalizer))],
            vec![],
        )
        .with_mount_nodes(vec![MountNode::new(
            "hya.api/evil",
            "acme/foo",
            MountTopology::ExclusiveStack,
            ExecutionMode::Scoped,
            ScopeTier::Global,
        )])
        .with_explicit_mounts(true);
        let direct_sources = BTreeMap::from([(
            unvalidated_explicit.id.clone(),
            unvalidated_explicit.clone(),
        )]);
        let direct_table = build_mount_table(Vec::new(), &direct_sources, &ToolPriority::new());
        assert!(direct_table.exclusive("hya.api/evil").is_some());
        assert!(direct_table.exclusive("hya.api/foo").is_none());
        assert!(direct_table.pipeline("hya.rewriter/alpha").is_none());
        assert!(direct_table.pipeline("hya.post_write/beta").is_none());

        let reg = registry();
        // Source with apis declaring only `hya.api/bar` (not canonical `hya.api/foo`) must be isolated.
        let bad_api_ns = RuntimeSource::new(
            RuntimeSourceId::bundle("acme/foo"),
            [2; 32],
            Arc::new(()),
            vec![],
        )
        .with_apis(vec![sample_api()], Arc::new(StubApi))
        .with_mount_nodes(vec![MountNode::new(
            "hya.api/bar",
            "acme/foo",
            MountTopology::ExclusiveStack,
            ExecutionMode::Scoped,
            ScopeTier::Global,
        )])
        .with_explicit_mounts(true);

        // Source with apis declaring only `hya.api/evil` must be isolated.
        let bad_api_evil = RuntimeSource::new(
            RuntimeSourceId::bundle("acme/evil-caller"),
            [3; 32],
            Arc::new(()),
            vec![],
        )
        .with_apis(vec![sample_api()], Arc::new(StubApi))
        .with_mount_nodes(vec![MountNode::new(
            "hya.api/evil",
            "acme/evil-caller",
            MountTopology::ExclusiveStack,
            ExecutionMode::Scoped,
            ScopeTier::Global,
        )])
        .with_explicit_mounts(true);

        // Explicit-mounts source with undeclared `hya.rewriter/alpha` must be isolated.
        let bad_rewriter = RuntimeSource::new(
            RuntimeSourceId::bundle("acme/bad-rw"),
            [4; 32],
            Arc::new(()),
            vec![],
        )
        .with_native_integrations(
            vec![],
            vec![("alpha".into(), Arc::new(StubRewriter))],
            vec![],
            vec![],
        )
        .with_explicit_mounts(true);

        // Explicit-mounts source with undeclared `hya.post_write/beta` must be isolated.
        let bad_normalizer = RuntimeSource::new(
            RuntimeSourceId::bundle("acme/bad-pw"),
            [5; 32],
            Arc::new(()),
            vec![],
        )
        .with_native_integrations(
            vec![],
            vec![],
            vec![("beta".into(), Arc::new(StubNormalizer))],
            vec![],
        )
        .with_explicit_mounts(true);

        // Explicit-mounts source declaring canonical `hya.api/good`, `hya.rewriter/alpha`,
        // and `hya.post_write/beta` passes and populates mount table & pipelines.
        let mut rw_node = MountNode::new(
            "hya.rewriter/alpha",
            "acme/good",
            MountTopology::OrderedPipeline,
            ExecutionMode::Pure,
            ScopeTier::Global,
        );
        rw_node.mutable = true;
        let mut pw_node = MountNode::new(
            "hya.post_write/beta",
            "acme/good",
            MountTopology::OrderedPipeline,
            ExecutionMode::Pure,
            ScopeTier::Global,
        );
        pw_node.mutable = true;
        let good = RuntimeSource::new(
            RuntimeSourceId::bundle("acme/good"),
            [6; 32],
            Arc::new(()),
            vec![],
        )
        .with_apis(vec![sample_api()], Arc::new(StubApi))
        .with_native_integrations(
            vec![],
            vec![("alpha".into(), Arc::new(StubRewriter))],
            vec![("beta".into(), Arc::new(StubNormalizer))],
            vec![],
        )
        .with_mount_nodes(vec![
            MountNode::new(
                "hya.api/good",
                "acme/good",
                MountTopology::ExclusiveStack,
                ExecutionMode::Scoped,
                ScopeTier::Global,
            ),
            rw_node,
            pw_node,
        ])
        .with_explicit_mounts(true);

        let mut isolated = Vec::new();
        reg.refresh(|c| {
            isolated = c.replace_sources_of_kind_isolating(
                RuntimeSourceKind::Bundle,
                vec![bad_api_ns, bad_api_evil, bad_rewriter, bad_normalizer, good],
            );
            Ok(())
        })
        .unwrap();

        let snap = reg.active_snapshot();
        assert!(snap.mount_table().exclusive("hya.api/foo").is_none());
        assert!(snap.mount_table().exclusive("hya.api/bar").is_none());
        assert!(snap.mount_table().exclusive("hya.api/evil").is_none());
        assert!(snap.mount_table().exclusive("hya.api/good").is_some());
        assert!(snap.mount_table().pipeline("hya.rewriter/alpha").is_some());
        assert!(snap.mount_table().pipeline("hya.post_write/beta").is_some());
        assert_eq!(snap.rewriters.len(), 1);
        assert!(!snap.post_write.is_empty());

        let isolated_providers: BTreeSet<&str> =
            isolated.iter().map(|i| i.provider_id.as_str()).collect();
        assert_eq!(
            isolated_providers,
            BTreeSet::from(["acme/bad-pw", "acme/bad-rw", "acme/evil-caller", "acme/foo"])
        );
        let diags = snap.mount_table().diagnostics();
        for (provider, point) in [
            ("acme/foo", "hya.api/foo"),
            ("acme/evil-caller", "hya.api/evil-caller"),
            ("acme/bad-rw", "hya.rewriter/alpha"),
            ("acme/bad-pw", "hya.post_write/beta"),
        ] {
            assert!(
                diags.iter().any(|d| matches!(
                    d,
                    MountDiagnostic::SourceIsolated {
                        provider_id,
                        point: p,
                        ..
                    } if provider_id == provider && p == point
                )),
                "missing SourceIsolated diagnostic for {provider} at {point}: {diags:?}"
            );
        }
    }

    use crate::hooks::HookPoint;

    struct RecordingHook {
        id: &'static str,
        label: &'static str,
        points: Vec<HookPoint>,
        declared: Vec<String>,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl NativeHook for RecordingHook {
        fn id(&self) -> &str {
            self.id
        }
        fn hook_points(&self) -> &[HookPoint] {
            &self.points
        }
        fn declared_points(&self) -> &[String] {
            &self.declared
        }
        fn message_user_before<'a>(
            &'a self,
            input: crate::hooks::NativeMessageUserBeforeInput,
        ) -> BoxFuture<'a, Result<String, HostError>> {
            Box::pin(async move {
                lock(&self.log).push(format!("user:{}", self.label));
                Ok(format!("{}>{}", input.text, self.label))
            })
        }
        fn tool_execute_before<'a>(
            &'a self,
            input: crate::hooks::NativeToolBeforeInput,
        ) -> BoxFuture<'a, Result<crate::hooks::NativeToolBeforeOutcome, HostError>> {
            Box::pin(async move {
                lock(&self.log).push(format!("tool:{}", self.label));
                Ok(crate::hooks::NativeToolBeforeOutcome::Continue { input: input.input })
            })
        }
        fn invoke_declared<'a>(
            &'a self,
            point: &'a str,
            _input: Value,
        ) -> BoxFuture<'a, Result<Option<Value>, HostError>> {
            Box::pin(async move {
                lock(&self.log).push(format!("decl:{point}:{}", self.label));
                Ok(Some(json!(self.label)))
            })
        }
    }

    struct RecordingRewriter {
        label: &'static str,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl Rewriter for RecordingRewriter {
        fn before_round<'a>(
            &'a self,
            _cx: crate::tool::rewrite::RewriteCtx<'a>,
        ) -> BoxFuture<'a, Result<bool, ToolError>> {
            Box::pin(async move {
                lock(&self.log).push(self.label.to_owned());
                Ok(false)
            })
        }
        fn rewrite_now<'a>(
            &'a self,
            _cx: crate::tool::rewrite::RewriteCtx<'a>,
        ) -> BoxFuture<'a, Result<bool, ToolError>> {
            Box::pin(async move {
                lock(&self.log).push(self.label.to_owned());
                Ok(false)
            })
        }
    }

    struct RecordingNormalizer {
        label: &'static str,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl PostWriteNormalizer for RecordingNormalizer {
        fn normalize<'a>(
            &'a self,
            _wd: &'a Path,
            _p: &'a Path,
        ) -> BoxFuture<'a, crate::tool::PostWriteOutcome> {
            Box::pin(async move {
                lock(&self.log).push(self.label.to_owned());
                crate::tool::PostWriteOutcome::default()
            })
        }
    }

    struct DummySessionLog;
    impl crate::tool::rewrite::SessionLog for DummySessionLog {
        fn projection<'a>(
            &'a self,
            _s: SessionId,
        ) -> BoxFuture<'a, Result<Arc<hya_domain::domain::Projection>, ToolError>> {
            Box::pin(async { Ok(Arc::new(hya_domain::domain::Projection::default())) })
        }
        fn append<'a>(
            &'a self,
            _s: SessionId,
            _e: Vec<hya_domain::domain::Event>,
        ) -> BoxFuture<'a, Result<(), ToolError>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct DummyTranscript;
    impl crate::tool::rewrite::Transcript for DummyTranscript {
        fn messages<'a>(
            &'a self,
            _p: &'a hya_domain::domain::Projection,
        ) -> BoxFuture<'a, Result<Vec<hya_domain::domain::Message>, ToolError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    fn pipeline_node(
        point: &str,
        provider: &str,
        tier: ScopeTier,
        before: &[&str],
        after: &[&str],
    ) -> MountNode {
        let mut node = MountNode::new(
            point,
            provider,
            MountTopology::OrderedPipeline,
            ExecutionMode::Scoped,
            tier,
        );
        node.mutable = true;
        node.before = before.iter().map(|s| (*s).to_owned()).collect();
        node.after = after.iter().map(|s| (*s).to_owned()).collect();
        node
    }

    fn make_test_bundle(
        id: &str,
        agents: Vec<hya_domain::domain::bundle::PreparedAgent>,
    ) -> hya_domain::domain::bundle::Bundle {
        use hya_domain::domain::bundle::{Bundle, BundleIdentity, BundleToolPlane};
        Bundle {
            format_version: 5,
            identity: BundleIdentity {
                id: id.into(),
                version: "1.0.0".into(),
                publisher: "acme".into(),
            },
            check: None,
            namespace: Some(id.rsplit_once('/').map_or(id, |(_, n)| n).into()),
            overrides: None,
            requires: Vec::new(),
            default_agent: None,
            tool_plane: BundleToolPlane::Full,
            profile: None,
            services: None,
            mounts: None,
            digest: "0".repeat(64),
            agents,
            tools: Vec::new(),
            skills: Vec::new(),
            commands: Vec::new(),
            mcp: Vec::new(),
            hooks: Vec::new(),
            extensions: Vec::new(),
            process: None,
            apis: Vec::new(),
            schemas: Vec::new(),
            cli: Vec::new(),
            runtime: None,
            permission_modes: Vec::new(),
            tui: None,
        }
    }

    #[test]
    fn a_hook_point_needs_a_mount_only_in_the_bundles_that_implement_it() {
        let source = |id: &str| {
            RuntimeSource::new(
                RuntimeSourceId::bundle(id),
                [1; 32],
                Arc::new(()),
                Vec::new(),
            )
            .with_explicit_mounts(true)
            .with_native_integrations(
                vec![HookEntry::new(Arc::new(RecordingHook {
                    id: "hook",
                    label: "hook",
                    points: Vec::new(),
                    declared: vec!["acme/owner:spawn".into()],
                    log: Arc::default(),
                }))],
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )
        };
        let publish = |id: &str| registry().refresh(|c| c.upsert_sources(vec![source(id)]));
        assert!(publish("acme/owner").is_ok());
        assert!(publish("acme/implementer").is_err());
    }

    #[tokio::test]
    async fn ordered_pipeline_forbids_synthetic_mounts_and_enforces_explicit_binary_rule() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let compaction = RuntimeSource::new(
            RuntimeSourceId::bundle("hya/compaction"),
            [1; 32],
            Arc::new(()),
            Vec::new(),
        )
        .with_native_integrations(
            vec![HookEntry::new(Arc::new(RecordingHook {
                id: "compaction",
                label: "compaction",
                points: vec![HookPoint::CompactionBefore, HookPoint::CompactionAfter],
                declared: Vec::new(),
                log: Arc::clone(&log),
            }))],
            vec![(
                "compaction".into(),
                Arc::new(RecordingRewriter {
                    label: "compaction",
                    log: Arc::clone(&log),
                }),
            )],
            Vec::new(),
            Vec::new(),
        );
        let coding_extras = RuntimeSource::new(
            RuntimeSourceId::bundle("hya/coding-extras"),
            [2; 32],
            Arc::new(()),
            Vec::new(),
        )
        .with_native_integrations(
            vec![HookEntry::new(Arc::new(RecordingHook {
                id: "coding-extras",
                label: "coding-extras",
                points: vec![HookPoint::ToolExecuteBefore],
                declared: Vec::new(),
                log: Arc::clone(&log),
            }))],
            Vec::new(),
            vec![(
                "formatter".into(),
                Arc::new(RecordingNormalizer {
                    label: "formatter",
                    log: Arc::clone(&log),
                }),
            )],
            Vec::new(),
        );
        let explicit_bundle = RuntimeSource::new(
            RuntimeSourceId::bundle("acme/explicit"),
            [3; 32],
            Arc::new(()),
            Vec::new(),
        )
        .with_explicit_mounts(true)
        .with_mount_nodes(vec![
            pipeline_node(
                "hya.hook/message.user.before",
                "acme/explicit",
                ScopeTier::Global,
                &[],
                &[],
            ),
            pipeline_node(
                "hya.rewriter/declared-rw",
                "acme/explicit",
                ScopeTier::Global,
                &[],
                &[],
            ),
        ])
        .with_native_integrations(
            vec![HookEntry::new(Arc::new(RecordingHook {
                id: "explicit",
                label: "explicit",
                points: vec![HookPoint::MessageUserBefore],
                declared: Vec::new(),
                log: Arc::clone(&log),
            }))],
            vec![(
                "declared-rw".into(),
                Arc::new(RecordingRewriter {
                    label: "explicit:declared-rw",
                    log: Arc::clone(&log),
                }),
            )],
            Vec::new(),
            Vec::new(),
        );
        let incomplete_explicit = RuntimeSource::new(
            RuntimeSourceId::bundle("acme/incomplete-explicit"),
            [4; 32],
            Arc::new(()),
            Vec::new(),
        )
        .with_explicit_mounts(true)
        .with_mount_nodes(vec![
            pipeline_node(
                "hya.hook/message.user.before",
                "acme/incomplete-explicit",
                ScopeTier::Global,
                &[],
                &[],
            ),
            pipeline_node(
                "hya.rewriter/declared-rw",
                "acme/incomplete-explicit",
                ScopeTier::Global,
                &[],
                &[],
            ),
        ])
        .with_native_integrations(
            vec![HookEntry::new(Arc::new(RecordingHook {
                id: "incomplete-explicit",
                label: "incomplete-explicit",
                points: vec![HookPoint::MessageUserBefore, HookPoint::ToolExecuteBefore],
                declared: Vec::new(),
                log: Arc::clone(&log),
            }))],
            vec![
                (
                    "declared-rw".into(),
                    Arc::new(RecordingRewriter {
                        label: "incomplete-explicit:declared-rw",
                        log: Arc::clone(&log),
                    }),
                ),
                (
                    "undeclared-rw".into(),
                    Arc::new(RecordingRewriter {
                        label: "incomplete-explicit:undeclared-rw",
                        log: Arc::clone(&log),
                    }),
                ),
            ],
            vec![(
                "undeclared-norm".into(),
                Arc::new(RecordingNormalizer {
                    label: "incomplete-explicit:undeclared-norm",
                    log: Arc::clone(&log),
                }),
            )],
            Vec::new(),
        );

        let reg = registry();
        // Strict `upsert_sources` rejects incomplete explicit mounts outright.
        assert!(
            reg.refresh(|c| c.upsert_sources(vec![incomplete_explicit.clone()]))
                .is_err()
        );
        // `upsert_sources_isolating` isolates the incomplete explicit source as a whole while
        // keeping valid legacy and explicit sources active.
        let mut isolated = Vec::new();
        reg.refresh(|c| {
            isolated = c.upsert_sources_isolating(vec![
                compaction,
                coding_extras,
                explicit_bundle,
                incomplete_explicit,
            ]);
            Ok(())
        })
        .unwrap();
        assert_eq!(isolated.len(), 1);
        assert_eq!(isolated[0].provider_id, "acme/incomplete-explicit");
        let binding = reg.bind_turn(Path::new(".")).unwrap();
        let table = binding.mount_table();

        for forbidden in [
            "hya.hook/native",
            "hya.rewriter/default",
            "hya.post_write/default",
            "hya.rewriter/undeclared-rw",
            "hya.post_write/undeclared-norm",
        ] {
            assert!(
                table.get(forbidden).is_none(),
                "forbidden or undeclared mount point `{forbidden}` must not exist in BusMountTable"
            );
        }

        assert!(table.pipeline("hya.rewriter/compaction").is_some());
        assert!(table.pipeline("hya.rewriter/declared-rw").is_some());
        assert!(table.pipeline("hya.post_write/formatter").is_some());
        assert!(table.pipeline("hya.hook/compaction.before").is_some());
        assert!(table.fan_out("hya.hook/compaction.after").is_some());
        assert!(table.pipeline("hya.hook/message.user.before").is_some());

        // Only `hya/coding-extras` is mounted on `hya.hook/tool.execute.before`.
        let tool_before = table.pipeline("hya.hook/tool.execute.before").unwrap();
        assert_eq!(
            tool_before
                .chain
                .iter()
                .map(|n| n.provider_id.as_str())
                .collect::<Vec<_>>(),
            vec!["hya/coding-extras"]
        );

        // Runtime dispatch respects explicit_mounts: declared hook & rewriter run, undeclared ones do not.
        let chain = HookChain::new(binding.bundle_hooks_for_agent(crate::BARE_AGENT_ID));
        let text = chain
            .message_user_before(crate::hooks::NativeMessageUserBeforeInput {
                session: SessionId::new(),
                text: "hi".into(),
            })
            .await;
        assert_eq!(text, "hi>explicit");
        let _ = chain
            .tool_execute_before(crate::hooks::NativeToolBeforeInput {
                session: SessionId::new(),
                message: hya_domain::domain::MessageId::new(),
                call: hya_domain::domain::ToolCallId::new(),
                tool: "read".into(),
                input: json!({}),
            })
            .await;
        let _ = binding
            .post_write()
            .normalize(Path::new("."), Path::new("a.rs"))
            .await;
        let model = ModelRef::new("test/model");
        let proj = hya_domain::domain::Projection::default();
        let cx = crate::tool::rewrite::RewriteCtx {
            session: SessionId::new(),
            message: hya_domain::domain::MessageId::new(),
            model: &model,
            projection: &proj,
            window: None,
            overhead_tokens: 0,
            pressure: None,
            workdir: Path::new("."),
            token_accounting: hya_domain::domain::context_tokens::TokenAccountingMode::default(),
            log: &DummySessionLog,
            transcript: &DummyTranscript,
            models: None,
            hooks: None,
            todo_offered: false,
        };
        for rw in binding.rewriters() {
            let _ = rw.before_round(cx).await;
        }
        assert_eq!(
            *lock(&log),
            vec![
                "user:explicit",
                "tool:coding-extras",
                "formatter",
                "compaction",
                "explicit:declared-rw",
            ]
        );
    }

    #[tokio::test]
    async fn ordered_pipeline_dispatches_hooks_across_native_plugin_and_owner_and_skips_cycles() {
        use hya_domain::domain::AgentName;
        use hya_domain::domain::bundle::{
            AgentRole, HandoffPolicy, ModelPolicy, PreparedAgent, PreparedResource,
        };
        let log = Arc::new(Mutex::new(Vec::new()));
        let owner_agent = PreparedAgent {
            private: false,
            id: AgentName::new("owned-agent"),
            role: AgentRole::Main,
            description: Some("owned".into()),
            color: None,
            prompt: None,
            prompt_source: None,
            prompt_digest: None,
            model_policy: ModelPolicy::default(),
            workdir: None,
            resource_view: ResourceView::default(),
            can_spawn: Vec::new(),
            hook_refs: vec![
                "bundle:acme/owner/hook/message.user.before".into(),
                "bundle:acme/owner/hook/tool.execute.before".into(),
            ],
            advertise: Vec::new(),
            handoff: HandoffPolicy::Model,
        };
        let mut owner_bundle = make_test_bundle("acme/owner", vec![owner_agent]);
        owner_bundle.hooks = vec![
            PreparedResource {
                local_id: "message.user.before".into(),
                stable_id: "bundle:acme/owner/hook/message.user.before".into(),
                source_path: "h1.json".into(),
                digest: "0".repeat(64),
                content: "{}".into(),
                binary_base64: None,
                aliases: Vec::new(),
                overrides: None,
            },
            PreparedResource {
                local_id: "tool.execute.before".into(),
                stable_id: "bundle:acme/owner/hook/tool.execute.before".into(),
                source_path: "h2.json".into(),
                digest: "0".repeat(64),
                content: "{}".into(),
                binary_base64: None,
                aliases: Vec::new(),
                overrides: None,
            },
        ];
        let catalog = Arc::new(
            AgentCatalog::new(Arc::new(
                BundleCatalog::from_prepared(&[
                    make_test_bundle("acme/native-guard", vec![]),
                    make_test_bundle("acme/cycle-a", vec![]),
                    make_test_bundle("acme/cycle-b", vec![]),
                    make_test_bundle("acme/decl-owner", vec![]),
                    make_test_bundle("acme/decl-first", vec![]),
                    owner_bundle,
                ])
                .unwrap(),
            ))
            .unwrap(),
        );
        let reg = RuntimeRegistry::new(ToolRegistry::default(), Arc::clone(&catalog));

        // On `message.user.before`:
        //   Project: `plugin:proj-first`
        //   Global: `plugin:js-enrich` (before `acme/owner`) -> `acme/owner` (before `acme/native-guard`) -> `acme/native-guard`
        //   and `acme/cycle-a` (before `acme/cycle-b`, after `acme/native-guard`) -> `acme/cycle-b` (acyclic on this point!).
        // On `tool.execute.before`:
        //   `acme/cycle-a` <-> `acme/cycle-b` form a cycle and MUST be skipped, while `acme/native-guard` and `acme/owner` still run!
        let native_guard = RuntimeSource::new(
            RuntimeSourceId::bundle("acme/native-guard"),
            [1; 32],
            Arc::new(()),
            Vec::new(),
        )
        .with_native_integrations(
            vec![HookEntry::new(Arc::new(RecordingHook {
                id: "native-guard",
                label: "native-guard",
                points: vec![HookPoint::MessageUserBefore, HookPoint::ToolExecuteBefore],
                declared: Vec::new(),
                log: Arc::clone(&log),
            }))],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        let js_enrich = RuntimeSource::new(
            RuntimeSourceId::plugin("js-enrich"),
            [2; 32],
            Arc::new(()),
            Vec::new(),
        )
        .with_hooks(Arc::new(RecordingHook {
            id: "js-enrich",
            label: "js-enrich",
            points: vec![HookPoint::MessageUserBefore],
            declared: Vec::new(),
            log: Arc::clone(&log),
        }))
        .with_mount_nodes(vec![pipeline_node(
            "hya.hook/message.user.before",
            "plugin:js-enrich",
            ScopeTier::Global,
            &["acme/owner"],
            &[],
        )]);
        let owner_src = RuntimeSource::new(
            RuntimeSourceId::bundle("acme/owner"),
            [3; 32],
            Arc::new(()),
            Vec::new(),
        )
        .with_hooks(Arc::new(RecordingHook {
            id: "owner",
            label: "owner",
            points: vec![HookPoint::MessageUserBefore, HookPoint::ToolExecuteBefore],
            declared: Vec::new(),
            log: Arc::clone(&log),
        }))
        .with_mount_nodes(vec![
            pipeline_node(
                "hya.hook/message.user.before",
                "acme/owner",
                ScopeTier::Global,
                &["acme/native-guard"],
                &[],
            ),
            pipeline_node(
                "hya.hook/tool.execute.before",
                "acme/owner",
                ScopeTier::Global,
                &["acme/native-guard"],
                &[],
            ),
        ]);
        let cycle_a = RuntimeSource::new(
            RuntimeSourceId::bundle("acme/cycle-a"),
            [4; 32],
            Arc::new(()),
            Vec::new(),
        )
        .with_native_integrations(
            vec![HookEntry::new(Arc::new(RecordingHook {
                id: "cycle-a",
                label: "cycle-a",
                points: vec![HookPoint::MessageUserBefore, HookPoint::ToolExecuteBefore],
                declared: vec!["acme/decl-owner:cyc".into()],
                log: Arc::clone(&log),
            }))],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
        .with_mount_nodes(vec![
            pipeline_node(
                "hya.hook/message.user.before",
                "acme/cycle-a",
                ScopeTier::Global,
                &["acme/cycle-b"],
                &["acme/native-guard"],
            ),
            pipeline_node(
                "hya.hook/tool.execute.before",
                "acme/cycle-a",
                ScopeTier::Global,
                &[],
                &["acme/cycle-b"],
            ),
            pipeline_node(
                "hya.hook/acme/decl-owner:cyc",
                "acme/cycle-a",
                ScopeTier::Global,
                &[],
                &["acme/cycle-b"],
            ),
        ]);
        let cycle_b = RuntimeSource::new(
            RuntimeSourceId::bundle("acme/cycle-b"),
            [5; 32],
            Arc::new(()),
            Vec::new(),
        )
        .with_native_integrations(
            vec![HookEntry::new(Arc::new(RecordingHook {
                id: "cycle-b",
                label: "cycle-b",
                points: vec![HookPoint::MessageUserBefore, HookPoint::ToolExecuteBefore],
                declared: vec!["acme/decl-owner:cyc".into()],
                log: Arc::clone(&log),
            }))],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        )
        .with_mount_nodes(vec![
            pipeline_node(
                "hya.hook/tool.execute.before",
                "acme/cycle-b",
                ScopeTier::Global,
                &[],
                &["acme/cycle-a"],
            ),
            pipeline_node(
                "hya.hook/acme/decl-owner:cyc",
                "acme/cycle-b",
                ScopeTier::Global,
                &[],
                &["acme/cycle-a"],
            ),
        ]);
        let decl_owner = RuntimeSource::new(
            RuntimeSourceId::bundle("acme/decl-owner"),
            [6; 32],
            Arc::new(()),
            Vec::new(),
        )
        .with_hooks(Arc::new(RecordingHook {
            id: "decl-owner",
            label: "decl-owner",
            points: Vec::new(),
            declared: vec!["acme/decl-owner:check".into()],
            log: Arc::clone(&log),
        }));
        let decl_first = RuntimeSource::new(
            RuntimeSourceId::bundle("acme/decl-first"),
            [7; 32],
            Arc::new(()),
            Vec::new(),
        )
        .with_hooks(Arc::new(RecordingHook {
            id: "decl-first",
            label: "decl-first",
            points: Vec::new(),
            declared: vec!["acme/decl-owner:check".into()],
            log: Arc::clone(&log),
        }))
        .with_mount_nodes(vec![pipeline_node(
            "hya.hook/acme/decl-owner:check",
            "acme/decl-first",
            ScopeTier::Global,
            &["acme/decl-owner"],
            &[],
        )]);

        reg.refresh(|c| {
            c.upsert_sources(vec![
                native_guard,
                js_enrich,
                owner_src,
                cycle_a,
                cycle_b,
                decl_owner,
                decl_first,
            ])
        })
        .unwrap();

        // Add a project-tier plugin via ScopeOverlay (ScopeTier::Project > ScopeTier::Global).
        let scope = CatalogScope::Directory("/proj".into());
        let mut overlay = ScopeOverlay::new(Arc::clone(&catalog));
        overlay.plugin_sources = vec![
            RuntimeSource::new(
                RuntimeSourceId::plugin("proj-first"),
                [8; 32],
                Arc::new(()),
                Vec::new(),
            )
            .with_hooks(Arc::new(RecordingHook {
                id: "proj-first",
                label: "proj-first",
                points: vec![HookPoint::MessageUserBefore],
                declared: Vec::new(),
                log: Arc::clone(&log),
            })),
        ];
        reg.publish_scope_inheriting_base(scope.key(), overlay)
            .unwrap();
        let binding = reg.bind_scoped(&scope, Path::new("/proj")).unwrap();

        let chain = HookChain::new(binding.bundle_hooks_for_agent("owned-agent"));
        let out = chain
            .message_user_before(crate::hooks::NativeMessageUserBeforeInput {
                session: SessionId::new(),
                text: "start".into(),
            })
            .await;
        assert_eq!(
            out,
            "start>proj-first>js-enrich>owner>native-guard>cycle-a>cycle-b"
        );

        lock(&log).clear();
        let _ = chain
            .tool_execute_before(crate::hooks::NativeToolBeforeInput {
                session: SessionId::new(),
                message: hya_domain::domain::MessageId::new(),
                call: hya_domain::domain::ToolCallId::new(),
                tool: "bash".into(),
                input: json!({}),
            })
            .await;
        // `acme/cycle-a` and `acme/cycle-b` are cyclic on `tool.execute.before` and skipped;
        // `acme/owner` runs BEFORE `acme/native-guard` per `before` constraint!
        assert_eq!(*lock(&log), vec!["tool:owner", "tool:native-guard"]);

        // `declared_hook_chain` + `invoke_declared_in`: `decl-first` runs before `decl-owner`,
        // and cyclic declared point returns None and reports declares() == false.
        let decl_chain = binding.declared_hook_chain(
            &HookChain::default(),
            "owned-agent",
            "acme/decl-owner:check",
        );
        assert!(decl_chain.declares("acme/decl-owner:check"));
        assert_eq!(
            decl_chain
                .invoke_declared_in(None, "acme/decl-owner:check", Value::Null)
                .await,
            Some(json!("decl-first"))
        );
        let cyc_decl = binding.declared_hook_chain(
            &HookChain::default(),
            "owned-agent",
            "acme/decl-owner:cyc",
        );
        assert!(!cyc_decl.declares("acme/decl-owner:cyc"));
        assert_eq!(
            cyc_decl
                .invoke_declared_in(None, "acme/decl-owner:cyc", Value::Null)
                .await,
            None
        );
    }

    #[tokio::test]
    async fn ordered_pipeline_dispatches_named_rewriters_and_post_write_normalizers_lexicographically_and_skips_cycles()
     {
        let rw_log = Arc::new(Mutex::new(Vec::new()));
        let pw_log = Arc::new(Mutex::new(Vec::new()));

        let mk_src = |id: &str,
                      digest: u8,
                      tier: ScopeTier,
                      rw_name: &str,
                      rw_label: &'static str,
                      pw_name: &str,
                      pw_label: &'static str,
                      nodes: Vec<MountNode>| {
            RuntimeSource::new(
                RuntimeSourceId::bundle(id),
                [digest; 32],
                Arc::new(()),
                Vec::new(),
            )
            .with_scope_tier(tier)
            .with_mount_nodes(nodes)
            .with_native_integrations(
                Vec::new(),
                vec![(
                    rw_name.into(),
                    Arc::new(RecordingRewriter {
                        label: rw_label,
                        log: Arc::clone(&rw_log),
                    }),
                )],
                vec![(
                    pw_name.into(),
                    Arc::new(RecordingNormalizer {
                        label: pw_label,
                        log: Arc::clone(&pw_log),
                    }),
                )],
                Vec::new(),
            )
        };

        let p_global = mk_src(
            "acme/p-global",
            1,
            ScopeTier::Global,
            "alpha",
            "alpha:p-global",
            "alpha",
            "alpha:p-global",
            vec![
                pipeline_node(
                    "hya.rewriter/alpha",
                    "acme/p-global",
                    ScopeTier::Global,
                    &[],
                    &["acme/q-global"],
                ),
                pipeline_node(
                    "hya.post_write/alpha",
                    "acme/p-global",
                    ScopeTier::Global,
                    &[],
                    &["acme/q-global"],
                ),
            ],
        );
        let q_global = mk_src(
            "acme/q-global",
            2,
            ScopeTier::Global,
            "alpha",
            "alpha:q-global",
            "alpha",
            "alpha:q-global",
            Vec::new(),
        );
        let r_project = mk_src(
            "acme/r-project",
            3,
            ScopeTier::Project,
            "alpha",
            "alpha:r-project",
            "alpha",
            "alpha:r-project",
            Vec::new(),
        );
        let cyc_1 = mk_src(
            "acme/cyc-1",
            4,
            ScopeTier::Global,
            "alpha",
            "alpha:cyc-1",
            "alpha",
            "alpha:cyc-1",
            vec![
                pipeline_node(
                    "hya.rewriter/alpha",
                    "acme/cyc-1",
                    ScopeTier::Global,
                    &[],
                    &["acme/cyc-2"],
                ),
                pipeline_node(
                    "hya.post_write/alpha",
                    "acme/cyc-1",
                    ScopeTier::Global,
                    &[],
                    &["acme/cyc-2"],
                ),
            ],
        );
        let cyc_2 = mk_src(
            "acme/cyc-2",
            5,
            ScopeTier::Global,
            "alpha",
            "alpha:cyc-2",
            "alpha",
            "alpha:cyc-2",
            vec![
                pipeline_node(
                    "hya.rewriter/alpha",
                    "acme/cyc-2",
                    ScopeTier::Global,
                    &[],
                    &["acme/cyc-1"],
                ),
                pipeline_node(
                    "hya.post_write/alpha",
                    "acme/cyc-2",
                    ScopeTier::Global,
                    &[],
                    &["acme/cyc-1"],
                ),
            ],
        );
        let b_two = mk_src(
            "acme/b-two",
            6,
            ScopeTier::Global,
            "beta",
            "beta:b-two",
            "beta",
            "beta:b-two",
            vec![
                pipeline_node(
                    "hya.rewriter/beta",
                    "acme/b-two",
                    ScopeTier::Global,
                    &[],
                    &["acme/b-one"],
                ),
                pipeline_node(
                    "hya.post_write/beta",
                    "acme/b-two",
                    ScopeTier::Global,
                    &[],
                    &["acme/b-one"],
                ),
            ],
        );
        let b_one = mk_src(
            "acme/b-one",
            7,
            ScopeTier::Global,
            "beta",
            "beta:b-one",
            "beta",
            "beta:b-one",
            Vec::new(),
        );

        let reg = registry();
        reg.refresh(|c| {
            c.upsert_sources(vec![
                b_two, b_one, p_global, q_global, r_project, cyc_1, cyc_2,
            ])
        })
        .unwrap();
        let binding = reg.bind_turn(Path::new(".")).unwrap();

        assert!(binding.mount_table().get("hya.rewriter/default").is_none());
        assert!(
            binding
                .mount_table()
                .get("hya.post_write/default")
                .is_none()
        );
        assert!(
            binding
                .mount_table()
                .diagnostics()
                .iter()
                .any(|d| matches!(d, MountDiagnostic::PipelineCycle { point, .. } if point == "hya.rewriter/alpha"))
        );
        assert!(
            binding
                .mount_table()
                .diagnostics()
                .iter()
                .any(|d| matches!(d, MountDiagnostic::PipelineCycle { point, .. } if point == "hya.post_write/alpha"))
        );

        let model = ModelRef::new("test/model");
        let proj = hya_domain::domain::Projection::default();
        let cx = crate::tool::rewrite::RewriteCtx {
            session: SessionId::new(),
            message: hya_domain::domain::MessageId::new(),
            model: &model,
            projection: &proj,
            window: None,
            overhead_tokens: 0,
            pressure: None,
            workdir: Path::new("."),
            token_accounting: hya_domain::domain::context_tokens::TokenAccountingMode::default(),
            log: &DummySessionLog,
            transcript: &DummyTranscript,
            models: None,
            hooks: None,
            todo_offered: false,
        };
        for rw in binding.rewriters() {
            let _ = rw.before_round(cx).await;
        }
        let _ = binding
            .post_write()
            .normalize(Path::new("."), Path::new("lib.rs"))
            .await;

        let expected = vec![
            "alpha:r-project",
            "alpha:q-global",
            "alpha:p-global",
            "beta:b-one",
            "beta:b-two",
        ];
        assert_eq!(*lock(&rw_log), expected);
        assert_eq!(*lock(&pw_log), expected);
    }

    #[tokio::test]
    async fn explicit_mounts_dispatch_canonical_event_close_headless_and_evict_session() {
        struct LifecycleHook {
            id: &'static str,
            points: Vec<HookPoint>,
            log: Arc<Mutex<Vec<String>>>,
        }
        impl NativeHook for LifecycleHook {
            fn id(&self) -> &str {
                self.id
            }
            fn hook_points(&self) -> &[HookPoint] {
                &self.points
            }
            fn on_event(&self, _env: &hya_domain::domain::Envelope) {
                lock(&self.log).push(format!("event:{}", self.id));
            }
            fn evict_session(&self, _session: SessionId) {
                lock(&self.log).push(format!("evict:{}", self.id));
            }
            fn session_end<'a>(
                &'a self,
                _i: crate::hooks::NativeSessionLifecycleInput,
            ) -> BoxFuture<'a, Result<(), HostError>> {
                Box::pin(async move {
                    lock(&self.log).push(format!("session_end:{}", self.id));
                    Ok(())
                })
            }
            fn session_close<'a>(
                &'a self,
                _i: crate::hooks::NativeSessionCloseInput,
            ) -> BoxFuture<'a, Result<(), HostError>> {
                Box::pin(async move {
                    lock(&self.log).push(format!("session_close:{}", self.id));
                    Ok(())
                })
            }
            fn headless_run<'a>(
                &'a self,
                _i: crate::hooks::NativeHeadlessRunInput,
            ) -> BoxFuture<'a, Result<Option<String>, HostError>> {
                Box::pin(async move {
                    lock(&self.log).push(format!("headless:{}", self.id));
                    Ok(Some(self.id.to_owned()))
                })
            }
        }

        let log = Arc::new(Mutex::new(Vec::new()));
        let event_node = MountNode::new(
            "hya.hook/event",
            "hya/session-title",
            MountTopology::FanOut,
            ExecutionMode::Scoped,
            ScopeTier::Global,
        );
        let end_node = MountNode::new(
            "hya.hook/session.end",
            "hya/multi-agent",
            MountTopology::FanOut,
            ExecutionMode::Scoped,
            ScopeTier::Global,
        );
        let title = RuntimeSource::new(
            RuntimeSourceId::bundle("hya/session-title"),
            [1; 32],
            Arc::new(()),
            Vec::new(),
        )
        .with_explicit_mounts(true)
        .with_mount_nodes(vec![
            event_node,
            pipeline_node(
                "hya.hook/run.headless",
                "hya/session-title",
                ScopeTier::Global,
                &[],
                &["hya/multi-agent"],
            ),
        ])
        .with_native_integrations(
            vec![HookEntry::new(Arc::new(LifecycleHook {
                id: "session-title",
                points: vec![HookPoint::EventObserve, HookPoint::HeadlessRun],
                log: Arc::clone(&log),
            }))],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        let multi = RuntimeSource::new(
            RuntimeSourceId::bundle("hya/multi-agent"),
            [2; 32],
            Arc::new(()),
            Vec::new(),
        )
        .with_explicit_mounts(true)
        .with_mount_nodes(vec![
            pipeline_node(
                "hya.hook/session.close.before",
                "hya/multi-agent",
                ScopeTier::Global,
                &[],
                &[],
            ),
            pipeline_node(
                "hya.hook/run.headless",
                "hya/multi-agent",
                ScopeTier::Global,
                &[],
                &[],
            ),
            end_node,
        ])
        .with_native_integrations(
            vec![HookEntry::new(Arc::new(LifecycleHook {
                id: "multi-agent",
                points: vec![
                    HookPoint::SessionClose,
                    HookPoint::HeadlessRun,
                    HookPoint::SessionEnd,
                ],
                log: Arc::clone(&log),
            }))],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );
        // Permission-only bundle with explicit_mounts = true (does NOT mount hya.hook/session.end):
        // its `evict_session` MUST still run on `session_end` without leaking, while its
        // `session_end` callback is NOT invoked and no phantom `hya.hook/session.end` is projected.
        let perm_only = RuntimeSource::new(
            RuntimeSourceId::bundle("hya/workspace-files"),
            [3; 32],
            Arc::new(()),
            Vec::new(),
        )
        .with_explicit_mounts(true)
        .with_mount_nodes(vec![pipeline_node(
            "hya.hook/permission.ask",
            "hya/workspace-files",
            ScopeTier::Global,
            &[],
            &[],
        )])
        .with_native_integrations(
            vec![HookEntry::new(Arc::new(LifecycleHook {
                id: "workspace-files",
                points: vec![HookPoint::PermissionAsk],
                log: Arc::clone(&log),
            }))],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );

        let reg = registry();
        reg.refresh(|c| c.upsert_sources(vec![title, multi, perm_only]))
            .unwrap();
        let binding = reg.bind_turn(Path::new(".")).unwrap();
        let table = binding.mount_table();

        // Only `hya/multi-agent` is on `hya.hook/session.end` — no phantom entry for `workspace-files`.
        let end_providers: Vec<&str> = table
            .fan_out("hya.hook/session.end")
            .unwrap()
            .providers
            .iter()
            .map(|n| n.provider_id.as_str())
            .collect();
        assert_eq!(end_providers, vec!["hya/multi-agent"]);
        assert!(table.fan_out("hya.hook/event").is_some());
        assert!(table.pipeline("hya.hook/session.close.before").is_some());
        assert!(table.pipeline("hya.hook/run.headless").is_some());

        let chain = HookChain::new(binding.bundle_hooks_for_agent(crate::BARE_AGENT_ID));
        let session = SessionId::new();
        assert!(chain.observes(false));
        chain.dispatch_legacy_event(&hya_domain::domain::Envelope {
            seq: hya_domain::domain::EventSeq(1),
            ts_millis: 0,
            event: hya_domain::domain::Event::SessionUnreverted {
                session,
                files: Vec::new(),
            },
        });
        chain
            .session_close(crate::hooks::NativeSessionCloseInput { session })
            .await
            .unwrap();
        let headless = chain
            .headless_run(crate::hooks::NativeHeadlessRunInput {
                session,
                phase: crate::hooks::HeadlessRunPhase::End,
            })
            .await;
        assert_eq!(headless, vec!["multi-agent", "session-title"]);

        chain.session_end(session).await;

        let events = lock(&log).clone();
        assert!(events.contains(&"event:session-title".to_owned()));
        assert!(events.contains(&"session_close:multi-agent".to_owned()));
        assert!(events.contains(&"evict:workspace-files".to_owned()));
        assert!(events.contains(&"evict:multi-agent".to_owned()));
        assert!(events.contains(&"evict:session-title".to_owned()));
        assert!(events.contains(&"session_end:multi-agent".to_owned()));
        assert!(!events.contains(&"session_end:workspace-files".to_owned()));
    }
}
