//! Manifest `mounts` validation and deterministic auto-projection for legacy v2 bundles.

use std::collections::{BTreeMap, BTreeSet};

use hya_domain::domain::bundle::{Bundle, CliCommand, PreparedNativeCapability};
use hya_domain::domain::bus_mount::{
    CapabilitySpecDecl, ExecutionMode, MountExportDecl, MountPoint, MountTopology,
    PreparedBundleMounts, SystemMountKind,
};
use thiserror::Error;

/// Tools that cannot be overridden or mounted by external bundles.
pub const RESERVED_OVERRIDE_TOOLS: [&str; 2] = ["todo", "rewrite"];

/// Statically protected built-in tools that may never appear in tool `aliases`.
///
/// `todo` and `rewrite` cannot be overridden at all; `read` may only be overridden
/// by a tool whose canonical name is `read` with `overrides: hya/bare`.
pub const PROTECTED_TOOL_ALIASES: [&str; 3] = ["todo", "rewrite", "read"];

/// Peer token referring to the host's built-in stack bottom implementation.
pub const BUILTIN_MOUNT_PEER: &str = "builtin";

/// Validation error returned when inspecting declarative bundle `mounts`.
#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum MountValidationError {
    /// Attempted to mount or replace a kernel-reserved tool (`todo` or `rewrite`).
    #[error("reserved tool `{tool}` cannot be overridden")]
    ReservedTool {
        /// Reserved tool name.
        tool: String,
    },
    /// Manifest `mounts` entry violated structural or contract rules.
    #[error("{0}")]
    Invalid(String),
}

fn is_bundle_id(id: &str) -> bool {
    let seg = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    id.split_once('/').is_some_and(|(p, n)| seg(p) && seg(n))
}

fn valid_peer_ref(bid: &str, peer: &str) -> bool {
    (peer == BUILTIN_MOUNT_PEER || is_bundle_id(peer)) && peer != bid
}

fn valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn validate_contract_spec(spec: &CapabilitySpecDecl) -> Result<MountPoint, MountValidationError> {
    let mp = spec.mount_point().map_err(|e| {
        MountValidationError::Invalid(format!("mounts.exports: invalid contract: {e}"))
    })?;
    if spec.major == 0 {
        return Err(MountValidationError::Invalid(format!(
            "mounts.exports: contract `{mp}` major version must be positive"
        )));
    }
    if spec.revision == Some(0) {
        return Err(MountValidationError::Invalid(format!(
            "mounts.exports: contract `{mp}` revision must be positive"
        )));
    }
    if let Some(sha) = &spec.schema_sha256
        && !valid_sha256_hex(sha)
    {
        return Err(MountValidationError::Invalid(format!(
            "mounts.exports: contract `{mp}` schema_sha256 must be 64 hex characters"
        )));
    }
    Ok(mp)
}

/// Validate and canonicalize explicit `mounts` declarations for bundle `bid`.
pub fn validate_mounts_decl(
    bid: &str,
    mounts: &PreparedBundleMounts,
) -> Result<PreparedBundleMounts, MountValidationError> {
    let mut seen_exports = BTreeSet::new();
    let mut exports = Vec::with_capacity(mounts.exports.len());
    for raw in &mounts.exports {
        let point_str = raw.point.canonical();
        if !seen_exports.insert(point_str.clone()) {
            return Err(MountValidationError::Invalid(format!(
                "mounts.exports: duplicate mount point `{point_str}`"
            )));
        }
        if let MountPoint::System {
            kind: SystemMountKind::Tool,
            target,
        } = &raw.point
            && RESERVED_OVERRIDE_TOOLS.contains(&target.as_str())
        {
            return Err(MountValidationError::ReservedTool {
                tool: target.clone(),
            });
        }
        if !raw.replaces.is_empty() {
            if raw.topology != MountTopology::ExclusiveStack {
                return Err(MountValidationError::Invalid(format!(
                    "mounts.exports `{point_str}`: `replaces` is only valid on `exclusive` topology"
                )));
            }
            for target in &raw.replaces {
                if !valid_peer_ref(bid, target) {
                    return Err(MountValidationError::Invalid(format!(
                        "mounts.exports `{point_str}`: invalid `replaces` target `{target}`"
                    )));
                }
            }
        }
        if !raw.before.is_empty() || !raw.after.is_empty() {
            if raw.topology != MountTopology::OrderedPipeline {
                return Err(MountValidationError::Invalid(format!(
                    "mounts.exports `{point_str}`: `before` and `after` require `pipeline` topology"
                )));
            }
            for peer in raw.before.iter().chain(&raw.after) {
                if !valid_peer_ref(bid, peer) {
                    return Err(MountValidationError::Invalid(format!(
                        "mounts.exports `{point_str}`: invalid pipeline peer `{peer}`"
                    )));
                }
            }
            let before_set: BTreeSet<&str> = raw.before.iter().map(String::as_str).collect();
            for peer in &raw.after {
                if before_set.contains(peer.as_str()) {
                    return Err(MountValidationError::Invalid(format!(
                        "mounts.exports `{point_str}`: peer `{peer}` cannot be in both `before` and `after`"
                    )));
                }
            }
        }
        if let MountPoint::Contract { .. } = &raw.point {
            let Some(spec) = &raw.contract else {
                return Err(MountValidationError::Invalid(format!(
                    "mounts.exports `{point_str}`: contract mount requires `contract` metadata"
                )));
            };
            let spec_point = validate_contract_spec(spec)?;
            if spec_point != raw.point {
                return Err(MountValidationError::Invalid(format!(
                    "mounts.exports `{point_str}`: contract metadata `{spec_point}` does not match mount point"
                )));
            }
        } else if let Some(spec) = &raw.contract {
            validate_contract_spec(spec)?;
        }
        if let Some(sha) = &raw.schema_sha256
            && !valid_sha256_hex(sha)
        {
            return Err(MountValidationError::Invalid(format!(
                "mounts.exports `{point_str}`: schema_sha256 must be 64 hex characters"
            )));
        }
        let mut entry = raw.clone();
        entry.replaces.sort();
        entry.replaces.dedup();
        entry.before.sort();
        entry.before.dedup();
        entry.after.sort();
        entry.after.dedup();
        if let Some(sha) = &mut entry.schema_sha256 {
            *sha = sha.to_ascii_lowercase();
        }
        if let Some(spec) = &mut entry.contract
            && let Some(sha) = &mut spec.schema_sha256
        {
            *sha = sha.to_ascii_lowercase();
        }
        exports.push(entry);
    }
    exports.sort_by(|a, b| a.point.cmp(&b.point));

    Ok(PreparedBundleMounts { exports })
}

fn collect_legacy_replaces(
    bid: &str,
    bundle_ov: Option<&str>,
    item_ov: Option<&str>,
) -> Vec<String> {
    let mut set = BTreeSet::new();
    for target in bundle_ov.into_iter().chain(item_ov) {
        if valid_peer_ref(bid, target) {
            set.insert(target.to_owned());
        }
    }
    set.into_iter().collect()
}

fn canonical_api_service(id: &str) -> &str {
    id.split_once('/').map_or(id, |(_, name)| name)
}

fn collect_cli_drivers(cmds: &[CliCommand], out: &mut BTreeSet<String>) {
    for cmd in cmds {
        if let Some(driver) = &cmd.driver {
            out.insert(driver.clone());
        }
        collect_cli_drivers(&cmd.subcommands, out);
    }
}

/// Deterministically project a legacy v2 [`Bundle`] without explicit `mounts` into unified mounts.
#[must_use]
pub fn auto_project_mounts(bundle: &Bundle) -> PreparedBundleMounts {
    let bid = bundle.identity().id.as_str();
    let bundle_ov = bundle.overrides();
    let mut exports: BTreeMap<MountPoint, MountExportDecl> = BTreeMap::new();

    let mut insert_export = |decl: MountExportDecl| {
        exports
            .entry(decl.point.clone())
            .and_modify(|existing| {
                for r in &decl.replaces {
                    if !existing.replaces.contains(r) {
                        existing.replaces.push(r.clone());
                    }
                }
                existing.replaces.sort();
            })
            .or_insert(decl);
    };

    for tool in bundle.tools() {
        let replaces = collect_legacy_replaces(bid, bundle_ov, tool.overrides.as_deref());
        let names = std::iter::once((tool.local_id.as_str(), false))
            .chain(tool.aliases.iter().map(|a| (a.as_str(), true)));
        for (name, is_alias) in names {
            if RESERVED_OVERRIDE_TOOLS.contains(&name)
                || (is_alias && PROTECTED_TOOL_ALIASES.contains(&name))
            {
                continue;
            }
            if let Ok(point) = MountPoint::system(SystemMountKind::Tool, name) {
                insert_export(MountExportDecl {
                    point,
                    topology: MountTopology::ExclusiveStack,
                    mode: ExecutionMode::Scoped,
                    replaces: replaces.clone(),
                    before: Vec::new(),
                    after: Vec::new(),
                    contract: None,
                    streams: false,
                    schema_version: None,
                    schema_sha256: None,
                });
            }
        }
    }

    for hook in bundle.hooks() {
        if let Ok(point) = MountPoint::system(SystemMountKind::Hook, &hook.local_id) {
            let topology = point.default_topology();
            insert_export(MountExportDecl {
                point,
                topology,
                mode: ExecutionMode::Scoped,
                replaces: Vec::new(),
                before: Vec::new(),
                after: Vec::new(),
                contract: None,
                streams: false,
                schema_version: None,
                schema_sha256: None,
            });
        }
    }

    let has_native_cap = |cap: PreparedNativeCapability| {
        bundle
            .runtime()
            .is_some_and(|rt| rt.capabilities.contains(&cap))
    };

    if (!bundle.apis.is_empty() || has_native_cap(PreparedNativeCapability::Apis))
        && let Ok(point) = MountPoint::system(SystemMountKind::Api, canonical_api_service(bid))
    {
        insert_export(MountExportDecl {
            point,
            topology: MountTopology::ExclusiveStack,
            mode: ExecutionMode::Scoped,
            replaces: collect_legacy_replaces(bid, bundle_ov, None),
            before: Vec::new(),
            after: Vec::new(),
            contract: None,
            streams: false,
            schema_version: None,
            schema_sha256: None,
        });
    }

    for schema in &bundle.schemas {
        if let Ok(point) = MountPoint::system(SystemMountKind::Uri, &schema.scheme) {
            insert_export(MountExportDecl {
                point,
                topology: MountTopology::ExclusiveStack,
                mode: ExecutionMode::Scoped,
                replaces: collect_legacy_replaces(bid, bundle_ov, None),
                before: Vec::new(),
                after: Vec::new(),
                contract: None,
                streams: false,
                schema_version: None,
                schema_sha256: None,
            });
        }
    }

    let mut drivers = BTreeSet::new();
    collect_cli_drivers(bundle.cli(), &mut drivers);
    for driver in drivers {
        if let Ok(point) = MountPoint::system(SystemMountKind::Driver, driver) {
            insert_export(MountExportDecl {
                point,
                topology: MountTopology::ExclusiveStack,
                mode: ExecutionMode::Scoped,
                replaces: Vec::new(),
                before: Vec::new(),
                after: Vec::new(),
                contract: None,
                streams: false,
                schema_version: None,
                schema_sha256: None,
            });
        }
    }

    for skill in bundle.skills() {
        if let Ok(point) = MountPoint::system(SystemMountKind::Skill, &skill.local_id) {
            insert_export(MountExportDecl {
                point,
                topology: MountTopology::ExclusiveStack,
                mode: ExecutionMode::Pure,
                replaces: Vec::new(),
                before: Vec::new(),
                after: Vec::new(),
                contract: None,
                streams: false,
                schema_version: None,
                schema_sha256: None,
            });
        }
    }

    for command in bundle.commands() {
        if let Ok(point) = MountPoint::system(SystemMountKind::Command, &command.local_id) {
            insert_export(MountExportDecl {
                point,
                topology: MountTopology::ExclusiveStack,
                mode: ExecutionMode::Pure,
                replaces: Vec::new(),
                before: Vec::new(),
                after: Vec::new(),
                contract: None,
                streams: false,
                schema_version: None,
                schema_sha256: None,
            });
        }
    }

    for agent in bundle.agents() {
        if let Ok(point) = MountPoint::system(SystemMountKind::Agent, agent.id.as_str()) {
            insert_export(MountExportDecl {
                point,
                topology: MountTopology::ExclusiveStack,
                mode: ExecutionMode::Pure,
                replaces: Vec::new(),
                before: Vec::new(),
                after: Vec::new(),
                contract: None,
                streams: false,
                schema_version: None,
                schema_sha256: None,
            });
        }
    }

    if has_native_cap(PreparedNativeCapability::Rewriters)
        && let Ok(point) = MountPoint::system(SystemMountKind::Rewriter, bundle.namespace())
    {
        insert_export(MountExportDecl {
            point,
            topology: MountTopology::OrderedPipeline,
            mode: ExecutionMode::Scoped,
            replaces: Vec::new(),
            before: Vec::new(),
            after: Vec::new(),
            contract: None,
            streams: false,
            schema_version: None,
            schema_sha256: None,
        });
    }

    if has_native_cap(PreparedNativeCapability::Providers)
        && let Ok(point) = MountPoint::system(SystemMountKind::Provider, bundle.namespace())
    {
        insert_export(MountExportDecl {
            point,
            topology: MountTopology::ExclusiveStack,
            mode: ExecutionMode::Scoped,
            replaces: collect_legacy_replaces(bid, bundle_ov, None),
            before: Vec::new(),
            after: Vec::new(),
            contract: None,
            streams: false,
            schema_version: None,
            schema_sha256: None,
        });
    }

    PreparedBundleMounts {
        exports: exports.into_values().collect(),
    }
}

/// Effective mount table for `bundle`: returns explicit `mounts` when declared,
/// or deterministically auto-projects legacy v2 fields otherwise.
#[must_use]
pub fn effective_mounts(bundle: &Bundle) -> PreparedBundleMounts {
    bundle
        .mounts()
        .cloned()
        .unwrap_or_else(|| auto_project_mounts(bundle))
}

/// Validate that a bundle with explicit `mounts` declares a mount export for
/// every canonical capability declared in its manifest.
///
/// Legacy bundles with `bundle.mounts().is_none()` use deterministic
/// [`auto_project_mounts`] and always pass this check. Tool `aliases` belong to
/// their canonical `hya.tool/<name>` mount and do not require separate entries.
pub fn validate_explicit_mounts_completeness(bundle: &Bundle) -> Result<(), MountValidationError> {
    let Some(mounts) = bundle.mounts() else {
        return Ok(());
    };
    let declared: BTreeSet<String> = mounts.exports.iter().map(|e| e.point.canonical()).collect();
    let mut missing = Vec::new();
    let mut require = |point: String| {
        if !declared.contains(&point) {
            missing.push(point);
        }
    };

    for tool in bundle.tools() {
        if !RESERVED_OVERRIDE_TOOLS.contains(&tool.local_id.as_str()) {
            require(format!("hya.tool/{}", tool.local_id));
        }
    }
    for hook in bundle.hooks() {
        require(format!("hya.hook/{}", hook.local_id));
    }
    for skill in bundle.skills() {
        require(format!("hya.skill/{}", skill.local_id));
    }
    for cmd in bundle.commands() {
        require(format!("hya.command/{}", cmd.local_id));
    }
    for agent in bundle.agents() {
        require(format!("hya.agent/{}", agent.id));
    }
    for schema in &bundle.schemas {
        require(format!("hya.uri/{}", schema.scheme));
    }
    let mut drivers = BTreeSet::new();
    collect_cli_drivers(bundle.cli(), &mut drivers);
    for driver in drivers {
        require(format!("hya.driver/{driver}"));
    }
    let has_apis = !bundle.apis.is_empty()
        || bundle
            .runtime()
            .is_some_and(|rt| rt.capabilities.contains(&PreparedNativeCapability::Apis));
    if has_apis {
        let service = canonical_api_service(bundle.identity().id.as_str());
        require(format!("hya.api/{service}"));
    }

    if !missing.is_empty() {
        missing.sort();
        missing.dedup();
        return Err(MountValidationError::Invalid(format!(
            "explicit `mounts.exports` is missing declared capabilities: {}",
            missing.join(", ")
        )));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use hya_domain::domain::bundle::{
        BundleIdentity, BundleToolPlane, PreparedResource, PreparedSchema,
    };

    fn dummy_resource(bid: &str, kind: &str, id: &str, ov: Option<&str>) -> PreparedResource {
        PreparedResource {
            local_id: id.into(),
            stable_id: format!("bundle:{bid}/{kind}/{id}"),
            source_path: format!("{kind}s/{id}.txt"),
            digest: "0".repeat(64),
            content: "body".into(),
            binary_base64: None,
            aliases: Vec::new(),
            overrides: ov.map(str::to_owned),
        }
    }

    #[test]
    fn validate_mounts_rejects_reserved_tools_and_topology_mismatches() {
        let reserved = PreparedBundleMounts {
            exports: vec![MountExportDecl {
                point: MountPoint::parse("hya.tool/todo").unwrap(),
                topology: MountTopology::ExclusiveStack,
                mode: ExecutionMode::Scoped,
                replaces: vec!["builtin".into()],
                before: vec![],
                after: vec![],
                contract: None,
                streams: false,
                schema_version: None,
                schema_sha256: None,
            }],
        };
        assert!(matches!(
            validate_mounts_decl("acme/bad", &reserved),
            Err(MountValidationError::ReservedTool { tool }) if tool == "todo"
        ));

        let bad_pipeline = PreparedBundleMounts {
            exports: vec![MountExportDecl {
                point: MountPoint::parse("hya.hook/tool.execute.before").unwrap(),
                topology: MountTopology::OrderedPipeline,
                mode: ExecutionMode::Scoped,
                replaces: vec![],
                before: vec!["hya/a".into()],
                after: vec!["hya/a".into()],
                contract: None,
                streams: false,
                schema_version: None,
                schema_sha256: None,
            }],
        };
        assert!(validate_mounts_decl("acme/bad", &bad_pipeline).is_err());

        let valid = PreparedBundleMounts {
            exports: vec![
                MountExportDecl {
                    point: MountPoint::parse("hya.api/demo").unwrap(),
                    topology: MountTopology::ExclusiveStack,
                    mode: ExecutionMode::Scoped,
                    replaces: vec!["other/demo".into(), "builtin".into()],
                    before: vec![],
                    after: vec![],
                    contract: None,
                    streams: true,
                    schema_version: None,
                    schema_sha256: None,
                },
                MountExportDecl {
                    point: MountPoint::parse("demo.eval/verify").unwrap(),
                    topology: MountTopology::ExclusiveStack,
                    mode: ExecutionMode::Pure,
                    replaces: vec![],
                    before: vec![],
                    after: vec![],
                    contract: Some(CapabilitySpecDecl {
                        namespace: "demo.eval".into(),
                        operation: "verify".into(),
                        major: 1,
                        revision: Some(1),
                        schema_sha256: None,
                    }),
                    streams: false,
                    schema_version: None,
                    schema_sha256: None,
                },
            ],
        };
        let canon = validate_mounts_decl("acme/demo", &valid).unwrap();
        assert_eq!(canon.exports[0].replaces, vec!["builtin", "other/demo"]);
    }

    #[test]
    fn auto_project_maps_legacy_resources_and_overrides_deterministically() {
        let bid = "acme/legacy";
        let bundle = Bundle {
            format_version: 5,
            identity: BundleIdentity {
                id: bid.into(),
                version: "0.1.0".into(),
                publisher: "acme".into(),
            },
            check: None,
            namespace: Some("legacy".into()),
            overrides: Some("other/base".into()),
            requires: vec![],
            default_agent: None,
            tool_plane: BundleToolPlane::InternalPublic,
            profile: None,
            services: None,
            mounts: None,
            digest: String::new(),
            agents: vec![],
            tools: vec![
                dummy_resource(bid, "tool", "read", Some("third/read")),
                dummy_resource(bid, "tool", "todo", None),
            ],
            skills: vec![dummy_resource(bid, "skill", "guide", None)],
            commands: vec![],
            mcp: vec![],
            hooks: vec![
                dummy_resource(bid, "hook", "session.start", None),
                dummy_resource(bid, "hook", "tool.execute.before", None),
            ],
            extensions: vec![],
            tui: None,
            schemas: vec![PreparedSchema {
                scheme: "mem".into(),
                tool: "read".into(),
                writable: false,
            }],
            process: None,
            runtime: None,
            apis: vec![],
            permission_modes: vec![],
            cli: vec![],
        };

        let projected = effective_mounts(&bundle);
        let by_point: BTreeMap<_, _> = projected
            .exports
            .iter()
            .map(|e| (e.point.canonical(), e))
            .collect();

        assert!(!by_point.contains_key("hya.tool/todo"));
        let read = by_point["hya.tool/read"];
        assert_eq!(read.topology, MountTopology::ExclusiveStack);
        assert_eq!(read.replaces, vec!["other/base", "third/read"]);
        assert_eq!(
            by_point["hya.hook/session.start"].topology,
            MountTopology::FanOut
        );
        assert_eq!(
            by_point["hya.hook/tool.execute.before"].topology,
            MountTopology::OrderedPipeline
        );
        assert_eq!(by_point["hya.uri/mem"].replaces, vec!["other/base"]);
        assert_eq!(by_point["hya.skill/guide"].mode, ExecutionMode::Pure);
    }

    #[test]
    fn explicit_mounts_completeness_enforces_binary_rule() {
        let bid = "acme/explicit";
        let mut tool = dummy_resource(bid, "tool", "fetch_url", None);
        tool.aliases = vec!["fetch".into()];
        let mut bundle = Bundle {
            format_version: 5,
            identity: BundleIdentity {
                id: bid.into(),
                version: "0.1.0".into(),
                publisher: "acme".into(),
            },
            check: None,
            namespace: Some("explicit".into()),
            overrides: None,
            requires: vec![],
            default_agent: None,
            tool_plane: BundleToolPlane::InternalPublic,
            profile: None,
            services: None,
            mounts: None,
            digest: String::new(),
            agents: vec![],
            tools: vec![tool],
            skills: vec![dummy_resource(bid, "skill", "guide", None)],
            commands: vec![],
            mcp: vec![],
            hooks: vec![],
            extensions: vec![],
            tui: None,
            schemas: vec![],
            process: None,
            runtime: None,
            apis: vec![],
            permission_modes: vec![],
            cli: vec![],
        };

        // Legacy bundle without `mounts` passes completeness (uses auto_project_mounts).
        assert!(validate_explicit_mounts_completeness(&bundle).is_ok());

        // Explicit `mounts` missing `hya.skill/guide` is rejected.
        let export = |point: &str, mode: ExecutionMode| MountExportDecl {
            point: MountPoint::parse(point).unwrap(),
            topology: MountTopology::ExclusiveStack,
            mode,
            replaces: vec![],
            before: vec![],
            after: vec![],
            contract: None,
            streams: false,
            schema_version: None,
            schema_sha256: None,
        };
        bundle.mounts = Some(PreparedBundleMounts {
            exports: vec![export("hya.tool/fetch_url", ExecutionMode::Scoped)],
        });
        let err = validate_explicit_mounts_completeness(&bundle).unwrap_err();
        assert!(
            err.to_string().contains("hya.skill/guide"),
            "unexpected error: {err}"
        );

        // Explicit `mounts` covering canonical capabilities (without needing alias `hya.tool/fetch`) passes.
        bundle.mounts = Some(PreparedBundleMounts {
            exports: vec![
                export("hya.tool/fetch_url", ExecutionMode::Scoped),
                export("hya.skill/guide", ExecutionMode::Pure),
            ],
        });
        assert!(validate_explicit_mounts_completeness(&bundle).is_ok());
    }

    #[test]
    fn explicit_mounts_api_requires_identity_basename_not_namespace() {
        use hya_domain::domain::bundle::{
            ApiMethod, ApiScope, PreparedApi, PreparedRuntime, PreparedRuntimeKind,
        };

        let bid = "acme/foo";
        let export = |point: &str| MountExportDecl {
            point: MountPoint::parse(point).unwrap(),
            topology: MountTopology::ExclusiveStack,
            mode: ExecutionMode::Scoped,
            replaces: vec![],
            before: vec![],
            after: vec![],
            contract: None,
            streams: false,
            schema_version: None,
            schema_sha256: None,
        };
        let mut bundle = Bundle {
            format_version: 5,
            identity: BundleIdentity {
                id: bid.into(),
                version: "0.1.0".into(),
                publisher: "acme".into(),
            },
            check: None,
            namespace: Some("bar".into()),
            overrides: None,
            requires: vec![],
            default_agent: None,
            tool_plane: BundleToolPlane::InternalPublic,
            profile: None,
            services: None,
            mounts: Some(PreparedBundleMounts {
                exports: vec![export("hya.api/bar")],
            }),
            digest: String::new(),
            agents: vec![],
            tools: vec![],
            skills: vec![],
            commands: vec![],
            mcp: vec![],
            hooks: vec![],
            extensions: vec![],
            tui: None,
            schemas: vec![],
            process: None,
            runtime: Some(PreparedRuntime {
                kind: PreparedRuntimeKind::Native,
                mode: None,
                entry: None,
                abi_version: Some(3),
                crate_dir: None,
                library: None,
                native_artifact: None,
                capabilities: vec![PreparedNativeCapability::Apis],
            }),
            apis: vec![PreparedApi {
                id: "status".into(),
                method: ApiMethod::Get,
                scope: ApiScope::Global,
                path: "/status".into(),
                description: "status".into(),
                request_schema: None,
                response_schema: None,
            }],
            permission_modes: vec![],
            cli: vec![],
        };

        // Declaring only `hya.api/bar` (matching namespace, not id basename) must fail and demand `hya.api/foo`.
        let err = validate_explicit_mounts_completeness(&bundle).unwrap_err();
        assert!(
            err.to_string().contains("hya.api/foo"),
            "expected missing canonical `hya.api/foo`, got: {err}"
        );

        // Declaring canonical `hya.api/foo` passes.
        bundle.mounts = Some(PreparedBundleMounts {
            exports: vec![export("hya.api/foo")],
        });
        assert!(validate_explicit_mounts_completeness(&bundle).is_ok());

        // Auto-projection for legacy bundle with namespace != id basename also uses `hya.api/foo`.
        bundle.mounts = None;
        let projected = effective_mounts(&bundle);
        assert!(
            projected
                .exports
                .iter()
                .any(|e| e.point.canonical() == "hya.api/foo")
        );
        assert!(
            !projected
                .exports
                .iter()
                .any(|e| e.point.canonical() == "hya.api/bar")
        );
    }
}
