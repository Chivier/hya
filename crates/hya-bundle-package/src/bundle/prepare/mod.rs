//! Bundle source preparation for hyabundle v2.

#[cfg(test)]
mod resources {
    pub(super) use super::SourceToolDescriptor;
}
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use hya_domain::domain::AgentName;
use hya_domain::domain::bus_mount::{
    CapabilitySpecDecl, ExecutionMode, MountConsumeDecl, MountExportDecl, MountPoint,
    MountTopology, PreparedBundleMounts,
};
use serde::{Deserialize, de::IgnoredAny};
use serde_json::Value;

use crate::bundle::validation::{
    PREPARED_FORMAT_VERSION, RESERVED_OVERRIDE_TOOLS, digest_bytes, native_v3_hooks,
    normalize_js_entry, normalize_source_path, resource_order, set_bundle_digest, validate_apis,
    validate_cli, validate_hook_local_id, validate_identity, validate_mounts,
    validate_override_target, validate_overrides, validate_permission_modes, validate_process, validate_relations,
    validate_resource_views, validate_schemas, validate_tui,
};
use crate::bundle::{
    AgentRole, ApiMethod, ApiScope, Bundle, BundleError, BundleIdentity, BundleSource,
    BundleToolPlane, ChatParamsScope, CliCommand, HandoffPolicy, ModelPolicy, NativeV3Encoding,
    NativeV3Interface, NativeV3Metadata, PreparedAgent, PreparedApi, PreparedBundleProfile,
    PreparedCatalog, PreparedCheck, PreparedJsRuntimeMode, PreparedNativeCapability,
    PreparedPermissionMode, PreparedProcessExtension, PreparedProcessKind, PreparedResource,
    PreparedRuntime, PreparedRuntimeKind, PreparedSchema, PreparedServiceRunIn, PreparedServices,
    PreparedTuiExtension, Res, ResourceView, SourceFile, all_resources, bail_manifest, check_all,
    closure_paths, ensure_manifest, invalid_manifest, prepare_native_v3_metadata,
    require_native_abi,
};

use super::{validate_bundle_profile, validate_services};

const MAX_COMMAND_BYTES: usize = 256 * 1024;
fn default_check_timeout() -> u64 {
    120
}
fn present_string<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}
macro_rules! manifest_dto {
    ($($(#[$sm:meta])* $vis:vis struct $name:ident { $($(#[$fm:meta])* $fvis:vis $f:ident: $t:ty),* $(,)? })*) => {
        $(
            #[derive(Debug, Deserialize)]
            #[serde(deny_unknown_fields)]
            $(#[$sm])*
            $vis struct $name { $($(#[$fm])* $fvis $f: $t,)* }
        )*
    };
}

manifest_dto! {
    #[derive(Clone)]
    pub struct SourceTuiExtension {
        pub api_version: u32,
        pub entry: String,
        pub sdk: String,
        #[serde(default)] pub permissions: Vec<String>,
    }
    struct SourceCheck {
        command: Vec<String>,
        #[serde(default = "default_check_timeout")] timeout_secs: u64,
    }
    struct SourceManifest {
        #[allow(dead_code)] kind: String,
        #[serde(default)] schema_version: Option<u32>,
        #[serde(default)] version_ref: Option<String>,
        identity: BundleIdentity,
        #[serde(default)] runtime: Option<SourceRuntime>,
        #[serde(default)] mounts: Option<SourceMounts>,
        #[serde(default)] profile: Option<PreparedBundleProfile>,
        #[serde(default)] services: Option<PreparedServices>,
        #[serde(default)] check: Option<SourceCheck>,
        #[serde(default)] namespace: Option<String>,
        #[serde(default)] overrides: Option<String>,
        #[serde(default)] requires: Vec<String>,
        #[serde(default)] default_agent: Option<String>,
        #[serde(default)] tool_plane: BundleToolPlane,
        #[serde(default)] schemas: Vec<SourceSchema>,
        #[serde(default)] resources: SourceResources,
        #[serde(default)] assets: Vec<SourceResource>,
        #[serde(default)] apis: Vec<SourceApi>,
        #[serde(default)] permission_modes: Vec<SourcePermissionMode>,
        #[serde(default)] tui: Option<SourceTuiExtension>,
        #[serde(default)] agents: Vec<SourceAgentSpec>,
        #[serde(default, rename = "channels")] removed_templates: Option<IgnoredAny>,
        #[serde(default)] cli: Vec<CliCommand>,
    }
    #[derive(Default)] #[serde(default)]
    struct SourceMounts {
        exports: Vec<SourceMountExport>,
        consumes: Vec<SourceMountConsume>,
    }
    struct SourceMountExport {
        point: MountPoint,
        #[serde(default)] topology: Option<MountTopology>,
        #[serde(default)] mode: Option<ExecutionMode>,
        #[serde(default)] replaces: Vec<String>,
        #[serde(default)] before: Vec<String>,
        #[serde(default)] after: Vec<String>,
        #[serde(default)] contract: Option<CapabilitySpecDecl>,
        #[serde(default)] streams: bool,
        #[serde(default)] schema_version: Option<u32>,
        #[serde(default)] schema_sha256: Option<String>,
    }
    struct SourceMountConsume {
        #[serde(default)] point: Option<MountPoint>,
        #[serde(default)] contract: Option<CapabilitySpecDecl>,
        #[serde(default)] optional: bool,
    }
    #[derive(Default)] #[serde(default)]
    struct SourceRuntime {
        kind: PreparedRuntimeKind,
        mode: Option<PreparedJsRuntimeMode>,
        entry: Option<String>,
        command: Vec<String>,
        timeout_ms: Option<u64>,
        abi_version: Option<u32>,
        encoding: Option<NativeV3Encoding>,
        required_interfaces: Vec<NativeV3Interface>,
        optional_interfaces: Vec<NativeV3Interface>,
        crate_dir: Option<String>,
        library: Option<String>,
        capabilities: Vec<PreparedNativeCapability>,
    }
    struct SourceApi {
        id: String, method: ApiMethod, scope: ApiScope, path: String,
        #[serde(default)] description: String,
        #[serde(default)] request_schema: Option<String>,
        #[serde(default)] response_schema: Option<String>,
    }
    struct SourcePermissionMode { id: String, title: String, #[serde(default)] description: String }
    struct SourceSchema { scheme: String, tool: String, #[serde(default)] writable: bool }
    #[derive(Default)] #[serde(default)]
    struct SourceAgentSpec {
        path: Option<String>,
        #[serde(deserialize_with = "present_string")] id: Option<String>,
        name: Option<String>, description: Option<String>, role: Option<AgentRole>, color: Option<String>,
        prompt: Option<String>, model_policy: ModelPolicy, workdir: Option<String>,
        spawn_lifecycle: Option<IgnoredAny>, resource_profile: Option<Value>, resource_view: ResourceView,
        can_spawn: Vec<String>, private: bool, advertise: Vec<Value>, handoff: HandoffPolicy,
        hook_refs: Vec<String>, harness_access: Option<IgnoredAny>,
    }
    #[derive(Default)] #[serde(default)]
    struct SourceResources {
        tools: Vec<SourceResource>, skills: Vec<SourceResource>, mcp: Vec<SourceResource>,
        hooks: Vec<SourceResource>, commands: Vec<SourceResource>,
    }
    struct SourceResource {
        id: String, path: String, #[serde(default)] aliases: Vec<String>, #[serde(default)] overrides: Option<String>,
    }
    #[derive(Default)] #[serde(default)]
    struct SourceMcpServer {
        command: Vec<String>, #[allow(dead_code)] env: Option<BTreeMap<String, String>>,
        url: Option<String>, headers: Option<BTreeMap<String, String>>, transport: Option<String>,
        #[allow(dead_code)] enabled: Option<bool>, timeout_ms: Option<u64>,
    }
    #[derive(Default)] #[serde(default)]
    struct SourceToolEntrypoint { js: Option<String>, #[allow(dead_code)] native: Option<String>, #[allow(dead_code)] rpc: Option<String> }
    #[derive(Default)] #[serde(default)]
    struct SourceToolView { #[allow(dead_code)] inject: Option<SourceToolInject>, #[allow(dead_code)] undeniable: bool }
    struct SourceToolDescriptor {
        #[serde(default)] schema_version: Option<u32>, name: String, description: String,
        #[allow(dead_code)] #[serde(default)] permission: Option<SourceToolPermission>,
        #[allow(dead_code)] #[serde(default)] effects: Option<hya_domain::domain::effects::EffectSelector>,
        #[serde(default)] aliases: Vec<SourceToolAlias>,
        #[allow(dead_code)] #[serde(default)] prompt_hint: Option<String>,
        #[allow(dead_code)] #[serde(default)] protected: bool,
        #[serde(default)] parameters: Option<Value>,
        #[serde(default)] entrypoint: Option<SourceToolEntrypoint>,
        #[serde(default)] overrides: Option<String>,
        #[allow(dead_code)] #[serde(default)] view: Option<SourceToolView>,
        #[allow(dead_code)] #[serde(default)] file_operations_rule: Option<String>,
    }
    struct SourceToolCollection { #[serde(default)] schema_version: Option<u32>, tools: Vec<SourceToolDescriptor> }
    struct SourceHookEntry {
        event: String, #[serde(default)] matcher: Option<String>,
        #[serde(default)] mode: Option<hya_domain::domain::hook_matcher::HookMode>,
        handler: SourceHookHandler, #[serde(default)] failure_mode: Option<SourceHookFailureMode>,
        #[serde(default)] timeout_ms: Option<u64>,
    }
    struct SourceHooksDescriptor {
        #[serde(default)] chat_params_scope: Option<ChatParamsScope>,
        #[serde(default)] schema_version: Option<u32>,
        hooks: Vec<SourceHookEntry>,
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SourceToolPermission {
    ReadOnly,
    Tool,
    Command,
    Task,
    Interactive,
}
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum SourceToolAlias {
    Name(String),
    Detailed {
        name: String,
        #[serde(default)]
        visibility: Option<String>,
    },
}
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SourceToolInject {
    Always,
    SpawnRights,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SourceHookFailureMode {
    FailClosed,
    FailOpen,
}
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum SourceHookCommand {
    Shell(String),
    Argv(Vec<String>),
}
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum SourceHookHandler {
    Js { target: String },
    Rpc { method: String },
    Command { command: SourceHookCommand },
    Native { target: String },
}
type ResourceSets = (
    Vec<PreparedResource>,
    Vec<PreparedResource>,
    Vec<PreparedResource>,
    Vec<PreparedResource>,
    Vec<PreparedResource>,
    Vec<PreparedResource>,
);

pub(crate) fn split_markdown(c: &str) -> Option<(&str, &str)> {
    let (fm, body) = c
        .strip_prefix("---\n")
        .or_else(|| c.strip_prefix("---\r\n"))?
        .split_once("\n---")?;
    Some((
        fm.strip_suffix('\r').unwrap_or(fm),
        body.strip_prefix("\r\n")
            .or_else(|| body.strip_prefix('\n'))
            .unwrap_or(body),
    ))
}
pub fn read_bundle_identity(root: &std::path::Path) -> Res<(String, String)> {
    let p = if root.join("bundle.yaml").exists() {
        root.join("bundle.yaml")
    } else {
        root.join("bundle.hya.md")
    };
    let (ps, text) = (
        p.display().to_string(),
        std::fs::read_to_string(&p).map_err(|e| BundleError::io(p.display().to_string(), e))?,
    );
    let mt = if p.extension().is_some_and(|e| e == "md") {
        split_markdown(&text)
            .ok_or_else(|| invalid_manifest(&ps, "bundle.hya.md requires YAML frontmatter"))?
            .0
    } else {
        &text
    };
    let v: Value = serde_norway::from_str(mt).map_err(|e| invalid_manifest(&ps, e.to_string()))?;
    let k = v["kind"]
        .as_str()
        .ok_or_else(|| invalid_manifest(&ps, "kind must be a string"))?;
    if k != "Bundle" {
        return Err(BundleError::WrongKind {
            source_name: ps,
            found: k.into(),
        });
    }
    let id = v["identity"]["id"]
        .as_str()
        .ok_or_else(|| invalid_manifest(&ps, "identity.id must be a string"))?;
    let ns = match v.get("namespace") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => bail_manifest!(&ps, "namespace must be a string"),
    };
    Ok((id.into(), resolve_namespace(id, id, &ns)?))
}
pub fn prepare_package(source: BundleSource) -> Res<PreparedCatalog> {
    let (files, manifest, md_prompt) = parse_source(source)?;
    let mut bundle = prepare_bundle(files, manifest, md_prompt)?;
    resolve_catalog_references(&mut bundle)?;
    let bytes = serde_json::to_vec(&bundle).map_err(BundleError::enc)?;
    PreparedCatalog::decode(&bytes, &digest_bytes(&bytes))
}
pub fn package_closure_with_prepared(
    source: &BundleSource,
) -> Res<(PreparedCatalog, Vec<SourceFile>)> {
    let mut by_path = BTreeMap::new();
    for f in source.files() {
        let p = normalize_source_path("public-package", f.path())?;
        if by_path.insert(p.clone(), f.bytes()).is_some() {
            return Err(BundleError::dup_path("public-package", p));
        }
    }
    let (manifest, prepared) = (
        if by_path.contains_key("bundle.yaml") {
            "bundle.yaml"
        } else {
            "bundle.hya.md"
        },
        prepare_package(source.clone())?,
    );
    let files = closure_paths(&prepared, manifest)
        .into_iter()
        .map(|p| {
            Ok(SourceFile::new(
                p.clone(),
                by_path
                    .remove(p.as_str())
                    .ok_or_else(|| BundleError::missing("public-package", &p))?
                    .to_vec(),
            ))
        })
        .collect::<Res<Vec<_>>>()?;
    Ok((prepared, files))
}
pub fn package_closure(source: &BundleSource) -> Res<Vec<SourceFile>> {
    package_closure_with_prepared(source).map(|(_, f)| f)
}
type ParsedSource = (BTreeMap<String, Vec<u8>>, SourceManifest, Option<String>);
type ResolvedRuntime = (
    Option<PreparedRuntime>,
    Option<PreparedProcessExtension>,
    Option<SourceResource>,
    Option<SourceResource>,
);
type ResolvedAgent = (String, AgentRole, SourceAgentSpec, Option<(String, String)>);

fn parse_source(source: BundleSource) -> Res<ParsedSource> {
    let ((name, sfs), mut files) = (source.into_parts(), BTreeMap::new());
    for f in sfs {
        let (p, b) = f.into_parts();
        let p = normalize_source_path(&name, &p)?;
        if files.insert(p.clone(), b).is_some() {
            return Err(BundleError::dup_path(&name, p));
        }
    }
    let parse_yaml = |bytes: &[u8]| -> Res<SourceManifest> {
        #[derive(Deserialize)]
        struct Kind {
            kind: String,
        }
        let k: Kind =
            serde_norway::from_slice(bytes).map_err(|e| invalid_manifest(&name, e.to_string()))?;
        if k.kind != "Bundle" {
            return Err(BundleError::WrongKind {
                source_name: name.clone(),
                found: k.kind,
            });
        }
        serde_norway::from_slice(bytes).map_err(|e| invalid_manifest(&name, e.to_string()))
    };
    let (mut m, md_prompt) = match (files.get("bundle.yaml"), files.get("bundle.hya.md")) {
        (Some(_), Some(_)) => {
            bail_manifest!(&name, "source contains both bundle.yaml and bundle.hya.md")
        }
        (Some(b), None) => (parse_yaml(b)?, None),
        (None, Some(b)) => {
            let t = str::from_utf8(b)
                .map_err(|e| invalid_manifest(&name, format!("bundle.hya.md is not UTF-8: {e}")))?;
            let (fm, body) = split_markdown(t).ok_or_else(|| {
                invalid_manifest(&name, "bundle.hya.md requires YAML frontmatter")
            })?;
            (parse_yaml(fm.as_bytes())?, Some(body.trim().to_string()))
        }
        (None, None) => return Err(BundleError::UnsupportedSource { source_name: name }),
    };
    match m.schema_version {
        Some(2) => {}
        Some(v) => bail_manifest!(
            &name,
            "unsupported schema_version `{v}`; only hyabundle schema_version `2` is supported"
        ),
        None => bail_manifest!(
            &name,
            "missing required `schema_version: 2`; legacy v1 manifests are no longer supported"
        ),
    }
    if let Some(vr) = m.version_ref.take() {
        if !matches!(vr.as_str(), "hya" | "backend") {
            bail_manifest!(
                &name,
                "unsupported version_ref `{vr}`; expected `hya` or `backend`"
            );
        }
        if m.identity.version != "0.0.0" {
            bail_manifest!(&name, "version_ref requires identity.version 0.0.0");
        }
        m.identity.version = crate::version::VERSION.to_string();
    }
    let md_prompt = md_prompt.filter(|b| !b.is_empty());
    let single = matches!(m.agents.as_slice(), [a] if a.path.is_none() && a.prompt.is_none());
    check_all(
        &name,
        &[
            (
                md_prompt.is_none() || single,
                "a Markdown body requires exactly one agent without an explicit prompt",
            ),
            (
                m.check.as_ref().is_none_or(|c| {
                    !c.command.is_empty() && !c.command.iter().any(String::is_empty)
                }),
                "check.command must be non-empty and contain no empty argv entries",
            ),
            (
                m.check
                    .as_ref()
                    .is_none_or(|c| (1..=600).contains(&c.timeout_secs)),
                "check.timeout_secs must be between 1 and 600",
            ),
        ],
    )?;
    Ok((files, m, md_prompt))
}
fn resolve_namespace(src: &str, id: &str, decl: &Option<String>) -> Res<String> {
    let ns = match decl {
        Some(v) if !v.is_empty() => v.clone(),
        _ => id.rsplit('/').next().unwrap_or_default().to_string(),
    };
    let err = if ns.is_empty() {
        Some("namespace must not be empty".into())
    } else if ns.contains("__") {
        Some("namespace must not contain the `__` separator".into())
    } else if !ns
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        Some("namespace may only contain ASCII letters, digits, `_`, and `-`".into())
    } else if ["mcp", "harness", "builtin", "plugin"].contains(&ns.as_str()) {
        Some(format!(
            "namespace `{ns}` is reserved; pick another namespace"
        ))
    } else {
        None
    };
    if let Some(detail) = err {
        let guidance = if decl.as_deref().is_none_or(str::is_empty) {
            format!("{detail}; declare an explicit `namespace:` in the manifest")
        } else {
            detail
        };
        return Err(BundleError::InvalidNamespace {
            source_name: src.into(),
            namespace: ns,
            guidance,
        });
    }
    Ok(ns)
}
fn resolve_runtime(bid: &str, rt: Option<&SourceRuntime>) -> Res<ResolvedRuntime> {
    let Some(r) = rt else {
        return Ok((None, None, None, None));
    };
    let meta = NativeV3Metadata {
        encoding: r.encoding,
        required_interfaces: r.required_interfaces.clone(),
        optional_interfaces: r.optional_interfaces.clone(),
    };
    if !meta.is_empty() {
        if r.kind != PreparedRuntimeKind::Native || r.abi_version != Some(3) {
            bail_manifest!(
                bid,
                "encoding and interface requirements require native ABI v3"
            );
        }
        meta.validate()
            .map_err(|d| invalid_manifest(bid, format!("runtime: {d}")))?;
    }
    let mut base = PreparedRuntime {
        kind: r.kind,
        mode: None,
        entry: None,
        abi_version: None,
        crate_dir: None,
        library: None,
        native_artifact: None,
        capabilities: Vec::new(),
    };
    let rt_res = |path: &str| SourceResource {
        id: "runtime".into(),
        path: path.into(),
        aliases: Vec::new(),
        overrides: None,
    };
    let has_nat_only = r.abi_version.is_some() || r.crate_dir.is_some() || r.library.is_some();
    let has_nat = has_nat_only || !r.capabilities.is_empty();
    let has_js =
        r.mode.is_some() || r.entry.is_some() || !r.command.is_empty() || r.timeout_ms.is_some();
    match r.kind {
        PreparedRuntimeKind::Static => {
            check_all(
                bid,
                &[(
                    !has_js && !has_nat,
                    "runtime: `kind: static` must not set js or native runtime fields",
                )],
            )?;
            Ok((Some(base), None, None, None))
        }
        PreparedRuntimeKind::Js => {
            if has_nat_only {
                bail_manifest!(
                    bid,
                    "runtime: `kind: js` must not set native fields (`abi_version`, `crate_dir`, `library`)"
                );
            }
            if let Some(t) = r.timeout_ms
                && !(1000..=3_600_000).contains(&t)
            {
                bail_manifest!(bid, "runtime.timeout_ms must be 1000..=3600000 (got {t})");
            }
            let entry = r
                .entry
                .as_deref()
                .map(|p| normalize_js_entry(bid, p))
                .transpose()?;
            let mode = match r.mode {
                Some(m) => m,
                None if !r.command.is_empty() && entry.is_none() => PreparedJsRuntimeMode::Process,
                None if entry.is_some() && r.command.is_empty() => PreparedJsRuntimeMode::Managed,
                None => bail_manifest!(
                    bid,
                    "runtime: `kind: js` requires `mode` (`managed`, `process`, or `claude`)"
                ),
            };
            if !r.capabilities.is_empty() {
                if mode != PreparedJsRuntimeMode::Process {
                    bail_manifest!(
                        bid,
                        "runtime.capabilities: `kind: js` capabilities require `mode: process`"
                    );
                }
                let mut seen = BTreeSet::new();
                for &c in &r.capabilities {
                    if c != PreparedNativeCapability::Providers {
                        bail_manifest!(
                            bid,
                            "runtime.capabilities: `kind: js` only supports `providers` (got `{}`)",
                            c.as_str()
                        );
                    }
                    if !seen.insert(c) {
                        bail_manifest!(
                            bid,
                            "runtime.capabilities: duplicate capability `{}`",
                            c.as_str()
                        );
                    }
                }
                base.capabilities = seen.into_iter().collect();
            }
            base.mode = Some(mode);
            match mode {
                PreparedJsRuntimeMode::Managed => {
                    if !r.command.is_empty() {
                        bail_manifest!(
                            bid,
                            "runtime: `kind: js` with `mode: managed` must not set `command`"
                        );
                    }
                    let ep = entry.ok_or_else(|| {
                        invalid_manifest(
                            bid,
                            "runtime: `kind: js` with `mode: managed` requires `entry`",
                        )
                    })?;
                    let je = Some(rt_res(&ep));
                    base.entry = Some(ep);
                    Ok((Some(base), None, je, None))
                }
                PreparedJsRuntimeMode::Process | PreparedJsRuntimeMode::Claude => {
                    if mode == PreparedJsRuntimeMode::Claude && entry.is_some() {
                        bail_manifest!(
                            bid,
                            "runtime: `kind: js` with `mode: claude` must not set `entry`"
                        );
                    }
                    validate_process(&r.command, r.timeout_ms).map_err(|d| {
                        invalid_manifest(bid, d.replace("extensions.process", "runtime"))
                    })?;
                    let (je, kind) = (
                        entry.as_deref().map(rt_res),
                        if mode == PreparedJsRuntimeMode::Process {
                            PreparedProcessKind::Bun
                        } else {
                            PreparedProcessKind::Claude
                        },
                    );
                    base.entry = entry;
                    Ok((
                        Some(base),
                        Some(PreparedProcessExtension {
                            kind,
                            command: r.command.clone(),
                            timeout_ms: r.timeout_ms,
                        }),
                        je,
                        None,
                    ))
                }
            }
        }
        PreparedRuntimeKind::Native => {
            if has_js {
                bail_manifest!(
                    bid,
                    "runtime: `kind: native` must not set JS fields (`mode`, `entry`, `command`, `timeout_ms`)"
                );
            }
            require_native_abi(bid, r.abi_version)?;
            base.abi_version = r.abi_version;
            base.crate_dir = r
                .crate_dir
                .as_deref()
                .map(|p| normalize_source_path(bid, p))
                .transpose()?;
            base.library = r
                .library
                .as_deref()
                .map(|p| normalize_source_path(bid, p))
                .transpose()?;
            let mut seen = BTreeSet::new();
            for &c in &r.capabilities {
                if !seen.insert(c) {
                    bail_manifest!(
                        bid,
                        "runtime.capabilities: duplicate capability `{}`",
                        c.as_str()
                    );
                }
            }
            base.capabilities = seen.into_iter().collect();
            let nl = base.library.as_deref().map(rt_res);
            Ok((Some(base), None, None, nl))
        }
    }
}
fn prepare_bundle(
    files: BTreeMap<String, Vec<u8>>,
    m: SourceManifest,
    md_prompt: Option<String>,
) -> Res<Bundle> {
    let bid = m.identity.id.clone();
    validate_identity(&bid, &m.identity.version)?;
    if let Some(p) = files
        .keys()
        .find(|p| *p == "exposure.yaml" || p.ends_with("/exposure.yaml"))
    {
        bail_manifest!(
            &bid,
            "`{p}` is not allowed: `exposure.yaml` was removed in hyabundle schema_version 2; declare tools under `resources.tools` instead"
        );
    }
    for a in &m.assets {
        if a.id == "exposure"
            || a.aliases.iter().any(|x| x == "exposure")
            || normalize_source_path(&bid, &a.path)
                .ok()
                .is_some_and(|p| p == "exposure.yaml" || p.ends_with("/exposure.yaml"))
        {
            bail_manifest!(
                &bid,
                "`assets` entry `exposure` / `exposure.yaml` was removed in hyabundle schema_version 2; declare tools under `resources.tools` instead"
            );
        }
    }
    if m.removed_templates.is_some() {
        return Err(BundleError::RemovedManifestKey {
            source_name: bid,
            key: "channels".into(),
            guidance: "list each template as an asset `channels/<id>.yaml` under `assets:`".into(),
        });
    }
    let namespace = Some(resolve_namespace(&bid, &m.identity.id, &m.namespace)?);
    let (runtime, process, js_entry, native_lib) = resolve_runtime(&bid, m.runtime.as_ref())?;
    let (tools, skills, commands, mcp, hooks, mut extensions) = prepare_resource_sets(
        &bid,
        &files,
        m.resources,
        m.assets,
        m.overrides.as_deref(),
        runtime.as_ref(),
        process.as_ref(),
        js_entry,
        native_lib,
    )?;
    validate_overrides(&bid, m.overrides.as_deref(), &tools)?;
    let tui = m
        .tui
        .map(|s| -> Res<PreparedTuiExtension> {
            let mut t = PreparedTuiExtension {
                api_version: s.api_version,
                entry: normalize_source_path(&bid, &s.entry)?,
                sdk: s.sdk,
                permissions: s.permissions,
            };
            validate_tui(&t, &extensions).map_err(|d| invalid_manifest(&bid, d))?;
            t.permissions.sort();
            Ok(t)
        })
        .transpose()?;
    let schemas = validate_schemas(
        &bid,
        &m.schemas
            .into_iter()
            .map(|s| PreparedSchema {
                scheme: s.scheme,
                tool: s.tool,
                writable: s.writable,
            })
            .collect::<Vec<_>>(),
        &tools,
    )?;
    let apis = validate_apis(
        &bid,
        &m.apis
            .into_iter()
            .map(|a| PreparedApi {
                id: a.id,
                method: a.method,
                scope: a.scope,
                path: a.path,
                description: a.description,
                request_schema: a.request_schema,
                response_schema: a.response_schema,
            })
            .collect::<Vec<_>>(),
        process.as_ref(),
        &extensions,
    )?;
    let permission_modes = validate_permission_modes(
        &bid,
        &m.permission_modes
            .into_iter()
            .map(|pm| PreparedPermissionMode {
                id: pm.id,
                title: pm.title,
                description: pm.description,
            })
            .collect::<Vec<_>>(),
        process.is_some() || native_v3_hooks(runtime.as_ref()),
        &hooks,
    )?;
    validate_cli(
        &bid,
        &m.cli,
        &apis.iter().map(|a| a.id.as_str()).collect(),
        runtime
            .as_ref()
            .is_some_and(|r| r.kind == PreparedRuntimeKind::Native),
    )?;
    let mut sa = m
        .agents
        .into_iter()
        .map(|e| resolve_source_agent(&bid, &files, e))
        .collect::<Res<Vec<_>>>()?;
    sa.sort_by(|a, b| a.0.cmp(&b.0));
    let (mut agents, mut lids, mut sids) = (
        Vec::with_capacity(sa.len()),
        BTreeSet::new(),
        BTreeSet::new(),
    );
    for (id, role, spec, fp) in sa {
        if spec.harness_access.is_some() {
            return Err(BundleError::RemovedManifestKey {
                source_name: bid,
                key: "harness_access".into(),
                guidance: "the tool plane is host-controlled".into(),
            });
        }
        if !lids.insert(id.clone()) {
            return Err(BundleError::ns(&bid, id));
        }
        let po = match (&fp, md_prompt.as_deref()) {
            (Some((b, p)), None) => Some((b.as_str(), p.as_str())),
            (None, Some(b)) => Some((b, "bundle.hya.md")),
            (None, None) => None,
            (Some(_), Some(_)) => bail_manifest!(
                &bid,
                "Markdown bundle body cannot combine with standalone agent files"
            ),
        };
        agents.push(prepare_agent(&bid, &files, po, id, role, spec, &mut sids)?);
    }
    agents.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));
    for a in &agents {
        validate_resource_views(&bid, a, &tools, &skills)?;
    }
    let mut requires = m.requires;
    requires.sort();
    requires.dedup();
    let default_agent = m.default_agent.map(AgentName::new);
    validate_relations(&bid, &requires, default_agent.as_ref(), &agents)?;
    if let Some(rt) = &m.runtime {
        let meta = NativeV3Metadata {
            encoding: rt.encoding,
            required_interfaces: rt.required_interfaces.clone(),
            optional_interfaces: rt.optional_interfaces.clone(),
        };
        if !meta.is_empty() {
            extensions.push(prepare_native_v3_metadata(&bid, &meta)?);
            extensions.sort_by(resource_order);
        }
    }
    let mut profile = m.profile;
    if let Some(p) = &mut profile {
        for value in p.config.values_mut() {
            value.sort_all_objects();
        }
        validate_bundle_profile(&bid, p, &agents)?;
    }
    if m.services.is_some() {
        validate_services(&bid, runtime.as_ref())?;
    }
    let mounts = m
        .mounts
        .map(|raw| {
            let decl = PreparedBundleMounts {
                exports: raw
                    .exports
                    .into_iter()
                    .map(|e| {
                        let topology = e
                            .topology
                            .unwrap_or_else(|| e.point.default_topology());
                        let mode = e.mode.unwrap_or_else(|| e.point.default_mode());
                        MountExportDecl {
                            point: e.point,
                            topology,
                            mode,
                            replaces: e.replaces,
                            before: e.before,
                            after: e.after,
                            contract: e.contract,
                            streams: e.streams,
                            schema_version: e.schema_version,
                            schema_sha256: e.schema_sha256,
                        }
                    })
                    .collect(),
                consumes: raw
                    .consumes
                    .into_iter()
                    .map(|c| MountConsumeDecl {
                        point: c.point,
                        contract: c.contract,
                        optional: c.optional,
                    })
                    .collect(),
            };
            validate_mounts(&bid, &decl)
        })
        .transpose()?;
    let mut bundle = Bundle {
        profile,
        services: m
            .services
            .filter(|s| s.run_in == PreparedServiceRunIn::Server),
        mounts,
        format_version: PREPARED_FORMAT_VERSION,
        check: m.check.map(|c| PreparedCheck {
            command: c.command,
            timeout_secs: c.timeout_secs,
        }),
        identity: m.identity,
        namespace,
        overrides: m.overrides,
        requires,
        default_agent,
        tool_plane: m.tool_plane,
        digest: String::new(),
        tui,
        agents,
        tools,
        skills,
        commands,
        mcp,
        hooks,
        extensions,
        schemas,
        process,
        runtime,
        apis,
        permission_modes,
        cli: m.cli,
    };
    set_bundle_digest(&mut bundle)?;
    Ok(bundle)
}
fn resolve_catalog_references(b: &mut Bundle) -> Res<()> {
    let (bid, mut local) = (
        b.identity.id.clone(),
        BTreeMap::<String, BTreeSet<String>>::new(),
    );
    for r in all_resources(b) {
        for n in std::iter::once(&r.local_id).chain(&r.aliases) {
            local
                .entry(n.clone())
                .or_default()
                .insert(r.stable_id.clone());
        }
    }
    let (hooks, all): (BTreeMap<_, _>, BTreeSet<_>) = (
        b.hooks
            .iter()
            .map(|h| (h.stable_id.clone(), h.local_id.clone()))
            .collect(),
        all_resources(b).map(|r| r.stable_id.clone()).collect(),
    );
    let res_ref = |r: &str| -> Res<String> {
        if r.starts_with("harness:") {
            if ["tool", "skill", "mcp"]
                .iter()
                .any(|k| r.starts_with(&format!("harness:{k}/")))
            {
                return Ok(r.into());
            }
        } else if r.starts_with("bundle:") {
            if all.contains(r) && r.starts_with(&format!("bundle:{bid}/")) {
                return Ok(r.into());
            }
        } else if let Some(cs) = local.get(r) {
            if cs.len() > 1 {
                return Err(BundleError::alias(&bid, r));
            }
            if let Some(c) = cs.iter().next() {
                return Ok(c.clone());
            }
        }
        Err(BundleError::unk(&bid, "resource", r))
    };
    for a in &mut b.agents {
        a.can_spawn.sort_by(|l, r| l.as_str().cmp(r.as_str()));
        a.can_spawn.dedup_by(|l, r| l.as_str() == r.as_str());
        for t in a.resource_view.aliases.values_mut() {
            *t = res_ref(t)?;
        }
        for list in [&mut a.resource_view.allow, &mut a.resource_view.deny] {
            *list = list.iter().map(|r| res_ref(r)).collect::<Res<Vec<_>>>()?;
            list.sort();
            list.dedup();
        }
        let mut hrefs = Vec::with_capacity(a.hook_refs.len());
        for r in &a.hook_refs {
            let unk = || BundleError::unk(&bid, "hook", r);
            let resolved = match res_ref(r) {
                Ok(v) => v,
                Err(BundleError::UnknownResourceReference { .. }) => return Err(unk()),
                Err(e) => return Err(e),
            };
            validate_hook_local_id(&bid, hooks.get(&resolved).ok_or_else(unk)?)?;
            hrefs.push(resolved);
        }
        hrefs.sort();
        if let Some(dup) = hrefs
            .windows(2)
            .find_map(|w| (w[0] == w[1]).then_some(w[0].clone()))
        {
            return Err(BundleError::alias(&bid, dup));
        }
        a.hook_refs = hrefs;
    }
    set_bundle_digest(b)
}
#[allow(clippy::too_many_arguments)]
fn prepare_resource_sets(
    bid: &str,
    files: &BTreeMap<String, Vec<u8>>,
    res: SourceResources,
    assets: Vec<SourceResource>,
    manifest_ov: Option<&str>,
    runtime: Option<&PreparedRuntime>,
    process: Option<&PreparedProcessExtension>,
    rt_js: Option<SourceResource>,
    rt_lib: Option<SourceResource>,
) -> Res<ResourceSets> {
    let (tools, skills, commands, mcp, hooks) = (
        prepare_tool_resources(bid, files, res.tools, manifest_ov)?,
        prepare_resources(bid, "skill", files, res.skills, false)?,
        prepare_command_resources(bid, files, res.commands)?,
        prepare_mcp_resources(bid, files, res.mcp)?,
        prepare_hook_resources(bid, files, res.hooks, runtime)?,
    );
    let (pb, mjs, nrt) = (
        process.is_some(),
        runtime.is_some_and(|r| {
            r.kind == PreparedRuntimeKind::Js && r.mode == Some(PreparedJsRuntimeMode::Managed)
        }),
        runtime.is_some_and(|r| r.kind == PreparedRuntimeKind::Native),
    );
    let nhooks =
        nrt && runtime.is_some_and(|r| r.capabilities.contains(&PreparedNativeCapability::Hooks));
    for h in &hooks {
        validate_hook_local_id(bid, &h.local_id)?;
        if !pb
            && !mjs
            && !nhooks
            && !matches!(
                h.local_id.as_str(),
                "event" | "tool.execute.before" | "tool.execute.after"
            )
        {
            return Err(BundleError::feat(bid, format!("hook:{}", h.local_id)));
        }
    }
    let mut exec_exts = Vec::new();
    if let Some(mut entry) = rt_js
        && !assets
            .iter()
            .any(|r| normalize_source_path(bid, &r.path).as_deref() == Ok(&entry.path))
    {
        if assets
            .iter()
            .any(|r| r.id == entry.id || r.aliases.contains(&entry.id))
        {
            entry.id = "runtime-entry".into();
        }
        exec_exts.push(entry);
    }
    let nlibs = prepare_resources(bid, "library", files, rt_lib.into_iter().collect(), true)?;
    let lb = !nlibs.is_empty() || nrt;
    let mut exts = if pb {
        exec_exts.extend(assets);
        prepare_resources(bid, "extension", files, exec_exts, false)?
    } else {
        let mut exts = prepare_resources(bid, "extension", files, exec_exts, false)?;
        let counts = exts
            .iter()
            .fold(BTreeMap::<&str, usize>::new(), |mut m, r| {
                *m.entry(&r.source_path).or_default() += 1;
                m
            });
        let (sel, rte): (BTreeSet<&str>, _) = (
            tools
                .iter()
                .chain(&hooks)
                .map(|r| r.source_path.as_str())
                .collect(),
            runtime.and_then(|r| r.entry.as_deref()),
        );
        for r in tools.iter().chain(&hooks) {
            if (lb && (tools.iter().any(|t| t.stable_id == r.stable_id) || nhooks))
                || (mjs && is_desc(&r.source_path))
            {
                continue;
            }
            match counts.get(r.source_path.as_str()).copied().unwrap_or(0) {
                1 => {}
                0 => {
                    return Err(BundleError::feat(
                        bid,
                        format!("unmatched executable resource:{}", r.stable_id),
                    ));
                }
                _ => {
                    return Err(BundleError::feat(
                        bid,
                        format!("ambiguous executable resource:{}", r.stable_id),
                    ));
                }
            }
        }
        for e in &exts {
            if rte != Some(e.source_path.as_str()) && !sel.contains(e.source_path.as_str()) {
                return Err(BundleError::feat(
                    bid,
                    format!("unreachable extension:{}", e.stable_id),
                ));
            }
        }
        for r in prepare_resources(bid, "extension", files, assets, false)? {
            if exts.iter().any(|e| e.stable_id == r.stable_id) {
                return Err(BundleError::ns(bid, r.stable_id));
            }
            exts.push(r);
        }
        exts
    };
    exts.extend(nlibs);
    exts.sort_by(resource_order);
    let mut names = BTreeSet::new();
    for e in &exts {
        for n in std::iter::once(&e.local_id).chain(&e.aliases) {
            if !names.insert(n.as_str()) {
                return Err(BundleError::ns(bid, n));
            }
        }
    }
    Ok((tools, skills, commands, mcp, hooks, exts))
}
fn is_desc(p: &str) -> bool {
    [".json", ".yaml", ".yml"].iter().any(|s| p.ends_with(s))
}
fn parse_desc(bid: &str, p: &str, c: &str, lbl: &str) -> Res<Value> {
    (if p.ends_with(".json") {
        serde_json::from_str(c).map_err(|e| e.to_string())
    } else {
        serde_norway::from_str(c).map_err(|e| e.to_string())
    })
    .map_err(|e| invalid_manifest(bid, format!("{lbl} descriptor `{p}` failed to parse: {e}")))
}
/// Paths in a tool descriptor's `parameters` that declare an array without
/// `items`. Some providers (Gemini) reject a whole request over one of these.
pub fn arrays_without_items(path: &str, content: &str) -> Vec<String> {
    fn walk(v: &Value, at: &str, out: &mut Vec<String>) {
        match v {
            Value::Object(m) => {
                let array = match m.get("type") {
                    Some(Value::String(t)) => t == "array",
                    Some(Value::Array(ts)) => ts.iter().any(|t| t == "array"),
                    _ => false,
                };
                if array && !m.contains_key("items") {
                    out.push(at.to_owned());
                }
                for (k, v) in m {
                    walk(v, &format!("{at}.{k}"), out);
                }
            }
            Value::Array(vs) => {
                for (i, v) in vs.iter().enumerate() {
                    walk(v, &format!("{at}[{i}]"), out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    if let Ok(d) = parse_desc("", path, content, "tool") {
        walk(&d["parameters"], "parameters", &mut out);
    }
    out
}
fn prepare_tool_resources(
    bid: &str,
    files: &BTreeMap<String, Vec<u8>>,
    res: Vec<SourceResource>,
    mov: Option<&str>,
) -> Res<Vec<PreparedResource>> {
    let mut prep = prepare_resources(bid, "tool", files, res, false)?;
    for r in &mut prep {
        if let Some(t) = r.overrides.as_deref() {
            validate_override_target(bid, t)?;
        }
        if !is_desc(&r.source_path) {
            continue;
        }
        let val = parse_desc(bid, &r.source_path, &r.content, "tool")?;
        let Some(obj) = val.as_object() else {
            bail_manifest!(
                bid,
                "tool descriptor `{}` must be a JSON/YAML object",
                r.source_path
            );
        };
        if obj.is_empty() {
            continue;
        }
        let is_col = obj.contains_key("tools");
        let tools: Vec<SourceToolDescriptor> = if is_col {
            let col: SourceToolCollection = serde_json::from_value(val).map_err(|e| {
                invalid_manifest(
                    bid,
                    format!("tool descriptor `{}` is invalid: {e}", r.source_path),
                )
            })?;
            if let Some(v) = col.schema_version
                && !matches!(v, 1 | 2)
            {
                bail_manifest!(
                    bid,
                    "tool descriptor `{}` has unsupported schema_version `{v}`",
                    r.source_path
                );
            }
            if col.tools.is_empty() {
                bail_manifest!(
                    bid,
                    "tool descriptor `{}` must declare at least one tool",
                    r.source_path
                );
            }
            col.tools
        } else {
            vec![serde_json::from_value(val).map_err(|e| {
                invalid_manifest(
                    bid,
                    format!("tool descriptor `{}` is invalid: {e}", r.source_path),
                )
            })?]
        };
        let mut matched = false;
        for d in &tools {
            validate_tool_descriptor(bid, &r.source_path, d, mov, r.overrides.as_deref())?;
            if d.name == r.local_id {
                matched = true;
                if let Some(t) = d.overrides.as_deref() {
                    validate_override_target(bid, t)?;
                    if let Some(ex) = r.overrides.as_deref()
                        && ex != t
                    {
                        return Err(BundleError::InvalidOverride {
                            bundle_id: bid.into(),
                            target: t.into(),
                            detail: format!(
                                "tool descriptor `{}` overrides `{t}` which conflicts with manifest overrides `{ex}`",
                                r.source_path
                            ),
                        });
                    }
                    r.overrides.get_or_insert_with(|| t.into());
                }
            }
        }
        if !matched {
            if is_col {
                bail_manifest!(
                    bid,
                    "tool descriptor `{}` does not contain an entry named `{}`",
                    r.source_path,
                    r.local_id
                );
            }
            bail_manifest!(
                bid,
                "tool descriptor `{}` declares name `{}` but manifest resource id is `{}`",
                r.source_path,
                tools[0].name,
                r.local_id
            );
        }
    }
    Ok(prep)
}
fn validate_tool_descriptor(
    bid: &str,
    path: &str,
    d: &SourceToolDescriptor,
    mov: Option<&str>,
    rov: Option<&str>,
) -> Res<()> {
    if let Some(t) = d.overrides.as_deref() {
        validate_override_target(bid, t)?;
    }
    if d.overrides.is_some() || rov.is_some() || mov.is_some() {
        for n in std::iter::once(d.name.as_str()).chain(d.aliases.iter().map(|a| match a {
            SourceToolAlias::Name(n) | SourceToolAlias::Detailed { name: n, .. } => n.as_str(),
        })) {
            if RESERVED_OVERRIDE_TOOLS.contains(&n) {
                return Err(BundleError::ReservedToolOverride {
                    bundle_id: bid.into(),
                    tool: n.into(),
                });
            }
        }
    }
    let bad_al = d.aliases.iter().any(|a| match a {
        SourceToolAlias::Name(n) => n.trim().is_empty(),
        SourceToolAlias::Detailed { name, visibility } => {
            name.trim().is_empty()
                || visibility
                    .as_deref()
                    .is_some_and(|v| !matches!(v, "public" | "hidden"))
        }
    });
    let bad_js = d
        .entrypoint
        .as_ref()
        .and_then(|e| e.js.as_deref())
        .is_some_and(|js| {
            let m = js.split('#').next().unwrap_or("");
            m.is_empty() || normalize_source_path(bid, m).is_err()
        });
    ensure_manifest!(
        d.schema_version.is_none_or(|v| matches!(v, 1 | 2)),
        bid,
        "tool descriptor `{path}`: unsupported schema_version"
    );
    ensure_manifest!(
        !d.name.trim().is_empty(),
        bid,
        "tool descriptor `{path}`: `name` must not be empty"
    );
    ensure_manifest!(
        !d.description.trim().is_empty(),
        bid,
        "tool descriptor `{path}`: `description` must not be empty"
    );
    ensure_manifest!(
        !bad_al,
        bid,
        "tool descriptor `{path}`: alias name must not be empty and visibility must be `public` or `hidden`"
    );
    ensure_manifest!(
        d.parameters
            .as_ref()
            .is_none_or(|p| p.get("type").and_then(Value::as_str) == Some("object")),
        bid,
        "tool descriptor `{path}`: `parameters` must be a JSON Schema object with `\"type\": \"object\"`"
    );
    ensure_manifest!(
        !bad_js,
        bid,
        "tool descriptor `{path}`: entrypoint.js must begin with a valid relative path"
    );
    Ok(())
}
fn prepare_hook_resources(
    bid: &str,
    files: &BTreeMap<String, Vec<u8>>,
    res: Vec<SourceResource>,
    rt: Option<&PreparedRuntime>,
) -> Res<Vec<PreparedResource>> {
    let prep = prepare_resources(bid, "hook", files, res, false)?;
    for r in &prep {
        if !is_desc(&r.source_path) {
            continue;
        }
        let val = parse_desc(bid, &r.source_path, &r.content, "hook")?;
        let Some(obj) = val.as_object() else {
            bail_manifest!(
                bid,
                "hook descriptor `{}` must be a JSON/YAML object",
                r.source_path
            );
        };
        if obj.is_empty() {
            continue;
        }
        let p = r.source_path.as_str();
        let d: SourceHooksDescriptor = serde_json::from_value(val)
            .map_err(|e| invalid_manifest(bid, format!("hook descriptor `{p}` is invalid: {e}")))?;
        let nv2 = rt
            .is_some_and(|rt| rt.kind == PreparedRuntimeKind::Native && rt.abi_version == Some(2));
        let hcp = d.hooks.iter().any(|e| {
            e.event == "chat.params" && matches!(e.handler, SourceHookHandler::Native { .. })
        });
        ensure_manifest!(
            d.schema_version.is_none_or(|v| v == 1),
            bid,
            "hook descriptor `{p}`: unsupported schema_version"
        );
        ensure_manifest!(
            !d.hooks.is_empty(),
            bid,
            "hook descriptor `{p}`: `hooks` must contain at least one entry"
        );
        ensure_manifest!(
            d.chat_params_scope.is_none() || r.local_id == "chat.params",
            bid,
            "hook descriptor `{p}`: `chat_params_scope` requires the `chat.params` resource ID"
        );
        ensure_manifest!(
            d.chat_params_scope.is_none() || (nv2 && hcp),
            bid,
            "hook descriptor `{p}`: `chat_params_scope` requires a native ABI v2 chat.params hook"
        );
        let mut matched = false;
        for e in &d.hooks {
            validate_hook_local_id(bid, &e.event)?;
            matched |= e.event == r.local_id;
            let (tp, nat) = (
                matches!(
                    e.event.as_str(),
                    "tool.execute.before" | "tool.execute.after"
                ),
                matches!(e.handler, SourceHookHandler::Native { .. }),
            );
            if tp && nat {
                hya_domain::domain::hook_matcher::HookMatcher::parse(
                    e.matcher.as_deref().unwrap_or("*"),
                    e.event == "tool.execute.after",
                )
                .map_err(|err| invalid_manifest(bid, format!("hook descriptor `{p}`: {err}")))?;
            }
            let h_ok = match &e.handler {
                SourceHookHandler::Js { target } => {
                    let m = target.split('#').next().unwrap_or("");
                    !target.trim().is_empty()
                        && !m.is_empty()
                        && normalize_source_path(bid, m).is_ok()
                }
                SourceHookHandler::Rpc { method } => !method.trim().is_empty(),
                SourceHookHandler::Command {
                    command: SourceHookCommand::Shell(c),
                } => !c.trim().is_empty(),
                SourceHookHandler::Command {
                    command: SourceHookCommand::Argv(a),
                } => !a.is_empty() && !a.iter().any(|x| x.trim().is_empty()),
                SourceHookHandler::Native { target } => !target.trim().is_empty(),
            };
            ensure_manifest!(
                e.matcher.as_deref().is_none_or(|m| !m.trim().is_empty()),
                bid,
                "hook descriptor `{p}`: `matcher` must not be blank"
            );
            ensure_manifest!(
                e.mode.is_none() || (tp && nat),
                bid,
                "hook descriptor `{p}`: `mode` requires a native tool execution hook"
            );
            ensure_manifest!(
                !(e.event == "tool.execute.before"
                    && e.failure_mode == Some(SourceHookFailureMode::FailOpen)),
                bid,
                "hook descriptor `{p}`: `tool.execute.before` hooks must be fail_closed"
            );
            ensure_manifest!(
                e.timeout_ms.is_none_or(|t| (1..=3_600_000).contains(&t)),
                bid,
                "hook descriptor `{p}`: timeout_ms must be 1..=3600000"
            );
            ensure_manifest!(
                h_ok,
                bid,
                "hook descriptor `{p}`: invalid hook handler target/command"
            );
        }
        if !matched {
            bail_manifest!(
                bid,
                "hook descriptor `{p}`: does not contain a hook entry for declared event `{}`",
                r.local_id
            );
        }
    }
    Ok(prep)
}
fn prepare_command_resources(
    bid: &str,
    files: &BTreeMap<String, Vec<u8>>,
    res: Vec<SourceResource>,
) -> Res<Vec<PreparedResource>> {
    let prep = prepare_resources(bid, "command", files, res, false)?;
    for r in &prep {
        if r.content.trim().is_empty() || r.content.len() > MAX_COMMAND_BYTES {
            bail_manifest!(
                bid,
                "command `{}` must be 1..={MAX_COMMAND_BYTES} non-blank bytes",
                r.source_path
            );
        }
        if let Some((fm, _)) = split_markdown(&r.content) {
            #[derive(Default, Deserialize)]
            #[serde(default, deny_unknown_fields)]
            struct CmdFm {
                #[allow(dead_code)]
                name: Option<String>,
                #[allow(dead_code)]
                description: Option<String>,
                hints: Option<Value>,
                #[allow(dead_code)]
                subtask: Option<bool>,
            }
            let parsed: CmdFm = serde_norway::from_str(fm).map_err(|e| {
                invalid_manifest(
                    bid,
                    format!(
                        "command `{}` has invalid YAML frontmatter: {e}",
                        r.source_path
                    ),
                )
            })?;
            if let Some(h) = parsed.hints
                && !(h.is_string()
                    || h.as_array()
                        .is_some_and(|xs| xs.iter().all(Value::is_string)))
            {
                bail_manifest!(
                    bid,
                    "command `{}` frontmatter `hints` must be a string or list of strings",
                    r.source_path
                );
            }
        }
    }
    Ok(prep)
}
fn prepare_mcp_resources(
    bid: &str,
    files: &BTreeMap<String, Vec<u8>>,
    res: Vec<SourceResource>,
) -> Res<Vec<PreparedResource>> {
    let prep = prepare_resources(bid, "mcp", files, res, false)?;
    for r in &prep {
        let p = r.source_path.as_str();
        let s: SourceMcpServer = serde_json::from_str(&r.content).map_err(|e| {
            invalid_manifest(bid, format!("MCP declaration `{p}` invalid JSON: {e}"))
        })?;
        let (hc, hu) = (
            !s.command.is_empty(),
            s.url.as_deref().is_some_and(|u| !u.is_empty()),
        );
        let u_ok = s.url.as_deref().filter(|u| !u.is_empty()).is_none_or(|u| {
            (u.starts_with("http://") || u.starts_with("https://"))
                && !u.chars().any(char::is_whitespace)
        });
        let tr_ok = s.transport.as_deref().is_none_or(|tr| {
            if hc {
                tr == "stdio"
            } else {
                matches!(tr, "http" | "sse" | "streamable_http")
            }
        });
        ensure_manifest!(
            hc || hu,
            bid,
            "MCP declaration `{p}` must declare a non-empty `command` argv or `url`"
        );
        ensure_manifest!(
            !(hc && hu),
            bid,
            "MCP declaration `{p}` must declare either `command` or `url`, not both"
        );
        ensure_manifest!(
            !hc || !s.command.iter().any(|a| a.trim().is_empty()),
            bid,
            "MCP declaration `{p}` command arguments must not be blank"
        );
        ensure_manifest!(
            u_ok,
            bid,
            "MCP declaration `{p}` url must be a valid http:// or https:// URL"
        );
        ensure_manifest!(
            s.headers.is_none() || hu,
            bid,
            "MCP declaration `{p}` `headers` is only valid with a remote `url`"
        );
        ensure_manifest!(
            tr_ok,
            bid,
            "MCP declaration `{p}` has incompatible transport"
        );
        ensure_manifest!(
            s.timeout_ms != Some(0),
            bid,
            "MCP declaration `{p}` timeout_ms must be greater than 0"
        );
    }
    Ok(prep)
}
fn resolve_source_agent(
    bid: &str,
    files: &BTreeMap<String, Vec<u8>>,
    e: SourceAgentSpec,
) -> Res<ResolvedAgent> {
    if let Some(rp) = e.path {
        let inline = e.id.is_some()
            || e.name.is_some()
            || e.description.is_some()
            || e.role.is_some()
            || e.color.is_some()
            || e.prompt.is_some()
            || e.model_policy != ModelPolicy::default()
            || e.workdir.is_some()
            || e.spawn_lifecycle.is_some()
            || e.resource_profile.is_some()
            || e.resource_view != ResourceView::default()
            || !e.can_spawn.is_empty()
            || e.private
            || !e.advertise.is_empty()
            || e.handoff != HandoffPolicy::Model
            || !e.hook_refs.is_empty()
            || e.harness_access.is_some();
        if inline {
            bail_manifest!(
                bid,
                "agent file reference `{rp}` must not also declare inline agent fields"
            );
        }
        let path = normalize_source_path(bid, &rp)?;
        let text = str::from_utf8(
            files
                .get(&path)
                .ok_or_else(|| BundleError::missing(bid, &path))?,
        )
        .map_err(|e| invalid_manifest(bid, format!("agent file `{path}` is not UTF-8: {e}")))?;
        let (fm, body) = split_markdown(text).ok_or_else(|| {
            invalid_manifest(
                bid,
                format!("agent file `{path}` requires YAML frontmatter"),
            )
        })?;
        let mut fa: SourceAgentSpec = serde_norway::from_str(fm).map_err(|e| {
            invalid_manifest(
                bid,
                format!("agent file `{path}` has invalid frontmatter: {e}"),
            )
        })?;
        if fa.path.is_some() {
            bail_manifest!(
                bid,
                "agent file `{path}` has invalid frontmatter: unknown field `path`"
            );
        }
        if fa.prompt.is_some() {
            bail_manifest!(
                bid,
                "agent file `{path}` cannot declare `prompt`; put prompt text in the Markdown body"
            );
        }
        let id = match (fa.id.take(), fa.name.take()) {
            (Some(i), Some(n)) if i != n => bail_manifest!(
                bid,
                "agent file `{path}` declares conflicting `id` (`{i}`) and `name` (`{n}`)"
            ),
            (Some(i), _) | (None, Some(i)) => i,
            (None, None) => {
                let f = path.rsplit('/').next().unwrap_or("");
                let stem = f.strip_suffix(".md").unwrap_or(f);
                if stem.trim().is_empty() {
                    bail_manifest!(bid, "agent file `{path}` requires an `id` or `name`");
                }
                stem.into()
            }
        };
        return Ok((
            id,
            fa.role.unwrap_or(AgentRole::Child),
            fa,
            Some((body.trim().to_string(), path)),
        ));
    }
    if e.name.is_some() {
        bail_manifest!(bid, "unknown field `name` in inline agent declaration");
    }
    let id = e.id.clone().ok_or_else(|| {
        invalid_manifest(
            bid,
            "inline agent declaration requires `id` (or `path` for an agent file)",
        )
    })?;
    let role = e
        .role
        .ok_or_else(|| invalid_manifest(bid, format!("inline agent `{id}` requires `role`")))?;
    Ok((id, role, e, None))
}
fn prepare_agent(
    bid: &str,
    files: &BTreeMap<String, Vec<u8>>,
    md_p: Option<(&str, &str)>,
    id: String,
    role: AgentRole,
    mut s: SourceAgentSpec,
    sids: &mut BTreeSet<String>,
) -> Res<PreparedAgent> {
    if s.spawn_lifecycle.is_some() {
        return Err(BundleError::RemovedManifestKey {
            source_name: bid.into(),
            key: "spawn_lifecycle".into(),
            guidance: format!("delete it from agent `{id}`; every subagent is a resident actor"),
        });
    }
    if s.resource_profile.is_some() {
        return Err(BundleError::feat(bid, "agent.resource_profile"));
    }
    if !sids.insert(id.clone()) {
        return Err(BundleError::DuplicateStableAgentId { stable_id: id });
    }
    let (prompt, prompt_source) = match (s.prompt.take(), md_p) {
        (Some(p), None) => {
            let p = normalize_source_path(bid, &p)?;
            let t = str::from_utf8(files.get(&p).ok_or_else(|| BundleError::missing(bid, &p))?)
                .map_err(|e| invalid_manifest(bid, format!("prompt `{p}` is not UTF-8: {e}")))?;
            (Some(t.trim_end().to_string()), Some(p))
        }
        (None, Some((b, src))) => (Some(b.into()), Some(src.into())),
        (None, None) => (None, None),
        (Some(_), Some(_)) => {
            bail_manifest!(bid, "Markdown Agent cannot also name a prompt resource")
        }
    };
    let prompt_digest = prompt.as_deref().map(|t| digest_bytes(t.as_bytes()));
    let mut advertise = s
        .advertise
        .into_iter()
        .map(|v| match v {
            Value::String(n) => Ok(n),
            _ => Err(invalid_manifest(
                bid,
                format!("agent `{id}` advertise entries must be tool name strings"),
            )),
        })
        .collect::<Res<Vec<_>>>()?;
    for list in [
        &mut advertise,
        &mut s.can_spawn,
        &mut s.resource_view.allow,
        &mut s.resource_view.deny,
    ] {
        list.sort();
        list.dedup();
    }
    s.hook_refs.sort();
    Ok(PreparedAgent {
        id: AgentName::new(id),
        description: s.description,
        role,
        color: s.color,
        prompt,
        prompt_source,
        prompt_digest,
        model_policy: s.model_policy,
        workdir: s.workdir,
        resource_view: s.resource_view,
        can_spawn: s.can_spawn.into_iter().map(AgentName::new).collect(),
        private: s.private,
        hook_refs: s.hook_refs,
        advertise,
        handoff: s.handoff,
    })
}
fn prepare_resources(
    bid: &str,
    kind: &str,
    files: &BTreeMap<String, Vec<u8>>,
    res: Vec<SourceResource>,
    bin: bool,
) -> Res<Vec<PreparedResource>> {
    use base64::Engine as _;
    let (mut canon, mut aliases, mut out) = (
        BTreeSet::new(),
        BTreeSet::new(),
        Vec::with_capacity(res.len()),
    );
    for mut r in res {
        if !canon.insert(r.id.clone()) || (bin && !r.aliases.is_empty()) {
            return Err(BundleError::ns(bid, r.id));
        }
        r.aliases.sort();
        r.aliases.dedup();
        for a in &r.aliases {
            if canon.contains(a) || !aliases.insert(a.clone()) {
                return Err(BundleError::alias(bid, a));
            }
        }
        if aliases.contains(&r.id) {
            return Err(BundleError::ns(bid, r.id));
        }
        if (bin || kind != "tool")
            && let Some(target) = r.overrides
        {
            return Err(BundleError::InvalidOverride {
                bundle_id: bid.into(),
                target,
                detail: format!("`overrides` is not supported on `{kind}` `{}`", r.id),
            });
        }
        let path = normalize_source_path(bid, &r.path)?;
        let bytes = files
            .get(&path)
            .ok_or_else(|| BundleError::missing(bid, &path))?;
        let (content, binary_base64) = if bin {
            (
                String::new(),
                Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
            )
        } else {
            (
                str::from_utf8(bytes)
                    .map_err(|e| {
                        invalid_manifest(bid, format!("resource `{path}` is not UTF-8: {e}"))
                    })?
                    .into(),
                None,
            )
        };
        out.push(PreparedResource {
            stable_id: format!("bundle:{bid}/{kind}/{}", r.id),
            local_id: r.id,
            source_path: path,
            digest: digest_bytes(bytes),
            content,
            binary_base64,
            aliases: r.aliases,
            overrides: r.overrides,
        });
    }
    out.sort_by(resource_order);
    Ok(out)
}
