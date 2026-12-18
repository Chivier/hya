//! Shared iteration-driver primitives used by iterative native bundles
//! (`hya/goal` and `hya/loop`).

use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use std::fmt::Write as _;

use hya_bus::dispatch::host::session_store;
use hya_bus::status::{STATUS_CANCELLED, STATUS_INTERNAL};
use hya_bus::wire::{self as w, host as h};
use hya_bus::{CallContext, CallError, Packet, SessionId};
use tokio_util::sync::CancellationToken;

/// Runs started inside an open session, behind a bundle's slash command.
pub mod session_runs;

/// Terminal outcome of a goal or loop run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DriverRunOutcome {
    /// Target or goal condition was satisfied.
    Achieved {
        /// Iterations completed.
        iterations: u32,
        /// Reason reported by evaluator/verifier.
        reason: String,
    },
    /// Hit a safety cap before satisfaction.
    Capped {
        /// Iterations completed.
        iterations: u32,
        /// Name of the triggered cap (`max_iterations`, `max_wall_clock`, etc.).
        which: String,
    },
    /// Hit a safety cap and finished one wrap-up pass.
    BudgetLimited {
        /// Iterations completed before wrap-up.
        iterations: u32,
        /// Name of the triggered cap.
        which: String,
    },
    /// Progress stalled before budget exhaustion.
    Stalled {
        /// Iterations completed.
        iterations: u32,
    },
    /// Deterministic condition could not be evaluated.
    InvalidCondition {
        /// Iterations completed.
        iterations: u32,
        /// Condition failure diagnostic.
        reason: String,
    },
    /// Cooperative cancellation was triggered.
    Cancelled,
}

impl DriverRunOutcome {
    /// The outcome in one line, for a person reading a status message.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Achieved { iterations, reason } => {
                format!("achieved after {iterations} iteration(s): {reason}")
            }
            Self::Capped { iterations, which } | Self::BudgetLimited { iterations, which } => {
                format!("not achieved: {which} reached after {iterations} iteration(s)")
            }
            Self::Stalled { iterations } => {
                format!("not achieved: no progress after {iterations} iteration(s)")
            }
            Self::InvalidCondition { reason, .. } => {
                format!("not achieved: the condition is broken: {reason}")
            }
            Self::Cancelled => "stopped".to_owned(),
        }
    }
}

/// Default wall-clock safety cap in seconds (30 minutes).
pub const DEFAULT_MAX_WALL_CLOCK_SECS: u64 = 1800;

/// Hard stops for iteration drivers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SafetyCaps {
    /// Maximum worker iterations before capping / budget-limited wrap-up.
    pub max_iterations: u32,
    /// Wall-clock budget for the whole run.
    pub max_wall_clock: Duration,
}

impl Default for SafetyCaps {
    fn default() -> Self {
        Self {
            max_iterations: 50,
            max_wall_clock: Duration::from_secs(DEFAULT_MAX_WALL_CLOCK_SECS),
        }
    }
}

/// Decision from an [`IterationGate`] after one transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateOutcome {
    /// Stop the driver successfully.
    Stop {
        /// Reason recorded on [`DriverRunOutcome::Achieved`].
        reason: String,
    },
    /// Stop without achieving the target.
    Stalled,
    /// Stop because a deterministic condition is unusable.
    InvalidCondition {
        /// Condition failure description.
        reason: String,
    },
    /// Run another worker iteration with this directive.
    Continue {
        /// Next prompt/directive for the executor.
        directive: String,
    },
}

/// Independent stop authority for iterative runs.
#[async_trait]
pub trait IterationGate: Send + Sync {
    /// Judge whether to stop or continue.
    ///
    /// # Errors
    /// Return [`CallError`] to fail the run.
    async fn judge(
        &self,
        transcript: &str,
        cancel: &CancellationToken,
    ) -> Result<GateOutcome, CallError>;
}

/// Runs one worker iteration given a directive string.
#[async_trait]
pub trait IterationExecutor: Send + Sync {
    /// Execute one iteration and return a transcript for judging.
    ///
    /// # Errors
    /// Propagates turn/store failures.
    async fn run_iteration(
        &self,
        directive: &str,
        cancel: &CancellationToken,
    ) -> Result<String, CallError>;
}

/// Drives executor/gate pairs under [`SafetyCaps`].
pub struct IterationDriver {
    /// Caps applied each iteration.
    pub caps: SafetyCaps,
    /// Behavioral stall guard: stop as [`DriverRunOutcome::Stalled`] when two
    /// consecutive iterations render identical activity.
    stall_guard: bool,
}

impl IterationDriver {
    /// Create a driver with the given caps.
    #[must_use]
    pub fn new(caps: SafetyCaps) -> Self {
        Self {
            caps,
            stall_guard: false,
        }
    }

    /// Enable the behavioral stall guard (goal mode).
    #[must_use]
    pub fn with_stall_guard(mut self) -> Self {
        self.stall_guard = true;
        self
    }

    /// Run until the gate stops, a cap trips, or cancel fires.
    ///
    /// # Errors
    /// Propagates non-cancellation executor/gate errors.
    pub async fn run(
        &self,
        executor: &dyn IterationExecutor,
        gate: &dyn IterationGate,
        initial_directive: String,
        cancel: CancellationToken,
    ) -> Result<DriverRunOutcome, CallError> {
        let start = Instant::now();
        let mut directive = initial_directive;
        let mut iterations = 0u32;
        let mut previous_transcript: Option<String> = None;
        let mut previous_activity: Option<u64> = None;
        loop {
            if cancel.is_cancelled() {
                return Ok(DriverRunOutcome::Cancelled);
            }
            let which = if iterations >= self.caps.max_iterations {
                Some("max_iterations")
            } else if start.elapsed() >= self.caps.max_wall_clock {
                Some("max_wall_clock")
            } else {
                None
            };
            if let Some(which) = which {
                if iterations == 0 {
                    return Ok(DriverRunOutcome::Capped {
                        iterations,
                        which: which.to_string(),
                    });
                }
                // Budget exhaustion is not completion: run exactly one wrap-up
                // pass that demands a handoff summary, then report
                // `BudgetLimited` instead of forging an `Achieved`.
                match executor
                    .run_iteration(&wrap_up_directive(which), &cancel)
                    .await
                {
                    Err(err) if err.code == STATUS_CANCELLED => {
                        return Ok(DriverRunOutcome::Cancelled);
                    }
                    result => {
                        result?;
                    }
                }
                if cancel.is_cancelled() {
                    return Ok(DriverRunOutcome::Cancelled);
                }
                return Ok(DriverRunOutcome::BudgetLimited {
                    iterations,
                    which: which.to_string(),
                });
            }
            iterations += 1;
            let transcript = match executor.run_iteration(&directive, &cancel).await {
                Err(err) if err.code == STATUS_CANCELLED => return Ok(DriverRunOutcome::Cancelled),
                result => result?,
            };
            if cancel.is_cancelled() {
                return Ok(DriverRunOutcome::Cancelled);
            }
            if self.stall_guard {
                // Stall guard (behavioral tripwire): fingerprint this iteration's
                // own activity — the transcript suffix appended over the previous
                // one. Two identical consecutive contributions mean the run is
                // repeating itself; stop instead of burning the budget.
                let activity = previous_transcript
                    .as_ref()
                    .and_then(|previous| transcript.strip_prefix(previous.as_str()))
                    .unwrap_or(transcript.as_str());
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                activity.hash(&mut hasher);
                let activity_fp = hasher.finish();
                if previous_activity == Some(activity_fp) {
                    return Ok(DriverRunOutcome::Stalled { iterations });
                }
                previous_activity = Some(activity_fp);
                previous_transcript = Some(transcript.clone());
            }
            let judgment = match gate.judge(&transcript, &cancel).await {
                Err(err) if err.code == STATUS_CANCELLED => return Ok(DriverRunOutcome::Cancelled),
                result => result?,
            };
            if cancel.is_cancelled() {
                return Ok(DriverRunOutcome::Cancelled);
            }
            match judgment {
                GateOutcome::Stop { reason } => {
                    return Ok(DriverRunOutcome::Achieved { iterations, reason });
                }
                GateOutcome::Stalled => return Ok(DriverRunOutcome::Stalled { iterations }),
                GateOutcome::InvalidCondition { reason } => {
                    return Ok(DriverRunOutcome::InvalidCondition { iterations, reason });
                }
                GateOutcome::Continue { directive: next } => directive = next,
            }
        }
    }
}

/// Wrap-up directive for the [`DriverRunOutcome::BudgetLimited`] pass: no new
/// substantive work, hand off verifiable state instead.
#[must_use]
pub fn wrap_up_directive(which: &str) -> String {
    format!(
        "BUDGET LIMIT REACHED ({which}). Do not start any new substantive work. \
         Wrap up now: report what was completed, the current verifiable state, \
         and the remaining work as a handoff. Budget exhaustion is not completion."
    )
}

/// Render role-tagged text and tool statuses from a paged session transcript.
///
/// # Errors
/// Propagates query and attachment decoding failures.
pub async fn render_transcript(
    host: &CallContext<'_>,
    session: SessionId,
) -> Result<String, CallError> {
    use w::message_part::Content;

    let mut out = String::new();
    let mut cursor = Vec::new();
    loop {
        let reply = host
            .host()
            .call(
                session_store::READ_PROJECTION,
                Packet::new(h::ReadProjectionRequest {
                    session: session.to_string(),
                    field_mask: Some(w::FieldMask {
                        paths: vec!["messages.text".into(), "messages.tools".into()],
                    }),
                    page: Some(w::Page { cursor, limit: 32 }),
                    ..Default::default()
                }),
            )
            .await?;
        let view = reply.message.projection.as_ref().ok_or(STATUS_INTERNAL)?;
        for row in &view.messages {
            let decoded;
            let message = match (&row.message, &row.message_body) {
                (Some(message), _) => message,
                (_, Some(body)) => {
                    decoded = hya_bus_transport::decode_message::<w::Message>(
                        &reply.attachment(body)?.bytes,
                        host.encoding() as u32,
                    )?;
                    &decoded
                }
                _ => return Err(STATUS_INTERNAL.into()),
            };
            let _ = write!(out, "[{:?}] ", message.role());
            for part in &message.parts {
                match &part.content {
                    Some(Content::Text(text)) => out.push_str(text),
                    Some(Content::TextBody(reference)) => {
                        out.push_str(
                            std::str::from_utf8(&reply.attachment(reference)?.bytes)
                                .map_err(|_| STATUS_INTERNAL)?,
                        );
                    }
                    Some(Content::Tool(tool)) => {
                        let phase = tool.state.as_ref().ok_or(STATUS_INTERNAL)?.phase();
                        let _ = write!(out, "[tool:{}:{phase:?}]", tool.name);
                    }
                    _ => {}
                }
            }
            out.push('\n');
        }
        cursor = view.next_cursor.clone();
        if cursor.is_empty() {
            return Ok(out);
        }
    }
}

/// Strip YAML frontmatter (`---\n...\n---\n`) from a `SKILL.md` document,
/// returning its trimmed body.
#[must_use]
pub fn skill_prompt_body(content: &str) -> &str {
    content
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n").map(|(_, body)| body.trim()))
        .unwrap_or(content)
}
