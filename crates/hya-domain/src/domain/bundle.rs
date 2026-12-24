//! Prepared installable bundle value types, API templates, and CLI declarations.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::domain::AgentName;
use crate::domain::bus_mount::PreparedBundleMounts;

/// `can_spawn` entry that grants every non-private agent of the catalog.
pub const SPAWN_ANY_AGENT: &str = "*";
/// Maximum UTF-8 byte length of a path template.
pub const MAX_API_PATH_BYTES: usize = 256;
/// Maximum number of segments in a path template.
pub const MAX_API_PATH_SEGMENTS: usize = 16;
/// Maximum byte length of a path parameter name.
pub const MAX_API_PARAM_NAME_BYTES: usize = 64;
/// Maximum byte length of a concrete request path (below the bundle mount).
pub const MAX_API_REQUEST_PATH_BYTES: usize = 4096;

str_enum! {
    #[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
    PreparedBundleKind { Bundle => "Bundle" };
    #[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)] #[serde(rename_all = "snake_case")]
    PreparedRuntimeKind { #[default] Static => "static", Js => "js", Native => "native" };
    #[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)] #[serde(rename_all = "snake_case")]
    PreparedServiceRunIn { #[default] All => "all", Server => "server" };
    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(rename_all = "snake_case")]
    PreparedJsRuntimeMode { Managed => "managed", Process => "process", Claude => "claude" };
    #[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)] #[serde(rename_all = "snake_case")]
    PreparedNativeCapability { Tools => "tools", Hooks => "hooks", Rewriters => "rewriters", Services => "services", Drivers => "drivers", Schemas => "schemas", Apis => "apis", Providers => "providers" };
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)] #[serde(rename_all = "snake_case")]
    PreparedProcessKind { Rust => "rust", Bun => "bun", Claude => "claude" };
    #[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
    ExportKind { Tool => "tool", Skill => "skill", Command => "command", Mcp => "mcp", Hook => "hook", Extension => "extension" };
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)] #[serde(rename_all = "UPPERCASE")]
    ApiMethod { Get => "GET", Post => "POST", Put => "PUT", Patch => "PATCH", Delete => "DELETE" };
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)] #[serde(rename_all = "snake_case")]
    ApiScope { Session => "session", Global => "global" };
}

/// Source role controlling selector visibility.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRole {
    /// Primary/main agent.
    Main,
    /// Child-only agent (manifest `"subagent"`).
    #[serde(rename = "subagent")]
    Child,
}

/// Harness tool plane requested by a bundle's agents.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BundleToolPlane {
    /// Internal-public tool plane (default).
    #[default]
    InternalPublic,
    /// Full Harness plane (trusted first-party bundles only).
    Full,
}

/// How a reported episode's terminal handoff document is written.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffPolicy {
    /// Written by summarizer model.
    #[default]
    Model,
    /// Deterministic projection-derived document.
    Deterministic,
}

/// One segment of a parsed path template.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApiTemplateSegment {
    /// Literal segment compared byte-for-byte.
    Literal(String),
    /// `{name}` parameter matching any non-empty segment.
    Param(String),
}

/// [`CliCommand::database`]: `false` (default), `true`, or `read`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CliDatabase {
    /// Headless in-memory store.
    #[default]
    None,
    /// Claim `--db`, or route through owning server.
    Write,
    /// Open `--db` read-only for Project lookup.
    Read,
}

/// JSON type of a parsed [`CliArg`].
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CliValue {
    /// String.
    #[default]
    String,
    /// Unsigned 32-bit integer.
    Integer,
    /// Boolean flag.
    Flag,
    /// Repeatable string list.
    List,
    /// Existing session id.
    Session,
}

/// A global `hya` flag a [`CliRoutedRefusal`] can name.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CliGlobalFlag {
    /// `--pure`.
    Pure,
    /// `--yolo`.
    Yolo,
}

impl AgentRole {
    /// Compat/TUI selector mode (`"primary"` or `"subagent"`).
    #[must_use]
    pub const fn selector_mode(self) -> &'static str {
        match self {
            Self::Main => "primary",
            Self::Child => "subagent",
        }
    }
}
impl BundleToolPlane {
    /// Whether this is the default plane.
    #[must_use]
    pub const fn is_internal_public(&self) -> bool {
        matches!(self, Self::InternalPublic)
    }
}
impl HandoffPolicy {
    /// Whether this is the default policy.
    #[must_use]
    pub const fn is_model(&self) -> bool {
        matches!(self, Self::Model)
    }
}
impl CliDatabase {
    fn is_none(&self) -> bool {
        *self == Self::None
    }
}
impl CliValue {
    fn is_string(&self) -> bool {
        *self == Self::String
    }
}
impl Serialize for CliDatabase {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::None => s.serialize_bool(false),
            Self::Write => s.serialize_bool(true),
            Self::Read => s.serialize_str("read"),
        }
    }
}
impl<'de> Deserialize<'de> for CliDatabase {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            B(bool),
            S(String),
        }
        match Repr::deserialize(d)? {
            Repr::B(false) => Ok(Self::None),
            Repr::B(true) => Ok(Self::Write),
            Repr::S(s) if s == "read" => Ok(Self::Read),
            Repr::S(s) => Err(serde::de::Error::custom(format!(
                "invalid database mode `{s}`"
            ))),
        }
    }
}
impl ApiMethod {
    /// Every supported method, in canonical order.
    pub const ALL: [Self; 5] = [Self::Get, Self::Post, Self::Put, Self::Patch, Self::Delete];
    /// Parse an upper-case method name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.as_str() == name)
    }
}
impl ApiScope {
    /// Parse a lower-case scope name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        [Self::Session, Self::Global]
            .into_iter()
            .find(|s| s.as_str() == name)
    }
}
macro_rules! impl_display_as_str {
    ($($t:ty),+) => {$(impl fmt::Display for $t { fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(self.as_str()) } })+};
}
impl_display_as_str!(PreparedBundleKind, ApiMethod, ApiScope, ApiPathTemplate);

pub_struct! {
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    BundleIdentity { id: String, version: String, publisher: String };
    #[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)] #[serde(default, deny_unknown_fields)]
    ModelPolicy { model: Option<String>, category: Option<String>, reasoning: Option<String> };
    #[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)] #[serde(default, deny_unknown_fields)]
    ResourceView { allow: Vec<String>, deny: Vec<String>, aliases: BTreeMap<String, String>, namespace: Option<String> };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    PreparedAgent {
        id: AgentName, description: Option<String>, role: AgentRole, color: Option<String>,
        prompt: Option<String>, prompt_source: Option<String>, prompt_digest: Option<String>,
        model_policy: ModelPolicy, workdir: Option<String>, resource_view: ResourceView,
        can_spawn: Vec<AgentName>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")] private: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] advertise: Vec<String>,
        #[serde(default, skip_serializing_if = "HandoffPolicy::is_model")] handoff: HandoffPolicy,
        hook_refs: Vec<String>,
    };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    PreparedResource {
        local_id: String, stable_id: String, source_path: String, digest: String, content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")] binary_base64: Option<String>,
        aliases: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] overrides: Option<String>,
    };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    PreparedCheck { command: Vec<String>, timeout_secs: u64 };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    PreparedBundleProfile {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")] description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] default_agent: Option<AgentName>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")] config: BTreeMap<String, serde_json::Value>,
    };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    PreparedServices { #[serde(default)] run_in: PreparedServiceRunIn };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    PreparedNativeArtifact { target: String, abi_version: u32, abi_digest: String, rustc: String, library_sha256: String };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    PreparedRuntime {
        kind: PreparedRuntimeKind,
        #[serde(default, skip_serializing_if = "Option::is_none")] mode: Option<PreparedJsRuntimeMode>,
        #[serde(default, skip_serializing_if = "Option::is_none")] entry: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] abi_version: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")] crate_dir: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] library: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] native_artifact: Option<PreparedNativeArtifact>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] capabilities: Vec<PreparedNativeCapability>,
    };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    PreparedTuiExtension { api_version: u32, entry: String, sdk: String, permissions: Vec<String> };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    PreparedSchema { scheme: String, tool: String, writable: bool };
    #[derive(Clone, Debug, Eq, PartialEq)]
    PreparedBundleSchemas { bundle_id: String, schemas: Vec<PreparedSchema> };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    PreparedApi {
        id: String, method: ApiMethod, scope: ApiScope, path: String, description: String,
        #[serde(default, skip_serializing_if = "Option::is_none")] request_schema: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] response_schema: Option<String>,
    };
    #[derive(Clone, Debug, Eq, PartialEq)]
    PreparedBundleApis { bundle_id: String, apis: Vec<PreparedApi> };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    PreparedPermissionMode { id: String, title: String, description: String };
    #[derive(Clone, Debug, Eq, PartialEq)]
    PreparedBundlePermissionModes { bundle_id: String, modes: Vec<PreparedPermissionMode> };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    PreparedProcessExtension {
        kind: PreparedProcessKind, command: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] timeout_ms: Option<u64>,
    };
    #[derive(Clone, Debug, Eq, PartialEq)]
    PreparedBundleProcess { bundle_id: String, process: PreparedProcessExtension };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    CliCommand {
        name: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] parent: Vec<String>,
        #[serde(default, skip_serializing_if = "String::is_empty")] about: String,
        #[serde(default, skip_serializing_if = "Option::is_none")] driver: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] api: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] args: Vec<CliArg>,
        #[serde(default, skip_serializing_if = "CliDatabase::is_none")] database: CliDatabase,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] routed_refuse: Vec<CliRoutedRefusal>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] subcommands: Vec<CliCommand>,
    };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    CliArg {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")] long: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] short: Option<char>,
        #[serde(default, skip_serializing_if = "CliValue::is_string")] value: CliValue,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")] required: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")] default: Option<String>,
        #[serde(default, skip_serializing_if = "String::is_empty")] help: String,
        #[serde(default, skip_serializing_if = "Option::is_none")] value_name: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] aliases: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] conflicts_with: Vec<String>,
    };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    CliRoutedRefusal {
        #[serde(default, skip_serializing_if = "Option::is_none")] arg: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] flag: Option<CliGlobalFlag>,
        reason: String,
    };
    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)] #[serde(deny_unknown_fields)]
    Bundle {
        format_version: u32, identity: BundleIdentity,
        #[serde(default, skip_serializing_if = "Option::is_none")] check: Option<PreparedCheck>,
        #[serde(default, skip_serializing_if = "Option::is_none")] namespace: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] overrides: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] requires: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")] default_agent: Option<AgentName>,
        #[serde(default, skip_serializing_if = "BundleToolPlane::is_internal_public")] tool_plane: BundleToolPlane,
        #[serde(default, skip_serializing_if = "Option::is_none")] profile: Option<PreparedBundleProfile>,
        #[serde(default, skip_serializing_if = "Option::is_none")] services: Option<PreparedServices>,
        #[serde(default, skip_serializing_if = "Option::is_none")] mounts: Option<PreparedBundleMounts>,
        digest: String, agents: Vec<PreparedAgent>, tools: Vec<PreparedResource>, skills: Vec<PreparedResource>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] commands: Vec<PreparedResource>,
        mcp: Vec<PreparedResource>, hooks: Vec<PreparedResource>, extensions: Vec<PreparedResource>,
        #[serde(default, skip_serializing_if = "Option::is_none")] tui: Option<PreparedTuiExtension>,
        schemas: Vec<PreparedSchema>, process: Option<PreparedProcessExtension>,
        #[serde(default, skip_serializing_if = "Option::is_none")] runtime: Option<PreparedRuntime>,
        apis: Vec<PreparedApi>, permission_modes: Vec<PreparedPermissionMode>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")] cli: Vec<CliCommand>,
    };
}

impl PreparedResource {
    /// Decode this resource's original source bytes for materialization.
    pub fn source_bytes(&self) -> Result<Vec<u8>, base64::DecodeError> {
        use base64::Engine as _;
        self.binary_base64.as_ref().map_or_else(
            || Ok(self.content.as_bytes().to_vec()),
            |e| base64::engine::general_purpose::STANDARD.decode(e),
        )
    }
}

macro_rules! bundle_getters {
    ($($name:ident -> $ret:ty : |$s:ident| $body:expr;)*) => {
        impl Bundle { $(#[doc = concat!("Accessor for `", stringify!($name), "`.")] #[must_use] pub fn $name(&self) -> $ret { let $s = self; $body })* }
    };
}
bundle_getters! {
    identity -> &BundleIdentity : |s| &s.identity;
    digest -> &str : |s| &s.digest;
    namespace -> &str : |s| s.namespace.as_deref().unwrap_or_else(|| s.identity.id.rsplit('/').next().unwrap_or_default());
    check -> Option<&PreparedCheck> : |s| s.check.as_ref();
    profile -> Option<&PreparedBundleProfile> : |s| s.profile.as_ref();
    service_run_in -> PreparedServiceRunIn : |s| s.services.as_ref().map_or(PreparedServiceRunIn::All, |v| v.run_in);
    mounts -> Option<&PreparedBundleMounts> : |s| s.mounts.as_ref();
    agents -> &[PreparedAgent] : |s| &s.agents;
    tui -> Option<&PreparedTuiExtension> : |s| s.tui.as_ref();
    tools -> &[PreparedResource] : |s| &s.tools;
    skills -> &[PreparedResource] : |s| &s.skills;
    commands -> &[PreparedResource] : |s| &s.commands;
    mcp -> &[PreparedResource] : |s| &s.mcp;
    hooks -> &[PreparedResource] : |s| &s.hooks;
    extensions -> &[PreparedResource] : |s| &s.extensions;
    runtime -> Option<&PreparedRuntime> : |s| s.runtime.as_ref();
    cli -> &[CliCommand] : |s| &s.cli;
    overrides -> Option<&str> : |s| s.overrides.as_deref();
    requires -> &[String] : |s| &s.requires;
    default_agent -> Option<&AgentName> : |s| s.default_agent.as_ref();
}
impl Bundle {
    /// Bundle kind exposed to catalogs.
    pub const fn kind(&self) -> PreparedBundleKind {
        PreparedBundleKind::Bundle
    }
    /// Requested tool plane declared by this bundle's manifest.
    #[must_use]
    pub const fn tool_plane(&self) -> BundleToolPlane {
        self.tool_plane
    }
    /// Resources of a selected family.
    pub fn resources(&self, kind: ExportKind) -> &[PreparedResource] {
        match kind {
            ExportKind::Tool => &self.tools,
            ExportKind::Skill => &self.skills,
            ExportKind::Command => &self.commands,
            ExportKind::Mcp => &self.mcp,
            ExportKind::Hook => &self.hooks,
            ExportKind::Extension => &self.extensions,
        }
    }
}

/// Validated endpoint path template such as `/items/{id}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiPathTemplate {
    raw: String,
    segments: Vec<ApiTemplateSegment>,
}
impl ApiPathTemplate {
    /// Parse and validate `template`.
    pub fn parse(tpl: &str) -> Result<Self, String> {
        if tpl.len() > MAX_API_PATH_BYTES {
            return Err(format!("must be at most {MAX_API_PATH_BYTES} bytes"));
        }
        let rest = tpl
            .strip_prefix('/')
            .ok_or_else(|| "must start with `/`".to_string())?;
        if rest.is_empty() {
            return Err("must name at least one segment".into());
        }
        let (mut segments, mut params) = (Vec::new(), BTreeSet::new());
        for seg in rest.split('/') {
            if segments.len() == MAX_API_PATH_SEGMENTS {
                return Err(format!(
                    "must have at most {MAX_API_PATH_SEGMENTS} segments"
                ));
            }
            if seg.is_empty() {
                return Err("must not contain empty segments or a trailing `/`".into());
            }
            if let Some(n) = seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                let valid = n.len() <= MAX_API_PARAM_NAME_BYTES
                    && n.bytes()
                        .next()
                        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                    && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
                if !valid {
                    return Err(format!(
                        "parameter `{{{n}}}` must be named `[A-Za-z_][A-Za-z0-9_]*` (at most {MAX_API_PARAM_NAME_BYTES} bytes)"
                    ));
                }
                if !params.insert(n) {
                    return Err(format!("parameter `{{{n}}}` appears more than once"));
                }
                segments.push(ApiTemplateSegment::Param(n.into()));
            } else if !matches!(seg, "." | "..")
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            {
                segments.push(ApiTemplateSegment::Literal(seg.into()));
            } else {
                return Err(format!(
                    "segment `{seg}` must be a `[A-Za-z0-9._-]+` literal (not `.` or `..`) or a whole-segment `{{name}}` parameter"
                ));
            }
        }
        Ok(Self {
            raw: tpl.into(),
            segments,
        })
    }
    /// The template text as declared.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.raw
    }
    /// Parsed segments.
    #[must_use]
    pub fn segments(&self) -> &[ApiTemplateSegment] {
        &self.segments
    }
    /// Whether some concrete path matches both `self` and `other`.
    #[must_use]
    pub fn overlaps(&self, other: &Self) -> bool {
        self.segments.len() == other.segments.len()
            && self.segments.iter().zip(&other.segments).all(|p| !matches!(p, (ApiTemplateSegment::Literal(a), ApiTemplateSegment::Literal(b)) if a != b))
    }
    /// Match percent-decoded request `segments`, returning parameter bindings.
    #[must_use]
    pub fn match_segments(&self, segs: &[String]) -> Option<BTreeMap<String, String>> {
        if segs.len() != self.segments.len() {
            return None;
        }
        let mut params = BTreeMap::new();
        for (tpl, act) in self.segments.iter().zip(segs) {
            match tpl {
                ApiTemplateSegment::Literal(l) if l == act => {}
                ApiTemplateSegment::Param(n) if !act.is_empty() => {
                    params.insert(n.clone(), act.clone());
                }
                _ => return None,
            }
        }
        Some(params)
    }
}

/// Split a concrete request path into percent-decoded segments.
pub fn split_request_path(path: &str) -> Result<Vec<String>, String> {
    if path.len() > MAX_API_REQUEST_PATH_BYTES {
        return Err(format!(
            "path must be at most {MAX_API_REQUEST_PATH_BYTES} bytes"
        ));
    }
    let rest = path
        .strip_prefix('/')
        .ok_or_else(|| "path must start with `/`".to_string())?;
    if path.contains(['?', '#']) {
        return Err("path must not contain `?` or `#`".into());
    }
    rest.split('/').map(percent_decode).collect()
}
fn percent_decode(seg: &str) -> Result<String, String> {
    let hex = |b: u8| (b as char).to_digit(16).map(|v| v as u8);
    let (b, mut out, mut i) = (seg.as_bytes(), Vec::with_capacity(seg.len()), 0);
    while i < b.len() {
        if b[i] == b'%' {
            let (Some(h), Some(l)) = (
                b.get(i + 1).copied().and_then(hex),
                b.get(i + 2).copied().and_then(hex),
            ) else {
                return Err(format!("invalid percent escape in path segment `{seg}`"));
            };
            out.push(h << 4 | l);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| format!("path segment `{seg}` is not UTF-8 after percent-decoding"))
}
