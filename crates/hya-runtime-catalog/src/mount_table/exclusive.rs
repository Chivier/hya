//! Deterministic `ExclusiveStack` adjudication.
//!
//! Precedence order:
//! 1. Administrator environment lock (`$HYA_BUS_POLICY`)
//! 2. User mount policy (`owner`, explicit `order`, numeric `priority`)
//! 3. `ScopeTier` (`Session > Project > Profile > Global > Builtin`)
//! 4. Intra-tier `replaces` DAG
//!
//! Undeclared same-tier ties NEVER elect a winner by alphabetical order or
//! installation timestamp: they emit a structured `MountConflict` and fall back
//! to the highest conflict-free lower layer, or freeze as `MountStatus::Conflict`.

use std::collections::{BTreeMap, BTreeSet};

use super::types::{
    ConflictReason, MountDiagnostic, MountNode, MountPolicyOverride, MountStatus,
    ResolvedExclusiveStack, ScopeTier, dedupe_by_provider,
};

/// Effective rank bucket ordered from lowest to highest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct RankKey {
    admin_lock: u8,
    policy_owner: u8,
    policy_order: Option<usize>,
    policy_priority: i32,
    tier: ScopeTier,
}

fn rank_of(node: &MountNode, policy: Option<&MountPolicyOverride>) -> RankKey {
    let Some(policy) = policy else {
        return RankKey {
            admin_lock: 0,
            policy_owner: 0,
            policy_order: None,
            policy_priority: 0,
            tier: node.tier,
        };
    };
    let admin_lock = u8::from(
        policy
            .admin_owner
            .as_deref()
            .is_some_and(|o| o == node.provider_id),
    );
    let policy_owner = u8::from(
        policy
            .owner
            .as_deref()
            .is_some_and(|o| o == node.provider_id),
    );
    let policy_order = policy
        .order
        .iter()
        .position(|p| p == &node.provider_id)
        .map(|idx| usize::MAX - idx);
    let policy_priority = policy.priority.get(&node.provider_id).copied().unwrap_or(0);
    RankKey {
        admin_lock,
        policy_owner,
        policy_order,
        policy_priority,
        tier: node.tier,
    }
}

pub(super) fn resolve(
    point: &str,
    nodes: Vec<MountNode>,
    policy: Option<&MountPolicyOverride>,
    diagnostics: &mut Vec<MountDiagnostic>,
) -> ResolvedExclusiveStack {
    let deduped = dedupe_by_provider(nodes, policy.map(|p| &p.disable));
    if deduped.is_empty() {
        return ResolvedExclusiveStack {
            point: point.to_owned(),
            status: MountStatus::Empty,
            conflicted: Vec::new(),
            stack: Vec::new(),
        };
    }

    // Group by rank key; BTreeMap iterates ascending, so `.rev()` yields highest rank first.
    let mut buckets: BTreeMap<RankKey, Vec<MountNode>> = BTreeMap::new();
    for node in deduped {
        let key = rank_of(&node, policy);
        buckets.entry(key).or_default().push(node);
    }

    let mut conflicted_top: Vec<MountNode> = Vec::new();
    let mut stack: Vec<MountNode> = Vec::new();
    let mut conflict_recorded: Option<(ScopeTier, Vec<String>, ConflictReason)> = None;

    for (key, bucket) in buckets.into_iter().rev() {
        let is_top_stage = stack.is_empty();
        let outcome = resolve_bucket(point, bucket, is_top_stage, diagnostics);

        if is_top_stage {
            if !outcome.conflicted.is_empty() {
                if conflict_recorded.is_none() {
                    let ids = outcome
                        .conflicted
                        .iter()
                        .map(|n| n.provider_id.clone())
                        .collect();
                    let reason = outcome
                        .conflict_reason
                        .unwrap_or(ConflictReason::UndeclaredSameTierTie);
                    conflict_recorded = Some((key.tier, ids, reason));
                }
                conflicted_top.extend(outcome.conflicted);
            }
            stack.extend(outcome.ordered);
        } else {
            // Once an unambiguous active owner has been established above,
            // cycle members are still excluded (already diagnosed), and valid
            // lower nodes remain available on the fallback stack.
            stack.extend(outcome.ordered);
        }
    }

    conflicted_top.sort_by(|a, b| a.provider_id.cmp(&b.provider_id));

    let status = if let Some((tier, candidates, reason)) = conflict_recorded {
        let fallback_provider = stack.first().map(|n| n.provider_id.clone());
        diagnostics.push(MountDiagnostic::MountConflict {
            point: point.to_owned(),
            tier,
            candidates,
            fallback_provider: fallback_provider.clone(),
            reason,
        });
        if fallback_provider.is_some() {
            MountStatus::FallbackOnConflict
        } else {
            MountStatus::Conflict
        }
    } else if stack.is_empty() {
        MountStatus::Empty
    } else {
        MountStatus::Active
    };

    ResolvedExclusiveStack {
        point: point.to_owned(),
        status,
        conflicted: conflicted_top,
        stack,
    }
}

struct BucketOutcome {
    ordered: Vec<MountNode>,
    conflicted: Vec<MountNode>,
    conflict_reason: Option<ConflictReason>,
}

/// Resolve a single equal-rank bucket using its intra-bucket `replaces` DAG.
fn resolve_bucket(
    point: &str,
    bucket: Vec<MountNode>,
    is_top_stage: bool,
    diagnostics: &mut Vec<MountDiagnostic>,
) -> BucketOutcome {
    if bucket.len() <= 1 {
        return BucketOutcome {
            ordered: bucket,
            conflicted: Vec::new(),
            conflict_reason: None,
        };
    }

    let mut by_id: BTreeMap<String, MountNode> = bucket
        .into_iter()
        .map(|n| (n.provider_id.clone(), n))
        .collect();

    // Edge `u -> v` means `u` declares `replaces` containing `v` (so `u` sits above `v`).
    let mut replaces_out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut replaced_by_in: BTreeMap<String, usize> = BTreeMap::new();
    for id in by_id.keys() {
        replaces_out.insert(id.clone(), BTreeSet::new());
        replaced_by_in.insert(id.clone(), 0);
    }
    for (id, node) in &by_id {
        for target in &node.replaces {
            if target != id
                && by_id.contains_key(target)
                && let Some(edges) = replaces_out.get_mut(id)
                && edges.insert(target.clone())
                && let Some(deg) = replaced_by_in.get_mut(target)
            {
                *deg += 1;
            }
        }
    }

    // Kahn pass to find nodes that belong to (or are blocked by) a `replaces` cycle.
    let mut in_deg = replaced_by_in.clone();
    let mut queue: BTreeSet<String> = in_deg
        .iter()
        .filter(|&(_, &deg)| deg == 0)
        .map(|(id, _)| id.clone())
        .collect();
    let mut acyclic_seen: BTreeSet<String> = BTreeSet::new();
    while let Some(u) = queue.pop_first() {
        acyclic_seen.insert(u.clone());
        if let Some(targets) = replaces_out.get(&u) {
            for v in targets {
                if let Some(deg) = in_deg.get_mut(v) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        queue.insert(v.clone());
                    }
                }
            }
        }
    }

    let cyclic_ids: Vec<String> = by_id
        .keys()
        .filter(|id| !acyclic_seen.contains(*id))
        .cloned()
        .collect();

    let mut conflicted = Vec::new();
    let mut conflict_reason = None;

    if !cyclic_ids.is_empty() {
        diagnostics.push(MountDiagnostic::ReplacesCycle {
            point: point.to_owned(),
            cycle_members: cyclic_ids.clone(),
        });
        conflict_reason = Some(ConflictReason::ReplacesCycle);
        for id in &cyclic_ids {
            if let Some(node) = by_id.remove(id) {
                conflicted.push(node);
            }
            replaces_out.remove(id);
            replaced_by_in.remove(id);
        }
        // Recompute in-degrees among remaining acyclic nodes.
        for deg in replaced_by_in.values_mut() {
            *deg = 0;
        }
        for targets in replaces_out.values_mut() {
            targets.retain(|t| by_id.contains_key(t));
            for t in targets.iter() {
                if let Some(deg) = replaced_by_in.get_mut(t) {
                    *deg += 1;
                }
            }
        }
    }

    // Peel layers from top downward.
    // While we still have not elected a top owner (`is_top_stage && ordered.is_empty()`),
    // any maximal layer with >= 2 unconstrained nodes is a tie conflict and MUST NOT
    // elect a winner alphabetically; those nodes move to `conflicted`, and peeling
    // continues to look for a conflict-free lower layer (e.g. a node replaced by all of them).
    let mut ordered = Vec::new();
    while !by_id.is_empty() {
        let maximal: Vec<String> = replaced_by_in
            .iter()
            .filter(|&(_, &deg)| deg == 0)
            .map(|(id, _)| id.clone())
            .collect();
        if maximal.is_empty() {
            break;
        }

        if is_top_stage && ordered.is_empty() && maximal.len() >= 2 {
            if conflict_reason.is_none() {
                conflict_reason = Some(ConflictReason::UndeclaredSameTierTie);
            }
            for id in maximal {
                if let Some(node) = by_id.remove(&id) {
                    conflicted.push(node);
                }
                replaced_by_in.remove(&id);
                if let Some(targets) = replaces_out.remove(&id) {
                    for t in targets {
                        if let Some(deg) = replaced_by_in.get_mut(&t) {
                            *deg = deg.saturating_sub(1);
                        }
                    }
                }
            }
            continue;
        }

        // Either unique maximal element, or we are below an already-unambiguous owner.
        // Pop all maximal elements in deterministic order and update in-degrees.
        for id in maximal {
            if let Some(node) = by_id.remove(&id) {
                ordered.push(node);
            }
            replaced_by_in.remove(&id);
            if let Some(targets) = replaces_out.remove(&id) {
                for t in targets {
                    if let Some(deg) = replaced_by_in.get_mut(&t) {
                        *deg = deg.saturating_sub(1);
                    }
                }
            }
        }
    }

    BucketOutcome {
        ordered,
        conflicted,
        conflict_reason,
    }
}
