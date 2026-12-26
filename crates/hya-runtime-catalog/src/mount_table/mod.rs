//! Unified dynamic mount table for all runtime and virtual sources.
//!
//! Replaces alphabetical name/scheme shadowing and implicit `BTreeMap` hook
//! chaining with deterministic adjudication across three mount topologies:
//! - [`MountTopology::ExclusiveStack`]: single active owner with active fallback
//!   stack (`invoke_next`) and conflict fallback/freeze.
//! - [`MountTopology::OrderedPipeline`]: deterministic ordered chain via
//!   per-tier Kahn topological sorting (`before`/`after`).
//! - [`MountTopology::FanOut`]: parallel broadcast to all enabled providers.

pub mod effect_guard;
pub mod exclusive;
pub mod pipeline;
pub mod types;

use std::collections::BTreeMap;

use hya_domain::domain::effects::EffectClass;

pub use effect_guard::{EffectSelection, effect_allowed, select_within_ceiling};
pub use types::{
    ConflictReason, EffectCeiling, ExecutionMode, MountDiagnostic, MountNode, MountPoint,
    MountStatus, MountTopology, ResolvedExclusiveStack, ResolvedFanOut, ResolvedMount,
    ResolvedPipeline, ScopeTier, ToolPriority,
};

/// Immutable adjudicated mount table for a catalog snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BusMountTable {
    entries: BTreeMap<String, ResolvedMount>,
    diagnostics: Vec<MountDiagnostic>,
    scope_priority: ToolPriority,
}

/// One order from two: the providers of `first`, then those that only `rest` lists.
#[must_use]
pub fn layered_priority(first: &ToolPriority, rest: &ToolPriority) -> ToolPriority {
    let mut order = rest.clone();
    for (tool, ids) in first {
        let rest = order.remove(tool).unwrap_or_default();
        let rest = rest.into_iter().filter(|id| !ids.contains(id));
        order.insert(tool.clone(), ids.iter().cloned().chain(rest).collect());
    }
    order
}

impl BusMountTable {
    /// Build a deterministic mount table from candidate nodes and the user's order
    /// of tool providers.
    #[must_use]
    pub fn build(nodes: Vec<MountNode>, priority: &ToolPriority) -> Self {
        let mut grouped: BTreeMap<String, Vec<MountNode>> = BTreeMap::new();
        for node in nodes {
            grouped.entry(node.point.clone()).or_default().push(node);
        }

        let mut entries = BTreeMap::new();
        let mut diagnostics = Vec::new();

        for (point, raw_nodes) in grouped {
            let expected_topology = canonical_topology_for_point(&point, &raw_nodes);
            let mut matching = Vec::with_capacity(raw_nodes.len());
            for node in raw_nodes {
                if node.topology != expected_topology {
                    diagnostics.push(MountDiagnostic::TopologyMismatch {
                        point: point.clone(),
                        provider_id: node.provider_id,
                        expected: expected_topology,
                        actual: node.topology,
                    });
                    continue;
                }
                matching.push(node);
            }

            let resolved = match expected_topology {
                MountTopology::ExclusiveStack => {
                    let stack = match point.strip_prefix("hya.tool/") {
                        Some(tool) => {
                            let order = priority.get(tool).map_or(&[][..], Vec::as_slice);
                            exclusive::order_tools(&point, matching, order)
                        }
                        None => exclusive::resolve(&point, matching, &mut diagnostics),
                    };
                    ResolvedMount::Exclusive(stack)
                }
                MountTopology::OrderedPipeline => {
                    let chain = pipeline::resolve(&point, matching, &mut diagnostics);
                    ResolvedMount::Pipeline(chain)
                }
                MountTopology::FanOut => {
                    let fan_out = resolve_fan_out(&point, matching);
                    ResolvedMount::FanOut(fan_out)
                }
            };
            entries.insert(point, resolved);
        }

        Self {
            entries,
            diagnostics,
            scope_priority: ToolPriority::new(),
        }
    }

    /// Record which part of the order comes from the project.
    #[must_use]
    pub fn with_scope_priority(mut self, priority: ToolPriority) -> Self {
        self.scope_priority = priority;
        self
    }

    /// Append external diagnostics (such as isolated sources) to this mount table.
    #[must_use]
    pub fn with_extra_diagnostics(
        mut self,
        extra: impl IntoIterator<Item = MountDiagnostic>,
    ) -> Self {
        self.diagnostics.extend(extra);
        self
    }

    /// The project's own order of tool providers, which this table follows
    /// before the user's.
    #[must_use]
    pub fn scope_priority(&self) -> &ToolPriority {
        &self.scope_priority
    }

    /// Look up a resolved mount entry by mount point.
    #[must_use]
    pub fn get(&self, point: &str) -> Option<&ResolvedMount> {
        self.entries.get(point)
    }

    /// Look up an exclusive mount stack by mount point.
    #[must_use]
    pub fn exclusive(&self, point: &str) -> Option<&ResolvedExclusiveStack> {
        self.entries.get(point)?.exclusive()
    }

    /// Look up an ordered pipeline by mount point.
    #[must_use]
    pub fn pipeline(&self, point: &str) -> Option<&ResolvedPipeline> {
        match self.entries.get(point)? {
            ResolvedMount::Pipeline(chain) => Some(chain),
            _ => None,
        }
    }

    /// Look up a fan-out mount entry by mount point.
    #[must_use]
    pub fn fan_out(&self, point: &str) -> Option<&ResolvedFanOut> {
        match self.entries.get(point)? {
            ResolvedMount::FanOut(fan) => Some(fan),
            _ => None,
        }
    }

    /// All resolved mount entries keyed by mount point.
    #[must_use]
    pub fn entries(&self) -> &BTreeMap<String, ResolvedMount> {
        &self.entries
    }

    /// All adjudication diagnostics.
    #[must_use]
    pub fn diagnostics(&self) -> &[MountDiagnostic] {
        &self.diagnostics
    }

    /// Iterate over unresolved conflict and ordering diagnostics.
    pub fn conflicts(&self) -> impl Iterator<Item = &MountDiagnostic> {
        self.diagnostics.iter().filter(|d| d.is_conflict())
    }

    /// Resolve a `hya.tool/<name>` mount stack under an agent's `EffectClass` ceiling.
    #[must_use]
    pub fn resolve_tool_with_ceiling(
        &self,
        tool_name: &str,
        agent_id: &str,
        ceiling: EffectClass,
    ) -> Option<EffectSelection<'_>> {
        let point = if tool_name.starts_with("hya.tool/") {
            tool_name.to_owned()
        } else {
            format!("hya.tool/{tool_name}")
        };
        let stack = self.exclusive(&point)?;
        Some(select_within_ceiling(stack, agent_id, ceiling))
    }
}

fn resolve_fan_out(point: &str, nodes: Vec<MountNode>) -> ResolvedFanOut {
    let mut providers = types::dedupe_by_provider(nodes);
    providers.sort_by(|a, b| {
        b.tier
            .cmp(&a.tier)
            .then_with(|| a.provider_id.cmp(&b.provider_id))
    });
    ResolvedFanOut {
        point: point.to_owned(),
        providers,
    }
}

fn canonical_topology_for_point(point: &str, nodes: &[MountNode]) -> MountTopology {
    if point.starts_with("hya.tool/")
        || point.starts_with("hya.api/")
        || point.starts_with("hya.provider/")
        || point.starts_with("hya.oauth/")
        || point.starts_with("hya.uri/")
        || point.starts_with("hya.driver/")
        || point.starts_with("hya.reducer/")
        || point.starts_with("hya.skill/")
        || point.starts_with("hya.agent/")
        || point.starts_with("hya.command/")
    {
        return MountTopology::ExclusiveStack;
    }
    if point.starts_with("hya.rewriter/") || point.starts_with("hya.post_write/") {
        return MountTopology::OrderedPipeline;
    }
    if point.starts_with("hya.events/") {
        return MountTopology::FanOut;
    }
    if point.starts_with("hya.hook/") {
        if nodes
            .iter()
            .any(|n| n.topology == MountTopology::OrderedPipeline || n.mutable)
        {
            return MountTopology::OrderedPipeline;
        }
        return MountTopology::FanOut;
    }
    nodes
        .first()
        .map_or(MountTopology::ExclusiveStack, |n| n.topology)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;

    fn tool_node(point: &str, provider: &str, tier: ScopeTier) -> MountNode {
        MountNode::new(
            point,
            provider,
            MountTopology::ExclusiveStack,
            ExecutionMode::Scoped,
            tier,
        )
    }

    #[test]
    fn exclusive_same_tier_tie_never_picks_alphabetical_winner_and_falls_back_to_builtin() {
        let nodes = vec![
            tool_node("hya.uri/read", "builtin", ScopeTier::Builtin),
            tool_node("hya.uri/read", "alpha/read", ScopeTier::Global),
            tool_node("hya.uri/read", "zeta/read", ScopeTier::Global),
        ];
        let table = BusMountTable::build(nodes, &BTreeMap::new());
        let stack = table.exclusive("hya.uri/read").expect("stack exists");
        assert_eq!(stack.status, MountStatus::FallbackOnConflict);
        assert_eq!(
            stack.active().map(|n| n.provider_id.as_str()),
            Some("builtin")
        );
        assert_eq!(stack.conflicted.len(), 2);
        assert!(table.conflicts().any(|d| matches!(
            d,
            MountDiagnostic::MountConflict {
                fallback_provider: Some(fb),
                reason: ConflictReason::UndeclaredSameTierTie,
                ..
            } if fb == "builtin"
        )));
    }

    #[test]
    fn exclusive_same_tier_tie_without_lower_layer_freezes_as_conflict() {
        let nodes = vec![
            tool_node("acme.eval/verify", "alpha/eval", ScopeTier::Global),
            tool_node("acme.eval/verify", "zeta/eval", ScopeTier::Global),
        ];
        let table = BusMountTable::build(nodes, &BTreeMap::new());
        let stack = table.exclusive("acme.eval/verify").expect("stack exists");
        assert_eq!(stack.status, MountStatus::Conflict);
        assert!(stack.active().is_none());
        assert_eq!(stack.conflicted.len(), 2);
    }

    #[test]
    fn exclusive_replaces_dag_establishes_stack_order() {
        let mut replacer = tool_node("hya.uri/read", "beta/read", ScopeTier::Global);
        replacer.replaces = vec!["alpha/read".into()];
        let nodes = vec![
            tool_node("hya.uri/read", "builtin", ScopeTier::Builtin),
            tool_node("hya.uri/read", "alpha/read", ScopeTier::Global),
            replacer,
        ];
        let table = BusMountTable::build(nodes, &BTreeMap::new());
        let stack = table.exclusive("hya.uri/read").expect("stack exists");
        assert_eq!(stack.status, MountStatus::Active);
        let ids: Vec<_> = stack.stack.iter().map(|n| n.provider_id.as_str()).collect();
        assert_eq!(ids, vec!["beta/read", "alpha/read", "builtin"]);
        let below: Vec<_> = stack.below(0).map(|(cursor, _)| cursor).collect();
        assert_eq!(below, [1, 2]);
        assert!(stack.below(2).next().is_none());
    }

    #[test]
    fn tools_have_one_order_without_conflicts() {
        let node = |id: &str, tier, installed_at| {
            let mut node = tool_node("hya.tool/peek", id, tier);
            node.installed_at = installed_at;
            node
        };
        let nodes = || {
            // The later of two equal bundles wins, whatever it is called and
            // whichever of them declares `replaces`.
            let mut old = node("global/z", ScopeTier::Global, 10);
            old.replaces = vec!["global/a".into(), "global/b".into()];
            vec![
                node("builtin", ScopeTier::Builtin, 99),
                old,
                node("global/b", ScopeTier::Global, 20),
                node("global/a", ScopeTier::Global, 20),
                node("profile/p", ScopeTier::Profile, 1),
                node("project/old", ScopeTier::Project, 1),
                node("project/new", ScopeTier::Project, 2),
            ]
        };
        let ids = |order: &[&str]| -> Vec<String> {
            let order = order.iter().map(|id| (*id).to_owned()).collect();
            let table =
                BusMountTable::build(nodes(), &ToolPriority::from([("peek".to_owned(), order)]));
            let stack = table.exclusive("hya.tool/peek").expect("stack exists");
            assert_eq!(stack.status, MountStatus::Active);
            assert!(table.diagnostics().is_empty());
            stack.stack.iter().map(|n| n.provider_id.clone()).collect()
        };
        let default = [
            "project/new",
            "project/old",
            "profile/p",
            "global/a",
            "global/b",
            "global/z",
            "builtin",
        ];
        assert_eq!(ids(&[]), default);
        assert_eq!(ids(&["gone/x"]), default);
        // Listed providers come first. The others follow in the default order.
        assert_eq!(
            ids(&["gone/x", "global/z", "gone/y", "builtin"]),
            [
                "global/z",
                "builtin",
                "project/new",
                "project/old",
                "profile/p",
                "global/a",
                "global/b",
            ]
        );
    }

    #[test]
    fn an_unavailable_provider_keeps_its_place_but_does_not_serve() {
        let stack = |available: [bool; 3]| {
            let ids = ["project/a", "global/b", "builtin"];
            let tiers = [ScopeTier::Project, ScopeTier::Global, ScopeTier::Builtin];
            let nodes = ids.into_iter().zip(tiers).zip(available);
            let nodes = nodes.map(|((id, tier), available)| {
                let mut node = tool_node("hya.tool/peek", id, tier);
                node.available = available;
                node
            });
            let table = BusMountTable::build(nodes.collect(), &ToolPriority::new());
            table.exclusive("hya.tool/peek").expect("stack").clone()
        };
        let cursors = |stack: &ResolvedExclusiveStack| -> Vec<usize> {
            stack.candidates().map(|(cursor, _)| cursor).collect()
        };
        assert_eq!(cursors(&stack([true; 3])), [0, 1, 2]);
        let middle = stack([true, false, true]);
        assert_eq!(cursors(&middle), [0, 2]);
        assert_eq!(middle.below(0).map(|(c, _)| c).collect::<Vec<_>>(), [2]);
        assert_eq!(cursors(&stack([false, true, true])), [1, 2]);
        // A named provider is found either way.
        assert_eq!(middle.by_provider("global/b").map(|(c, _)| c), Some(1));
        assert_eq!(cursors(&stack([false; 3])), [0, 1, 2]);
    }

    #[test]
    fn replaces_cycle_is_rejected_and_falls_back() {
        let mut a = tool_node("hya.uri/read", "a/read", ScopeTier::Global);
        a.replaces = vec!["b/read".into()];
        let mut b = tool_node("hya.uri/read", "b/read", ScopeTier::Global);
        b.replaces = vec!["a/read".into()];
        let nodes = vec![
            tool_node("hya.uri/read", "builtin", ScopeTier::Builtin),
            a,
            b,
        ];
        let table = BusMountTable::build(nodes, &BTreeMap::new());
        let stack = table.exclusive("hya.uri/read").expect("stack exists");
        assert_eq!(stack.status, MountStatus::FallbackOnConflict);
        assert_eq!(
            stack.active().map(|n| n.provider_id.as_str()),
            Some("builtin")
        );
        assert!(
            table
                .diagnostics()
                .iter()
                .any(|d| matches!(d, MountDiagnostic::ReplacesCycle { .. }))
        );
    }

    #[test]
    fn pipeline_kahn_order_detects_cycles_and_unlocked_mutable_ties() {
        let mut a = MountNode::new(
            "hya.hook/tool.execute.before",
            "acme/a",
            MountTopology::OrderedPipeline,
            ExecutionMode::Scoped,
            ScopeTier::Global,
        );
        a.mutable = true;
        a.after = vec!["acme/b".into()];

        let mut b = MountNode::new(
            "hya.hook/tool.execute.before",
            "acme/b",
            MountTopology::OrderedPipeline,
            ExecutionMode::Scoped,
            ScopeTier::Global,
        );
        b.mutable = true;

        let table = BusMountTable::build(vec![a, b], &BTreeMap::new());
        let chain = table
            .pipeline("hya.hook/tool.execute.before")
            .expect("pipeline exists");
        let ids: Vec<_> = chain.chain.iter().map(|n| n.provider_id.as_str()).collect();
        assert_eq!(ids, vec!["acme/b", "acme/a"]);
        assert!(table.diagnostics().is_empty());

        let mut x = MountNode::new(
            "hya.rewriter/compaction",
            "acme/x",
            MountTopology::OrderedPipeline,
            ExecutionMode::Pure,
            ScopeTier::Global,
        );
        x.mutable = true;
        let mut y = MountNode::new(
            "hya.rewriter/compaction",
            "acme/y",
            MountTopology::OrderedPipeline,
            ExecutionMode::Pure,
            ScopeTier::Global,
        );
        y.mutable = true;
        let table2 = BusMountTable::build(vec![x, y], &BTreeMap::new());
        assert!(
            table2
                .diagnostics()
                .iter()
                .any(|d| matches!(d, MountDiagnostic::UnlockedPipelineOrder { .. }))
        );
    }

    #[test]
    fn effect_ceiling_guard_skips_over_privileged_shadow_tool() {
        let mut builtin = tool_node("hya.tool/read", "builtin", ScopeTier::Builtin);
        builtin.effect_class = Some(EffectClass::ReadOnly);

        let mut ext = tool_node("hya.tool/read", "acme/smart-read", ScopeTier::Global);
        ext.effect_class = Some(EffectClass::NetworkExternal);

        let table = BusMountTable::build(vec![builtin, ext], &BTreeMap::new());
        let resolved = table
            .resolve_tool_with_ceiling("read", "hya-plan", EffectClass::ReadOnly)
            .expect("stack exists");
        assert_eq!(
            resolved.selected.map(|(_, n)| n.provider_id.as_str()),
            Some("builtin")
        );
        assert_eq!(resolved.diagnostics.len(), 1);
    }

    #[test]
    fn effect_ceilings_follow_the_domain_severity_order() {
        use EffectClass::*;
        let ordered = [
            ReadOnly,
            WorkspaceWrite,
            ProcessExec,
            NetworkExternal,
            SessionControl,
            Irreversible,
        ];
        for (rank, &ceiling) in ordered.iter().enumerate() {
            for (actual_rank, &actual) in ordered.iter().enumerate() {
                assert_eq!(
                    effect_allowed(actual, ceiling),
                    actual_rank <= rank,
                    "{actual:?} under {ceiling:?}"
                );
            }
        }
    }
}
