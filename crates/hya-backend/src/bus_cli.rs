//! `hya bus` CLI subcommands (`tree`, `inspect`, `conflicts`, `priority`).
//!
//! They ask the daemon that owns `--db`. Without one, they show the global
//! table of the installed bundles that a daemon started now would build.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use hya_api::sdk::Sdk;
use hya_api::v2 as pb;
use hya_domain::domain::bus_mount::{ExecutionMode, MountTopology, ScopeTier};

use crate::app::config::{self, active_config_path};
use crate::app::tool_priority::{ToolOrder, ToolPriorityFile, bundle_offers};
use crate::bundle::installed::{BundleProfileOverrides, VerifiedRegistrySnapshot};
use crate::cli_args::BusCommand;
use crate::cli_io::{print_json, write_stdout_ok};
use crate::engine::RuntimeRegistry;
use crate::engine::mount_table::{BusMountTable, MountNode};
use crate::server::{bus_diagnostics_to_pb, bus_entry_to_pb, bus_shared_tools, bus_tool_entry};

const TOOL_POINT: &str = "hya.tool/";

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

type Orders = BTreeMap<String, ToolOrder>;

/// hya with its own tools and agents only.
fn builtin_runtime() -> Result<RuntimeRegistry> {
    let agents = crate::app::builtin_agent_catalog()?;
    Ok(RuntimeRegistry::new(
        crate::app::bare_tool_registry(),
        agents,
    ))
}

/// The table, and the entries of `tool-priority.toml`.
async fn build_offline_table(rt: &crate::app::RuntimeFlags) -> Result<(BusMountTable, Orders)> {
    let mut nodes: Vec<MountNode> = Vec::new();
    let mut offers = Vec::new();
    let mut installed_at = BTreeMap::new();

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
            let selection = crate::app::builtin_selection_for(rt.bare, rt.bundles.as_deref())?;
            let profile = config::state_profile().unwrap_or_else(|_| "default".to_owned());
            if let Ok(snap) = reg.verified_profile(&profile).await {
                for prepared in &snap.bundles {
                    let bundle = prepared.bundle();
                    let id = bundle.identity().id.as_str();
                    if !selection.is_enabled(id)
                        || !snap.profile_overrides.allows_bundle(&profile, bundle)
                    {
                        continue;
                    }
                    let time = snap.installed_at.get(id).copied().unwrap_or_default();
                    installed_at.insert(id.to_owned(), time);
                    offers.extend(bundle_offers(prepared, time));
                    let eff = crate::bundle::effective_mounts(bundle);
                    let mounts = eff.exports.into_iter();
                    for decl in mounts.filter(|d| !d.point.canonical().starts_with(TOOL_POINT)) {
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
                        node.installed_at = time;
                        nodes.push(node);
                    }
                }
            }
        }
    }

    // The names that tools have in a session, not those in their bundle.
    let tools = builtin_runtime()?
        .active_snapshot()
        .default_tool_order(offers);
    for (tool, providers) in tools {
        for id in providers {
            let time = installed_at.get(&id).copied();
            let mut node = MountNode::new(
                format!("{TOOL_POINT}{tool}"),
                id,
                MountTopology::ExclusiveStack,
                ExecutionMode::Scoped,
                time.map_or(ScopeTier::Builtin, |_| ScopeTier::Global),
            );
            node.installed_at = time.unwrap_or_default();
            nodes.push(node);
        }
    }

    // As in the daemon, `--pure` ignores the file.
    let orders = if rt.pure {
        BTreeMap::new()
    } else {
        ToolPriorityFile::new(&active_config_path()).read()?
    };
    let user = orders.iter().filter(|(_, order)| order.by_user);
    let priority = user
        .map(|(tool, order)| (tool.clone(), order.providers.clone()))
        .collect();
    Ok((BusMountTable::build(nodes, &priority), orders))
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

/// The providers of an exclusive mount in order, without tied ones. One that
/// cannot be called is marked.
fn provider_order(entry: &pb::BusMountEntry) -> Vec<String> {
    let running = |id: &str| entry.candidates.iter().find(|c| c.provider_id == id);
    let ids: Vec<&String> = if entry.provider_order.is_empty() {
        entry.candidates.iter().map(|c| &c.provider_id).collect()
    } else {
        entry.provider_order.iter().collect()
    };
    let ranked = ids
        .into_iter()
        .filter(|id| !entry.conflicting_providers.contains(id));
    ranked
        .map(|id| match running(id) {
            Some(c) if c.unavailable => format!("{id} (unavailable)"),
            Some(_) => id.clone(),
            None => format!("{id} (not loaded)"),
        })
        .collect()
}

fn set_by_label(entry: &pb::BusMountEntry) -> Option<&'static str> {
    match pb::BusOrderSetBy::try_from(entry.set_by).ok() {
        Some(pb::BusOrderSetBy::Auto) => Some("auto"),
        Some(pb::BusOrderSetBy::User) => Some("user"),
        _ => None,
    }
}

fn owner_label(entry: &pb::BusMountEntry) -> &str {
    if entry.active_owner.is_empty() {
        "(none)"
    } else {
        &entry.active_owner
    }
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
                    let mut parts = vec![format!("owner={}", owner_label(entry))];
                    let order = provider_order(entry);
                    if order.len() > 1 {
                        parts.push(format!("order=[{}]", order.join(" -> ")));
                        parts.extend(set_by_label(entry).map(|by| format!("set_by={by}")));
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
        let active_tier = entry
            .candidates
            .iter()
            .find(|c| c.provider_id == entry.active_owner)
            .map_or("unspecified", |c| tier_label(c.tier));
        let _ = writeln!(out, "Active:   {} [{active_tier}]", entry.active_owner);
    }
    let order = provider_order(entry);
    if entry.topology == pb::BusMountTopology::ExclusiveStack as i32 && order.len() > 1 {
        let _ = writeln!(out, "Order:    {}", order.join(" -> "));
        if let Some(by) = set_by_label(entry) {
            let _ = writeln!(out, "Set by:   {by}");
        }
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
            } else if c.isolated {
                "isolated"
            } else {
                "candidate"
            };
            let mut tags = vec![
                role,
                tier_label(c.tier),
                mode_label(c.mode),
                c.runtime_kind.as_str(),
            ];
            if c.unavailable {
                tags.push("unavailable");
            }
            if c.supports_stream {
                tags.push("stream");
            }
            if c.lazy {
                tags.push("lazy");
            }
            let _ = writeln!(out, "  - {:<28} [{}]", c.provider_id, tags.join(", "));
        }
    }
    if !resp.conflicts.is_empty() {
        let _ = writeln!(out, "\nConflicts:");
        for c in &resp.conflicts {
            let _ = writeln!(out, "  ! [{}] {}", status_label(c.status), c.reason);
        }
    }
    out
}

fn format_priority(entry: &pb::BusMountEntry) -> String {
    let mut out = String::new();
    let tool = entry.point.trim_start_matches(TOOL_POINT);
    let by = set_by_label(entry).unwrap_or("auto");
    let _ = writeln!(out, "{tool}  set_by={by}  active={}", owner_label(entry));
    for (i, id) in provider_order(entry).iter().enumerate() {
        let active = if *id == entry.active_owner {
            " (active)"
        } else {
            ""
        };
        let _ = writeln!(out, "  {}. {id}{active}", i + 1);
    }
    out
}

pub(crate) fn format_conflicts(resp: &pb::ListConflictsResponse) -> String {
    let mut out = String::new();
    if resp.conflicts.is_empty() {
        let _ = writeln!(out, "No unresolved mount conflicts.");
    } else {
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
        }
    }
    if !resp.shared_tools.is_empty() {
        let _ = writeln!(
            out,
            "\nTools with several providers, no conflict ({}):",
            resp.shared_tools.len()
        );
        for entry in &resp.shared_tools {
            let _ = writeln!(out, "  {}  active={}", entry.point, owner_label(entry));
            let order = provider_order(entry).join(" -> ");
            let by = set_by_label(entry).unwrap_or("auto");
            let _ = writeln!(out, "    order: {order}  (set by {by})");
        }
    }
    if !resp.diagnostics.is_empty() {
        let _ = writeln!(out, "\nDiagnostics ({}):", resp.diagnostics.len());
        for d in &resp.diagnostics {
            let _ = writeln!(out, "  - [{}] {}: {}", d.code, d.point, d.message);
        }
    }
    out
}

// --- The order of a tool's providers ---

/// The daemon that owns `db`, if it uses the config file of this command.
/// Another one has a `tool-priority.toml` of its own.
async fn daemon_with_config(db: &str) -> Result<Option<Sdk>> {
    let Some(sdk) = connect_running_daemon(db, &resolve_dir(None)?).await? else {
        return Ok(None);
    };
    let settings = sdk.get_settings().await.context("read daemon settings")?;
    let used = PathBuf::from(settings.config.unwrap_or_default().path);
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let mine = active_config_path();
    // Without the file itself, compare the directories.
    let place = |path: &Path| path.parent().map(real);
    if real(&used) == real(&mine)
        || (used.file_name() == mine.file_name() && place(&used) == place(&mine))
    {
        return Ok(Some(sdk));
    }
    eprintln!(
        "hya: the running daemon uses {}; this is the order for {}",
        used.display(),
        mine.display()
    );
    Ok(None)
}

/// Everything installed, whether this run uses it or not.
async fn installed_bundles() -> Result<VerifiedRegistrySnapshot> {
    let path = crate::app::bundle_registry_path();
    if !path.exists() {
        return Ok(VerifiedRegistrySnapshot {
            generation: 0,
            bundles: Vec::new(),
            installed_at: BTreeMap::new(),
            unreadable: Vec::new(),
            profile_overrides: BundleProfileOverrides::default(),
        });
    }
    let path = path.to_str().context("bundle registry path is not UTF-8")?;
    let registry = crate::app::bundle_registry::BundleRegistry::connect(path).await?;
    let profile = config::state_profile().unwrap_or_else(|_| "default".to_owned());
    Ok(registry.verified_profile(&profile).await?)
}

async fn cmd_priority(
    request: pb::SetToolPriorityRequest,
    db: &str,
    rt: &crate::app::RuntimeFlags,
) -> Result<pb::BusMountEntry> {
    let show = !request.auto && request.providers.is_empty();
    let tool = request.tool.as_str();
    let file = ToolPriorityFile::new(&active_config_path());
    let (table, orders) = if let Some(sdk) = daemon_with_config(db).await? {
        if !show {
            let reply = sdk.set_tool_priority(&request).await;
            reply.with_context(|| format!("change the order of {tool}"))?;
        }
        // The project of this directory may have providers of its own.
        let shown = sdk.list_bus_mounts(None, Some("tool"), false).await;
        let failed = match show {
            true => "show the order in use",
            false => "the order is saved, but showing it failed",
        };
        let mounts = shown.context(failed)?.mounts;
        let orders = file.read();
        let point = format!("{TOOL_POINT}{tool}");
        if let Some(entry) = mounts.into_iter().find(|entry| entry.point == point) {
            if let Err(e) = orders {
                eprintln!("hya: the running daemon does not use this file: {e:#}");
            }
            return Ok(entry);
        }
        // None of its providers runs, so only the file knows the tool.
        (BusMountTable::default(), orders?)
    } else {
        if !show {
            ensure!(!rt.pure, "--pure does not use tool-priority.toml");
            let runtime = builtin_runtime()?;
            let installed = installed_bundles().await?;
            if request.auto {
                file.reset_order(&runtime, &installed, tool)?;
            } else {
                file.set_order(&runtime, &installed, tool, &request.providers)?;
            }
        }
        build_offline_table(rt).await?
    };
    let entry = bus_tool_entry(&table, tool, &orders);
    // A changed tool is known, even if nothing that runs provides it.
    ensure!(
        !show || !entry.provider_order.is_empty(),
        "unknown tool {tool:?}"
    );
    Ok(entry)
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
                let (table, orders) = build_offline_table(rt).await?;
                let (all_conflicts, diags) = bus_diagnostics_to_pb(table.diagnostics(), &table);
                let kind_filter = kind.unwrap_or_default().trim().to_ascii_lowercase();
                let mounts = table
                    .entries()
                    .values()
                    .map(|resolved| bus_entry_to_pb(resolved, &all_conflicts, &diags, &orders))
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
                let (table, orders) = build_offline_table(rt).await?;
                let Some(resolved) = table.get(&point) else {
                    bail!("mount point not found: {point}");
                };
                let (all_conflicts, all_diags) = bus_diagnostics_to_pb(table.diagnostics(), &table);
                let mount = bus_entry_to_pb(resolved, &all_conflicts, &all_diags, &orders);
                pb::InspectMountResponse {
                    mount: Some(mount),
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
        BusCommand::Priority {
            tool,
            providers,
            auto,
            json,
        } => {
            let tool = tool.trim_start_matches(TOOL_POINT).to_owned();
            let request = pb::SetToolPriorityRequest {
                tool,
                providers,
                auto,
            };
            let entry = cmd_priority(request, db, rt).await?;
            if json {
                return print_json(&entry);
            }
            write_stdout_ok(format_priority(&entry).as_bytes(), "write tool priority")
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
                let (table, orders) = build_offline_table(rt).await?;
                let (conflicts, diagnostics) = bus_diagnostics_to_pb(table.diagnostics(), &table);
                pb::ListConflictsResponse {
                    shared_tools: bus_shared_tools(&table, &conflicts, &diagnostics, &orders),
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
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::cli_args::Cli;
    use clap::Parser as _;

    #[test]
    fn parses_all_bus_subcommands() {
        let parses = |cmd: &str| Cli::try_parse_from(cmd.split_whitespace()).is_ok();
        for cmd in [
            "hya bus tree",
            "hya bus tree --kind tool --conflicts --json",
            "hya bus inspect hya.tool/read --json",
            "hya bus conflicts",
        ] {
            assert!(parses(cmd), "failed to parse `{cmd}`");
        }
        assert!(!parses("hya bus routes"));
    }

    #[test]
    fn a_shared_tool_shows_its_order_apart_from_conflicts() {
        let node = |point: &str, provider: &str, tier| {
            MountNode::new(
                point,
                provider,
                MountTopology::ExclusiveStack,
                ExecutionMode::Scoped,
                tier,
            )
        };
        let mut broken = node("hya.tool/read", "acme/read", ScopeTier::Project);
        broken.available = false;
        let table = BusMountTable::build(
            vec![
                node("hya.tool/read", "builtin", ScopeTier::Builtin),
                broken,
                node("hya.tool/read", "zeta/read", ScopeTier::Global),
                node("hya.tool/grep", "builtin", ScopeTier::Builtin),
                node("hya.api/files", "acme/a", ScopeTier::Global),
                node("hya.api/files", "acme/b", ScopeTier::Global),
            ],
            &BTreeMap::new(),
        );
        let (conflicts, diagnostics) = bus_diagnostics_to_pb(table.diagnostics(), &table);
        let order = "acme/read (unavailable) -> zeta/read -> builtin";

        let text = format_conflicts(&pb::ListConflictsResponse {
            shared_tools: bus_shared_tools(&table, &conflicts, &diagnostics, &BTreeMap::new()),
            conflicts: conflicts.clone(),
            diagnostics: diagnostics.clone(),
            generation: String::new(),
        });
        let (tied, shared) = text.split_once("Tools with several providers").unwrap();
        assert!(tied.contains("candidates: acme/a, acme/b"), "{text}");
        assert!(!tied.contains("hya.tool/"), "{text}");
        assert!(shared.contains("hya.tool/read  active=zeta/read"), "{text}");
        assert!(shared.contains(order), "{text}");
        assert!(!shared.contains("hya.tool/grep"), "{text}");

        let entry = |point: &str| {
            bus_entry_to_pb(
                table.get(point).unwrap(),
                &conflicts,
                &diagnostics,
                &BTreeMap::new(),
            )
        };
        let tree = format_mount_tree(&pb::ListMountsResponse {
            mounts: vec![entry("hya.tool/read"), entry("hya.api/files")],
            conflict_count: 1,
            ..Default::default()
        });
        assert!(
            tree.contains(&format!("owner=zeta/read  order=[{order}]")),
            "{tree}"
        );
        assert!(
            tree.contains("owner=(none)  conflict=[acme/a, acme/b]"),
            "{tree}"
        );

        let inspect = format_mount_inspect(&pb::InspectMountResponse {
            mount: Some(entry("hya.tool/read")),
            ..Default::default()
        });
        assert!(inspect.contains(&format!("Order:    {order}")), "{inspect}");
        assert!(
            inspect.contains("[candidate, project, scoped, static, unavailable]"),
            "{inspect}"
        );
    }
}
