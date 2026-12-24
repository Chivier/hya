//! `/v2/bus/*` mount table inspection, live policy control, and logical API dispatch.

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
use hya_domain::domain::hook_matcher::glob_match;
use serde_json::Value;

use crate::app::config::bus_policy::{BusPolicyEdit, EnforcedRoute, apply_bus_policy_edit};
use crate::app::config::{
    BusConfigFile, BusRouteAction as CfgRouteAction, active_config_path, load_effective_config,
};
use crate::app::enforced_bus::{enforced_mounts, enforced_routes};
use crate::engine::mount_table::{
    BusMountTable, ConflictReason, MountDiagnostic, MountNode, MountPolicyOverride, MountStatus,
    ResolvedExclusiveStack, ResolvedMount,
};
use crate::engine::{
    ApiMethod, BundleApiCall, BundleApiError, BundleApiOutcome, CatalogScope,
    MAX_BUNDLE_API_BODY_BYTES, TurnBinding,
};
use crate::server::{ServerState, SharedState};

use super::convert::to_pb_value;
use super::scope::{catalog_scope, request_scope, scope_session};
use super::{QMap, V2Error, ep, parse_session};

/// Starts the `ReloadServerResponse.errors` entry of a reload that could not
/// publish the mount policies.
pub const BUS_POLICY_RELOAD_FAILED: &str = "bus policy reload failed";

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
        ScopeTier::PolicyPin => pb::BusScopeTier::PolicyPin as i32,
        ScopeTier::AdminEnvLock => pb::BusScopeTier::AdminEnvLock as i32,
    }
}

fn pb_route_action(a: CfgRouteAction) -> i32 {
    match a {
        CfgRouteAction::Allow => pb::BusRouteAction::Allow as i32,
        CfgRouteAction::Deny => pb::BusRouteAction::Deny as i32,
        CfgRouteAction::DiscoverOnly => pb::BusRouteAction::DiscoverOnly as i32,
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

fn candidate_pb(
    node: &MountNode,
    active: bool,
    shadowed: bool,
    disabled: bool,
    policy: Option<&MountPolicyOverride>,
) -> pb::BusMountCandidate {
    let id = &node.provider_id;
    let owns = |owner: Option<&String>| !disabled && owner == Some(id);
    let tier = if node.topology != MountTopology::ExclusiveStack {
        node.tier
    } else if owns(policy.and_then(|p| p.admin_owner.as_ref())) {
        ScopeTier::AdminEnvLock
    } else if owns(policy.and_then(|p| p.owner.as_ref())) {
        ScopeTier::PolicyPin
    } else {
        node.tier
    };
    let priority = policy.and_then(|p| p.priority.get(id).copied());
    pb::BusMountCandidate {
        provider_id: node.provider_id.clone(),
        runtime_kind: runtime_kind_of(node).to_owned(),
        tier: pb_tier(tier),
        mode: pb_mode(node.mode),
        effect_class: node
            .effect_class
            .map_or_else(String::new, |e| effect_class_str(e).to_owned()),
        active,
        shadowed,
        disabled,
        lazy: node.needs_start && node.instance_id == 0,
        instance_id: if node.instance_id == 0 {
            String::new()
        } else {
            node.instance_id.to_string()
        },
        priority: priority.unwrap_or(0),
        replaces: node.replaces.clone(),
        before: node.before.clone(),
        after: node.after.clone(),
        supports_stream: node.supports_stream,
        contract_major: 0,
        contract_revision: 0,
        schema_sha256: node.contract_digest.map_or_else(String::new, hex::encode),
    }
}

fn conflict_reason_text(reason: ConflictReason) -> &'static str {
    match reason {
        ConflictReason::UndeclaredSameTierTie => {
            "undeclared same-tier tie without replaces or policy order; run `hya bus pin`"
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
        }
    }
    conflicts.sort_by(|a, b| a.point.cmp(&b.point));
    notes.sort_by(|a, b| a.point.cmp(&b.point).then_with(|| a.code.cmp(&b.code)));
    (conflicts, notes)
}

pub fn entry_to_pb(
    resolved: &ResolvedMount,
    table: &BusMountTable,
    conflicts: &[pb::BusMountConflict],
    diags: &[pb::BusDiagnostic],
) -> pb::BusMountEntry {
    let point = resolved.point();
    let (domain, kind) = point_domain_and_kind(point);
    let policy = table.policy(point);
    let pinned_owner = policy.and_then(|p| p.owner.clone()).unwrap_or_default();
    let disabled = table
        .disabled(point)
        .iter()
        .map(|node| candidate_pb(node, false, false, true, policy));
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
                candidates.push(candidate_pb(node, false, false, false, policy));
            }
            for (idx, node) in stack.stack.iter().enumerate() {
                candidates.push(candidate_pb(node, idx == 0, idx > 0, false, policy));
            }
            candidates.extend(disabled);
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
                pinned_owner,
                candidates,
                pipeline_order: Vec::new(),
                conflicting_providers: stack
                    .conflicted
                    .iter()
                    .map(|n| n.provider_id.clone())
                    .collect(),
                conflict_reason,
                diagnostics: point_diags,
            }
        }
        ResolvedMount::Pipeline(pipe) => {
            let mut candidates = Vec::with_capacity(pipe.chain.len() + pipe.rejected_cyclic.len());
            for node in &pipe.chain {
                candidates.push(candidate_pb(node, true, false, false, policy));
            }
            for node in &pipe.rejected_cyclic {
                candidates.push(candidate_pb(node, false, false, true, policy));
            }
            candidates.extend(disabled);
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
                pinned_owner: String::new(),
                candidates,
                pipeline_order: pipe.chain.iter().map(|n| n.provider_id.clone()).collect(),
                conflicting_providers: pipe
                    .rejected_cyclic
                    .iter()
                    .map(|n| n.provider_id.clone())
                    .collect(),
                conflict_reason,
                diagnostics: point_diags,
            }
        }
        ResolvedMount::FanOut(fan) => {
            let candidates: Vec<_> = fan
                .providers
                .iter()
                .map(|node| candidate_pb(node, true, false, false, policy))
                .chain(disabled)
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
                pinned_owner: String::new(),
                candidates,
                pipeline_order: Vec::new(),
                conflicting_providers: Vec::new(),
                conflict_reason,
                diagnostics: point_diags,
            }
        }
    }
}

/// The base and profile layers. The host has one bus policy for all projects,
/// so a project's `[bus]` table never applies.
fn load_effective_bus_config(st: &ServerState) -> anyhow::Result<BusConfigFile> {
    let base = st
        .user_settings
        .get()
        .map(|ctx| ctx.config_path().to_path_buf())
        .unwrap_or_else(active_config_path);
    Ok(load_effective_config(&base, &[])?
        .settings
        .bus_config()
        .clone())
}

/// The routes the running host enforces. A state without an application has no
/// live policy, so it reports what the configuration would enforce.
fn live_routes(st: &ServerState) -> Vec<pb::BusRouteRule> {
    let live = st.installed.get().and_then(|i| i.bus_routes());
    routes_to_pb(
        &live
            .unwrap_or_else(|| enforced_routes(&load_effective_bus_config(st).unwrap_or_default())),
    )
}

pub fn routes_to_pb(routes: &[EnforcedRoute]) -> Vec<pb::BusRouteRule> {
    routes
        .iter()
        .map(|r| pb::BusRouteRule {
            caller: r.caller.clone(),
            target: r.target.clone(),
            action: pb_route_action(r.action),
            source: r.source.into(),
        })
        .collect()
}

/// Match a rule's target as the host does. `busRouteCovers` in the TUI mirrors it.
pub fn route_matches_point(rule: &pb::BusRouteRule, point: &str) -> bool {
    glob_match(&rule.target, point)
}

async fn scoped_mount_table(
    st: &ServerState,
    session: &str,
    directory: &str,
) -> Result<Arc<BusMountTable>, V2Error> {
    if let Some(sid) = scope_session(st, session).await? {
        return Ok(st.engine.session_bus_mount_table(sid).await?);
    }
    request_scope(directory)?;
    let place = catalog_scope(st, directory).await?;
    if matches!(place.scope(), CatalogScope::Global) {
        return Ok(st.engine.bus_mount_table());
    }
    let binding = place.bind(st.command_catalog()).await?;
    Ok(Arc::new(binding.mount_table().clone()))
}

/// Enforce the policy that was just written. A daemon's reload is the only
/// thing that publishes it, so administrator locks are never lifted meanwhile.
async fn enforce_bus_config(st: &ServerState) -> Result<(), String> {
    if let Some(ctrl) = st.reload_control() {
        let reloaded = ctrl
            .reload_server(None, false)
            .await
            .map_err(|e| e.message)?;
        let failed = reloaded
            .errors
            .into_iter()
            .find(|e| e.message.starts_with(BUS_POLICY_RELOAD_FAILED));
        return failed.map_or(Ok(()), |e| Err(e.message));
    }
    let cfg = load_effective_bus_config(st).map_err(|e| format!("{e:#}"))?;
    let mounts = match st.installed.get() {
        Some(installed) => installed.apply_bus_config(&cfg),
        None => enforced_mounts(&cfg),
    };
    st.engine
        .publish_bus_policy_reload(mounts)
        .map_err(|e| format!("{BUS_POLICY_RELOAD_FAILED}: {e}"))?;
    let next_gen = st.server_generation().saturating_add(1);
    st.set_server_generation(next_gen);
    st.notify_catalog_updated_with_generation(None, next_gen, false);
    Ok(())
}

// --- Control RPCs ---

ep!(list_mounts(st, query req: pb::ListMountsRequest) -> pb::ListMountsResponse {
    let table = scoped_mount_table(&st, &req.session, &req.directory).await?;
    let (conflicts, diagnostics) = diagnostics_to_pb(table.diagnostics(), &table);
    let routes = live_routes(&st);
    let kind_filter = req.kind.trim().to_ascii_lowercase();
    let mounts: Vec<pb::BusMountEntry> = table
        .entries()
        .values()
        .map(|resolved| entry_to_pb(resolved, &table, &conflicts, &diagnostics))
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
        routes,
        diagnostics,
    }
});

ep!(inspect_mount(st, path point as "point", query req: pb::InspectMountRequest) -> pb::InspectMountResponse {
    let point = req.point.trim_start_matches('/');
    let table = scoped_mount_table(&st, &req.session, &req.directory).await?;
    let resolved = table
        .get(point)
        .ok_or_else(|| V2Error::not_found(format!("mount point not found: {point}")))?;
    let (all_conflicts, all_diags) = diagnostics_to_pb(table.diagnostics(), &table);
    let mount = entry_to_pb(resolved, &table, &all_conflicts, &all_diags);
    let routes = live_routes(&st)
        .into_iter()
        .filter(|r| route_matches_point(r, point))
        .collect();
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
        routes,
        conflicts,
        diagnostics,
    }
});

ep!(list_conflicts(st, query req: pb::ListConflictsRequest) -> pb::ListConflictsResponse {
    let table = scoped_mount_table(&st, &req.session, &req.directory).await?;
    let (conflicts, diagnostics) = diagnostics_to_pb(table.diagnostics(), &table);
    pb::ListConflictsResponse {
        conflicts,
        diagnostics,
        generation: st.server_generation().to_string(),
    }
});

ep!(update_mount_policy(st, json req: pb::UpdateMountPolicyRequest) -> pb::UpdateMountPolicyResponse {
    use pb::update_mount_policy_request::Action;
    let dir = request_scope(&req.directory)?;
    let (edit, affected_point) = match req.action {
        Some(Action::PinOwner(a)) => (
            BusPolicyEdit::PinOwner {
                point: a.point.clone(),
                owner: a.owner,
            },
            Some(a.point),
        ),
        Some(Action::UnpinOwner(a)) => (
            BusPolicyEdit::UnpinOwner {
                point: a.point.clone(),
            },
            Some(a.point),
        ),
        Some(Action::SetOrder(a)) => (
            BusPolicyEdit::SetOrder {
                point: a.point.clone(),
                order: a.order,
            },
            Some(a.point),
        ),
        Some(Action::SetPriority(a)) => (
            BusPolicyEdit::SetPriority {
                point: a.point.clone(),
                priority: a.priority.into_iter().collect(),
            },
            Some(a.point),
        ),
        Some(Action::SetDisabled(a)) => (
            BusPolicyEdit::SetDisabled {
                point: a.point.clone(),
                disable: a.disable,
            },
            Some(a.point),
        ),
        Some(Action::UpsertRoute(a)) => {
            let action = match pb::BusRouteAction::try_from(a.action) {
                Ok(pb::BusRouteAction::Allow) => "allow",
                Ok(pb::BusRouteAction::Deny) => "deny",
                Ok(pb::BusRouteAction::DiscoverOnly) => "discover_only",
                _ => {
                    return Err(V2Error::invalid_argument(
                        "route action must be ALLOW, DENY, or DISCOVER_ONLY",
                    ));
                }
            };
            (
                BusPolicyEdit::UpsertRoute {
                    caller: a.caller,
                    target: a.target,
                    action: action.to_owned(),
                },
                None,
            )
        }
        None => return Err(V2Error::invalid_argument("missing bus policy action")),
    };

    let target_path = if req.project {
        let project_dir = dir.as_deref().ok_or_else(|| {
            V2Error::invalid_argument("project policy updates require an absolute `directory`")
        })?;
        project_dir.join(".hya").join("config.toml")
    } else {
        st.user_settings
            .get()
            .map(|ctx| ctx.config_path().to_path_buf())
            .unwrap_or_else(active_config_path)
    };

    let is_project = req.project;
    let edit_for_task = edit.clone();
    let written = tokio::task::spawn_blocking(move || {
        apply_bus_policy_edit(&target_path, is_project, &edit_for_task)
    })
    .await
    .map_err(|e| V2Error::internal(format!("bus policy task failed: {e}")))?
    .map_err(|e| V2Error::invalid_argument(format!("{e:#}")))?;

    enforce_bus_config(&st).await.map_err(|e| {
        let path = written.display();
        V2Error::failed_precondition(format!("`{path}` was saved but not applied: {e}"))
    })?;

    let table = st.engine.bus_mount_table();
    let (conflicts, diagnostics) = diagnostics_to_pb(table.diagnostics(), &table);
    let mount = affected_point
        .as_deref()
        .and_then(|pt| table.get(pt))
        .map(|resolved| entry_to_pb(resolved, &table, &conflicts, &diagnostics));

    pb::UpdateMountPolicyResponse {
        applied: true,
        config_path: written.to_string_lossy().into_owned(),
        generation: st.server_generation().to_string(),
        mount,
        conflicts,
    }
});

// --- Logical API & Backward-Compatible Bundle API Resolution ---

fn conflict_error(stack: &ResolvedExclusiveStack) -> V2Error {
    let tied: Vec<_> = stack
        .conflicted
        .iter()
        .map(|n| n.provider_id.as_str())
        .collect();
    V2Error::failed_precondition(format!(
        "mount `{}` is frozen in conflict ({}); pin an owner with `hya bus pin` or pass `?provider=<bundle_id>`",
        stack.point,
        tied.join(", ")
    ))
}

/// Whether `provider` is an enabled candidate, active, shadowed or tied.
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
/// only if it replaces that bundle or a policy puts it above.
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
    let disabled = table.disabled(&point);
    stack
        .active()
        .filter(|owner| {
            stack.by_provider(bundle).is_some()
                || owner.replaces.iter().any(|id| id == bundle)
                || disabled.iter().any(|n| n.provider_id == bundle)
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
    fn matches_route_targets_like_the_host() {
        // `busRouteCovers` in the TUI has the same cases.
        for (target, point, covers) in [
            ("hya.api/files", "hya.api/files", true),
            ("*", "hya.api/files", true),
            ("hya.api/*", "hya.api/files", true),
            ("*/files", "hya.api/files", true),
            ("demo/*/normalize", "demo/text/v2/normalize", true),
            ("hya.api/*", "hya.apix/files", false),
            ("hya.api/file?", "hya.api/files", false),
            ("hya-api/files", "hya.api/files", false),
            ("hya.api", "hya.api/files", false),
        ] {
            let rule = pb::BusRouteRule {
                target: target.into(),
                ..Default::default()
            };
            assert_eq!(
                route_matches_point(&rule, point),
                covers,
                "{target} {point}"
            );
        }
    }

    #[test]
    fn converts_exclusive_conflict_and_pipeline_entries_to_proto() {
        let nodes = vec![
            MountNode::new(
                "hya.tool/read",
                "builtin",
                MountTopology::ExclusiveStack,
                ExecutionMode::Scoped,
                ScopeTier::Builtin,
            ),
            MountNode::new(
                "hya.tool/read",
                "acme/a",
                MountTopology::ExclusiveStack,
                ExecutionMode::Scoped,
                ScopeTier::Global,
            ),
            MountNode::new(
                "hya.tool/read",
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
        assert_eq!(conflicts[0].point, "hya.tool/read");
        assert_eq!(conflicts[0].fallback_owner, "builtin");
        assert_eq!(conflicts[0].status, pb::BusMountStatus::Fallback as i32);

        let read_entry = entry_to_pb(
            table.get("hya.tool/read").unwrap(),
            &table,
            &conflicts,
            &diags,
        );
        assert_eq!(read_entry.domain, "hya.tool");
        assert_eq!(read_entry.kind, "tool");
        assert_eq!(read_entry.active_owner, "builtin");
        assert_eq!(read_entry.conflicting_providers, vec!["acme/a", "acme/b"]);

        let hook_entry = entry_to_pb(
            table.get("hya.hook/tool.execute.before").unwrap(),
            &table,
            &conflicts,
            &diags,
        );
        assert_eq!(hook_entry.pipeline_order, vec!["hya/direct-shell"]);

        let events_entry = entry_to_pb(
            table.get("hya.events/turn").unwrap(),
            &table,
            &conflicts,
            &diags,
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

    fn api_table(nodes: Vec<MountNode>, policy: MountPolicyOverride) -> BusMountTable {
        BusMountTable::build(nodes, &BTreeMap::from([("hya.api/files".into(), policy)]))
    }

    fn disabling(ids: &[&str]) -> MountPolicyOverride {
        MountPolicyOverride {
            disable: ids.iter().map(|&id| id.to_owned()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn a_named_bundle_is_served_by_itself_unless_it_is_replaced() {
        let pair = || vec![api_node("acme/files"), api_node("hya/files")];
        let target = |table: &BusMountTable, bundle: &str| {
            legacy_target(table, bundle, None).map_err(|e| e.code)
        };
        // Both sides of a tie stay reachable by their own ID.
        let tied = api_table(pair(), Default::default());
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

        let pinned = MountPolicyOverride {
            owner: Some("acme/files".into()),
            ..Default::default()
        };
        assert_eq!(
            target(&api_table(pair(), pinned), "hya/files").unwrap(),
            "acme/files"
        );
        let mut replacer = api_node("acme/files");
        replacer.replaces = vec!["hya/files".into()];
        let alone = api_table(vec![replacer], Default::default());
        assert_eq!(target(&alone, "hya/files").unwrap(), "acme/files");
        assert_eq!(target(&alone, "other/files"), Err(Code::BundleApiNotFound));
    }

    #[test]
    fn only_enabled_candidates_of_the_mount_can_be_named() {
        let pair = || vec![api_node("acme/files"), api_node("hya/files")];
        let one = api_table(pair(), disabling(&["acme/files"]));
        let none = api_table(pair(), disabling(&["acme/files", "hya/files"]));
        let empty = BusMountTable::default();
        for (table, provider) in [
            (&one, "acme/files"),
            (&one, "hya/workflow"),
            (&none, "acme/files"),
            (&empty, "acme/files"),
        ] {
            let named = Some(provider.to_owned());
            let legacy = legacy_target(table, "acme/files", named.clone()).unwrap_err();
            assert_eq!(legacy.code, Code::NotFound, "{provider}");
            let logical = logical_target(table, "hya.api/files", named).unwrap_err();
            assert_eq!(logical.code, Code::NotFound, "{provider}");
        }
        // The other provider takes over, but an empty stack serves nothing.
        assert_eq!(
            legacy_target(&one, "acme/files", None).unwrap(),
            "hya/files"
        );
        assert!(legacy_target(&none, "acme/files", None).is_err());
        // The engine reports a bundle that has no API mount at all.
        assert_eq!(
            legacy_target(&empty, "acme/files", None).unwrap(),
            "acme/files"
        );
    }

    #[test]
    fn inspection_shows_locks_pins_and_disabled_providers() {
        let policy = MountPolicyOverride {
            admin_owner: Some("hya/files".into()),
            owner: Some("acme/files".into()),
            ..disabling(&["noisy/files"])
        };
        let nodes = ["acme/files", "hya/files", "noisy/files"].map(api_node);
        let table = api_table(nodes.into(), policy);
        let entry = entry_to_pb(table.get("hya.api/files").unwrap(), &table, &[], &[]);
        assert_eq!(entry.active_owner, "hya/files");
        assert_eq!(entry.pinned_owner, "acme/files");
        let shown: Vec<_> = entry
            .candidates
            .iter()
            .map(|c| (c.provider_id.as_str(), c.tier(), c.active, c.disabled))
            .collect();
        assert_eq!(
            shown,
            [
                ("hya/files", pb::BusScopeTier::AdminEnvLock, true, false),
                ("acme/files", pb::BusScopeTier::PolicyPin, false, false),
                ("noisy/files", pb::BusScopeTier::Global, false, true),
            ]
        );
    }
}
