//! Iteration driver, child worker session executor, and the `hya/loop:loop` driver
//! implementation for `hya/loop`.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use hya_bundle_iteration_driver::DriverRunOutcome;
pub use hya_bundle_iteration_driver::IterationDriver;
use hya_bundle_iteration_driver::session_runs::SessionRunner;
use hya_bundle_native_v3::{
    bundle_config, decode_path,
    session::{get_bundle, publish_extension, session_metadata},
};
use hya_bus::conversion::{decode_body, model, model_ref};
use hya_bus::dispatch::{bundle::driver, host::turn_runner};
use hya_bus::wire::{bundle as b, host as h};
use hya_bus::{AgentName, ModelRef, SessionId};
use hya_bus::{AttachmentData, CallContext, CallError, Packet};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::evaluators::{
    AgentLoopVerifier, DEFAULT_LOOP_PLANNER_SYSTEM, DEFAULT_LOOP_VERIFIER_RUBRIC, HookLoopPlanner,
    HookLoopVerifier, ModelLoopPlanner, RuntimeShouldStopHook,
};
use crate::gate::LoopGate;
use crate::predicate::LoopPredicate;
use crate::service::LoopService;
use crate::types::{
    DEFAULT_LOOP_BUDGET, DEFAULT_MAX_WALL_CLOCK_SECS, HARD_MAX_ITERATIONS, IterationExecutor,
    LOOP_BUNDLE_ID, LoopConfig, LoopPlanner, LoopShouldStopHook, LoopVerifier, SafetyCaps,
    render_transcript, skill_prompt_body, validate_budget,
};

/// [`IterationExecutor`] that runs each loop step in a fresh child session
/// through the host and reads its transcript through
/// the host.
pub struct WorkerSessionExecutor<'a> {
    runtime: &'a CallContext<'a>,
    lead_session: SessionId,
    agent: AgentName,
    model: Option<ModelRef>,
    workdir: Option<PathBuf>,
}

impl<'a> WorkerSessionExecutor<'a> {
    /// Create a worker executor spawning child sessions under `lead_session`.
    #[must_use]
    pub fn new(
        runtime: &'a CallContext<'a>,
        lead_session: SessionId,
        agent: AgentName,
        model: Option<ModelRef>,
        workdir: Option<PathBuf>,
    ) -> Self {
        Self {
            runtime,
            lead_session,
            agent,
            model,
            workdir,
        }
    }
}

#[async_trait]
impl IterationExecutor for WorkerSessionExecutor<'_> {
    async fn run_iteration(
        &self,
        directive: &str,
        cancel: &CancellationToken,
    ) -> Result<String, CallError> {
        let host = self.runtime.host();
        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(hya_bus::status::STATUS_CANCELLED.into()),
            outcome = host.call(turn_runner::SPAWN_SESSION_AND_RUN, Packet::new(h::SpawnSessionAndRunRequest {
                    parent: Some(self.lead_session.to_string()),
                    agent: self.agent.to_string(),
                    model: self.model.as_ref().map(model),
                    workdir: self.workdir.as_ref().map(|path| path.as_os_str().as_encoded_bytes().to_vec()),
                    prompt: directive.into(),
                    ..Default::default()
                })) => outcome?,
        };
        if let Some(message) = outcome.message.error {
            return Err(hya_bundle_native_v3::error(
                hya_bus::status::STATUS_INTERNAL,
                message,
            ));
        }
        render_transcript(self.runtime, parse_session(&outcome.message.session)?).await
    }
}

/// Drive loop iterations with the given gate/executor under safety caps.
///
/// # Errors
/// Propagates executor/gate host errors.
pub async fn drive_loop<'a>(
    executor: &dyn IterationExecutor,
    verifier: Arc<dyn LoopVerifier + 'a>,
    planner: Arc<dyn LoopPlanner + 'a>,
    target: String,
    config: LoopConfig,
    cancel: CancellationToken,
    should_stop: Option<Arc<dyn LoopShouldStopHook + 'a>>,
) -> Result<DriverRunOutcome, CallError> {
    let gate = LoopGate::new(target.clone(), verifier, planner, config.clone())
        .with_should_stop_hook(should_stop);
    let caps = SafetyCaps {
        max_iterations: config.budget,
        max_wall_clock: config.max_wall_clock,
    };
    IterationDriver::new(caps)
        .run(executor, &gate, target, cancel)
        .await
}

/// High-level loop mode entry: validate budget, create child-session worker
/// executor, and drive iterations until a terminal [`DriverRunOutcome`].
///
/// # Errors
/// Returns [`CallError`] on out-of-range budget or propagates
/// host runtime errors.
#[allow(clippy::too_many_arguments)]
pub async fn run_loop<'a>(
    runtime: &'a CallContext<'a>,
    lead_session: SessionId,
    agent: AgentName,
    model: Option<ModelRef>,
    workdir: Option<PathBuf>,
    target: String,
    verifier: Arc<dyn LoopVerifier + 'a>,
    planner: Arc<dyn LoopPlanner + 'a>,
    config: LoopConfig,
    cancel: CancellationToken,
    should_stop: Option<Arc<dyn LoopShouldStopHook + 'a>>,
) -> Result<DriverRunOutcome, CallError> {
    validate_budget(&config)?;
    let executor = WorkerSessionExecutor::new(runtime, lead_session, agent, model, workdir);
    drive_loop(
        &executor,
        verifier,
        planner,
        target,
        config,
        cancel,
        should_stop,
    )
    .await
}

#[derive(Default, Deserialize)]
struct LoopDriverConfigPayload {
    #[serde(default)]
    evaluator_model: Option<String>,
    #[serde(default)]
    stop_when_satisfied: Option<bool>,
    #[serde(default)]
    workdir: Option<PathBuf>,
}

/// Native driver `hya/loop:loop`, behind `hya loop`.
pub struct NativeLoopDriver {
    service: Arc<LoopService>,
    session_bound: bool,
}

impl NativeLoopDriver {
    /// Create a driver backed by `service` for run health/metrics tracking.
    #[must_use]
    pub fn new(service: Arc<LoopService>) -> Self {
        Self {
            service,
            session_bound: true,
        }
    }
}

pub(super) async fn resolve_skill_prompt(
    runtime: &CallContext<'_>,
    skill_id: &str,
    default_prompt: &str,
) -> String {
    if let Ok(Some(bundle)) = get_bundle(runtime, LOOP_BUNDLE_ID).await
        && let Some(skill) = bundle
            .skills()
            .iter()
            .find(|resource| resource.local_id == skill_id)
    {
        return skill_prompt_body(&skill.content).to_string();
    }
    default_prompt.to_string()
}

fn outcome_label(outcome: &DriverRunOutcome) -> &'static str {
    match outcome {
        DriverRunOutcome::Achieved { .. } => "achieved",
        DriverRunOutcome::Capped { .. } => "capped",
        DriverRunOutcome::BudgetLimited { .. } => "budget_limited",
        DriverRunOutcome::Stalled { .. } => "stalled",
        DriverRunOutcome::InvalidCondition { .. } => "invalid_condition",
        DriverRunOutcome::Cancelled => "cancelled",
    }
}

/// One loop-mode run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LoopRunRequest {
    /// Lead session the loop drives.
    pub session: SessionId,
    /// Loop target.
    pub target: String,
    /// Iteration budget.
    pub budget: u32,
    /// Wall-clock cap in seconds (`0` uses the default).
    pub max_wall_clock_secs: u64,
    /// Verifier score that counts as satisfied.
    pub satisfaction_threshold: u8,
    /// Iterations without progress before the loop stalls.
    pub max_no_progress: u32,
    /// Deterministic `--while`/`--until` predicate (`{command, mode, workdir}`).
    pub predicate: Option<Value>,
    /// Worker agent.
    pub agent: Option<AgentName>,
    /// Worker model.
    pub model: Option<ModelRef>,
    /// `{evaluator_model?, stop_when_satisfied?, workdir?}`.
    pub config: Value,
}

/// Arguments of the `hya loop` CLI contribution.
#[derive(Deserialize)]
struct LoopArgs {
    target: String,
    #[serde(default)]
    budget: Option<u32>,
    #[serde(default)]
    max_iterations: Option<u32>,
    #[serde(default, rename = "while")]
    while_command: Option<String>,
    #[serde(default, rename = "until")]
    until_command: Option<String>,
    #[serde(default)]
    evaluator_model: Option<String>,
}

const GOAL_BUNDLE_ID: &str = "hya/goal";

fn extract_evaluator_model(config: &Value, section: &str) -> Option<String> {
    config
        .get(section)
        .and_then(|section| section.get("evaluator_model"))
        .or_else(|| config.get("evaluator_model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_string)
}

/// `loop.evaluator_model` (or a top-level `evaluator_model`) of `hya/loop`'s
/// `config.yml`, falling back to `hya/goal`'s `goal.evaluator_model` (where v1
/// migration writes `goal.evaluator_model`).
async fn configured_evaluator_model(runtime: &CallContext<'_>) -> Option<String> {
    for (bundle_id, section) in [(LOOP_BUNDLE_ID, "loop"), (GOAL_BUNDLE_ID, "goal")] {
        if let Ok(config) = bundle_config(runtime, bundle_id).await
            && let Some(model) = extract_evaluator_model(&config, section)
        {
            return Some(model);
        }
    }
    None
}

impl driver::Handler<CallContext<'_>, AttachmentData> for NativeLoopDriver {
    async fn run(
        &self,
        runtime: &CallContext<'_>,
        input: Packet<b::RunRequest, AttachmentData>,
    ) -> Result<Packet<b::RunResponse, AttachmentData>, CallError> {
        let args: LoopArgs = decode_body(&input, &input.message.args)?
            .ok_or(hya_bus::status::STATUS_INVALID_ARGUMENT)?;
        let request = input.message;
        let cancel = runtime.cancellation().clone();
        let workdir = hya_bundle_native_v3::decode_path(request.workdir);
        let predicate = match (args.while_command, args.until_command) {
            (Some(_), Some(_)) => {
                return Err(hya_bundle_native_v3::error(
                    hya_bus::status::STATUS_INVALID_ARGUMENT,
                    "--while and --until are mutually exclusive; give exactly one loop condition"
                        .to_string(),
                ));
            }
            (Some(command), None) => Some(json!({
                "command": command, "mode": "while", "workdir": workdir,
            })),
            (None, Some(command)) => Some(json!({
                "command": command, "mode": "until", "workdir": workdir,
            })),
            (None, None) => None,
        };
        let budget = args
            .budget
            .or(args.max_iterations)
            .unwrap_or(DEFAULT_LOOP_BUDGET)
            .clamp(1, HARD_MAX_ITERATIONS);
        let evaluator_model = match args.evaluator_model {
            Some(model) => Some(model),
            None => configured_evaluator_model(runtime).await,
        };
        let run = LoopRunRequest {
            session: parse_session(&request.session)?,
            target: args.target,
            budget,
            max_wall_clock_secs: DEFAULT_MAX_WALL_CLOCK_SECS,
            satisfaction_threshold: 90,
            max_no_progress: 3,
            predicate,
            agent: request.agent.map(AgentName::new),
            model: request.model.as_ref().map(model_ref),
            config: json!({
                "evaluator_model": evaluator_model,
                "stop_when_satisfied": true,
                "workdir": workdir,
            }),
        };
        let outcome = self.run_loop(runtime, run, cancel).await?;
        let mut report = b::RunResponse {
            stdout: format!("loop outcome: {outcome:?}\n"),
            ..b::RunResponse::default()
        };
        if let DriverRunOutcome::InvalidCondition { reason, .. } = &outcome {
            report.stderr = format!(
                "warning: the loop condition itself is broken, so this is NOT a success: {reason}\n\
                 Error: loop ended on a broken condition; not a success\n"
            );
            report.exit_code = 1;
        }
        Ok(Packet::new(report))
    }
}

impl NativeLoopDriver {
    /// Run one loop to its terminal outcome.
    ///
    /// # Errors
    /// Invalid budgets or predicates, and host failures.
    pub async fn run_loop<'a>(
        &self,
        runtime: &'a CallContext<'a>,
        request: LoopRunRequest,
        cancel: CancellationToken,
    ) -> Result<DriverRunOutcome, CallError> {
        let extra: LoopDriverConfigPayload = if request.config.is_null() {
            LoopDriverConfigPayload::default()
        } else {
            serde_json::from_value(request.config.clone()).map_err(|error| {
                hya_bundle_native_v3::error(
                    hya_bus::status::STATUS_INVALID_ARGUMENT,
                    format!("invalid loop driver config: {error}"),
                )
            })?
        };
        let session_meta = session_metadata(runtime, request.session)
            .await
            .ok()
            .flatten();
        let workdir = extra
            .workdir
            .or_else(|| {
                session_meta
                    .as_ref()
                    .and_then(|meta| meta.workdir.clone())
                    .map(decode_path)
            })
            .unwrap_or_else(|| PathBuf::from("."));
        let predicate = request
            .predicate
            .as_ref()
            .map(|value| LoopPredicate::from_json_value(value, Path::new(&workdir)))
            .transpose()?;
        let max_wall_clock_secs = if request.max_wall_clock_secs == 0 {
            DEFAULT_MAX_WALL_CLOCK_SECS
        } else {
            request.max_wall_clock_secs
        };
        let config = LoopConfig {
            budget: request.budget,
            max_wall_clock: Duration::from_secs(max_wall_clock_secs),
            stop_when_satisfied: extra.stop_when_satisfied.unwrap_or(true),
            satisfaction_threshold: request.satisfaction_threshold,
            max_no_progress: request.max_no_progress,
            predicate,
        };
        validate_budget(&config)?;

        let agent = request
            .agent
            .or_else(|| {
                session_meta
                    .as_ref()
                    .and_then(|meta| meta.agent.clone().map(AgentName::new))
            })
            .unwrap_or_else(|| AgentName::new("hya-main"));
        let worker_model = request.model.or_else(|| {
            session_meta
                .as_ref()
                .and_then(|meta| meta.model.as_ref().map(model_ref))
        });
        let evaluator_model = match extra
            .evaluator_model
            .filter(|model| !model.trim().is_empty())
        {
            Some(model) => Some(ModelRef::new(model)),
            None => configured_evaluator_model(runtime)
                .await
                .map(ModelRef::new)
                .or_else(|| worker_model.clone()),
        };

        let verifier_rubric = resolve_skill_prompt(
            runtime,
            "loop-verifier-prompt",
            DEFAULT_LOOP_VERIFIER_RUBRIC,
        )
        .await;
        let planner_prompt =
            resolve_skill_prompt(runtime, "loop-planner-prompt", DEFAULT_LOOP_PLANNER_SYSTEM).await;

        // The default verifier is the bundle's own read-only agent. It checks
        // the workspace itself instead of grading the worker's prose.
        let verifier_fallback: Arc<dyn LoopVerifier + 'a> = Arc::new(
            AgentLoopVerifier::new(
                runtime,
                request.session,
                evaluator_model.clone(),
                Some(workdir.clone()),
            )
            .with_rubric(verifier_rubric),
        );
        let planner_fallback: Arc<dyn LoopPlanner + 'a> = Arc::new(
            ModelLoopPlanner::new(runtime, evaluator_model).with_system_prompt(planner_prompt),
        );
        let mut verifier = HookLoopVerifier::new(runtime, request.session, verifier_fallback);
        let mut planner = HookLoopPlanner::new(runtime, request.session, planner_fallback);
        let mut should_stop = RuntimeShouldStopHook::new(runtime, request.session);
        verifier.session_bound = self.session_bound;
        planner.session_bound = self.session_bound;
        should_stop.session_bound = self.session_bound;

        let _run_guard = self.service.enter_run();
        let _ = publish_extension(
            runtime,
            request.session,
            LOOP_BUNDLE_ID,
            "loop.started",
            json!({
                "target": request.target,
                "budget": config.budget,
                "has_predicate": config.predicate.is_some(),
            }),
        )
        .await;

        let result = run_loop(
            runtime,
            request.session,
            agent,
            worker_model,
            Some(workdir),
            request.target,
            Arc::new(verifier),
            Arc::new(planner),
            config,
            cancel,
            Some(Arc::new(should_stop)),
        )
        .await;

        if let Ok(ref outcome) = result {
            let _ = publish_extension(
                runtime,
                request.session,
                LOOP_BUNDLE_ID,
                "loop.finished",
                json!({
                    "outcome": outcome_label(outcome),
                }),
            )
            .await;
        }
        result
    }
}

/// Body of the bundle API's `POST /start`, sent by the `/loop` command.
#[derive(Deserialize)]
struct StartLoop {
    target: String,
    #[serde(default)]
    budget: Option<u32>,
    #[serde(default, rename = "while")]
    while_command: Option<String>,
    #[serde(default, rename = "until")]
    until_command: Option<String>,
}

fn start_loop(body: &Value) -> Result<StartLoop, String> {
    let start: StartLoop =
        serde_json::from_value(body.clone()).map_err(|_| "a target is required".to_owned())?;
    if start.target.trim().is_empty() {
        return Err("a target is required".into());
    }
    if start.while_command.is_some() && start.until_command.is_some() {
        return Err("--while and --until are mutually exclusive".into());
    }
    Ok(start)
}

/// Runs a loop from an open session for the `/loop` command, on the same
/// path as `hya loop`. The session's agent, model and workdir are used.
pub struct LoopRunner {
    driver: NativeLoopDriver,
}

impl LoopRunner {
    /// A runner reporting its runs to `service`.
    #[must_use]
    pub fn new(service: Arc<LoopService>) -> Self {
        Self {
            // The service runs after the API callback has returned. Its host
            // context has no live session token for exact bus contracts.
            driver: NativeLoopDriver {
                service,
                session_bound: false,
            },
        }
    }
}

impl SessionRunner for LoopRunner {
    fn describe(&self, body: &Value) -> Result<String, String> {
        let start = start_loop(body)?;
        Ok(start.target.lines().next().unwrap_or_default().to_owned())
    }

    fn run<'a>(
        &'a self,
        runtime: &'a CallContext<'a>,
        session: SessionId,
        body: Value,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<String, CallError>> + Send + 'a>> {
        Box::pin(async move {
            let start = start_loop(&body).map_err(|message| {
                hya_bundle_native_v3::error(hya_bus::status::STATUS_INVALID_ARGUMENT, message)
            })?;
            let predicate = match (start.while_command, start.until_command) {
                (Some(command), _) => Some(json!({ "command": command, "mode": "while" })),
                (None, Some(command)) => Some(json!({ "command": command, "mode": "until" })),
                (None, None) => None,
            };
            let run = LoopRunRequest {
                session,
                target: start.target,
                budget: start
                    .budget
                    .unwrap_or(DEFAULT_LOOP_BUDGET)
                    .clamp(1, HARD_MAX_ITERATIONS),
                max_wall_clock_secs: DEFAULT_MAX_WALL_CLOCK_SECS,
                satisfaction_threshold: 90,
                max_no_progress: 3,
                predicate,
                agent: None,
                model: None,
                config: Value::Null,
            };
            let outcome = self.driver.run_loop(runtime, run, cancel).await?;
            Ok(outcome.describe())
        })
    }
}

fn parse_session(session: &str) -> Result<SessionId, CallError> {
    session.parse::<SessionId>().map_err(|err| {
        hya_bundle_native_v3::error(hya_bus::status::STATUS_INVALID_ARGUMENT, err.to_string())
    })
}
