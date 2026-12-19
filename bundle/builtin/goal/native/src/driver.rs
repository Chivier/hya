//! Goal-mode iteration driver, safety caps, contract validation, and ABI v3
//! The `hya/goal` driver (`hya/goal:goal`), backed strictly by [`HostRuntime`].

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use hya_bundle_iteration_driver::DriverRunOutcome;
use hya_bundle_iteration_driver::session_runs::SessionRunner;
pub use hya_bundle_iteration_driver::{
    GateOutcome, IterationDriver, IterationExecutor, IterationGate, SafetyCaps, render_transcript,
    wrap_up_directive,
};
use hya_bundle_native_v3::{bundle_config, session::get_bundle};
use hya_bus::conversion::{decode_body, model, model_ref};
use hya_bus::dispatch::{
    bundle::driver,
    host::{extension_registry, turn_runner},
};
use hya_bus::wire::{bundle as b, host as h};
use hya_bus::{AgentName, ModelRef, SessionId};
use hya_bus::{AttachmentData, CallContext, CallError, Packet};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::evaluator::{
    DEFAULT_EVALUATOR_SYSTEM_PROMPT, GoalEvaluator, ModelGoalEvaluator, PluginGoalEvaluator,
    extract_config_string, resolve_evaluator_model, skill_prompt_body,
};
use crate::review::{ActiveGoals, REPORT_HINT, TOOL};
use crate::service::BUNDLE_ID;

/// Stable driver identifier registered by `hya/goal`.
pub const GOAL_DRIVER_ID: &str = "goal";

/// Goal-condition contract sections (`/guided-goal` shape): when an author
/// structures a goal at all, these are the expected `##` sections.
const GOAL_CONTRACT_SECTIONS: [&str; 5] = [
    "objective",
    "success criteria",
    "verification",
    "boundaries",
    "stop conditions",
];

/// Validate the structural goal-condition contract.
///
/// Free-form conditions stay allowed — the checks apply only when the author
/// already uses `##` section structure:
/// - at least four of the five contract sections must be present;
/// - the `verification` section, when present, must contain an executable
///   signal: a fenced code block, a backtick-quoted command, or a `$ ` line.
///
/// # Errors
/// Returns [`CallError`] with the missing sections / missing
/// verification signal.
pub fn validate_goal_condition(condition: &str) -> Result<(), CallError> {
    let section_line = |section: &str| {
        condition.lines().any(|line| {
            let trimmed = line.trim_start();
            trimmed.starts_with("## ")
                && trimmed[3..]
                    .trim()
                    .to_ascii_lowercase()
                    .starts_with(section)
        })
    };
    let present = GOAL_CONTRACT_SECTIONS
        .iter()
        .filter(|section| section_line(section))
        .count();
    if present == 0 {
        return Ok(());
    }
    if present < 4 {
        return Err(hya_bundle_native_v3::error(
            hya_bus::status::STATUS_INVALID_ARGUMENT,
            format!(
                "structured goal condition carries only {present}/5 contract sections \
             (objective, success criteria, verification, boundaries, stop conditions); \
             either complete the structure or drop the `##` headers"
            ),
        ));
    }
    let verification = condition
        .lines()
        .skip_while(|line| {
            !line
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("## verification")
        })
        .skip(1)
        .take_while(|line| !line.trim_start().starts_with("## "))
        .collect::<Vec<_>>()
        .join("\n");
    let has_executable_signal = verification.contains("```")
        || verification.contains('`')
        || verification
            .lines()
            .any(|line| line.trim_start().starts_with("$ "));
    if !has_executable_signal {
        return Err(hya_bundle_native_v3::error(
            hya_bus::status::STATUS_INVALID_ARGUMENT,
            "structured goal condition has a `## Verification` section without an \
             executable signal; add the exact command (fenced block, backticks, or a \
             `$ ` line)"
                .to_string(),
        ));
    }
    Ok(())
}

/// [`IterationGate`] that wraps a [`GoalEvaluator`].
pub struct GoalGate<'a> {
    condition: String,
    evaluator: Arc<dyn GoalEvaluator + 'a>,
    reviews: Option<(SessionId, Arc<ActiveGoals>)>,
}

impl<'a> GoalGate<'a> {
    /// Construct a new [`GoalGate`] for `condition` backed by `evaluator`.
    #[must_use]
    pub fn new(condition: String, evaluator: Arc<dyn GoalEvaluator + 'a>) -> Self {
        Self {
            condition,
            evaluator,
            reviews: None,
        }
    }

    /// Let a review started by the worker's `goal_complete` call decide the
    /// round. The evaluator still judges a round that ends without a report.
    #[must_use]
    pub fn with_reviews(mut self, session: SessionId, goals: Arc<ActiveGoals>) -> Self {
        self.reviews = Some((session, goals));
        self
    }

    /// The wrap-up pass after a cap runs without the gate, but `goal_complete`
    /// still works there: a confirmation it recorded achieves the goal.
    pub(crate) fn settle(&self, outcome: DriverRunOutcome) -> DriverRunOutcome {
        if let DriverRunOutcome::BudgetLimited { iterations, .. } = outcome
            && let Some(verdict) = self
                .reviews
                .as_ref()
                .and_then(|(session, goals)| goals.take_verdict(*session))
                .filter(|verdict| verdict.met)
        {
            return DriverRunOutcome::Achieved {
                iterations,
                reason: verdict.reason,
            };
        }
        outcome
    }
}

#[async_trait]
impl IterationGate for GoalGate<'_> {
    async fn judge(
        &self,
        transcript: &str,
        cancel: &CancellationToken,
    ) -> Result<GateOutcome, CallError> {
        let reviewed = self
            .reviews
            .as_ref()
            .and_then(|(session, goals)| goals.take_verdict(*session));
        let verdict = match reviewed {
            Some(verdict) if verdict.met => verdict,
            Some(verdict) => {
                return Ok(GateOutcome::Continue {
                    directive: format!(
                        "{}\n\nThe reviewer did not confirm the goal: {}\nContinue working \
                         toward it, then call `{TOOL}` again.",
                        self.condition, verdict.reason
                    ),
                });
            }
            None => tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(hya_bus::status::STATUS_CANCELLED.into()),
                verdict = self.evaluator.evaluate(&self.condition, transcript, cancel) => verdict?,
            },
        };
        if verdict.met {
            Ok(GateOutcome::Stop {
                reason: verdict.reason,
            })
        } else {
            let mut directive = format!(
                "{}\n\nThe goal is not yet met: {}\nContinue working toward it.",
                self.condition, verdict.reason
            );
            if self.reviews.is_some() {
                directive = format!("{directive}\n\n{REPORT_HINT}");
            }
            Ok(GateOutcome::Continue { directive })
        }
    }
}

/// [`IterationExecutor`] that runs one lead turn via the host
/// and renders the session transcript from the host.
pub struct LeadTurnExecutor<'a> {
    runtime: &'a CallContext<'a>,
    session: SessionId,
    agent: Option<AgentName>,
    model: Option<ModelRef>,
}

impl<'a> LeadTurnExecutor<'a> {
    /// Construct a lead-turn executor bound to `runtime` and `session`.
    #[must_use]
    pub fn new(
        runtime: &'a CallContext<'a>,
        session: SessionId,
        agent: Option<AgentName>,
        model: Option<ModelRef>,
    ) -> Self {
        Self {
            runtime,
            session,
            agent,
            model,
        }
    }
}

#[async_trait]
impl IterationExecutor for LeadTurnExecutor<'_> {
    async fn run_iteration(
        &self,
        directive: &str,
        cancel: &CancellationToken,
    ) -> Result<String, CallError> {
        let host = self.runtime.host();
        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(hya_bus::status::STATUS_CANCELLED.into()),
            outcome = host.call(turn_runner::RUN_TURN, Packet::new(h::TurnStartInput {
                    session: self.session.to_string(),
                    prompt: Some(directive.into()),
                    agent: self.agent.as_ref().map(ToString::to_string),
                    model: self.model.as_ref().map(model),
                    start: h::TurnStart::Always as i32,
                    ..Default::default()
                })) => outcome?,
        };
        if let Some(message) = outcome.message.error {
            return Err(hya_bundle_native_v3::error(
                hya_bus::status::STATUS_INTERNAL,
                message,
            ));
        }
        render_transcript(self.runtime, self.session).await
    }
}

/// Run goal mode: loop the lead session until the independent evaluator reports
/// the condition met, or a safety cap trips.
///
/// # Errors
/// Propagates non-cancellation host runtime or evaluator errors.
#[allow(clippy::too_many_arguments)]
pub async fn run_goal<'a>(
    runtime: &'a CallContext<'a>,
    session: SessionId,
    agent: Option<AgentName>,
    model: Option<ModelRef>,
    condition: String,
    evaluator: Arc<dyn GoalEvaluator + 'a>,
    caps: SafetyCaps,
    cancel: CancellationToken,
) -> Result<DriverRunOutcome, CallError> {
    let gate = GoalGate::new(condition.clone(), evaluator);
    drive(
        runtime, session, agent, model, condition, gate, caps, cancel,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn drive<'a>(
    runtime: &'a CallContext<'a>,
    session: SessionId,
    agent: Option<AgentName>,
    model: Option<ModelRef>,
    directive: String,
    gate: GoalGate<'a>,
    caps: SafetyCaps,
    cancel: CancellationToken,
) -> Result<DriverRunOutcome, CallError> {
    let executor = LeadTurnExecutor::new(runtime, session, agent, model);
    let outcome = IterationDriver::new(caps)
        .with_stall_guard()
        .run(&executor, &gate, directive, cancel)
        .await?;
    Ok(gate.settle(outcome))
}

pub(super) async fn resolve_evaluator_system_prompt(runtime: &CallContext<'_>) -> String {
    for bundle_id in [BUNDLE_ID, "hya/goal-loop"] {
        if let Ok(Some(bundle)) = get_bundle(runtime, bundle_id).await
            && let Some(skill) = bundle
                .skills()
                .iter()
                .find(|skill| skill.local_id == "evaluator-prompt")
        {
            return skill_prompt_body(&skill.content).to_string();
        }
    }
    DEFAULT_EVALUATOR_SYSTEM_PROMPT.to_string()
}

async fn resolve_configured_evaluator_model(runtime: &CallContext<'_>) -> Option<String> {
    for bundle_id in [BUNDLE_ID, "hya/goal-loop"] {
        if let Ok(config) = bundle_config(runtime, bundle_id).await
            && let Some(model) = extract_config_string(&config, "evaluator_model")
        {
            return Some(model);
        }
    }
    None
}

/// One goal-mode run.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GoalRunRequest {
    /// Lead session the goal drives.
    pub session: SessionId,
    /// Goal condition.
    pub goal: String,
    /// Iteration cap.
    pub max_iterations: u32,
    /// Wall-clock cap in seconds (`0` uses the default).
    pub max_wall_clock_secs: u64,
    /// Worker agent.
    pub agent: Option<AgentName>,
    /// Worker model.
    pub model: Option<ModelRef>,
    /// `{evaluator_model?, default_model?}`.
    pub config: Value,
}

/// Default `--max-iterations` of `hya goal`.
pub const DEFAULT_MAX_ITERATIONS: u32 = 6;

/// Arguments of the `goal` CLI contribution.
#[derive(serde::Deserialize)]
struct GoalArgs {
    prompt: String,
    #[serde(default)]
    max_iterations: Option<u32>,
    #[serde(default)]
    evaluator_model: Option<String>,
}

/// Bind goal evaluator resources through `runtime` and prepare the cancellable
/// goal driver future.
///
/// # Errors
/// Returns [`CallError`] if a structured goal condition violates
/// the goal contract.
pub async fn prepare_goal<'a>(
    runtime: &'a CallContext<'a>,
    request: GoalRunRequest,
    cancel: CancellationToken,
) -> Result<impl Future<Output = Result<DriverRunOutcome, CallError>> + use<'a>, CallError> {
    prepare(runtime, request, None, cancel).await
}

/// [`prepare_goal`], with the goal registered in `goals` for the whole run so
/// the worker's `goal_complete` call can find and review it.
async fn prepare<'a>(
    runtime: &'a CallContext<'a>,
    request: GoalRunRequest,
    goals: Option<Arc<ActiveGoals>>,
    cancel: CancellationToken,
) -> Result<impl Future<Output = Result<DriverRunOutcome, CallError>> + use<'a>, CallError> {
    validate_goal_condition(&request.goal)?;

    let cli_model = extract_config_string(&request.config, "evaluator_model");
    let config_model = resolve_configured_evaluator_model(runtime).await;
    let default_model = extract_config_string(&request.config, "default_model")
        .or_else(|| request.model.as_ref().map(|m| m.as_str().to_string()));
    let evaluator_model = resolve_evaluator_model(
        cli_model.as_deref(),
        config_model.as_deref(),
        default_model.as_deref(),
    )
    .map(ModelRef::new);

    let system_prompt = resolve_evaluator_system_prompt(runtime).await;
    let fallback: Arc<dyn GoalEvaluator + 'a> = Arc::new(
        ModelGoalEvaluator::new(runtime, evaluator_model).with_system_prompt(system_prompt),
    );
    let has_hook = runtime
        .host()
        .call(
            extension_registry::HAS_HOOK,
            Packet::new(h::HasHookRequest {
                session: Some(request.session.to_string()),
                point: crate::evaluator::EVALUATE_HOOK.into(),
            }),
        )
        .await
        .is_ok_and(|reply| reply.message.present);
    // A bus evaluator can be present even when no legacy hook is installed.
    let evaluator = Arc::new(
        PluginGoalEvaluator::new(runtime, Some(request.session))
            .with_hook_enabled(has_hook)
            .with_fallback(fallback),
    );

    let caps = SafetyCaps {
        max_iterations: request.max_iterations,
        max_wall_clock: if request.max_wall_clock_secs == 0 {
            SafetyCaps::default().max_wall_clock
        } else {
            Duration::from_secs(request.max_wall_clock_secs)
        },
    };

    let gate = GoalGate::new(request.goal.clone(), evaluator);
    let (gate, active, directive) = match goals {
        Some(goals) => {
            let active = goals.begin(request.session, &request.goal);
            (
                gate.with_reviews(request.session, goals),
                Some(active),
                format!("{}\n\n{REPORT_HINT}", request.goal),
            )
        }
        None => (gate, None, request.goal),
    };
    Ok(async move {
        // Held until the run ends: the goal is active exactly that long.
        let _active = active;
        drive(
            runtime,
            request.session,
            request.agent,
            request.model,
            directive,
            gate,
            caps,
            cancel,
        )
        .await
    })
}

/// Native ABI v3 driver `hya/goal:goal`.
#[derive(Debug, Default, Clone)]
pub struct NativeGoalDriver {
    /// Shared with the `goal_complete` tool of the same bundle instance.
    pub goals: Arc<ActiveGoals>,
}

impl driver::Handler<CallContext<'_>, AttachmentData> for NativeGoalDriver {
    async fn run(
        &self,
        runtime: &CallContext<'_>,
        input: Packet<b::RunRequest, AttachmentData>,
    ) -> Result<Packet<b::RunResponse, AttachmentData>, CallError> {
        let args: GoalArgs = decode_body(&input, &input.message.args)?
            .ok_or(hya_bus::status::STATUS_INVALID_ARGUMENT)?;
        let request = input.message;
        let cancel = runtime.cancellation().clone();
        let run = GoalRunRequest {
            session: parse_session(&request.session)?,
            goal: args.prompt,
            max_iterations: args.max_iterations.unwrap_or(DEFAULT_MAX_ITERATIONS),
            max_wall_clock_secs: 1800,
            agent: request.agent.map(AgentName::new),
            model: request.model.as_ref().map(model_ref),
            config: serde_json::json!({ "evaluator_model": args.evaluator_model }),
        };
        let outcome = prepare(runtime, run, Some(Arc::clone(&self.goals)), cancel)
            .await?
            .await?;
        Ok(Packet::new(b::RunResponse {
            stdout: format!("goal outcome: {outcome:?}\n"),
            ..b::RunResponse::default()
        }))
    }
}

/// Body of the bundle API's `POST /start`, sent by the `/goal` command.
#[derive(serde::Deserialize)]
struct StartGoal {
    goal: String,
    #[serde(default)]
    max_iterations: Option<u32>,
}

fn start_goal(body: &Value) -> Result<StartGoal, String> {
    let start: StartGoal =
        serde_json::from_value(body.clone()).map_err(|_| "a goal is required".to_owned())?;
    if start.goal.trim().is_empty() {
        return Err("a goal is required".into());
    }
    validate_goal_condition(&start.goal).map_err(|error| error.message)?;
    Ok(start)
}

/// Runs a goal in an open session for the `/goal` command, on the same path
/// as `hya goal`: the session's own agent works, `goal_complete` reviews.
#[derive(Debug, Default, Clone)]
pub struct GoalRunner {
    /// Shared with the `goal_complete` tool of the same bundle instance.
    pub goals: Arc<ActiveGoals>,
}

impl SessionRunner for GoalRunner {
    fn describe(&self, body: &Value) -> Result<String, String> {
        let start = start_goal(body)?;
        Ok(start.goal.lines().next().unwrap_or_default().to_owned())
    }

    fn run<'a>(
        &'a self,
        runtime: &'a CallContext<'a>,
        session: SessionId,
        body: Value,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<String, CallError>> + Send + 'a>> {
        Box::pin(async move {
            let start = start_goal(&body).map_err(|message| {
                hya_bundle_native_v3::error(hya_bus::status::STATUS_INVALID_ARGUMENT, message)
            })?;
            let run = GoalRunRequest {
                session,
                goal: start.goal,
                max_iterations: start.max_iterations.unwrap_or(DEFAULT_MAX_ITERATIONS),
                max_wall_clock_secs: 0,
                agent: None,
                model: None,
                config: Value::Null,
            };
            let outcome = prepare(runtime, run, Some(Arc::clone(&self.goals)), cancel)
                .await?
                .await?;
            Ok(outcome.describe())
        })
    }
}

fn parse_session(session: &str) -> Result<SessionId, CallError> {
    session.parse::<SessionId>().map_err(|err| {
        hya_bundle_native_v3::error(hya_bus::status::STATUS_INVALID_ARGUMENT, err.to_string())
    })
}
