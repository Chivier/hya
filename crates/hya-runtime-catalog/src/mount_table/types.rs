//! Shared leaf types for [`crate::mount_table`].
//!
//! Kept in a dedicated leaf submodule so `exclusive`, `pipeline`, and
//! `effect_guard` never import back from `@root` (`mount_table/mod.rs`),
//! preserving strict sibling module acyclicity.

use std::collections::{BTreeMap, BTreeSet};

pub use hya_domain::domain::bus_mount::{
    EffectCeiling, ExecutionMode, MountPoint, MountTopology, ScopeTier,
};
use hya_domain::domain::effects::EffectClass;

/// Per-mount-point policy overrides from `[bus.mounts."<point>"]` and `$HYA_BUS_POLICY`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MountPolicyOverride {
    /// Highest-precedence administrator environment lock (`$HYA_BUS_POLICY`).
    pub admin_owner: Option<String>,
    /// User-configured active owner for an exclusive stack.
    pub owner: Option<String>,
    /// Explicit numeric priority per provider (higher ranks earlier/above).
    pub priority: BTreeMap<String, i32>,
    /// Explicit provider ordering (front ranks highest/runs first).
    pub order: Vec<String>,
    /// Providers explicitly disabled on this mount point.
    pub disable: BTreeSet<String>,
}

/// A single registered mount candidate before adjudication.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountNode {
    /// Logical mount point (e.g. `hya.tool/read`, `hya.api/workspace-files`, `loop.eval/verify`).
    pub point: String,
    /// Logical provider identity (bundle ID, `builtin`, `plugin:<id>`, `mcp:<id>`).
    pub provider_id: String,
    /// Physical runtime instance identity (0 for static/builtin virtual nodes).
    pub instance_id: u64,
    /// Declared mount topology.
    pub topology: MountTopology,
    /// Execution mode (`Pure` or `Scoped`).
    pub mode: ExecutionMode,
    /// Scope precedence tier.
    pub tier: ScopeTier,
    /// Explicit replacement edges for `ExclusiveStack` (provider IDs this node replaces).
    pub replaces: Vec<String>,
    /// Explicit precedence edges for `OrderedPipeline` (providers this node runs before).
    pub before: Vec<String>,
    /// Explicit precedence edges for `OrderedPipeline` (providers this node runs after).
    pub after: Vec<String>,
    /// Whether this pipeline node mutates/intercepts (triggers `UnlockedPipelineOrder` on ties).
    pub mutable: bool,
    /// Static maximum effect class (for `hya.tool/*` `EffectCeilingGuard` enforcement).
    pub effect_class: Option<EffectClass>,
    /// Whether this mount supports bidirectional streaming conduits.
    pub supports_stream: bool,
    /// Whether this mount lazily activates its runtime on first call.
    pub needs_start: bool,
    /// Optional canonical target name (e.g. canonical tool name or URI scheme).
    pub canonical_name: Option<String>,
    /// Optional schema digest (for contracts and `hya.reducer/<ns>` takeover checks).
    pub contract_digest: Option<[u8; 32]>,
}

impl MountNode {
    /// Construct a minimal mount node with sensible defaults.
    #[must_use]
    pub fn new(
        point: impl Into<String>,
        provider_id: impl Into<String>,
        topology: MountTopology,
        mode: ExecutionMode,
        tier: ScopeTier,
    ) -> Self {
        Self {
            point: point.into(),
            provider_id: provider_id.into(),
            instance_id: 0,
            topology,
            mode,
            tier,
            replaces: Vec::new(),
            before: Vec::new(),
            after: Vec::new(),
            mutable: false,
            effect_class: None,
            supports_stream: false,
            needs_start: false,
            canonical_name: None,
            contract_digest: None,
        }
    }
}

/// Effective runtime state of an exclusive mount point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountStatus {
    /// Active owner elected unambiguously at the top of the stack.
    Active,
    /// Top layer had an unresolved conflict; active owner fell back to a lower layer.
    FallbackOnConflict,
    /// Top layer conflicted and no conflict-free lower layer exists; calls are rejected.
    Conflict,
    /// No enabled providers remain on this mount point.
    Empty,
}

/// Reason an exclusive mount point experienced a conflict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictReason {
    /// Two or more providers at the same effective rank had neither policy order nor `replaces`.
    UndeclaredSameTierTie,
    /// Providers formed a cycle in their `replaces` declarations.
    ReplacesCycle,
}

/// Adjudicated exclusive stack for a mount point.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedExclusiveStack {
    /// Mount point identifier.
    pub point: String,
    /// Effective resolution status.
    pub status: MountStatus,
    /// Top-layer conflicted candidates excluded from execution (sorted for reporting only).
    pub conflicted: Vec<MountNode>,
    /// Active stack from index 0 (Active Owner) downward through shadowed fallbacks.
    pub stack: Vec<MountNode>,
}

impl ResolvedExclusiveStack {
    /// Return the active owner at the top of the stack, if any.
    #[must_use]
    pub fn active(&self) -> Option<&MountNode> {
        self.stack.first()
    }

    /// Return the next fallback provider below `current_cursor` for `bus::invoke_next`.
    #[must_use]
    pub fn next_after(&self, current_cursor: usize) -> Option<&MountNode> {
        self.stack.get(current_cursor.checked_add(1)?)
    }

    /// Look up a provider explicitly by ID within the resolved active stack.
    #[must_use]
    pub fn by_provider(&self, provider_id: &str) -> Option<(usize, &MountNode)> {
        self.stack
            .iter()
            .enumerate()
            .find(|(_, node)| node.provider_id == provider_id)
    }
}

/// Adjudicated ordered processing chain for a pipeline mount point.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedPipeline {
    /// Mount point identifier.
    pub point: String,
    /// Deterministic ordered chain from first-to-run to last-to-run.
    pub chain: Vec<MountNode>,
    /// Nodes excluded from activation due to `before`/`after` dependency cycles.
    pub rejected_cyclic: Vec<MountNode>,
}

impl ResolvedPipeline {
    /// Return true when no nodes are active in this pipeline.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.chain.is_empty()
    }
}

/// Resolved fan-out mount entry containing all active broadcast subscribers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedFanOut {
    /// Mount point identifier.
    pub point: String,
    /// Active providers receiving broadcast notifications.
    pub providers: Vec<MountNode>,
}

/// Adjudicated mount entry for a single mount point.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedMount {
    /// Single active owner with ordered fallback stack.
    Exclusive(ResolvedExclusiveStack),
    /// Deterministic ordered processing pipeline.
    Pipeline(ResolvedPipeline),
    /// Broadcast fan-out set.
    FanOut(ResolvedFanOut),
}

impl ResolvedMount {
    /// Return the mount point string.
    #[must_use]
    pub fn point(&self) -> &str {
        match self {
            Self::Exclusive(e) => &e.point,
            Self::Pipeline(p) => &p.point,
            Self::FanOut(f) => &f.point,
        }
    }

    /// Return the topology of this resolved mount.
    #[must_use]
    pub const fn topology(&self) -> MountTopology {
        match self {
            Self::Exclusive(_) => MountTopology::ExclusiveStack,
            Self::Pipeline(_) => MountTopology::OrderedPipeline,
            Self::FanOut(_) => MountTopology::FanOut,
        }
    }
}

/// Structured diagnostics emitted during mount adjudication and agent view resolution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MountDiagnostic {
    /// Undeclared same-tier conflict or replacement cycle on an exclusive mount point.
    MountConflict {
        point: String,
        tier: ScopeTier,
        candidates: Vec<String>,
        fallback_provider: Option<String>,
        reason: ConflictReason,
    },
    /// Cycle detected in `replaces` declarations for an exclusive mount point.
    ReplacesCycle {
        point: String,
        cycle_members: Vec<String>,
    },
    /// Cycle detected in `before`/`after` declarations for a pipeline mount point.
    PipelineCycle {
        point: String,
        cycle_members: Vec<String>,
    },
    /// Multiple mutable pipeline nodes share a tier with no `before`/`after` or policy order.
    UnlockedPipelineOrder {
        point: String,
        tier: ScopeTier,
        providers: Vec<String>,
    },
    /// A candidate declared a different topology than the mount point's canonical topology.
    TopologyMismatch {
        point: String,
        provider_id: String,
        expected: MountTopology,
        actual: MountTopology,
    },
    /// A shadowed tool node was skipped because its static effect class exceeded the agent's ceiling.
    EffectCeilingSkipped {
        point: String,
        agent_id: String,
        skipped_provider: String,
        provider_effect: EffectClass,
        ceiling: EffectClass,
        resolved_provider: Option<String>,
    },
}

impl MountDiagnostic {
    /// Return true when this diagnostic represents an unresolved conflict or cycle.
    #[must_use]
    pub const fn is_conflict(&self) -> bool {
        matches!(
            self,
            Self::MountConflict { .. }
                | Self::ReplacesCycle { .. }
                | Self::PipelineCycle { .. }
                | Self::UnlockedPipelineOrder { .. }
        )
    }

    /// Return the mount point associated with this diagnostic.
    #[must_use]
    pub fn point(&self) -> &str {
        match self {
            Self::MountConflict { point, .. }
            | Self::ReplacesCycle { point, .. }
            | Self::PipelineCycle { point, .. }
            | Self::UnlockedPipelineOrder { point, .. }
            | Self::TopologyMismatch { point, .. }
            | Self::EffectCeilingSkipped { point, .. } => point,
        }
    }
}

/// Deduplicate candidates by `provider_id`, retaining the highest `ScopeTier`.
pub(crate) fn dedupe_by_provider(
    nodes: Vec<MountNode>,
    disable: Option<&BTreeSet<String>>,
) -> Vec<MountNode> {
    let mut best: BTreeMap<String, MountNode> = BTreeMap::new();
    for node in nodes {
        if disable.is_some_and(|d| d.contains(&node.provider_id)) {
            continue;
        }
        match best.get(&node.provider_id) {
            Some(existing) if existing.tier >= node.tier => {}
            _ => {
                best.insert(node.provider_id.clone(), node);
            }
        }
    }
    best.into_values().collect()
}
