//! `hya bus` CLI subcommands (`tree`, `inspect`, `conflicts`, `priority`).
//!
//! They ask the daemon that owns `--db`. Without one, they show the table that
//! a daemon started now would build for the directory.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use hya_api::sdk::Sdk;
use hya_api::v2 as pb;
use hya_domain::domain::bus_mount::{ExecutionMode, MountTopology, ScopeTier};

use crate::admin::{registered_roots, trusted_roots};
use crate::app::config::{self, active_config_path};
use crate::app::project_bundles::{contained_bundle_root, install_times};
use crate::app::project_tool_priority::{
    ProjectPriorityEdit, containing_root, merge_project_priorities, read_project_priority,
};
use crate::app::tool_priority::{ToolOrder, ToolPriorityFile, bundle_offers};
use crate::bundle::Bundle;
use crate::bundle::installed::{BundleProfileOverrides, VerifiedRegistrySnapshot};
use crate::bundle_tooling::project_install::project_bundles;
use crate::cli_args::BusCommand;
use crate::cli_io::{print_json, write_stdout_ok};
use crate::engine::RuntimeRegistry;
use crate::engine::mount_table::{BusMountTable, MountNode, ToolPriority, layered_priority};
use crate::server::{
    BusToolOrders, bus_diagnostics_to_pb, bus_entry_to_pb, bus_shared_tools, bus_tool_entry,
};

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

/// What a daemon started now would serve.
struct Offline {
    table: BusMountTable,
    /// The entries of the user's `tool-priority.toml`.
    orders: BTreeMap<String, ToolOrder>,
    /// The tools of hya and all bundles, including disabled ones.
    known: BTreeSet<String>,
}

impl Offline {
    fn orders(&self) -> BusToolOrders<'_> {
        BusToolOrders::new(&self.table, self.orders.clone())
    }
}

/// hya with its own tools and agents only.
fn builtin_runtime() -> Result<RuntimeRegistry> {
    let agents = crate::app::builtin_agent_catalog()?;
    Ok(RuntimeRegistry::new(
        crate::app::bare_tool_registry(),
        agents,
    ))
}

/// The user's entries in `tool-priority.toml`, and those of the project with
/// these fully trusted `roots`. As in the daemon, `--pure` ignores both.
fn read_orders(
    rt: &crate::app::RuntimeFlags,
    roots: &[PathBuf],
) -> Result<(BTreeMap<String, ToolOrder>, ToolPriority)> {
    if rt.pure {
        return Ok(Default::default());
    }
    let user = ToolPriorityFile::new(&active_config_path()).read()?;
    let files = roots.iter().map(|root| read_project_priority(root));
    let files: Vec<_> = files.collect::<Result<_>>()?;
    Ok((user, merge_project_priorities(&files)))
}

/// The global table, or that of the project with these fully trusted `roots`.
async fn build_offline_table(rt: &crate::app::RuntimeFlags, roots: &[PathBuf]) -> Result<Offline> {
    let mut nodes: Vec<MountNode> = Vec::new();
    for agent in crate::app::builtin_agent_catalog()?.selectable() {
        nodes.push(MountNode::new(
            format!("hya.agent/{}", agent.stable_id),
            "builtin",
            MountTopology::ExclusiveStack,
            ExecutionMode::Scoped,
            ScopeTier::Builtin,
        ));
    }
    let (mut offers, mut all_offers) = (Vec::new(), Vec::new());
    let mut placed = BTreeMap::new();

    let selection = crate::app::builtin_selection_for(rt.bare, rt.bundles.as_deref())?;
    let profile = config::state_profile().unwrap_or_else(|_| "default".to_owned());
    let installed = installed_bundles().await.unwrap_or_else(|_| no_bundles());
    let overrides = &installed.profile_overrides;
    let mut claimed = BTreeSet::new();
    let mut add = |bundle: &Bundle, enabled: bool, tier: ScopeTier, installed_at: i64| {
        let id = bundle.identity().id.as_str();
        all_offers.extend(bundle_offers(bundle, installed_at));
        // A project bundle hides an installed one with its ID or namespace.
        let names = [id, bundle.namespace()].map(str::to_owned);
        if !enabled
            || !overrides.allows_bundle(&profile, bundle)
            || names.iter().any(|name| claimed.contains(name))
        {
            return;
        }
        if tier == ScopeTier::Project {
            claimed.extend(names);
        }
        placed.insert(id.to_owned(), (tier, installed_at));
        offers.extend(bundle_offers(bundle, installed_at));
        let mounts = crate::bundle::effective_mounts(bundle).exports.into_iter();
        for decl in mounts.filter(|d| !d.point.canonical().starts_with(TOOL_POINT)) {
            let mut node =
                MountNode::new(decl.point.canonical(), id, decl.topology, decl.mode, tier);
            node.replaces = decl.replaces;
            node.before = decl.before;
            node.after = decl.after;
            node.mutable = decl.topology == MountTopology::OrderedPipeline;
            node.supports_stream = decl.streams;
            node.installed_at = installed_at;
            nodes.push(node);
        }
    };
    for root in roots.iter().filter(|_| !rt.pure) {
        let Some(dir) = contained_bundle_root(root)? else {
            continue;
        };
        let times = install_times(&dir).unwrap_or_default();
        for project in project_bundles(&dir).into_iter().flatten() {
            let time = times.get(project.bundle_id()).copied().unwrap_or_default();
            add(project.bundle(), !rt.bare, ScopeTier::Project, time);
        }
    }
    for prepared in installed.bundles.iter().filter(|_| !rt.pure) {
        let id = &prepared.bundle().identity().id;
        let time = installed.installed_at.get(id).copied().unwrap_or_default();
        let enabled = selection.is_enabled(id);
        add(prepared.bundle(), enabled, ScopeTier::Global, time);
    }

    // The names that tools have in a session, not those in their bundle.
    let builtins = builtin_runtime()?.active_snapshot();
    for (tool, providers) in builtins.default_tool_order(offers) {
        for id in providers {
            let (tier, time) = placed.get(&id).copied().unwrap_or((ScopeTier::Builtin, 0));
            let mut node = MountNode::new(
                format!("{TOOL_POINT}{tool}"),
                id,
                MountTopology::ExclusiveStack,
                ExecutionMode::Scoped,
                tier,
            );
            node.installed_at = time;
            nodes.push(node);
        }
    }
    let known = builtins
        .default_tool_order(all_offers)
        .into_keys()
        .collect();

    let (orders, project) = read_orders(rt, roots)?;
    let user = orders.iter().filter(|(_, order)| order.by_user);
    let user = user
        .map(|(tool, order)| (tool.clone(), order.providers.clone()))
        .collect();
    let order = layered_priority(&project, &user);
    Ok(Offline {
        table: BusMountTable::build(nodes, &order).with_scope_priority(project),
        orders,
        known,
    })
}

/// The roots of the project around `dir` whose extensions a daemon would load.
async fn offline_roots(db: &str, dir: &Path) -> Result<Vec<PathBuf>> {
    let roots = registered_roots(db, Some(dir.to_owned())).await?;
    trusted_roots(&roots)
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
        Some(pb::BusOrderSetBy::Project) => Some("project"),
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
    if !resp.diagnostics.is_empty() {
        let _ = writeln!(out, "\nDiagnostics:");
        for d in &resp.diagnostics {
            let _ = writeln!(out, "  ! [{}] {}", d.code, d.message);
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
async fn daemon_with_config(db: &str, dir: &Path) -> Result<Option<Sdk>> {
    let Some(sdk) = connect_running_daemon(db, dir).await? else {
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

fn no_bundles() -> VerifiedRegistrySnapshot {
    VerifiedRegistrySnapshot {
        generation: 0,
        bundles: Vec::new(),
        installed_at: BTreeMap::new(),
        unreadable: Vec::new(),
        profile_overrides: BundleProfileOverrides::default(),
    }
}

/// Everything installed, whether this run uses it or not.
async fn installed_bundles() -> Result<VerifiedRegistrySnapshot> {
    let path = crate::app::bundle_registry_path();
    if !path.exists() {
        return Ok(no_bundles());
    }
    let path = path.to_str().context("bundle registry path is not UTF-8")?;
    let registry = crate::app::bundle_registry::BundleRegistry::connect(path).await?;
    let profile = config::state_profile().unwrap_or_else(|_| "default".to_owned());
    Ok(registry.verified_profile(&profile).await?)
}

/// Apply the change in `request`, if it has one, and return the order that is
/// in use in `dir`.
async fn cmd_priority(
    request: pb::SetToolPriorityRequest,
    dir: &Path,
    db: &str,
    rt: &crate::app::RuntimeFlags,
) -> Result<pb::BusMountEntry> {
    let show = !request.auto && request.providers.is_empty();
    let tool = request.tool.as_str();
    let offline = if let Some(sdk) = daemon_with_config(db, dir).await? {
        if !show {
            let reply = sdk.set_tool_priority(&request).await;
            reply.with_context(|| format!("change the order of {tool}"))?;
        }
        let failed = match show {
            true => "show the order in use",
            false => "the order is saved, but showing it failed",
        };
        let shown = sdk.list_bus_mounts(None, Some("tool"), false).await;
        let mounts = shown.context(failed)?.mounts;
        let orders = offline_roots(db, dir).await;
        let orders = orders.and_then(|roots| read_orders(rt, &roots));
        let point = format!("{TOOL_POINT}{tool}");
        if let Some(entry) = mounts.into_iter().find(|entry| entry.point == point) {
            if let Err(e) = orders {
                eprintln!("hya: the running daemon does not use this file: {e:#}");
            }
            return Ok(entry);
        }
        // None of its providers runs, so only the files know the tool.
        let (orders, project) = orders?;
        Offline {
            table: BusMountTable::default().with_scope_priority(project),
            orders,
            known: BTreeSet::new(),
        }
    } else {
        if !show {
            ensure!(!rt.pure, "--pure uses no order of tool providers");
            change_offline(&request, dir, db, rt).await?;
        }
        build_offline_table(rt, &offline_roots(db, dir).await?).await?
    };
    let entry = bus_tool_entry(&offline.table, tool, &offline.orders());
    // A changed tool is known, even if nothing that runs provides it.
    ensure!(
        !show || !entry.provider_order.is_empty(),
        "unknown tool {tool:?}"
    );
    Ok(entry)
}

async fn change_offline(
    request: &pb::SetToolPriorityRequest,
    dir: &Path,
    db: &str,
    rt: &crate::app::RuntimeFlags,
) -> Result<()> {
    let tool = request.tool.as_str();
    if !request.project {
        let (runtime, installed) = (builtin_runtime()?, installed_bundles().await?);
        let file = ToolPriorityFile::new(&active_config_path());
        return if request.auto {
            file.reset_order(&runtime, &installed, tool)
        } else {
            file.set_order(&runtime, &installed, tool, &request.providers)
        };
    }
    let roots = registered_roots(db, Some(dir.to_owned())).await?;
    let root = containing_root(&roots, dir)?;
    let trusted = trusted_roots(&roots)?;
    let edit = ProjectPriorityEdit {
        roots: &roots,
        root: &root,
        tool,
        known: trusted.contains(&root)
            && build_offline_table(rt, &trusted)
                .await?
                .known
                .contains(tool),
        providers: (!request.auto).then_some(request.providers.as_slice()),
    };
    edit.apply(&active_config_path(), || trusted_roots(&roots))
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
                let offline = build_offline_table(rt, &offline_roots(db, &dir).await?).await?;
                let (table, orders) = (&offline.table, offline.orders());
                let (all_conflicts, diags) = bus_diagnostics_to_pb(table.diagnostics(), table);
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
                    project: String::new(),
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
                let offline = build_offline_table(rt, &offline_roots(db, &dir).await?).await?;
                let (table, orders) = (&offline.table, offline.orders());
                let Some(resolved) = table.get(&point) else {
                    bail!("mount point not found: {point}");
                };
                let (all_conflicts, all_diags) = bus_diagnostics_to_pb(table.diagnostics(), table);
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
            project,
            directory,
            json,
        } => {
            let tool = tool.trim_start_matches(TOOL_POINT).to_owned();
            let dir = resolve_dir(directory)?;
            let changes = auto || !providers.is_empty();
            let request = pb::SetToolPriorityRequest {
                tool,
                providers,
                auto,
                project,
                directory: if project {
                    dir.to_string_lossy().into_owned()
                } else {
                    String::new()
                },
            };
            let entry = cmd_priority(request, &dir, db, rt).await?;
            if changes && !project && entry.set_by() == pb::BusOrderSetBy::Project {
                eprintln!(
                    "hya: your order is saved, but this project has its own, which decides here; change it with --project"
                );
            }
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
                let offline = build_offline_table(rt, &offline_roots(db, &dir).await?).await?;
                let (table, orders) = (&offline.table, offline.orders());
                let (conflicts, diagnostics) = bus_diagnostics_to_pb(table.diagnostics(), table);
                pb::ListConflictsResponse {
                    shared_tools: bus_shared_tools(table, &conflicts, &diagnostics, &orders),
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
            "hya bus priority grep acme/a --project --directory /p",
            "hya bus priority grep --directory /p",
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
        let orders = BusToolOrders::new(&table, BTreeMap::new());
        let order = "acme/read (unavailable) -> zeta/read -> builtin";

        let text = format_conflicts(&pb::ListConflictsResponse {
            shared_tools: bus_shared_tools(&table, &conflicts, &diagnostics, &orders),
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
            bus_entry_to_pb(table.get(point).unwrap(), &conflicts, &diagnostics, &orders)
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
            diagnostics: vec![pb::BusDiagnostic {
                point: "hya.tool/read".into(),
                code: "source_isolated".into(),
                message: "source `acme/bad` isolated: protected tool `read` cannot be masked"
                    .into(),
                providers: vec!["acme/bad".into()],
            }],
            ..Default::default()
        });
        assert!(inspect.contains(&format!("Order:    {order}")), "{inspect}");
        assert!(
            inspect.contains("[candidate, project, scoped, static, unavailable]"),
            "{inspect}"
        );
        assert!(
            inspect.contains("[source_isolated] source `acme/bad` isolated"),
            "{inspect}"
        );
    }
}
