//! The worker's completion report and the independent review it starts.
//!
//! The worker calls `goal_complete` when it believes the goal is met. The
//! tool starts the bundle's own reviewer agent in a child session and returns
//! that agent's verdict as the tool result. The reviewer inspects the
//! workspace with its own tools, so the worker's report is only a claim.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use hya_bundle_native_v3::session::turn_text;
use hya_bundle_native_v3::{arguments, error};
use hya_bus::dispatch::host::turn_runner;
use hya_bus::status::{STATUS_FAILED_PRECONDITION, STATUS_INVALID_ARGUMENT};
use hya_bus::tools::{Tool, ToolOutput, ToolRequest};
use hya_bus::wire::{self as w, bundle as b, host as h};
use hya_bus::{AttachmentData, CallContext, CallError, Packet, SessionId};
use serde_json::json;

use crate::evaluator::Verdict;

/// Name of the tool the worker calls to report completion.
pub const TOOL: &str = "goal_complete";

/// The bundle's reviewer agent (`agents/hya-goal-verifier.md`).
pub const REVIEWER_AGENT: &str = "hya-goal-verifier";

/// Appended to the worker's directive while reviews are available. Nothing
/// else tells the worker that its own statement does not end the goal.
pub const REPORT_HINT: &str = "When the goal is fully met, call `goal_complete` with what you did \
     and how to check it. An independent reviewer then decides whether the goal is met. Saying \
     that you are done does not end the goal.";

/// Prefix of the reason recorded when the reviewer could not run.
pub const REVIEW_FAILED_REASON: &str = "the review could not run";

/// Reason recorded when the reviewer ends without a verdict.
pub const NO_VERDICT_REASON: &str = "the reviewer returned no verdict";

struct Active {
    condition: String,
    verdict: Option<Verdict>,
}

/// Goals with a running driver, by lead session. A goal lives in memory for
/// as long as its driver call, and so does its latest review.
#[derive(Default)]
pub struct ActiveGoals(Mutex<HashMap<String, Active>>);

impl std::fmt::Debug for ActiveGoals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ActiveGoals")
    }
}

/// Keeps one goal active. Dropping it ends the goal.
#[derive(Debug)]
pub struct ActiveGoal {
    goals: Arc<ActiveGoals>,
    session: String,
}

impl ActiveGoals {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Active>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `session` currently has an active goal.
    #[must_use]
    pub fn is_active(&self, session: &str) -> bool {
        self.lock().contains_key(session)
    }

    /// Makes `condition` the active goal of `session` until the guard drops.
    #[must_use]
    pub fn begin(self: &Arc<Self>, session: SessionId, condition: &str) -> ActiveGoal {
        let session = session.to_string();
        self.lock().insert(
            session.clone(),
            Active {
                condition: condition.into(),
                verdict: None,
            },
        );
        ActiveGoal {
            goals: Arc::clone(self),
            session,
        }
    }

    fn condition(&self, session: &str) -> Option<String> {
        self.lock().get(session).map(|goal| goal.condition.clone())
    }

    pub(crate) fn record(&self, session: &str, verdict: Verdict) {
        if let Some(goal) = self.lock().get_mut(session) {
            goal.verdict = Some(verdict);
        }
    }

    /// Takes the review of the latest completion report, if the worker made one.
    pub fn take_verdict(&self, session: SessionId) -> Option<Verdict> {
        self.lock()
            .get_mut(&session.to_string())
            .and_then(|goal| goal.verdict.take())
    }
}

impl Drop for ActiveGoal {
    fn drop(&mut self) {
        self.goals.lock().remove(&self.session);
    }
}

fn review_prompt(condition: &str, report: &str) -> String {
    format!(
        "Verify whether this goal is complete. The worker's report is a claim, not evidence: \
         inspect the workspace yourself and run the checks the goal names.\n\n\
         ## GOAL\n{condition}\n\n## WORKER REPORT\n{report}\n\n\
         End your reply with one line of JSON: {{\"met\": true|false, \"reason\": \"...\"}}."
    )
}

/// A reviewer may explain the evidence before the final verdict. A reply
/// without a final verdict counts as not met.
fn parse_verdict(reply: &str) -> Verdict {
    #[derive(serde::Deserialize)]
    struct Json {
        met: bool,
        #[serde(default)]
        reason: String,
    }
    hya_bundle_native_v3::session::parse_final_verdict(reply, |text| {
        serde_json::from_str::<Json>(text).ok()
    })
    .map_or_else(
        || Verdict {
            met: false,
            reason: NO_VERDICT_REASON.into(),
        },
        |verdict| Verdict {
            met: verdict.met,
            reason: verdict.reason,
        },
    )
}

/// The `goal_complete` tool.
#[derive(Debug)]
pub struct GoalComplete(pub Arc<ActiveGoals>);

impl Tool for GoalComplete {
    async fn effects(
        &self,
        request: Packet<b::EffectsRequest, AttachmentData>,
    ) -> Result<b::EffectsResponse, CallError> {
        Ok(b::EffectsResponse {
            footprints: vec![
                b::EffectFootprint {
                    effect_class: b::EffectClass::SessionControl as i32,
                    ..Default::default()
                };
                request.message.arguments.len()
            ],
        })
    }

    async fn execute(
        &self,
        context: &CallContext<'_>,
        _: u64,
        request: ToolRequest<'_>,
    ) -> Result<ToolOutput, CallError> {
        let session = request
            .message
            .context
            .as_ref()
            .map(|ctx| ctx.session.clone())
            .filter(|session| !session.is_empty())
            .ok_or_else(|| error(STATUS_INVALID_ARGUMENT, "goal_complete requires a session"))?;
        let condition = self.0.condition(&session).ok_or_else(|| {
            error(
                STATUS_FAILED_PRECONDITION,
                "no goal is active in this session",
            )
        })?;
        let input = arguments(&request)?;
        let report = input
            .get("summary")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let spawned = context
            .host()
            .call(
                turn_runner::SPAWN_SESSION_AND_RUN,
                Packet::new(h::SpawnSessionAndRunRequest {
                    parent: Some(session.clone()),
                    agent: REVIEWER_AGENT.into(),
                    title: Some("Goal review".into()),
                    prompt: review_prompt(&condition, report),
                    ..Default::default()
                }),
            )
            .await
            .and_then(|mut reply| {
                let session = std::mem::take(&mut reply.message.session);
                let finish = reply.message.finish_reason();
                // A reply over the inline limit arrives as an attachment.
                let text = turn_text(reply)?;
                let verdict = match finish {
                    w::FinishReason::Stop | w::FinishReason::Unspecified => parse_verdict(&text),
                    _ => Verdict {
                        met: false,
                        reason: NO_VERDICT_REASON.into(),
                    },
                };
                Ok((session, verdict))
            });
        let (review_session, verdict) = match spawned {
            Ok(decision) => decision,
            Err(failure) => {
                // A report was made, so this round is not left to another judge.
                self.0.record(
                    &session,
                    Verdict {
                        met: false,
                        reason: format!("{REVIEW_FAILED_REASON}: {}", failure.message),
                    },
                );
                return Err(failure);
            }
        };
        let (title, output) = if verdict.met {
            (
                "Goal confirmed",
                format!(
                    "The reviewer confirmed the goal: {}\nStop working and give your final answer.",
                    verdict.reason
                ),
            )
        } else {
            (
                "Goal not confirmed",
                format!(
                    "The reviewer did not confirm the goal: {}\nKeep working, then call \
                     `{TOOL}` again.",
                    verdict.reason
                ),
            )
        };
        let met = verdict.met;
        self.0.record(&session, verdict);
        Ok(ToolOutput {
            bytes: json!({
                "title": title,
                "output": output,
                "metadata": { "met": met, "review_session": review_session },
            })
            .to_string()
            .into_bytes(),
            opaque: false,
            notices: w::NoticesPolicy::Unspecified,
        })
    }
}
