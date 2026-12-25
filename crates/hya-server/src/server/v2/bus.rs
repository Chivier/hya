//! `/v2/bus/*` mount table inspection and logical API dispatch.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use hya_api::error::Code;
use hya_api::protobuf::Value as PbValue;
use hya_api::v2 as pb;
use hya_domain::domain::SessionId;
use hya_domain::domain::bus_mount::{ExecutionMode, MountPoint, MountTopology, ScopeTier};
use hya_domain::domain::effects::EffectClass;
use serde_json::Value;

use crate::app::project_tool_priority::containing_root;
use crate::app::tool_priority::ToolOrder;
use crate::engine::mount_table::{
    BusMountTable, ConflictReason, MountDiagnostic, MountNode, MountStatus, ResolvedExclusiveStack,
    ResolvedMount, ToolPriority,
};
use crate::engine::{
    ApiMethod, BundleApiCall, BundleApiError, BundleApiOutcome, CatalogScope,
    MAX_BUNDLE_API_BODY_BYTES, TurnBinding,
};
use crate::server::{ServerState, SharedState};

use super::convert::to_pb_value;
use super::scope::{catalog_scope, request_scope, scope_directory, scope_session};
use super::{QMap, V2Error, ep, parse_session};

fn pb_topology(t: MountTopology) -> i32 {
    match t {
        MountTopology::ExclusiveStack => pb::BusMountTopology::ExclusiveStack as i32,
        MountTopology::OrderedPipeline => pb::BusMountTopology::OrderedPipeline as i32,
        MountTopology::FanOut => pb::BusMountTopology::FanOut as i32,
    }
}

fn pb_mode(m: ExecutionMode) -> i32 {
    match m {
        ExecutionMode::Pure => pb::BusExecutionMode::Pure as i32,
        ExecutionMode::Scoped => pb::BusExecutionMode::Scoped as i32,
    }
}

fn pb_status(s: MountStatus) -> i32 {
    match s {
        MountStatus::Active => pb::BusMountStatus::Active as i32,
        MountStatus::FallbackOnConflict => pb::BusMountStatus::Fallback as i32,
        MountStatus::Conflict => pb::BusMountStatus::Conflict as i32,
        MountStatus::Empty => pb::BusMountStatus::Empty as i32,
    }
}

fn pb_tier(t: ScopeTier) -> i32 {
    match t {
        ScopeTier::Builtin => pb::BusScopeTier::Builtin as i32,
        ScopeTier::Global => pb::BusScopeTier::Global as i32,
        ScopeTier::Profile => pb::BusScopeTier::Profile as i32,
        ScopeTier::Project => pb::BusScopeTier::Project as i32,
        ScopeTier::Session => pb::BusScopeTier::Session as i32,
    }
}

fn effect_class_str(e: EffectClass) -> &'static str {
    match e {
        EffectClass::ReadOnly => "read_only",
        EffectClass::WorkspaceWrite => "workspace_write",
        EffectClass::ProcessExec => "process_exec",
        EffectClass::NetworkExternal => "network_external",
        EffectClass::SessionControl => "session_control",
        EffectClass::Irreversible => "irreversible",
    }
}

fn runtime_kind_of(node: &MountNode) -> &'static str {
    if node.tier == ScopeTier::Builtin || node.provider_id == "builtin" {
        "builtin"
    } else if node.provider_id.starts_with("mcp:") {
        "mcp"
    } else if node.provider_id.starts_with("plugin:") {
        "process"
    } else if node.instance_id != 0 {
        "native"
    } else {
        "static"
    }
}

fn point_domain_and_kind(point: &str) -> (String, String) {
    match MountPoint::parse(point) {
        Ok(MountPoint::System { kind, .. }) => {
            (format!("hya.{}", kind.as_str()), kind.as_str().to_owned())
        }
        Ok(MountPoint::Contract { namespace, .. }) => (namespace, "contract".to_owned()),
        Err(_) => {
            let domain = point
                .split_once('/')
                .map_or_else(|| "other".to_owned(), |(d, _)| d.to_owned());
            let kind = domain
                .strip_prefix("hya.")
                .map_or_else(|| "contract".to_owned(), str::to_owned);
            (domain, kind)
        }
    }
}

/// How a mount point uses one of its candidates.
enum Role {
    Active,
    Shadowed,
    /// Tied for the top of a stack, or passed over because it is unavailable.
    Idle,
    /// Kept out of its pipeline by a cycle.
    Isolated,
}

fn candidate_pb(node: &MountNode, role: Role) -> pb::BusMountCandidate {
    pb::BusMountCandidate {
        provider_id: node.provider_id.clone(),
        runtime_kind: runtime_kind_of(node).to_owned(),
        tier: pb_tier(node.tier),
        mode: pb_mode(node.mode),
        effect_class: node
            .effect_class
            .map_or_else(String::new, |e| effect_class_str(e).to_owned()),
        active: matches!(role, Role::Active),
        shadowed: matches!(role, Role::Shadowed),
        isolated: matches!(role, Role::Isolated),
        lazy: node.needs_start && node.instance_id == 0,
        instance_id: if node.instance_id == 0 {
            String::new()
        } else {
            node.instance_id.to_string()
        },
        replaces: node.replaces.clone(),
        before: node.before.clone(),
        after: node.after.clone(),
        supports_stream: node.supports_stream,
        contract_major: 0,
        contract_revision: 0,
        schema_sha256: node.contract_digest.map_or_else(String::new, hex::encode),
        unavailable: !node.available,
    }
}

fn conflict_reason_text(reason: ConflictReason) -> &'static str {
    match reason {
        ConflictReason::UndeclaredSameTierTie => {
            "providers of the same tier without `replaces`; disable or remove all but one of them"
        }
        ConflictReason::ReplacesCycle => "cyclic replaces declarations between candidates",
    }
}

pub fn diagnostics_to_pb(
    diags: &[MountDiagnostic],
    table: &BusMountTable,
) -> (Vec<pb::BusMountConflict>, Vec<pb::BusDiagnostic>) {
    let mut conflicts = Vec::new();
    let mut notes = Vec::new();
    for d in diags {
        match d {
            MountDiagnostic::MountConflict {
                point,
                tier,
                candidates,
                fallback_provider,
                reason,
            } => {
                let status = if fallback_provider.is_some() {
                    pb::BusMountStatus::Fallback as i32
                } else {
                    pb::BusMountStatus::Conflict as i32
                };
                let topology = table
                    .get(point)
                    .map_or(MountTopology::ExclusiveStack, ResolvedMount::topology);
                conflicts.push(pb::BusMountConflict {
                    point: point.clone(),
                    topology: pb_topology(topology),
                    status,
                    tier: pb_tier(*tier),
                    candidates: candidates.clone(),
                    fallback_owner: fallback_provider.clone().unwrap_or_default(),
                    reason: conflict_reason_text(*reason).to_owned(),
                });
            }
            MountDiagnostic::ReplacesCycle {
                point,
                cycle_members,
            } => {
                notes.push(pb::BusDiagnostic {
                    point: point.clone(),
                    code: "replaces_cycle".into(),
                    message: format!("cyclic replaces declarations: {}", cycle_members.join(", ")),
                    providers: cycle_members.clone(),
                });
            }
            MountDiagnostic::PipelineCycle {
                point,
                cycle_members,
            } => {
                conflicts.push(pb::BusMountConflict {
                    point: point.clone(),
                    topology: pb_topology(MountTopology::OrderedPipeline),
                    status: pb::BusMountStatus::Conflict as i32,
                    tier: pb::BusScopeTier::Unspecified as i32,
                    candidates: cycle_members.clone(),
                    fallback_owner: String::new(),
                    reason: "cyclic before/after pipeline constraints; cyclic nodes isolated"
                        .into(),
                });
                notes.push(pb::BusDiagnostic {
                    point: point.clone(),
                    code: "pipeline_cycle".into(),
                    message: format!(
                        "cyclic before/after constraints isolated: {}",
                        cycle_members.join(", ")
                    ),
                    providers: cycle_members.clone(),
                });
            }
            MountDiagnostic::UnlockedPipelineOrder {
                point,
                tier,
                providers,
            } => {
                notes.push(pb::BusDiagnostic {
                    point: point.clone(),
                    code: "unlocked_pipeline_order".into(),
                    message: format!(
                        "multiple mutable interceptors at {} tier without explicit order: {}",
                        tier.as_str(),
                        providers.join(", ")
                    ),
                    providers: providers.clone(),
                });
            }
            MountDiagnostic::TopologyMismatch {
                point,
                provider_id,
                expected,
                actual,
            } => {
                notes.push(pb::BusDiagnostic {
                    point: point.clone(),
                    code: "topology_mismatch".into(),
                    message: format!(
                        "provider `{provider_id}` declared {} but mount expects {}",
                        actual.as_str(),
                        expected.as_str()
                    ),
                    providers: vec![provider_id.clone()],
                });
            }
            MountDiagnostic::EffectCeilingSkipped {
                point,
                agent_id,
                skipped_provider,
                provider_effect,
                ceiling,
                resolved_provider,
            } => {
                notes.push(pb::BusDiagnostic {
                    point: point.clone(),
                    code: "effect_ceiling_downgrade".into(),
                    message: format!(
                        "agent `{agent_id}` skipped `{skipped_provider}` ({} > {}); resolved to {}",
                        effect_class_str(*provider_effect),
                        effect_class_str(*ceiling),
                        resolved_provider.as_deref().unwrap_or("none")
                    ),
                    providers: vec![skipped_provider.clone()],
                });
            }
            MountDiagnostic::SourceIsolated {
                provider_id,
                point,
                reason,
            } => {
                notes.push(pb::BusDiagnostic {
                    point: point.clone(),
                    code: "source_isolated".into(),
                    message: format!("source `{provider_id}` isolated: {reason}"),
                    providers: vec![provider_id.clone()],
                });
            }
        }
    }
    conflicts.sort_by(|a, b| a.point.cmp(&b.point));
    notes.sort_by(|a, b| a.point.cmp(&b.point).then_with(|| a.code.cmp(&b.code)));
    (conflicts, notes)
}

pub fn entry_to_pb(
    resolved: &ResolvedMount,
    conflicts: &[pb::BusMountConflict],
    diags: &[pb::BusDiagnostic],
    orders: &ToolOrders<'_>,
) -> pb::BusMountEntry {
    let mut entry = mount_to_pb(resolved, conflicts, diags);
    if let Some(tool) = entry.point.strip_prefix("hya.tool/") {
        let (set_by, listed) = orders.of(tool);
        entry.set_by = set_by as i32;
        let running = entry.candidates.iter().map(|c| c.provider_id.clone());
        entry.provider_order = merged_order(running.collect(), &listed);
    }
    entry
}

/// Who set the order of each tool: the project of the table, or the user or
/// hya in `tool-priority.toml`.
pub struct ToolOrders<'a> {
    project: &'a ToolPriority,
    global: BTreeMap<String, ToolOrder>,
}

impl<'a> ToolOrders<'a> {
    pub fn new(table: &'a BusMountTable, global: BTreeMap<String, ToolOrder>) -> Self {
        Self {
            project: table.scope_priority(),
            global,
        }
    }

    fn of(&self, tool: &str) -> (pb::BusOrderSetBy, Vec<String>) {
        let global = self.global.get(tool);
        let rest = global.map_or(&[][..], |o| &o.providers);
        if let Some(project) = self.project.get(tool) {
            let rest = rest.iter().filter(|id| !project.contains(id));
            let listed = project.iter().chain(rest).cloned().collect();
            return (pb::BusOrderSetBy::Project, listed);
        }
        let set_by = if global.is_some_and(|o| o.by_user) {
            pb::BusOrderSetBy::User
        } else {
            pb::BusOrderSetBy::Auto
        };
        (set_by, rest.to_vec())
    }
}

/// The `running` providers in their order, with the others of `listed` in
/// front of the next one that runs.
fn merged_order(mut running: Vec<String>, listed: &[String]) -> Vec<String> {
    let mut at = running.len();
    for id in listed.iter().rev() {
        match running.iter().position(|r| r == id) {
            Some(i) => at = i,
            None => running.insert(at, id.clone()),
        }
    }
    running
}

fn mount_to_pb(
    resolved: &ResolvedMount,
    conflicts: &[pb::BusMountConflict],
    diags: &[pb::BusDiagnostic],
) -> pb::BusMountEntry {
    let point = resolved.point();
    let (domain, kind) = point_domain_and_kind(point);
    let point_diags: Vec<String> = diags
        .iter()
        .filter(|d| d.point == point)
        .map(|d| format!("{}: {}", d.code, d.message))
        .collect();
    let conflict_reason = conflicts
        .iter()
        .find(|c| c.point == point)
        .map(|c| c.reason.clone())
        .unwrap_or_default();

    match resolved {
        ResolvedMount::Exclusive(stack) => {
            let mut candidates = Vec::with_capacity(stack.conflicted.len() + stack.stack.len());
            for node in &stack.conflicted {
                candidates.push(candidate_pb(node, Role::Idle));
            }
            let serving = stack.candidates().next().map(|(cursor, _)| cursor);
            for (cursor, node) in stack.stack.iter().enumerate() {
                let role = match serving {
                    Some(top) if cursor == top => Role::Active,
                    Some(top) if cursor > top => Role::Shadowed,
                    _ => Role::Idle,
                };
                candidates.push(candidate_pb(node, role));
            }
            pb::BusMountEntry {
                point: point.to_owned(),
                domain,
                kind,
                topology: pb_topology(MountTopology::ExclusiveStack),
                status: pb_status(stack.status),
                active_owner: stack
                    .active()
                    .map(|n| n.provider_id.clone())
                    .unwrap_or_default(),
                candidates,
                pipeline_order: Vec::new(),
                conflicting_providers: stack
                    .conflicted
                    .iter()
                    .map(|n| n.provider_id.clone())
                    .collect(),
                conflict_reason,
                diagnostics: point_diags,
                ..Default::default()
            }
        }
        ResolvedMount::Pipeline(pipe) => {
            let mut candidates = Vec::with_capacity(pipe.chain.len() + pipe.rejected_cyclic.len());
            for node in &pipe.chain {
                candidates.push(candidate_pb(node, Role::Active));
            }
            for node in &pipe.rejected_cyclic {
                candidates.push(candidate_pb(node, Role::Isolated));
            }
            let status = if !pipe.rejected_cyclic.is_empty() && pipe.chain.is_empty() {
                pb::BusMountStatus::Conflict as i32
            } else if pipe.chain.is_empty() {
                pb::BusMountStatus::Empty as i32
            } else {
                pb::BusMountStatus::Active as i32
            };
            pb::BusMountEntry {
                point: point.to_owned(),
                domain,
                kind,
                topology: pb_topology(MountTopology::OrderedPipeline),
                status,
                active_owner: String::new(),
                candidates,
                pipeline_order: pipe.chain.iter().map(|n| n.provider_id.clone()).collect(),
                conflicting_providers: pipe
                    .rejected_cyclic
                    .iter()
                    .map(|n| n.provider_id.clone())
                    .collect(),
                conflict_reason,
                diagnostics: point_diags,
                ..Default::default()
            }
        }
        ResolvedMount::FanOut(fan) => {
            let candidates: Vec<_> = fan
                .providers
                .iter()
                .map(|node| candidate_pb(node, Role::Active))
                .collect();
            let status = if fan.providers.is_empty() {
                pb::BusMountStatus::Empty as i32
            } else {
                pb::BusMountStatus::Active as i32
            };
            pb::BusMountEntry {
                point: point.to_owned(),
                domain,
                kind,
                topology: pb_topology(MountTopology::FanOut),
                status,
                active_owner: String::new(),
                candidates,
                pipeline_order: Vec::new(),
                conflicting_providers: Vec::new(),
                conflict_reason,
                diagnostics: point_diags,
                ..Default::default()
            }
        }
    }
}

/// The tools with more than one provider. They have an order, not a conflict.
pub fn shared_tools(
    table: &BusMountTable,
    conflicts: &[pb::BusMountConflict],
    diags: &[pb::BusDiagnostic],
    orders: &ToolOrders<'_>,
) -> Vec<pb::BusMountEntry> {
    let mounts = table.entries().iter();
    mounts
        .filter(|(point, mount)| {
            point.starts_with("hya.tool/") && mount.exclusive().is_some_and(|s| s.stack.len() > 1)
        })
        .map(|(_, mount)| entry_to_pb(mount, conflicts, diags, orders))
        .collect()
}

/// The mount table of a request and the catalog it comes from, which is None
/// for the global one.
struct ScopedTable {
    binding: Option<TurnBinding>,
    table: Arc<BusMountTable>,
}

impl ScopedTable {
    async fn new(st: &ServerState, session: &str, directory: &str) -> Result<Self, V2Error> {
        let binding = if let Some(sid) = scope_session(st, session).await? {
            Some(st.engine.acquire_session_catalog(sid).await?)
        } else {
            request_scope(directory)?;
            let place = catalog_scope(st, directory).await?;
            match place.scope() {
                CatalogScope::Global => None,
                _ => Some(place.bind(st.command_catalog()).await?),
            }
        };
        let table = match &binding {
            Some(binding) => Arc::new(binding.mount_table().clone()),
            None => st.engine.bus_mount_table(),
        };
        Ok(Self { binding, table })
    }

    fn orders(&self, st: &ServerState) -> ToolOrders<'_> {
        let global = st.reload_control().map(|c| c.tool_orders());
        ToolOrders::new(&self.table, global.unwrap_or_default())
    }

    /// The project root that can have its own order of tool providers.
    fn project(&self) -> Option<String> {
        let binding = self.binding.as_ref()?;
        let roots = binding.scope().project_roots();
        let root = containing_root(roots, binding.workdir()).ok()?;
        let trusted = binding.trusted_skill_roots()?.contains(&root);
        trusted.then(|| root.to_string_lossy().into_owned())
    }
}

// --- Inspection RPCs ---

ep!(list_mounts(st, query req: pb::ListMountsRequest) -> pb::ListMountsResponse {
    let scoped = ScopedTable::new(&st, &req.session, &req.directory).await?;
    let table = &scoped.table;
    let (conflicts, diagnostics) = diagnostics_to_pb(table.diagnostics(), table);
    let orders = scoped.orders(&st);
    let kind_filter = req.kind.trim().to_ascii_lowercase();
    let mounts: Vec<pb::BusMountEntry> = table
        .entries()
        .values()
        .map(|resolved| entry_to_pb(resolved, &conflicts, &diagnostics, &orders))
        .filter(|entry| {
            if !kind_filter.is_empty() && entry.kind != kind_filter {
                return false;
            }
            if req.conflicts_only
                && entry.status != pb::BusMountStatus::Conflict as i32
                && entry.status != pb::BusMountStatus::Fallback as i32
                && entry.conflicting_providers.is_empty()
            {
                return false;
            }
            true
        })
        .collect();
    pb::ListMountsResponse {
        mounts,
        conflict_count: u32::try_from(conflicts.len()).unwrap_or(u32::MAX),
        generation: st.server_generation().to_string(),
        diagnostics,
        project: scoped.project().unwrap_or_default(),
    }
});

ep!(inspect_mount(st, path point as "point", query req: pb::InspectMountRequest) -> pb::InspectMountResponse {
    let point = req.point.trim_start_matches('/');
    let scoped = ScopedTable::new(&st, &req.session, &req.directory).await?;
    let table = &scoped.table;
    let resolved = table
        .get(point)
        .ok_or_else(|| V2Error::not_found(format!("mount point not found: {point}")))?;
    let (all_conflicts, all_diags) = diagnostics_to_pb(table.diagnostics(), table);
    let mount = entry_to_pb(resolved, &all_conflicts, &all_diags, &scoped.orders(&st));
    let conflicts = all_conflicts
        .into_iter()
        .filter(|c| c.point == point)
        .collect();
    let diagnostics = all_diags
        .into_iter()
        .filter(|d| d.point == point)
        .collect();
    pb::InspectMountResponse {
        mount: Some(mount),
        conflicts,
        diagnostics,
    }
});

ep!(list_conflicts(st, query req: pb::ListConflictsRequest) -> pb::ListConflictsResponse {
    let scoped = ScopedTable::new(&st, &req.session, &req.directory).await?;
    let table = &scoped.table;
    let (conflicts, diagnostics) = diagnostics_to_pb(table.diagnostics(), table);
    pb::ListConflictsResponse {
        shared_tools: shared_tools(table, &conflicts, &diagnostics, &scoped.orders(&st)),
        conflicts,
        diagnostics,
        generation: st.server_generation().to_string(),
    }
});

ep!(set_tool_priority(st, json req: pb::SetToolPriorityRequest) -> pb::SetToolPriorityResponse {
    if req.auto != req.providers.is_empty() {
        return Err(V2Error::invalid_argument("set either `providers` or `auto`"));
    }
    let tool = req.tool.strip_prefix("hya.tool/").unwrap_or(&req.tool);
    let control = st.reload_control().ok_or_else(|| {
        V2Error::failed_precondition("this server cannot change tool-priority.toml")
    })?;
    let providers = (!req.auto).then_some(req.providers.as_slice());
    let directory = req.project.then(|| scope_directory(&req.directory)).transpose()?;
    control.set_tool_order(tool, providers, directory.as_deref()).await?;
    let shown = directory.map(|d| d.to_string_lossy().into_owned()).unwrap_or_default();
    let scoped = ScopedTable::new(&st, "", &shown).await?;
    pb::SetToolPriorityResponse {
        mount: Some(tool_entry(&scoped.table, tool, &scoped.orders(&st))),
        generation: st.server_generation().to_string(),
    }
});

/// The entry of a tool, which has no mount while none of its providers runs.
pub fn tool_entry(table: &BusMountTable, tool: &str, orders: &ToolOrders<'_>) -> pb::BusMountEntry {
    let point = format!("hya.tool/{tool}");
    if let Some(mount) = table.get(&point) {
        let (conflicts, diags) = diagnostics_to_pb(table.diagnostics(), table);
        return entry_to_pb(mount, &conflicts, &diags, orders);
    }
    let (set_by, provider_order) = orders.of(tool);
    let (domain, kind) = point_domain_and_kind(&point);
    pb::BusMountEntry {
        point,
        domain,
        kind,
        topology: pb::BusMountTopology::ExclusiveStack as i32,
        status: pb::BusMountStatus::Empty as i32,
        set_by: set_by as i32,
        provider_order,
        ..Default::default()
    }
}

// --- Logical API & Backward-Compatible Bundle API Resolution ---

fn conflict_error(stack: &ResolvedExclusiveStack) -> V2Error {
    let tied: Vec<_> = stack
        .conflicted
        .iter()
        .map(|n| n.provider_id.as_str())
        .collect();
    V2Error::failed_precondition(format!(
        "mount `{}` is frozen in conflict ({}); pass `?provider=<bundle_id>`, or disable or remove all but one provider",
        stack.point,
        tied.join(", ")
    ))
}

/// Whether `provider` is a candidate, active, shadowed or tied.
fn is_candidate(stack: &ResolvedExclusiveStack, provider: &str) -> bool {
    stack.by_provider(provider).is_some()
        || stack.conflicted.iter().any(|n| n.provider_id == provider)
}

fn explicit_candidate(
    table: &BusMountTable,
    point: &str,
    provider: String,
) -> Result<String, V2Error> {
    if table
        .exclusive(point)
        .is_some_and(|stack| is_candidate(stack, &provider))
    {
        return Ok(provider);
    }
    Err(V2Error::not_found(format!(
        "provider `{provider}` is not mounted on `{point}`"
    )))
}

/// Resolve a legacy `/v2/.../bundles/{bundle}/...` target through the
/// corresponding `hya.api/<service>` mount stack, honoring an optional
/// `?provider=<bundle_id>` candidate of that stack in `query`.
pub(super) async fn resolve_bundle_api_target(
    st: &ServerState,
    bundle: &str,
    session: Option<SessionId>,
    query: &mut BTreeMap<String, String>,
) -> Result<String, V2Error> {
    let explicit = query.remove("provider").filter(|p| !p.trim().is_empty());
    let table = match session {
        Some(sid) => match st.engine.session_bus_mount_table(sid).await {
            Ok(t) => t,
            // The call reports why the session cannot serve it.
            Err(_) if explicit.is_none() => return Ok(bundle.to_owned()),
            Err(e) => return Err(e.into()),
        },
        None => st.engine.refreshed_bus_mount_table().await,
    };
    legacy_target(&table, bundle, explicit)
}

/// The bundle that serves a request for exactly `bundle`. Another one does so
/// only if it replaces that bundle or its mount ranks higher.
fn legacy_target(
    table: &BusMountTable,
    bundle: &str,
    explicit: Option<String>,
) -> Result<String, V2Error> {
    let service = bundle.rsplit_once('/').map_or(bundle, |(_, s)| s);
    let point = format!("hya.api/{service}");
    if let Some(provider) = explicit {
        return explicit_candidate(table, &point, provider);
    }
    let Some(stack) = table.exclusive(&point) else {
        return Ok(bundle.to_owned());
    };
    // A tie does not matter to a request that already names one side of it.
    if stack.conflicted.iter().any(|n| n.provider_id == bundle) {
        return Ok(bundle.to_owned());
    }
    stack
        .active()
        .filter(|owner| {
            stack.by_provider(bundle).is_some() || owner.replaces.iter().any(|id| id == bundle)
        })
        .map(|owner| owner.provider_id.clone())
        .ok_or_else(|| {
            V2Error::new(
                Code::BundleApiNotFound,
                format!("bundle `{bundle}` is not mounted on `{point}`"),
            )
        })
}

/// The provider of a logical API, and the directory's catalog it comes from.
/// Without a catalog, the engine finds it in the session's or the global one.
async fn resolve_logical_api_target(
    st: &ServerState,
    service: &str,
    session: Option<SessionId>,
    directory: Option<&str>,
    explicit_provider: Option<String>,
) -> Result<(String, Option<TurnBinding>), V2Error> {
    let mount_point = if service.starts_with("hya.api/") {
        service.to_owned()
    } else {
        format!("hya.api/{service}")
    };
    let mut binding = None;
    let shared;
    let table = if let Some(sid) = session {
        shared = st.engine.session_bus_mount_table(sid).await?;
        &*shared
    } else {
        let place = match directory.filter(|d| !d.is_empty()) {
            Some(dir) => Some(catalog_scope(st, dir).await?),
            None => None,
        };
        match place.filter(|p| !matches!(p.scope(), CatalogScope::Global)) {
            Some(place) => binding
                .insert(place.bind(st.command_catalog()).await?)
                .mount_table(),
            None => {
                shared = st.engine.refreshed_bus_mount_table().await;
                &*shared
            }
        }
    };
    let provider = logical_target(table, &mount_point, explicit_provider)?;
    Ok((provider, binding))
}

fn logical_target(
    table: &BusMountTable,
    point: &str,
    explicit: Option<String>,
) -> Result<String, V2Error> {
    if let Some(provider) = explicit.filter(|p| !p.trim().is_empty()) {
        return explicit_candidate(table, point, provider);
    }
    let stack = table
        .exclusive(point)
        .ok_or_else(|| V2Error::not_found(format!("logical API service not mounted: {point}")))?;
    if stack.status == MountStatus::Conflict {
        return Err(conflict_error(stack));
    }
    stack
        .active()
        .map(|n| n.provider_id.clone())
        .ok_or_else(|| V2Error::not_found(format!("no active provider mounted on `{point}`")))
}

/// Call the provider in the catalog that selected it.
async fn invoke_logical_api(
    st: &ServerState,
    binding: Option<TurnBinding>,
    call: BundleApiCall,
) -> Result<BundleApiOutcome, BundleApiError> {
    let Some(binding) = binding else {
        return st.engine.invoke_bundle_api(call).await;
    };
    let apis = binding
        .bundle_apis(&call.bundle)
        .ok_or_else(|| BundleApiError::NotFound {
            bundle: call.bundle.clone(),
            scope: call.scope(),
            path: call.path.clone(),
        })?;
    apis.invoke(call).await
}

fn decode_json_body(bytes: &[u8]) -> Result<Value, BundleApiError> {
    if bytes.len() > MAX_BUNDLE_API_BODY_BYTES {
        return Err(BundleApiError::BadRequest(format!(
            "request body must be at most {MAX_BUNDLE_API_BODY_BYTES} bytes"
        )));
    }
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Null);
    }
    serde_json::from_slice(bytes)
        .map_err(|e| BundleApiError::BadRequest(format!("request body must be JSON: {e}")))
}

fn api_err_resp(e: BundleApiError) -> Response {
    let allow = match &e {
        BundleApiError::MethodNotAllowed { allow, .. } => Some(
            allow
                .iter()
                .map(|m| m.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        ),
        _ => None,
    };
    let mut r = V2Error::from(e).into_response();
    if let Some(v) = allow.and_then(|a| HeaderValue::from_str(&a).ok()) {
        r.headers_mut().insert(header::ALLOW, v);
    }
    r
}

pub(super) async fn invoke_global_logical_api(
    State(st): State<SharedState>,
    AxumPath((service, _)): AxumPath<(String, String)>,
    method: Method,
    uri: Uri,
    body: Body,
) -> Response {
    serve_logical_http(&st, service, None, method, &uri, 5, body).await
}

pub(super) async fn invoke_session_logical_api(
    State(st): State<SharedState>,
    AxumPath((id, service, _)): AxumPath<(String, String, String)>,
    method: Method,
    uri: Uri,
    body: Body,
) -> Response {
    match parse_session(&id) {
        Ok(s) => serve_logical_http(&st, service, Some(s), method, &uri, 7, body).await,
        Err(e) => V2Error::from(e).into_response(),
    }
}

async fn serve_logical_http(
    st: &ServerState,
    service: String,
    session: Option<SessionId>,
    method: Method,
    uri: &Uri,
    tail_idx: usize,
    body: Body,
) -> Response {
    let Some(method) = ApiMethod::parse(method.as_str()) else {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    };
    let mut query = match Query::<QMap>::try_from_uri(uri) {
        Ok(Query(q)) => q,
        Err(e) => {
            return api_err_resp(BundleApiError::BadRequest(format!(
                "invalid query string: {e}"
            )));
        }
    };
    let explicit_provider = query.remove("provider");
    let directory = query.get("directory").cloned();
    let (bundle, binding) = match resolve_logical_api_target(
        st,
        &service,
        session,
        directory.as_deref(),
        explicit_provider,
    )
    .await
    {
        Ok(target) => target,
        Err(e) => return e.into_response(),
    };
    let Ok(bytes) = axum::body::to_bytes(body, MAX_BUNDLE_API_BODY_BYTES).await else {
        return api_err_resp(BundleApiError::BadRequest(format!(
            "request body must be at most {MAX_BUNDLE_API_BODY_BYTES} bytes"
        )));
    };
    let body = match decode_json_body(&bytes) {
        Ok(b) => b,
        Err(e) => return api_err_resp(e),
    };
    let tail = uri
        .path()
        .splitn(tail_idx + 1, '/')
        .nth(tail_idx)
        .unwrap_or_default();
    let call = BundleApiCall {
        bundle,
        method,
        session,
        path: format!("/{tail}"),
        query,
        body,
    };
    match invoke_logical_api(st, binding, call).await {
        Ok(out) => {
            let status = StatusCode::from_u16(out.status).unwrap_or(StatusCode::BAD_GATEWAY);
            if out.body.is_null() {
                return status.into_response();
            }
            match serde_json::to_vec(&out.body) {
                Ok(b) => (
                    status,
                    [(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    )],
                    b,
                )
                    .into_response(),
                Err(e) => {
                    V2Error::internal(format!("encode logical API body: {e}")).into_response()
                }
            }
        }
        Err(e) => api_err_resp(e),
    }
}

/// Execute `Bus.InvokeGlobalLogicalApi` / `Bus.InvokeSessionLogicalApi` for gRPC.
#[allow(clippy::too_many_arguments)]
pub(super) async fn invoke_logical_api_grpc(
    st: &ServerState,
    service: String,
    session: Option<&str>,
    directory: Option<&str>,
    provider: Option<&str>,
    method: &str,
    path: String,
    query: HashMap<String, String>,
    body: Option<PbValue>,
    body_json: Option<Vec<u8>>,
) -> Result<pb::BundleApiResponse, V2Error> {
    let session = session.map(parse_session).transpose()?;
    let method = ApiMethod::parse(method).ok_or_else(|| {
        BundleApiError::BadRequest(format!(
            "method `{method}` must be GET, POST, PUT, PATCH, or DELETE"
        ))
    })?;
    let body = match (body, body_json) {
        (Some(_), Some(_)) => {
            return Err(
                BundleApiError::BadRequest("set only one of body and body_json".into()).into(),
            );
        }
        (None, Some(b)) => decode_json_body(&b)?,
        (Some(v), None) => {
            serde_json::to_value(v).map_err(|e| V2Error::internal(format!("decode body: {e}")))?
        }
        (None, None) => Value::Null,
    };
    let mut query: BTreeMap<String, String> = query.into_iter().collect();
    // As over HTTP, the provider sees the directory and routing sees the query.
    if let Some(dir) = directory {
        query
            .entry("directory".into())
            .or_insert_with(|| dir.to_owned());
    }
    let directory = directory
        .map(str::to_owned)
        .or_else(|| query.get("directory").cloned());
    let in_query = query.remove("provider");
    let explicit = provider
        .filter(|p| !p.trim().is_empty())
        .map(str::to_owned)
        .or(in_query);
    let (bundle, binding) =
        resolve_logical_api_target(st, &service, session, directory.as_deref(), explicit).await?;
    let call = BundleApiCall {
        bundle: bundle.clone(),
        method,
        session,
        path,
        query,
        body,
    };
    let out = invoke_logical_api(st, binding, call).await?;
    let (content_type, body, body_json) = if out.body.is_null() {
        (String::new(), None, None)
    } else {
        let exact = serde_json::to_vec(&out.body)
            .map_err(|e| V2Error::internal(format!("encode body: {e}")))?;
        (
            "application/json".into(),
            Some(to_pb_value(out.body)),
            Some(exact),
        )
    };
    Ok(pb::BundleApiResponse {
        bundle,
        api: out.api,
        status: u32::from(out.status),
        content_type,
        body,
        body_json,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn providers_that_do_not_run_keep_their_place() {
        let ids = |ids: &[&str]| ids.iter().map(ToString::to_string).collect::<Vec<_>>();
        for (running, listed, merged) in [
            (
                &["p", "a", "z"][..],
                &["b", "a", "z"][..],
                &["p", "b", "a", "z"][..],
            ),
            (
                &["a", "z"],
                &["a", "b", "c", "z", "d"],
                &["a", "b", "c", "z", "d"],
            ),
            (&["a", "z"], &[], &["a", "z"]),
            (&[], &["b", "c"], &["b", "c"]),
        ] {
            assert_eq!(merged_order(ids(running), &ids(listed)), ids(merged));
        }
    }

    #[test]
    fn converts_exclusive_conflict_and_pipeline_entries_to_proto() {
        let nodes = vec![
            MountNode::new(
                "hya.uri/read",
                "builtin",
                MountTopology::ExclusiveStack,
                ExecutionMode::Scoped,
                ScopeTier::Builtin,
            ),
            MountNode::new(
                "hya.uri/read",
                "acme/a",
                MountTopology::ExclusiveStack,
                ExecutionMode::Scoped,
                ScopeTier::Global,
            ),
            MountNode::new(
                "hya.uri/read",
                "acme/b",
                MountTopology::ExclusiveStack,
                ExecutionMode::Pure,
                ScopeTier::Global,
            ),
            MountNode::new(
                "hya.hook/tool.execute.before",
                "hya/direct-shell",
                MountTopology::OrderedPipeline,
                ExecutionMode::Scoped,
                ScopeTier::Global,
            ),
            MountNode::new(
                "hya.events/turn",
                "acme/observer",
                MountTopology::FanOut,
                ExecutionMode::Scoped,
                ScopeTier::Global,
            ),
        ];
        let table = BusMountTable::build(nodes, &BTreeMap::new());
        let (conflicts, diags) = diagnostics_to_pb(table.diagnostics(), &table);
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].point, "hya.uri/read");
        assert_eq!(conflicts[0].fallback_owner, "builtin");
        assert_eq!(conflicts[0].status, pb::BusMountStatus::Fallback as i32);

        let orders = ToolOrders::new(&table, BTreeMap::new());
        let read_entry = entry_to_pb(
            table.get("hya.uri/read").unwrap(),
            &conflicts,
            &diags,
            &orders,
        );
        assert_eq!(read_entry.domain, "hya.uri");
        assert_eq!(read_entry.kind, "uri");
        assert_eq!(read_entry.active_owner, "builtin");
        assert_eq!(read_entry.conflicting_providers, vec!["acme/a", "acme/b"]);

        let hook_entry = entry_to_pb(
            table.get("hya.hook/tool.execute.before").unwrap(),
            &conflicts,
            &diags,
            &orders,
        );
        assert_eq!(hook_entry.pipeline_order, vec!["hya/direct-shell"]);

        let events_entry = entry_to_pb(
            table.get("hya.events/turn").unwrap(),
            &conflicts,
            &diags,
            &orders,
        );
        assert_eq!(events_entry.domain, "hya.events");
        assert_eq!(events_entry.kind, "events");
        assert_eq!(events_entry.topology, pb::BusMountTopology::FanOut as i32);
        assert_eq!(events_entry.candidates[0].provider_id, "acme/observer");
    }

    fn api_node(provider: &str) -> MountNode {
        MountNode::new(
            "hya.api/files",
            provider,
            MountTopology::ExclusiveStack,
            ExecutionMode::Scoped,
            ScopeTier::Global,
        )
    }

    fn api_table(nodes: Vec<MountNode>) -> BusMountTable {
        BusMountTable::build(nodes, &BTreeMap::new())
    }

    #[test]
    fn a_named_bundle_is_served_by_itself_unless_it_is_replaced() {
        let pair = || vec![api_node("acme/files"), api_node("hya/files")];
        let target = |table: &BusMountTable, bundle: &str| {
            legacy_target(table, bundle, None).map_err(|e| e.code)
        };
        // Both sides of a tie stay reachable by their own ID.
        let tied = api_table(pair());
        for id in ["acme/files", "hya/files"] {
            assert_eq!(target(&tied, id).unwrap(), id);
            assert_eq!(
                logical_target(&tied, "hya.api/files", Some(id.into())).unwrap(),
                id
            );
        }
        let frozen = logical_target(&tied, "hya.api/files", None).unwrap_err();
        assert_eq!(frozen.code, Code::FailedPrecondition);
        // An uninstalled bundle is not served by one that shares its name.
        assert_eq!(target(&tied, "other/files"), Err(Code::BundleApiNotFound));

        let mut project = pair();
        project[0].tier = ScopeTier::Project;
        let project = api_table(project);
        assert_eq!(target(&project, "hya/files").unwrap(), "acme/files");
        let mut replacer = api_node("acme/files");
        replacer.replaces = vec!["hya/files".into()];
        let alone = api_table(vec![replacer]);
        assert_eq!(target(&alone, "hya/files").unwrap(), "acme/files");
        assert_eq!(target(&alone, "other/files"), Err(Code::BundleApiNotFound));
    }

    #[test]
    fn only_candidates_of_the_mount_can_be_named() {
        let one = api_table(vec![api_node("hya/files")]);
        let empty = BusMountTable::default();
        for (table, provider) in [
            (&one, "acme/files"),
            (&one, "hya/workflow"),
            (&empty, "acme/files"),
        ] {
            let named = Some(provider.to_owned());
            let legacy = legacy_target(table, "acme/files", named.clone()).unwrap_err();
            assert_eq!(legacy.code, Code::NotFound, "{provider}");
            let logical = logical_target(table, "hya.api/files", named).unwrap_err();
            assert_eq!(logical.code, Code::NotFound, "{provider}");
        }
        // The engine reports a bundle that has no API mount at all.
        assert_eq!(
            legacy_target(&empty, "acme/files", None).unwrap(),
            "acme/files"
        );
    }

    #[test]
    fn a_tool_shows_its_full_order_and_unavailable_providers() {
        let tool = |provider: &str, tier, available| {
            let mut node = api_node(provider);
            node.point = "hya.tool/peek".into();
            node.tier = tier;
            node.available = available;
            node
        };
        let shown = |available: [bool; 3]| {
            let table = api_table(vec![
                tool("builtin", ScopeTier::Builtin, available[2]),
                tool("acme/peek", ScopeTier::Project, available[0]),
                tool("hya/peek", ScopeTier::Global, available[1]),
                api_node("acme/files"),
                api_node("hya/files"),
            ]);
            let (conflicts, diags) = diagnostics_to_pb(table.diagnostics(), &table);
            assert_eq!(conflicts.len(), 1);
            assert_eq!(conflicts[0].point, "hya.api/files");
            let shared = shared_tools(
                &table,
                &conflicts,
                &diags,
                &ToolOrders::new(&table, BTreeMap::new()),
            );
            assert_eq!(shared.len(), 1);
            let entry = &shared[0];
            assert_eq!(entry.status(), pb::BusMountStatus::Active);
            assert!(entry.conflicting_providers.is_empty());
            let ids: Vec<_> = entry.candidates.iter().map(|c| &*c.provider_id).collect();
            assert_eq!(ids, ["acme/peek", "hya/peek", "builtin"]);
            let state = |c: &pb::BusMountCandidate| (c.active, c.shadowed, c.unavailable);
            let states: Vec<_> = entry.candidates.iter().map(state).collect();
            (entry.active_owner.clone(), states)
        };
        let below = (false, true, false);
        assert_eq!(
            shown([true; 3]),
            ("acme/peek".into(), vec![(true, false, false), below, below])
        );
        assert_eq!(
            shown([false, true, true]),
            (
                "hya/peek".into(),
                vec![(false, false, true), (true, false, false), below]
            )
        );
        // Without any available provider, the highest one is still tried.
        assert_eq!(shown([false; 3]).0, "acme/peek");
    }

    #[test]
    fn source_isolated_diagnostic_maps_to_pb_bus_diagnostic() {
        let table = BusMountTable::build(vec![api_node("hya/files")], &BTreeMap::new())
            .with_extra_diagnostics(vec![MountDiagnostic::SourceIsolated {
                provider_id: "acme/bad".into(),
                point: "hya.tool/read".into(),
                reason: "source bundle:acme/bad: protected tool `read` cannot be masked".into(),
            }]);
        let (conflicts, diags) = diagnostics_to_pb(table.diagnostics(), &table);
        assert!(conflicts.is_empty());
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].code, "source_isolated");
        assert_eq!(diags[0].point, "hya.tool/read");
        assert_eq!(diags[0].providers, vec!["acme/bad"]);
        assert!(diags[0].message.contains("protected tool `read`"));
    }
}
