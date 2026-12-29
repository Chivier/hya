//! The verifier agent, the model-backed planner, their hook-backed wrappers,
//! and the `loop.should_stop` consult, built on the host's ABI v3 reverse RPCs.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use hya_bundle_native_v3::session::{complete_prompt, invoke_hook, turn_text};
use hya_bus::conversion::model;
use hya_bus::dispatch::host::turn_runner;
use hya_bus::wire::{FinishReason, UsagePurpose, host as h};
use hya_bus::{CallContext, CallError, ModelRef, Packet, SessionId};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::types::{
    EvidenceQuality, LoopPlanner, LoopShouldStopHook, LoopVerifier, PlannerOutput, VerdictWire,
    VerifierVerdict,
};

/// The bundle's verifier agent (`agents/hya-loop-verifier.md`).
pub const VERIFIER_AGENT: &str = "hya-loop-verifier";

/// Grading rubric given to the verifier agent when the bundle's
/// `loop-verifier-prompt` skill cannot be read.
pub const DEFAULT_LOOP_VERIFIER_RUBRIC: &str = "The worker's report is a claim, not evidence.      `satisfied=true` requires evidence you checked yourself for every criterion of the target;      an uncertain or partial result is not satisfied.";

/// Prefix of the reason recorded when the verifier agent could not run.
pub const VERIFIER_FAILED_REASON: &str = "the verifier agent could not run";

/// Reason recorded when the verifier agent ends without a parseable verdict.
pub const VERIFIER_NO_VERDICT_REASON: &str = "the verifier agent returned no parseable verdict";

/// Default system prompt for [`ModelLoopPlanner`].
pub const DEFAULT_LOOP_PLANNER_SYSTEM: &str =
    "You are an independent loop planner. No tools. Plan only from the inputs you are given.";

/// Neutral directive used when the planner's reply is unusable: the loop keeps
/// making progress instead of aborting or repeating a broken plan.
const NEUTRAL_LOOP_DIRECTIVE: &str = "Continue working toward the target. Re-check what the \
     verifier flagged as missing, keep changes small and verifiable, and summarize evidence.";

/// Tolerant strict-JSON object extraction: pulls the outermost `{...}` span out
/// of a reply that may be fenced or prose-wrapped.
fn extract_json_object(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    (end >= start).then_some(&trimmed[start..=end])
}

/// The not-satisfied verdict every tolerance path degrades to.
fn not_satisfied(reason: String) -> VerifierVerdict {
    VerifierVerdict {
        score: 0,
        satisfied: false,
        evidence_quality: EvidenceQuality::Missing,
        critical_gaps: Vec::new(),
        iteration_summary: String::new(),
        reason,
    }
}

/// The neutral continue plan every planner tolerance path degrades to.
fn neutral_plan() -> PlannerOutput {
    PlannerOutput {
        directive: NEUTRAL_LOOP_DIRECTIVE.to_string(),
        continuity_brief: String::new(),
        planner_notes: String::new(),
        strategy_change: false,
        change_note: String::new(),
    }
}

#[derive(Deserialize)]
struct VerifierReplyJson {
    #[serde(default)]
    score: Option<u8>,
    #[serde(default)]
    satisfied: Option<bool>,
    #[serde(default)]
    evidence_quality: Option<String>,
    #[serde(default)]
    critical_gaps: Option<Vec<String>>,
    #[serde(default)]
    iteration_summary: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

/// The verifier may explain its checks before the final JSON verdict.
fn parse_verdict(reply: &str) -> Option<VerifierVerdict> {
    let reply_json = hya_bundle_native_v3::session::parse_final_verdict(reply, |text| {
        serde_json::from_str::<VerifierReplyJson>(text).ok()
    })
    .filter(|reply| reply.score.is_none_or(|score| score <= 100))?;
    Some(VerifierVerdict {
        score: reply_json.score.unwrap_or(0),
        satisfied: reply_json.satisfied.unwrap_or(false),
        evidence_quality: EvidenceQuality::from_wire(reply_json.evidence_quality.as_deref()),
        critical_gaps: reply_json.critical_gaps.unwrap_or_default(),
        iteration_summary: reply_json.iteration_summary.unwrap_or_default(),
        reason: reply_json
            .reason
            .unwrap_or_else(|| "no reason given".to_string()),
    })
}

fn review_prompt(target: &str, report: &str, rubric: &str) -> String {
    format!(
        "Verify whether this loop target is met. The worker's report is a claim, not evidence: \
         inspect the workspace yourself and run the checks the target names.\n\n\
         ## TARGET\n{target}\n\n## WORKER REPORT\n{report}\n\n## RUBRIC\n{rubric}\n\n\
         End your reply with exactly one JSON object and nothing after it: {{\"score\": 0-100, \
         \"satisfied\": true|false, \"evidence_quality\": \
         \"missing\"|\"claim_only\"|\"supported\"|\"verified\", \"critical_gaps\": [\"...\"], \
         \"iteration_summary\": \"...\", \"reason\": \"...\"}}. If you could not check that the \
         target is met, answer satisfied=false."
    )
}

/// Default verifier: the bundle's own read-only agent ([`VERIFIER_AGENT`]),
/// started in a child session of the lead session. It inspects the workspace
/// with its own tools and ends its reply with the loop verdict JSON, so the
/// worker's report is only a claim.
///
/// Tolerance contract: an agent that cannot start, fails, or ends without a
/// parseable verdict yields a not-satisfied verdict with score 0 and
/// [`EvidenceQuality::Missing`]. Such a round counts against the no-progress
/// and cap machinery. It is never satisfied and no other judge is asked.
pub struct AgentLoopVerifier<'a> {
    runtime: &'a CallContext<'a>,
    lead_session: SessionId,
    model: Option<ModelRef>,
    workdir: Option<PathBuf>,
    rubric: String,
}

impl<'a> AgentLoopVerifier<'a> {
    /// Build a verifier that starts [`VERIFIER_AGENT`] under `lead_session`
    /// in `workdir`, on `model` when one is given.
    #[must_use]
    pub fn new(
        runtime: &'a CallContext<'a>,
        lead_session: SessionId,
        model: Option<ModelRef>,
        workdir: Option<PathBuf>,
    ) -> Self {
        Self {
            runtime,
            lead_session,
            model,
            workdir,
            rubric: DEFAULT_LOOP_VERIFIER_RUBRIC.to_string(),
        }
    }

    /// Replace the built-in grading rubric with a bundle-owned one.
    #[must_use]
    pub fn with_rubric(mut self, rubric: impl Into<String>) -> Self {
        self.rubric = rubric.into();
        self
    }
}

#[async_trait]
impl LoopVerifier for AgentLoopVerifier<'_> {
    async fn grade(
        &self,
        target: &str,
        transcript: &str,
        cancel: &CancellationToken,
    ) -> Result<VerifierVerdict, CallError> {
        if cancel.is_cancelled() {
            return Err(hya_bus::status::STATUS_CANCELLED.into());
        }
        let request = h::SpawnSessionAndRunRequest {
            parent: Some(self.lead_session.to_string()),
            agent: VERIFIER_AGENT.into(),
            model: self.model.as_ref().map(model),
            workdir: self
                .workdir
                .as_ref()
                .map(|path| path.as_os_str().as_encoded_bytes().to_vec()),
            title: Some("Loop verification".into()),
            prompt: review_prompt(target, transcript, &self.rubric),
            ..Default::default()
        };
        let host = self.runtime.host();
        let spawned = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(hya_bus::status::STATUS_CANCELLED.into()),
            reply = host.call(turn_runner::SPAWN_SESSION_AND_RUN, Packet::new(request)) => reply,
        };
        let reply = spawned.and_then(|reply| {
            let finish = reply.message.finish_reason();
            Ok((finish, turn_text(reply)?))
        });
        let verdict = match reply {
            Ok((FinishReason::Stop | FinishReason::Unspecified, text)) => parse_verdict(&text),
            Ok(_) => None,
            Err(err) if err.code == hya_bus::status::STATUS_CANCELLED => {
                return Err(hya_bus::status::STATUS_CANCELLED.into());
            }
            Err(error) => {
                return Ok(not_satisfied(format!("{VERIFIER_FAILED_REASON}: {error}")));
            }
        };
        Ok(verdict.unwrap_or_else(|| not_satisfied(VERIFIER_NO_VERDICT_REASON.to_string())))
    }
}

/// Production planner: a separate model call with NO tools through
/// [`HostRuntime::model_caller`] that plans the next directive from history and
/// the last verdict.
///
/// Tolerance contract: a malformed reply or failing provider degrades to a
/// neutral continue directive so the loop keeps making progress and remains
/// cappable instead of erroring the run.
pub struct ModelLoopPlanner<'a> {
    runtime: &'a CallContext<'a>,
    model: Option<ModelRef>,
    system_prompt: String,
}

impl<'a> ModelLoopPlanner<'a> {
    /// Build a planner that calls `model` through `runtime.model_caller()`.
    #[must_use]
    pub fn new(runtime: &'a CallContext<'a>, model: Option<ModelRef>) -> Self {
        Self {
            runtime,
            model,
            system_prompt: DEFAULT_LOOP_PLANNER_SYSTEM.to_string(),
        }
    }

    /// Replace the built-in planner instructions with a bundle-owned prompt.
    #[must_use]
    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = prompt.into();
        self
    }
}

#[derive(Deserialize)]
struct PlannerReplyJson {
    #[serde(default)]
    directive: Option<String>,
    #[serde(default)]
    continuity_brief: Option<String>,
    #[serde(default)]
    planner_notes: Option<String>,
    #[serde(default)]
    strategy_change: Option<bool>,
    #[serde(default)]
    change_note: Option<String>,
}

#[async_trait]
impl LoopPlanner for ModelLoopPlanner<'_> {
    async fn plan_next(
        &self,
        target: &str,
        history: &[String],
        last: &VerifierVerdict,
        planner_notes: &str,
        cancel: &CancellationToken,
    ) -> Result<PlannerOutput, CallError> {
        if cancel.is_cancelled() {
            return Err(hya_bus::status::STATUS_CANCELLED.into());
        }
        let prompt = format!(
            "## TARGET\n{target}\n\n## ITERATION SUMMARIES\n{}\n\n## LAST VERDICT\nscore={} \
             satisfied={} evidence_quality={:?} gaps={:?} reason={}\n\n## PLANNER NOTES\n\
             {planner_notes}\n\nReply with ONLY a JSON object: {{\"directive\": \"...\", \
             \"continuity_brief\": \"...\", \"planner_notes\": \"...\", \"strategy_change\": \
             true|false}}. Plan the single next step that closes the largest gap.",
            history.join("\n"),
            last.score,
            last.satisfied,
            last.evidence_quality,
            last.critical_gaps,
            last.reason,
        );
        let call = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(hya_bus::status::STATUS_CANCELLED.into()),
            response = complete_prompt(self.runtime, self.model.as_ref(), &self.system_prompt, prompt, 1024, UsagePurpose::Unspecified) => response,
        };
        let response = match call {
            Ok(response) => response,
            Err(err) if err.code == hya_bus::status::STATUS_CANCELLED => {
                return Err(hya_bus::status::STATUS_CANCELLED.into());
            }
            Err(error) => {
                tracing::warn!(%error, "loop planner provider failed; planning neutrally");
                return Ok(neutral_plan());
            }
        };
        let Some(json) = extract_json_object(&response.0) else {
            return Ok(neutral_plan());
        };
        match serde_json::from_str::<PlannerReplyJson>(json) {
            Ok(reply) => {
                let Some(directive) = reply.directive.filter(|d| !d.trim().is_empty()) else {
                    return Ok(neutral_plan());
                };
                Ok(PlannerOutput {
                    directive,
                    continuity_brief: reply.continuity_brief.unwrap_or_default(),
                    planner_notes: reply.planner_notes.unwrap_or_default(),
                    strategy_change: reply.strategy_change.unwrap_or(false),
                    change_note: reply.change_note.unwrap_or_default(),
                })
            }
            Err(_) => Ok(neutral_plan()),
        }
    }
}

/// Session-scoped verifier: an authorized bus provider, then the
/// `hya/loop:verifier` hook, then `fallback` (the verifier agent in production).
pub struct HookLoopVerifier<'a> {
    runtime: &'a CallContext<'a>,
    session: SessionId,
    pub(super) session_bound: bool,
    fallback: Arc<dyn LoopVerifier + 'a>,
}

impl<'a> HookLoopVerifier<'a> {
    /// Try the authorized verifier, then the legacy hook, then `fallback`.
    #[must_use]
    pub fn new(
        runtime: &'a CallContext<'a>,
        session: SessionId,
        fallback: Arc<dyn LoopVerifier + 'a>,
    ) -> Self {
        Self {
            runtime,
            session,
            session_bound: true,
            fallback,
        }
    }
}

#[async_trait]
impl LoopVerifier for HookLoopVerifier<'_> {
    async fn grade(
        &self,
        target: &str,
        transcript: &str,
        cancel: &CancellationToken,
    ) -> Result<VerifierVerdict, CallError> {
        if cancel.is_cancelled() {
            return Err(hya_bus::status::STATUS_CANCELLED.into());
        }
        #[cfg(hya_bus)]
        if self.session_bound
            && let Some(verdict) = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(hya_bus::status::STATUS_CANCELLED.into()),
                result = crate::via_bus::verify(self.runtime, target, transcript) => result?,
            }
        {
            return Ok(verdict);
        }
        let hook_result = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(hya_bus::status::STATUS_CANCELLED.into()),
            res = invoke_hook(self.runtime,
                Some(self.session),
                crate::types::VERIFIER_HOOK,
                serde_json::json!({ "target": target, "transcript": transcript }),
            ) => res,
        };
        // A score outside 0..=100 is not a verdict, as on the bus contract.
        match hook_result.map(|reply| {
            reply
                .and_then(|value| serde_json::from_value::<VerdictWire>(value).ok())
                .filter(|wire| wire.score <= 100)
        }) {
            Ok(Some(wire)) => Ok(VerifierVerdict::from_wire(wire)),
            Ok(None) => self.fallback.grade(target, transcript, cancel).await,
            Err(err) if err.code == hya_bus::status::STATUS_CANCELLED => {
                Err(hya_bus::status::STATUS_CANCELLED.into())
            }
            Err(error) => {
                tracing::warn!(%error, "loop.verifier hook failed; using the default verifier");
                self.fallback.grade(target, transcript, cancel).await
            }
        }
    }
}

/// Session-scoped planner. Without a bus provider the legacy hook and model still apply.
pub struct HookLoopPlanner<'a> {
    runtime: &'a CallContext<'a>,
    session: SessionId,
    pub(super) session_bound: bool,
    fallback: Arc<dyn LoopPlanner + 'a>,
}

impl<'a> HookLoopPlanner<'a> {
    /// Try the authorized planner, then the legacy hook on absence.
    #[must_use]
    pub fn new(
        runtime: &'a CallContext<'a>,
        session: SessionId,
        fallback: Arc<dyn LoopPlanner + 'a>,
    ) -> Self {
        Self {
            runtime,
            session,
            session_bound: true,
            fallback,
        }
    }
}

#[async_trait]
impl LoopPlanner for HookLoopPlanner<'_> {
    async fn plan_next(
        &self,
        target: &str,
        history: &[String],
        last: &VerifierVerdict,
        planner_notes: &str,
        cancel: &CancellationToken,
    ) -> Result<PlannerOutput, CallError> {
        if cancel.is_cancelled() {
            return Err(hya_bus::status::STATUS_CANCELLED.into());
        }
        #[cfg(hya_bus)]
        if self.session_bound
            && let Some(directive) = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(hya_bus::status::STATUS_CANCELLED.into()),
                result = crate::via_bus::plan(self.runtime, target, history, last, planner_notes) => result?,
            }
        {
            return Ok(directive);
        }
        let input = crate::types::PlanHookInput {
            target: target.to_string(),
            history: history.to_vec(),
            last: last.to_wire(),
            planner_notes: planner_notes.to_string(),
        };
        let hook_result = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(hya_bus::status::STATUS_CANCELLED.into()),
            res = invoke_hook(self.runtime,
                Some(self.session),
                crate::types::PLANNER_HOOK,
                serde_json::json!(input),
            ) => res,
        };
        match hook_result.map(|reply| {
            reply.and_then(|value| serde_json::from_value::<crate::types::PlannerWire>(value).ok())
        }) {
            Ok(Some(native)) => Ok(PlannerOutput {
                directive: native.directive,
                continuity_brief: native.continuity_brief,
                planner_notes: native.planner_notes,
                strategy_change: native.strategy_change,
                change_note: native.change_note,
            }),
            Ok(None) => {
                self.fallback
                    .plan_next(target, history, last, planner_notes, cancel)
                    .await
            }
            Err(err) if err.code == hya_bus::status::STATUS_CANCELLED => {
                Err(hya_bus::status::STATUS_CANCELLED.into())
            }
            Err(error) => {
                tracing::warn!(%error, "loop.planner hook failed; using model fallback");
                self.fallback
                    .plan_next(target, history, last, planner_notes, cancel)
                    .await
            }
        }
    }
}

/// A fail-open stop consult. Only an absent bus route permits the legacy hook.
pub struct RuntimeShouldStopHook<'a> {
    runtime: &'a CallContext<'a>,
    session: SessionId,
    pub(super) session_bound: bool,
}

impl<'a> RuntimeShouldStopHook<'a> {
    /// Create a fail-open `hya/loop:should_stop` consult bound to `session`.
    #[must_use]
    pub fn new(runtime: &'a CallContext<'a>, session: SessionId) -> Self {
        Self {
            runtime,
            session,
            session_bound: true,
        }
    }
}

#[async_trait]
impl LoopShouldStopHook for RuntimeShouldStopHook<'_> {
    async fn should_stop(&self, target: &str, transcript: &str) -> Option<String> {
        // The enclosing LoopGate cancels this consult with the full judgment.
        #[cfg(hya_bus)]
        if self.session_bound {
            match crate::via_bus::should_stop(self.runtime, target, transcript).await {
                Ok(Some(reply)) => return stop_reason(reply.stop, reply.reason),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, "loop.should_stop bus consult failed; continuing loop");
                    return None;
                }
            }
        }
        match invoke_hook(
            self.runtime,
            Some(self.session),
            crate::types::SHOULD_STOP_HOOK,
            serde_json::json!({ "target": target, "transcript": transcript }),
        )
        .await
        {
            Ok(reply) => reply
                .and_then(|value| {
                    serde_json::from_value::<crate::types::ShouldStopWire>(value).ok()
                })
                .and_then(|wire| stop_reason(wire.stop, wire.reason)),
            Err(error) => {
                tracing::warn!(%error, "loop.should_stop hook failed; continuing loop");
                None
            }
        }
    }
}

fn stop_reason(stop: bool, reason: String) -> Option<String> {
    stop.then(|| {
        if reason.is_empty() {
            "no reason given".into()
        } else {
            reason
        }
    })
}
