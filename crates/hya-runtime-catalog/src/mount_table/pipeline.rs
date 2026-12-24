//! Deterministic `OrderedPipeline` adjudication via a per-tier Kahn topological sort.

use std::collections::{BTreeMap, BTreeSet};

use super::types::{MountDiagnostic, MountNode, ResolvedPipeline, ScopeTier, dedupe_by_provider};

pub(super) fn resolve(
    point: &str,
    nodes: Vec<MountNode>,
    diagnostics: &mut Vec<MountDiagnostic>,
) -> ResolvedPipeline {
    let mut buckets: BTreeMap<ScopeTier, Vec<MountNode>> = BTreeMap::new();
    for node in dedupe_by_provider(nodes) {
        buckets.entry(node.tier).or_default().push(node);
    }
    let (mut chain, mut rejected_cyclic) = (Vec::new(), Vec::new());
    for (tier, bucket) in buckets.into_iter().rev() {
        let (ordered, cyclic) = kahn_sort_bucket(point, tier, bucket, diagnostics);
        chain.extend(ordered);
        rejected_cyclic.extend(cyclic);
    }
    ResolvedPipeline {
        point: point.to_owned(),
        chain,
        rejected_cyclic,
    }
}

fn kahn_sort_bucket(
    point: &str,
    tier: ScopeTier,
    bucket: Vec<MountNode>,
    diagnostics: &mut Vec<MountDiagnostic>,
) -> (Vec<MountNode>, Vec<MountNode>) {
    if bucket.len() <= 1 {
        return (bucket, Vec::new());
    }

    let mut by_id: BTreeMap<String, MountNode> = bucket
        .into_iter()
        .map(|n| (n.provider_id.clone(), n))
        .collect();

    // Edge `u -> v` means `u` must execute before `v`.
    let mut out_edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut in_deg: BTreeMap<String, usize> = BTreeMap::new();
    for id in by_id.keys() {
        out_edges.insert(id.clone(), BTreeSet::new());
        in_deg.insert(id.clone(), 0);
    }

    for (id, node) in &by_id {
        for target in &node.before {
            if target != id
                && by_id.contains_key(target)
                && let Some(edges) = out_edges.get_mut(id)
                && edges.insert(target.clone())
                && let Some(deg) = in_deg.get_mut(target)
            {
                *deg += 1;
            }
        }
        for predecessor in &node.after {
            if predecessor != id
                && by_id.contains_key(predecessor)
                && let Some(edges) = out_edges.get_mut(predecessor)
                && edges.insert(id.clone())
                && let Some(deg) = in_deg.get_mut(id)
            {
                *deg += 1;
            }
        }
    }

    let mut ready: BTreeSet<String> = in_deg
        .iter()
        .filter(|&(_, &deg)| deg == 0)
        .map(|(id, _)| id.clone())
        .collect();

    let mut ordered = Vec::with_capacity(by_id.len());
    let mut unlocked_mutable: BTreeSet<String> = BTreeSet::new();

    while let Some(id) = ready.pop_first() {
        // If another mutable node was simultaneously ready without a causal edge, record diagnostic.
        if by_id.get(&id).is_some_and(|n| n.mutable) {
            let ready_mutable: Vec<&String> = ready
                .iter()
                .filter(|other| by_id.get(*other).is_some_and(|n| n.mutable))
                .collect();
            if !ready_mutable.is_empty() {
                unlocked_mutable.insert(id.clone());
                for other in ready_mutable {
                    unlocked_mutable.insert(other.clone());
                }
            }
        }

        if let Some(node) = by_id.remove(&id) {
            ordered.push(node);
        }
        if let Some(targets) = out_edges.remove(&id) {
            for target in targets {
                if let Some(deg) = in_deg.get_mut(&target) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        ready.insert(target);
                    }
                }
            }
        }
    }

    if unlocked_mutable.len() >= 2 {
        diagnostics.push(MountDiagnostic::UnlockedPipelineOrder {
            point: point.to_owned(),
            tier,
            providers: unlocked_mutable.into_iter().collect(),
        });
    }

    let mut rejected = Vec::new();
    if !by_id.is_empty() {
        let cycle_members: Vec<String> = by_id.keys().cloned().collect();
        diagnostics.push(MountDiagnostic::PipelineCycle {
            point: point.to_owned(),
            cycle_members,
        });
        rejected.extend(by_id.into_values());
    }

    (ordered, rejected)
}
