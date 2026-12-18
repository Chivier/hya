//! Core domain types, traits, budget validation, and transcript rendering for `hya/loop`.

use std::time::Duration;

use async_trait::async_trait;
pub use hya_bundle_iteration_driver::{
    DEFAULT_MAX_WALL_CLOCK_SECS, GateOutcome, IterationExecutor, IterationGate, SafetyCaps,
    render_transcript, skill_prompt_body, wrap_up_directive,
};
use hya_bus::CallError;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::predicate::LoopPredicate;

/// Canonical bundle identity of the built-in loop bundle.
pub const LOOP_BUNDLE_ID: &str = "hya/loop";

/// Stable name of the exported `hya.native.v3.bundle.Driver`.
pub const LOOP_DRIVER_ID: &str = "loop";

/// Stable name of the exported `hya.native.v3.bundle.Service`.
pub const LOOP_SERVICE_ID: &str = "loop";

/// Hook points `hya/loop` declares, as local names; other bundles implement
/// them as `hya/loop:<name>`.
pub const LOOP_HOOK_POINTS: [&str; 3] = [
    hya_bundle_loop_contract::VERIFIER.operation,
    hya_bundle_loop_contract::PLANNER.operation,
    hya_bundle_loop_contract::SHOULD_STOP.operation,
];

/// `hya/loop:verifier`: `{target, transcript}` → [`VerdictWire`].
pub const VERIFIER_HOOK: &str = "hya/loop:verifier";

/// `hya/loop:planner`: [`PlanHookInput`] → [`PlannerWire`].
pub const PLANNER_HOOK: &str = "hya/loop:planner";

/// `hya/loop:should_stop`: `{target, transcript}` → `{stop, reason}`; `null`
/// or `stop: false` lets the loop continue.
pub const SHOULD_STOP_HOOK: &str = "hya/loop:should_stop";

/// JSON shape of a verifier verdict on the `hya/loop` hook points.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerdictWire {
    /// Score 0–100.
    pub score: u8,
    /// Whether the target is satisfied.
    pub satisfied: bool,
    /// `missing`, `claim_only`, `supported`, or `verified`.
    pub evidence_quality: String,
    /// Gaps that block satisfaction.
    #[serde(default)]
    pub critical_gaps: Vec<String>,
    /// One-line summary of the iteration.
    #[serde(default)]
    pub iteration_summary: String,
    /// Reason for the verdict.
    #[serde(default)]
    pub reason: String,
}

/// Input of `hya/loop:planner`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PlanHookInput {
    /// Loop target.
    pub target: String,
    /// Verifier iteration summaries in iteration order, the latest last.
    pub history: Vec<String>,
    /// Last verifier verdict.
    pub last: VerdictWire,
    /// Planner notes carried across iterations.
    pub planner_notes: String,
}

/// Reply of `hya/loop:planner`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct PlannerWire {
    /// Next directive for the worker.
    pub directive: String,
    /// Continuity brief.
    #[serde(default)]
    pub continuity_brief: String,
    /// Updated planner notes.
    #[serde(default)]
    pub planner_notes: String,
    /// Whether the planner changed strategy.
    #[serde(default)]
    pub strategy_change: bool,
    /// Note describing the change.
    #[serde(default)]
    pub change_note: String,
}

/// Reply of `hya/loop:should_stop`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ShouldStopWire {
    /// Whether to stop the loop now.
    pub stop: bool,
    /// Reason recorded with the stop.
    #[serde(default)]
    pub reason: String,
}

/// Hard upper bound on iterations enforced before any worker runs.
pub const HARD_MAX_ITERATIONS: u32 = 100;

/// Default iteration budget for loop runs.
pub const DEFAULT_LOOP_BUDGET: u32 = 10;

/// How strongly the evidence the verifier saw supports the loop target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EvidenceQuality {
    /// No relevant evidence.
    Missing,
    /// Claims without support.
    ClaimOnly,
    /// Partial supporting evidence.
    Supported,
    /// Fully verified against the target.
    Verified,
}

impl EvidenceQuality {
    /// Map a wire string onto [`EvidenceQuality`].
    #[must_use]
    pub fn from_wire(value: Option<&str>) -> Self {
        match value {
            Some("verified") => Self::Verified,
            Some("supported") => Self::Supported,
            Some("claim_only") => Self::ClaimOnly,
            _ => Self::Missing,
        }
    }

    /// Return the canonical snake-case wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::ClaimOnly => "claim_only",
            Self::Supported => "supported",
            Self::Verified => "verified",
        }
    }
}

/// Result of one verifier pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifierVerdict {
    /// Score 0–100 used with [`LoopConfig::satisfaction_threshold`].
    pub score: u8,
    /// Whether the verifier considers the target satisfied.
    pub satisfied: bool,
    /// Evidence quality band.
    pub evidence_quality: EvidenceQuality,
    /// Remaining gaps the planner should address.
    pub critical_gaps: Vec<String>,
    /// Short summary of this iteration's work.
    pub iteration_summary: String,
    /// Free-form reason string.
    pub reason: String,
}

impl VerifierVerdict {
    /// Convert from the hook-point JSON shape.
    #[must_use]
    pub fn from_wire(native: VerdictWire) -> Self {
        Self {
            score: native.score,
            satisfied: native.satisfied,
            evidence_quality: EvidenceQuality::from_wire(Some(native.evidence_quality.as_str())),
            critical_gaps: native.critical_gaps,
            iteration_summary: native.iteration_summary,
            reason: native.reason,
        }
    }

    /// Convert into the hook-point JSON shape.
    #[must_use]
    pub fn to_wire(&self) -> VerdictWire {
        VerdictWire {
            score: self.score,
            satisfied: self.satisfied,
            evidence_quality: self.evidence_quality.as_str().to_string(),
            critical_gaps: self.critical_gaps.clone(),
            iteration_summary: self.iteration_summary.clone(),
            reason: self.reason.clone(),
        }
    }
}

/// Independent loop grader (not the worker agent).
///
/// **Contract:** Grade `target`. `transcript` is the worker's report of the
/// latest round: a claim, not evidence. A grader may inspect the workspace to
/// check it. Do not mutate the session or the workspace.
#[async_trait]
pub trait LoopVerifier: Send + Sync {
    /// Produce a structured verdict for the current transcript.
    ///
    /// # Errors
    /// Propagates host/runtime failures or cancellation.
    async fn grade(
        &self,
        target: &str,
        transcript: &str,
        cancel: &CancellationToken,
    ) -> Result<VerifierVerdict, CallError>;
}

/// Planner output for the next worker directive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannerOutput {
    /// Next directive for the worker turn.
    pub directive: String,
    /// Continuity notes for the worker.
    pub continuity_brief: String,
    /// Notes retained across iterations.
    pub planner_notes: String,
    /// Whether strategy changed this step.
    pub strategy_change: bool,
    /// Explanation of strategy change.
    pub change_note: String,
}

/// Produces the next worker directive from history and the last verdict.
///
/// **Contract:** Pure planning relative to inputs; the loop gate owns stop
/// decisions via the deterministic predicate, `loop.should_stop` consult,
/// verifier, and [`LoopConfig`].
#[async_trait]
pub trait LoopPlanner: Send + Sync {
    /// Plan the next directive.
    ///
    /// # Errors
    /// Propagates host/runtime failures or cancellation.
    async fn plan_next(
        &self,
        target: &str,
        history: &[String],
        last: &VerifierVerdict,
        planner_notes: &str,
        cancel: &CancellationToken,
    ) -> Result<PlannerOutput, CallError>;
}

/// Consulted after each iteration (after any deterministic predicate, before
/// the verifier) to allow hooks/plugins to force a legitimate stop.
#[async_trait]
pub trait LoopShouldStopHook: Send + Sync {
    /// Return `Some(reason)` to stop the loop cleanly, or `None` to continue to
    /// the verifier.
    async fn should_stop(&self, target: &str, transcript: &str) -> Option<String>;
}

/// Tunables for loop satisfaction and no-progress detection.
#[derive(Clone, Debug)]
pub struct LoopConfig {
    /// Maximum iterations (bounded by [`HARD_MAX_ITERATIONS`] in preflight).
    pub budget: u32,
    /// Maximum wall-clock duration for the entire loop run.
    pub max_wall_clock: Duration,
    /// Stop when verifier marks satisfied above threshold.
    pub stop_when_satisfied: bool,
    /// Minimum score treated as satisfied when `stop_when_satisfied`.
    pub satisfaction_threshold: u8,
    /// Consecutive no-progress iterations before giving up.
    pub max_no_progress: u32,
    /// Deterministic exit predicate. When present it outranks the
    /// verifier's satisfied verdict: the predicate alone decides stop-vs-
    /// continue, and the verifier only feeds the planner.
    pub predicate: Option<LoopPredicate>,
}

impl Default for LoopConfig {
    fn default() -> Self {
        Self {
            budget: DEFAULT_LOOP_BUDGET,
            max_wall_clock: Duration::from_secs(DEFAULT_MAX_WALL_CLOCK_SECS),
            stop_when_satisfied: true,
            satisfaction_threshold: 90,
            max_no_progress: 3,
            predicate: None,
        }
    }
}

/// Clamp a requested loop budget into the range [`validate_budget`] enforces
/// (`1..=HARD_MAX_ITERATIONS`).
#[must_use]
pub fn clamp_budget(requested: u32) -> u32 {
    requested.clamp(1, HARD_MAX_ITERATIONS)
}

/// Reject an unservable loop before any worker runs: budget must be within
/// `1..=HARD_MAX_ITERATIONS`.
///
/// # Errors
/// Returns [`CallError`] if `config.budget` is `0` or exceeds
/// [`HARD_MAX_ITERATIONS`].
pub fn validate_budget(config: &LoopConfig) -> Result<(), CallError> {
    if config.budget == 0 || config.budget > HARD_MAX_ITERATIONS {
        return Err(hya_bundle_native_v3::error(
            hya_bus::status::STATUS_INVALID_ARGUMENT,
            format!(
                "loop budget must be 1..={HARD_MAX_ITERATIONS}, got {}",
                config.budget
            ),
        ));
    }
    Ok(())
}
