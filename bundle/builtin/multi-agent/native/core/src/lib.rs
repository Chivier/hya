//! Native ABI v3 multi-agent tools, resident supervisor, and team projection.

mod native;
mod runtime_rpc;
/// Domain types used by the bundle supervisor.
pub mod runtime_types;
mod tool_context;

pub use native::MultiAgent;

/// Native HTTP/gRPC `BundleApi` handler (`/members`, `/archive`, `/steer`).
pub mod api;
/// Actor claim leases (`bundle_claim`) and team checkpoints (`bundle_state`).
pub mod claims;
/// String contracts with other bundles.
pub mod contract;
/// Reducer folding team facts and observed mail into [`model::TeamState`].
pub mod fold;
/// Host depth tiers and team execution budgets.
pub mod governor;
/// Subagent handle naming (`<prefix>-<operator>`) and reservation tracking.
pub mod handle_naming;
/// Model-backed and deterministic degraded terminal handoff generation.
pub mod handoff;
/// The supervisor's hook points.
pub mod hooks;
/// `report`, `archive`, and `wait` over the supervisor.
pub mod lifecycle;
/// Durable payloads and folded team state owned by this bundle.
pub mod model;
/// The supervisor service and shared team reads.
pub mod service;
/// Member spawning and the `task` tool.
pub mod spawn;
/// Spawn target authorization and model/category/effort precedence.
pub mod spawn_policy;
/// Batched durable writes of the supervisor.
pub mod store;
/// Mail-woken team supervisor over the public ABI.
pub mod supervisor;
/// Model tools: `list_agents`, `task`, `search_agent`, and `archive`.
pub mod tools;
/// `wait` parsing and rendering; the `archive` receipt.
pub mod wait;

pub use api::SupervisorApiHandler;
pub use claims::{
    FencedActorLease, MULTI_AGENT_BUNDLE_ID, TeamCheckpoint, acquire_actor_claim,
    lease_root_session, lease_to_actor_claim, list_active_actor_claims, live_member_claim_count,
    load_team_checkpoint, read_actor_claim, recover_stale_actor_claims, release_actor_claim,
    renew_actor_claim, save_team_checkpoint,
};
pub use governor::{MAX_SUBAGENT_DEPTH, SubagentLimits};
pub use handle_naming::{
    HANDLE_SEED_ENV, HandleNamer, HandleReservation, HandleRng, PAIR_NAME_ATTEMPTS,
    SINGLE_NAME_ATTEMPTS, SplitMix64, mint_leaf, operator_names,
};
pub use handoff::{
    DEFAULT_HANDOFF_MAX_TOKENS, STATE_HANDOFF_TEMPLATE, TerminalHandoff, TerminalHandoffOptions,
    build_handoff_messages, degraded_handoff_doc, degraded_terminal_handoff,
    generate_terminal_handoff,
};
pub use hooks::MultiAgentHooks;
pub use lifecycle::{ArchiveTool, ReportTool, WaitTool};
pub use service::{ArchivedAgentRow, MULTI_AGENT_SERVICE_ID, MembersSnapshot, SupervisorService};
pub use spawn::TaskTool;
pub use supervisor::{Supervisor, USER_STEER_PREFIX};
pub use tools::{ListAgentsTool, SearchAgentTool};

#[cfg(test)]
mod channel_gap_tests;
#[cfg(test)]
mod sidecar_tests;
#[cfg(test)]
mod supervisor_gap_tests;
#[cfg(test)]
mod supervisor_tests;
#[cfg(test)]
mod testkit;
#[cfg(test)]
mod tests;
