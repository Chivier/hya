//! `hya bus` CLI subcommands (`tree`, `inspect`, `conflicts`, `pin`, `unpin`, `order`, `routes`).
//!
//! Routes requests through the running daemon's `hya.v2.Bus` HTTP/gRPC endpoints when a
//! daemon owns `--db`, and falls back to offline config/bundle inspection & atomic TOML
//! policy editing when no daemon is active.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use hya_api::sdk::Sdk;
use hya_api::v2 as pb;
use hya_domain::domain::bus_mount::{ExecutionMode, MountTopology, ScopeTier};

use crate::app::config::bus_policy::{BusPolicyEdit, apply_bus_policy_edit};
use crate::app::config::{
    self, BusConfigFile, PermissionsStore, active_config_path, load_effective_config,
};
use crate::cli_args::BusCommand;
use crate::cli_io::{print_json, write_stdout_ok};
use crate::engine::mount_table::{BusMountTable, MountNode, MountPolicyOverride};
use crate::server::{
    bus_diagnostics_to_pb, bus_entry_to_pb, bus_route_matches_point, bus_routes_to_pb,
};

fn resolve_dir(directory: Option<PathBuf>) -> Result<PathBuf> {
    let raw = match directory {
        Some(p) => p,
        None => std::env::current_dir().context("resolve current directory")?,
    };
    Ok(std::fs::canonicalize(&raw).unwrap_or(raw))
}

async fn connect_running_daemon(db: &str, dir: &Path) -> Result<Option<Sdk>> {
    let Some(found) = crate::discovery::running(db).await else {
        return Ok(None);
    };
    let sdk = Sdk::for_local_daemon(found.url, dir.to_string_lossy())
        .context("connect to running hya daemon")?;
    Ok(Some(sdk))
}

fn load_effective_bus_config(dir: &Path) -> Result<BusConfigFile> {
    let cfg_path = active_config_path();
    let trusted = config::active_permissions_path()
        .ok()
        .and_then(|p| PermissionsStore::open(p).ok())
        .map(|store| {
            config::runtime_roots_trust(&store.snapshot(), &[dir.to_path_buf()]).trusted_all_roots
        })
        .unwrap_or_default();
    match load_effective_config(&cfg_path, &trusted) {
        Ok(report) => Ok(report.settings.bus_config().clone()),
        Err(_) => Ok(load_effective_config(&cfg_path, &[])?
            .settings
            .bus_config()
            .clone()),
    }
}

fn mount_overrides(cfg: &BusConfigFile) -> BTreeMap<String, MountPolicyOverride> {
    cfg.mounts
        .iter()
        .map(|(point, file)| {
            (
                point.clone(),
                MountPolicyOverride {
                    admin_owner: None,
                    owner: file.owner.clone(),
                    priority: file.priority.clone(),
                    order: file.order.clone(),
                    disable: file.disable.iter().cloned().collect(),
                },
            )
        })
        .collect()
}

async fn build_offline_table(
    dir: &Path,
    rt: &crate::app::RuntimeFlags,
) -> Result<(BusMountTable, BusConfigFile)> {
    let bus_cfg = load_effective_bus_config(dir)?;
    let mut nodes: Vec<MountNode> = Vec::new();

    // Built-in core tools.
    for schema in crate::app::bare_tool_registry().schemas() {
        nodes.push(MountNode::new(
            format!("hya.tool/{}", schema.name),
            "builtin",
            MountTopology::ExclusiveStack,
            ExecutionMode::Scoped,
            ScopeTier::Builtin,
        ));
    }

    // Built-in agents.
    for agent in crate::app::builtin_agent_catalog()?.selectable() {
        nodes.push(MountNode::new(
            format!("hya.agent/{}", agent.stable_id),
            "builtin",
            MountTopology::ExclusiveStack,
            ExecutionMode::Scoped,
            ScopeTier::Builtin,
        ));
    }

    // Installed bundle manifests (unless `--pure` disables bundles).
    if !rt.pure {
        let reg_path = crate::app::bundle_registry_path();
        if reg_path.exists()
            && let Some(path_str) = reg_path.to_str()
            && let Ok(reg) = crate::app::bundle_registry::BundleRegistry::connect(path_str).await
        {
            let profile = config::state_profile().unwrap_or_else(|_| "default".to_owned());
            if let Ok(snap) = reg.verified_profile(&profile).await {
                for prepared in &snap.bundles {
                    let bundle = prepared.bundle();
                    if !snap.profile_overrides.allows_bundle(&profile, bundle) {
                        continue;
                    }
                    let id = bundle.identity().id.as_str();
                    let eff = crate::bundle::effective_mounts(bundle);
                    for decl in eff.exports {
                        let mut node = MountNode::new(
                            decl.point.canonical(),
                            id,
                            decl.topology,
                            decl.mode,
                            ScopeTier::Global,
                        );
                        node.replaces = decl.replaces;
                        node.before = decl.before;
                        node.after = decl.after;
                        node.mutable = decl.topology == MountTopology::OrderedPipeline;
                        node.supports_stream = decl.streams;
                        nodes.push(node);
                    }
                }
            }
        }
    }

    let overrides = mount_overrides(&bus_cfg);
    Ok((BusMountTable::build(nodes, &overrides), bus_cfg))
}

// --- Human-readable formatting ---

fn topology_label(v: i32) -> &'static str {
    match pb::BusMountTopology::try_from(v).ok() {
        Some(pb::BusMountTopology::ExclusiveStack) => "exclusive",
        Some(pb::BusMountTopology::OrderedPipeline) => "pipeline",
        Some(pb::BusMountTopology::FanOut) => "fan_out",
        _ => "unknown",
    }
}

fn mode_label(v: i32) -> &'static str {
    match pb::BusExecutionMode::try_from(v).ok() {
        Some(pb::BusExecutionMode::Pure) => "pure",
        Some(pb::BusExecutionMode::Scoped) => "scoped",
        _ => "unknown",
    }
}

fn status_label(v: i32) -> &'static str {
    match pb::BusMountStatus::try_from(v).ok() {
        Some(pb::BusMountStatus::Active) => "active",
        Some(pb::BusMountStatus::Fallback) => "fallback",
        Some(pb::BusMountStatus::Conflict) => "CONFLICT",
        Some(pb::BusMountStatus::Empty) => "empty",
        _ => "unknown",
    }
}

fn tier_label(v: i32) -> &'static str {
    match pb::BusScopeTier::try_from(v).ok() {
        Some(pb::BusScopeTier::Builtin) => "builtin",
        Some(pb::BusScopeTier::Global) => "global",
        Some(pb::BusScopeTier::Profile) => "profile",
        Some(pb::BusScopeTier::Project) => "project",
        Some(pb::BusScopeTier::Session) => "session",
        Some(pb::BusScopeTier::PolicyPin) => "policy-pin",
        Some(pb::BusScopeTier::AdminEnvLock) => "admin-lock",
        _ => "unspecified",
    }
}

fn route_action_label(v: i32) -> &'static str {
    match pb::BusRouteAction::try_from(v).ok() {
        Some(pb::BusRouteAction::Allow) => "allow",
        Some(pb::BusRouteAction::Deny) => "deny",
        Some(pb::BusRouteAction::DiscoverOnly) => "discover_only",
        _ => "unspecified",
    }
}

fn primary_mode_label(entry: &pb::BusMountEntry) -> &'static str {
    entry
        .candidates
        .iter()
        .find(|c| c.active)
        .or_else(|| entry.candidates.first())
        .map_or("scoped", |c| mode_label(c.mode))
}

fn shadowed_providers(entry: &pb::BusMountEntry) -> Vec<&str> {
    entry
        .candidates
        .iter()
        .filter(|c| c.shadowed)
        .map(|c| c.provider_id.as_str())
        .collect()
}

pub(crate) fn format_mount_tree(resp: &pb::ListMountsResponse) -> String {
    let mut out = String::new();
    let gen_label = if resp.generation.is_empty() {
        "offline"
    } else {
        &resp.generation
    };
    let _ = writeln!(
        out,
        "hya-bus mounts ({} entries, {} conflict(s), gen {gen_label})",
        resp.mounts.len(),
        resp.conflict_count
    );
    if resp.mounts.is_empty() {
        let _ = writeln!(out, "  (no mounts matched)");
        return out;
    }
    let mut grouped: BTreeMap<&str, Vec<&pb::BusMountEntry>> = BTreeMap::new();
    for entry in &resp.mounts {
        grouped
            .entry(if entry.domain.is_empty() {
                "other"
            } else {
                &entry.domain
            })
            .or_default()
            .push(entry);
    }
    for (domain, mut entries) in grouped {
        entries.sort_by(|a, b| a.point.cmp(&b.point));
        let _ = writeln!(out, "\n{domain} ({})", entries.len());
        for entry in entries {
            let status = status_label(entry.status);
            let topo = topology_label(entry.topology);
            let mode = primary_mode_label(entry);
            let detail = match pb::BusMountTopology::try_from(entry.topology).ok() {
                Some(pb::BusMountTopology::ExclusiveStack) => {
                    let owner = if entry.active_owner.is_empty() {
                        "(none)".to_owned()
                    } else if !entry.pinned_owner.is_empty()
                        && entry.pinned_owner == entry.active_owner
                    {
                        format!("{} [pinned]", entry.active_owner)
                    } else {
                        entry.active_owner.clone()
                    };
                    let mut parts = vec![format!("owner={owner}")];
                    let shadowed = shadowed_providers(entry);
                    if !shadowed.is_empty() {
                        parts.push(format!("shadowed=[{}]", shadowed.join(", ")));
                    }
                    if !entry.conflicting_providers.is_empty() {
                        parts.push(format!(
                            "conflict=[{}]",
                            entry.conflicting_providers.join(", ")
                        ));
                    }
                    parts.join("  ")
                }
                Some(pb::BusMountTopology::OrderedPipeline) => {
                    format!("pipeline=[{}]", entry.pipeline_order.join(" -> "))
                }
                Some(pb::BusMountTopology::FanOut) => {
                    let subs: Vec<&str> = entry
                        .candidates
                        .iter()
                        .filter(|c| c.active)
                        .map(|c| c.provider_id.as_str())
                        .collect();
                    format!("subscribers=[{}]", subs.join(", "))
                }
                _ => String::new(),
            };
            let _ = writeln!(
                out,
                "  {:<36} [{:<8}] {:<9} {:<6} {detail}",
                entry.point, status, topo, mode
            );
        }
    }
    out
}

pub(crate) fn format_mount_inspect(resp: &pb::InspectMountResponse) -> String {
    let mut out = String::new();
    let Some(entry) = &resp.mount else {
        let _ = writeln!(out, "(mount not found)");
        return out;
    };
    let _ = writeln!(out, "Mount:    {}", entry.point);
    let _ = writeln!(out, "Domain:   {} ({})", entry.domain, entry.kind);
    let _ = writeln!(
        out,
        "Topology: {}  Mode: {}  Status: {}",
        topology_label(entry.topology),
        primary_mode_label(entry),
        status_label(entry.status)
    );
    if !entry.active_owner.is_empty() {
        let pin = if entry.pinned_owner == entry.active_owner && !entry.pinned_owner.is_empty() {
            " (pinned)"
        } else {
            ""
        };
        let active_tier = entry
            .candidates
            .iter()
            .find(|c| c.provider_id == entry.active_owner)
            .map_or("unspecified", |c| tier_label(c.tier));
        let _ = writeln!(out, "Active:   {} [{active_tier}]{pin}", entry.active_owner);
    }
    let shadowed = shadowed_providers(entry);
    if !shadowed.is_empty() {
        let _ = writeln!(out, "Shadowed: {}", shadowed.join(" -> "));
    }
    if !entry.pipeline_order.is_empty() {
        let _ = writeln!(out, "Order:    {}", entry.pipeline_order.join(" -> "));
    }
    if !entry.conflict_reason.is_empty() {
        let _ = writeln!(out, "Conflict: {}", entry.conflict_reason);
    }
    if !entry.candidates.is_empty() {
        let _ = writeln!(out, "\nCandidates:");
        for c in &entry.candidates {
            let role = if c.active {
                "active"
            } else if c.shadowed {
                "shadowed"
            } else if c.disabled {
                "disabled"
            } else {
                "candidate"
            };
            let mut tags = vec![
                role,
                tier_label(c.tier),
                mode_label(c.mode),
                c.runtime_kind.as_str(),
            ];
            if !entry.pinned_owner.is_empty() && entry.pinned_owner == c.provider_id {
                tags.push("pinned");
            }
            if c.supports_stream {
                tags.push("stream");
            }
            if c.lazy {
                tags.push("lazy");
            }
            let _ = writeln!(
                out,
                "  - {:<28} priority={:<4} [{}]",
                c.provider_id,
                c.priority,
                tags.join(", ")
            );
        }
    }
    if !resp.conflicts.is_empty() {
        let _ = writeln!(out, "\nConflicts:");
        for c in &resp.conflicts {
            let _ = writeln!(out, "  ! [{}] {}", status_label(c.status), c.reason);
            if let Some(first) = c.candidates.first() {
                let _ = writeln!(out, "    fix: hya bus pin {} {first}", c.point);
            }
        }
    }
    if !resp.routes.is_empty() {
        let _ = writeln!(out, "\nMatching routes:");
        for r in &resp.routes {
            let _ = writeln!(
                out,
                "  {} -> {}  [{}] ({})",
                r.caller,
                r.target,
                route_action_label(r.action),
                r.source
            );
        }
    }
    out
}

pub(crate) fn format_conflicts(resp: &pb::ListConflictsResponse) -> String {
    let mut out = String::new();
    if resp.conflicts.is_empty() && resp.diagnostics.is_empty() {
        let _ = writeln!(out, "No mount conflicts or diagnostics.");
        return out;
    }
    if !resp.conflicts.is_empty() {
        let _ = writeln!(out, "Conflicts ({}):", resp.conflicts.len());
        for c in &resp.conflicts {
            let _ = writeln!(
                out,
                "  [{}] {} ({}, tier={})",
                status_label(c.status),
                c.point,
                topology_label(c.topology),
                tier_label(c.tier)
            );
            let _ = writeln!(out, "    candidates: {}", c.candidates.join(", "));
            if !c.fallback_owner.is_empty() {
                let _ = writeln!(out, "    fallback:   {}", c.fallback_owner);
            }
            if !c.reason.is_empty() {
                let _ = writeln!(out, "    reason:     {}", c.reason);
            }
            if let Some(first) = c.candidates.first() {
                let _ = writeln!(out, "    resolve:    hya bus pin {} {first}", c.point);
            }
        }
    }
    if !resp.diagnostics.is_empty() {
        let _ = writeln!(out, "Diagnostics ({}):", resp.diagnostics.len());
        for d in &resp.diagnostics {
            let _ = writeln!(out, "  - [{}] {}: {}", d.code, d.point, d.message);
        }
    }
    out
}

pub(crate) fn format_routes(routes: &[pb::BusRouteRule]) -> String {
    let mut out = String::new();
    if routes.is_empty() {
        let _ = writeln!(
            out,
            "No [[bus.routes]] rules configured (default policy applies)."
        );
        return out;
    }
    let _ = writeln!(
        out,
        "{:<28} {:<36} {:<14} SOURCE",
        "CALLER", "TARGET", "ACTION"
    );
    for r in routes {
        let _ = writeln!(
            out,
            "{:<28} {:<36} {:<14} {}",
            r.caller,
            r.target,
            route_action_label(r.action),
            r.source
        );
    }
    out
}

// --- Command entry point ---

pub(crate) async fn cmd_bus(
    cmd: BusCommand,
    db: &str,
    rt: &crate::app::RuntimeFlags,
) -> Result<()> {
    match cmd {
        BusCommand::Tree {
            session,
            directory,
            kind,
            conflicts,
            json,
        } => {
            let dir = resolve_dir(directory)?;
            let resp = if let Some(sdk) = connect_running_daemon(db, &dir).await? {
                sdk.list_bus_mounts(session.as_deref(), kind.as_deref(), conflicts)
                    .await
                    .context("list bus mounts from daemon")?
            } else {
                ensure!(
                    session.is_none(),
                    "--session requires a running hya daemon for {db}"
                );
                let (table, cfg) = build_offline_table(&dir, rt).await?;
                let (all_conflicts, diags) = bus_diagnostics_to_pb(table.diagnostics(), &table);
                let kind_filter = kind.unwrap_or_default().trim().to_ascii_lowercase();
                let mounts = table
                    .entries()
                    .values()
                    .map(|resolved| bus_entry_to_pb(resolved, &cfg, &all_conflicts, &diags))
                    .filter(|e| {
                        if !kind_filter.is_empty() && e.kind != kind_filter {
                            return false;
                        }
                        if conflicts
                            && e.status != pb::BusMountStatus::Conflict as i32
                            && e.status != pb::BusMountStatus::Fallback as i32
                            && e.conflicting_providers.is_empty()
                        {
                            return false;
                        }
                        true
                    })
                    .collect();
                pb::ListMountsResponse {
                    mounts,
                    conflict_count: u32::try_from(all_conflicts.len()).unwrap_or(u32::MAX),
                    generation: String::new(),
                    routes: bus_routes_to_pb(&cfg),
                    diagnostics: diags,
                }
            };
            if json {
                return print_json(&resp);
            }
            write_stdout_ok(format_mount_tree(&resp).as_bytes(), "write bus mount tree")
        }
        BusCommand::Inspect {
            point,
            session,
            directory,
            json,
        } => {
            let dir = resolve_dir(directory)?;
            let resp = if let Some(sdk) = connect_running_daemon(db, &dir).await? {
                sdk.inspect_bus_mount(&point, session.as_deref())
                    .await
                    .with_context(|| format!("inspect bus mount `{point}`"))?
            } else {
                ensure!(
                    session.is_none(),
                    "--session requires a running hya daemon for {db}"
                );
                let (table, cfg) = build_offline_table(&dir, rt).await?;
                let Some(resolved) = table.get(&point) else {
                    bail!("mount point not found: {point}");
                };
                let (all_conflicts, all_diags) = bus_diagnostics_to_pb(table.diagnostics(), &table);
                let mount = bus_entry_to_pb(resolved, &cfg, &all_conflicts, &all_diags);
                pb::InspectMountResponse {
                    mount: Some(mount),
                    routes: bus_routes_to_pb(&cfg)
                        .into_iter()
                        .filter(|r| bus_route_matches_point(r, &point))
                        .collect(),
                    conflicts: all_conflicts
                        .into_iter()
                        .filter(|c| c.point == point)
                        .collect(),
                    diagnostics: all_diags.into_iter().filter(|d| d.point == point).collect(),
                }
            };
            if json {
                return print_json(&resp);
            }
            write_stdout_ok(
                format_mount_inspect(&resp).as_bytes(),
                "write bus mount inspection",
            )
        }
        BusCommand::Conflicts {
            session,
            directory,
            json,
        } => {
            let dir = resolve_dir(directory)?;
            let resp = if let Some(sdk) = connect_running_daemon(db, &dir).await? {
                sdk.list_bus_conflicts(session.as_deref())
                    .await
                    .context("list bus conflicts from daemon")?
            } else {
                ensure!(
                    session.is_none(),
                    "--session requires a running hya daemon for {db}"
                );
                let (table, _cfg) = build_offline_table(&dir, rt).await?;
                let (conflicts, diagnostics) = bus_diagnostics_to_pb(table.diagnostics(), &table);
                pb::ListConflictsResponse {
                    conflicts,
                    diagnostics,
                    generation: String::new(),
                }
            };
            if json {
                return print_json(&resp);
            }
            write_stdout_ok(format_conflicts(&resp).as_bytes(), "write bus conflicts")
        }
        BusCommand::Routes {
            session,
            directory,
            json,
        } => {
            let dir = resolve_dir(directory)?;
            let routes = if let Some(sdk) = connect_running_daemon(db, &dir).await? {
                sdk.list_bus_mounts(session.as_deref(), None, false)
                    .await
                    .context("list bus routes from daemon")?
                    .routes
            } else {
                ensure!(
                    session.is_none(),
                    "--session requires a running hya daemon for {db}"
                );
                bus_routes_to_pb(&load_effective_bus_config(&dir)?)
            };
            if json {
                return print_json(&routes);
            }
            write_stdout_ok(format_routes(&routes).as_bytes(), "write bus routes")
        }
        BusCommand::Pin {
            point,
            bundle_id,
            project,
            directory,
            json,
        } => {
            let dir = resolve_dir(directory)?;
            apply_policy_command(
                db,
                &dir,
                project,
                json,
                pb::update_mount_policy_request::Action::PinOwner(pb::PinOwnerAction {
                    point: point.clone(),
                    owner: bundle_id.clone(),
                }),
                BusPolicyEdit::PinOwner {
                    point: point.clone(),
                    owner: bundle_id.clone(),
                },
                &format!("Pinned `{point}` to `{bundle_id}`"),
            )
            .await
        }
        BusCommand::Unpin {
            point,
            project,
            directory,
            json,
        } => {
            let dir = resolve_dir(directory)?;
            apply_policy_command(
                db,
                &dir,
                project,
                json,
                pb::update_mount_policy_request::Action::UnpinOwner(pb::UnpinOwnerAction {
                    point: point.clone(),
                }),
                BusPolicyEdit::UnpinOwner {
                    point: point.clone(),
                },
                &format!("Cleared explicit owner pin on `{point}`"),
            )
            .await
        }
        BusCommand::Order {
            point,
            providers,
            project,
            directory,
            json,
        } => {
            let dir = resolve_dir(directory)?;
            let summary = format!("Set `{point}` order to [{}]", providers.join(" -> "));
            apply_policy_command(
                db,
                &dir,
                project,
                json,
                pb::update_mount_policy_request::Action::SetOrder(pb::SetOrderAction {
                    point: point.clone(),
                    order: providers.clone(),
                }),
                BusPolicyEdit::SetOrder {
                    point,
                    order: providers,
                },
                &summary,
            )
            .await
        }
    }
}

async fn apply_policy_command(
    db: &str,
    dir: &Path,
    project: bool,
    json: bool,
    proto_action: pb::update_mount_policy_request::Action,
    offline_edit: BusPolicyEdit,
    summary: &str,
) -> Result<()> {
    let resp = if let Some(sdk) = connect_running_daemon(db, dir).await? {
        let req = pb::UpdateMountPolicyRequest {
            project,
            directory: dir.to_string_lossy().into_owned(),
            action: Some(proto_action),
        };
        sdk.update_bus_mount_policy(&req)
            .await
            .context("update bus mount policy via daemon")?
    } else {
        let target_path = if project {
            dir.join(".hya").join("config.toml")
        } else {
            active_config_path()
        };
        let written = apply_bus_policy_edit(&target_path, project, &offline_edit)?;
        pb::UpdateMountPolicyResponse {
            applied: true,
            config_path: written.to_string_lossy().into_owned(),
            generation: String::new(),
            mount: None,
            conflicts: Vec::new(),
        }
    };
    if json {
        return print_json(&resp);
    }
    let mut out = String::new();
    let _ = writeln!(out, "{summary}");
    let _ = writeln!(out, "  config: {}", resp.config_path);
    if !resp.generation.is_empty() {
        let _ = writeln!(out, "  generation: {} (live-reloaded)", resp.generation);
    }
    if let Some(m) = &resp.mount {
        let _ = writeln!(
            out,
            "  status: {}  active: {}",
            status_label(m.status),
            if m.active_owner.is_empty() {
                "-"
            } else {
                &m.active_owner
            }
        );
    }
    write_stdout_ok(out.as_bytes(), "write bus policy confirmation")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::cli_args::Cli;
    use clap::Parser as _;

    #[test]
    fn parses_all_bus_subcommands() {
        for cmd in [
            "hya bus tree",
            "hya bus tree --kind tool --conflicts --json",
            "hya bus inspect hya.tool/read --json",
            "hya bus conflicts",
            "hya bus pin hya.tool/read acme/semantic-read --project",
            "hya bus unpin hya.tool/read",
            "hya bus order hya.hook/tool.execute.before hya/direct-shell acme/guard",
            "hya bus routes --json",
        ] {
            assert!(
                Cli::try_parse_from(cmd.split_whitespace()).is_ok(),
                "failed to parse `{cmd}`"
            );
        }
    }

    #[test]
    fn formats_tree_inspect_conflicts_and_routes() {
        let resp = pb::ListMountsResponse {
            mounts: vec![pb::BusMountEntry {
                point: "hya.tool/read".into(),
                domain: "hya.tool".into(),
                kind: "tool".into(),
                topology: pb::BusMountTopology::ExclusiveStack as i32,
                status: pb::BusMountStatus::Fallback as i32,
                active_owner: "builtin".into(),
                pinned_owner: String::new(),
                candidates: vec![pb::BusMountCandidate {
                    provider_id: "builtin".into(),
                    runtime_kind: "builtin".into(),
                    tier: pb::BusScopeTier::Builtin as i32,
                    mode: pb::BusExecutionMode::Scoped as i32,
                    effect_class: "read_only".into(),
                    active: true,
                    ..Default::default()
                }],
                pipeline_order: vec![],
                conflicting_providers: vec!["acme/a".into(), "acme/b".into()],
                conflict_reason: "undeclared tie at global tier".into(),
                diagnostics: vec![],
            }],
            conflict_count: 1,
            generation: "7".into(),
            routes: vec![pb::BusRouteRule {
                caller: "acme/*".into(),
                target: "hya.api/*".into(),
                action: pb::BusRouteAction::Allow as i32,
                source: "config".into(),
            }],
            diagnostics: vec![],
        };
        let tree = format_mount_tree(&resp);
        assert!(tree.contains("hya.tool/read"));
        assert!(tree.contains("fallback"));
        assert!(tree.contains("acme/a, acme/b"));

        let routes = format_routes(&resp.routes);
        assert!(routes.contains("acme/*"));
        assert!(routes.contains("allow"));
    }
}
