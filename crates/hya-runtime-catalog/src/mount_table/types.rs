//! Shared leaf types for [`crate::mount_table`].
//!
//! Kept in a dedicated leaf submodule so `exclusive`, `pipeline`, and
//! `effect_guard` never import back from `@root` (`mount_table/mod.rs`),
//! preserving strict sibling module acyclicity.

use std::collections::BTreeMap;

pub use hya_domain::domain::bus_mount::{
    EffectCeiling, ExecutionMode, MountPoint, MountTopology, ScopeTier,
};
use hya_domain::domain::effects::EffectClass;

/// An order of the providers of each tool name, highest first. As the user's
/// order (`tool-priority.toml`), it ranks above the default one. Providers
/// that it does not list follow.
pub type ToolPriority = BTreeMap<String, Vec<String>>;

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
    /// When the provider was first installed, in milliseconds. It orders `hya.tool/*`.
    pub installed_at: i64,
    /// Whether the provider can be called. One that cannot keeps its place in
    /// the stack of a tool, but the next one serves.
    pub available: bool,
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
            installed_at: 0,
            available: true,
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
    /// Two or more providers at the same effective rank did not declare `replaces`.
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
    /// The layers that may serve a call, highest first: those of available
    /// providers, or every layer if no provider is available.
    pub fn candidates(&self) -> impl Iterator<Item = (usize, &MountNode)> {
        let any = self.stack.iter().any(|node| node.available);
        let layers = self.stack.iter().enumerate();
        layers.filter(move |(_, node)| node.available || !any)
    }

    /// Return the layer that serves the mount point, if any.
    #[must_use]
    pub fn active(&self) -> Option<&MountNode> {
        self.candidates().next().map(|(_, node)| node)
    }

    /// The layers below `current_cursor` that `bus::invoke_next` may reach.
    pub fn below(&self, current_cursor: usize) -> impl Iterator<Item = (usize, &MountNode)> {
        let layers = self.stack.iter().enumerate();
        layers.filter(move |(cursor, node)| *cursor > current_cursor && node.available)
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

    /// Return the stack of an exclusive mount.
    #[must_use]
    pub const fn exclusive(&self) -> Option<&ResolvedExclusiveStack> {
        match self {
            Self::Exclusive(stack) => Some(stack),
            _ => None,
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
    /// Multiple mutable pipeline nodes share a tier with no `before`/`after`.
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
    /// A bundle or plugin source failed runtime validation or conflict checks and was isolated as a whole.
    SourceIsolated {
        provider_id: String,
        point: String,
        reason: String,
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
            | Self::EffectCeilingSkipped { point, .. }
            | Self::SourceIsolated { point, .. } => point,
        }
    }
}

/// Deduplicate candidates by `provider_id`, retaining the highest `ScopeTier`.
pub(crate) fn dedupe_by_provider(nodes: Vec<MountNode>) -> Vec<MountNode> {
    let mut best: BTreeMap<String, MountNode> = BTreeMap::new();
    for node in nodes {
        match best.get(&node.provider_id) {
            Some(existing) if existing.tier >= node.tier => {}
            _ => {
                best.insert(node.provider_id.clone(), node);
            }
        }
    }
    best.into_values().collect()
}
