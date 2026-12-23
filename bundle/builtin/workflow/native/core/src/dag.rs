//! Workflow DAG preflight, topological scheduling, loop verification, and durable event emission.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use futures::{StreamExt, stream::FuturesUnordered};
use hya_bus::conversion::{model, model_ref};
use hya_bus::dispatch::host::{catalog_reader, model_caller};
use hya_bus::status::*;
use hya_bus::wire::{self as w, host as h};
use hya_bus::{AgentName, CallContext, CallError, ModelRef, Packet, SessionId};
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::compile::{
    CompiledWorkflow, FailurePolicy, MAX_PREDECESSOR_OUTPUT_BYTES, StageEvidence, StageMode,
    VerifySpec, WorkflowStage,
};
use crate::error::WorkflowError;
use crate::events::WorkflowEvent;
use crate::model::{
    WorkflowMemberRole, WorkflowModelAssignment, WorkflowRouteFailureClass, WorkflowRunId,
    WorkflowStageStatus,
};
use crate::reducer::extension_event_parts;
use members::{ActivationStatus, Member, MemberActivation, MemberSpawn};

/// Terminal status of one workflow stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StageStatus {
    /// The Stage has not started.
    Pending,
    /// The Stage finished successfully.
    Done,
    /// The Stage finished with an execution failure.
    Failed,
    /// The activated Stage was cancelled.
    Cancelled,
    /// The Stage never activated (failure policy, predecessor, or cancellation).
    Skipped,
}

impl std::fmt::Display for StageStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pending => write!(f, "pending"),
            Self::Done => write!(f, "done"),
            Self::Failed => write!(f, "failed"),
            Self::Cancelled => write!(f, "cancelled"),
            Self::Skipped => write!(f, "skipped"),
        }
    }
}

/// Lead-visible result of one stage.
#[derive(Clone, Debug, Serialize)]
pub struct StageReport {
    /// Stage id from the definition.
    pub stage: String,
    /// Resolved agent id that ran the stage.
    pub agent: String,
    /// Terminal member status.
    pub status: StageStatus,
    /// Child session carrying the transcript, when the member ran.
    pub session: Option<String>,
    /// Bounded terminal output or failure detail; empty while pending/skipped.
    pub output: String,
}

/// Overall terminal state of a workflow run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowStatus {
    /// Every Stage of the DAG ran successfully.
    Completed,
    /// At least one Stage failed.
    Failed,
    /// The run was cancelled.
    Cancelled,
}

impl std::fmt::Display for WorkflowStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Completed => write!(f, "completed"),
            Self::Failed => write!(f, "failed"),
            Self::Cancelled => write!(f, "cancelled"),
        }
    }
}

/// Result of a full workflow execution: overall status plus one row per stage
/// in declaration order.
#[derive(Clone, Debug, Serialize)]
pub struct WorkflowRunReport {
    /// Overall terminal state.
    pub status: WorkflowStatus,
    /// One row per compiled Stage; unstarted Stages are skipped.
    pub stages: Vec<StageReport>,
}

/// One configured route candidate in the multi-agent API's JSON format.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ResolvedModelRouteCandidate {
    /// Candidate model.
    pub model: ModelRef,
    /// Canonical reasoning effort.
    pub reasoning: String,
}

/// Selected route with fallback candidates in declaration order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ResolvedModelRoute {
    /// All candidates.
    pub candidates: Vec<ResolvedModelRouteCandidate>,
    /// Index of the selected candidate.
    pub selected_index: usize,
}

impl ResolvedModelRoute {
    /// The selected candidate, when the host selected an in-range index.
    #[must_use]
    pub fn selected(&self) -> Option<&ResolvedModelRouteCandidate> {
        self.candidates.get(self.selected_index)
    }
}

impl TryFrom<h::ResolvedModelRoute> for ResolvedModelRoute {
    type Error = CallError;

    fn try_from(route: h::ResolvedModelRoute) -> Result<Self, Self::Error> {
        Ok(Self {
            selected_index: usize::try_from(route.selected_index).map_err(|_| STATUS_INTERNAL)?,
            candidates: route
                .candidates
                .into_iter()
                .map(|entry| {
                    Ok(ResolvedModelRouteCandidate {
                        model: model_ref(&entry.model.ok_or(STATUS_INTERNAL)?),
                        reasoning: entry.reasoning.ok_or(STATUS_INTERNAL)?,
                    })
                })
                .collect::<Result<_, CallError>>()?,
        })
    }
}

// This response is JSON from the v2 supervisor and uses the durable failure enum.
#[derive(Debug, serde::Deserialize)]
pub(crate) struct TurnRouteOutcome {
    step: u32,
    candidate_index: u32,
    model: ModelRef,
    reasoning: String,
    failure_class: WorkflowRouteFailureClass,
}

/// Fully preflighted Workflow execution.
pub struct PreparedWorkflowRun {
    lead: SessionId,
    caller: AgentName,
    workflow: CompiledWorkflow,
    inputs: BTreeMap<String, String>,
    worker_routes: Vec<Option<ResolvedModelRoute>>,
    verifier_routes: Vec<Option<ResolvedModelRoute>>,
    durable_run: Option<WorkflowRunId>,
    actor_claim: Option<w::SessionFence>,
}

impl PreparedWorkflowRun {
    /// Return the prepared worker route for a Stage, when explicitly assigned.
    #[must_use]
    pub fn worker_route(&self, stage_index: usize) -> Option<&ResolvedModelRoute> {
        self.worker_routes.get(stage_index)?.as_ref()
    }

    /// Return the prepared verifier route for a Stage, when explicitly assigned.
    #[must_use]
    pub fn verifier_route(&self, stage_index: usize) -> Option<&ResolvedModelRoute> {
        self.verifier_routes.get(stage_index)?.as_ref()
    }

    /// Whether any Stage has an explicit worker or verifier route.
    #[must_use]
    pub fn has_explicit_routes(&self) -> bool {
        self.worker_routes.iter().any(Option::is_some)
            || self.verifier_routes.iter().any(Option::is_some)
    }

    /// Execute the already-validated DAG; registrations consume live capacity.
    ///
    /// # Errors
    /// Returns rendering or governed Stage execution failures.
    pub async fn execute(
        self,
        runtime: &CallContext<'_>,
        cancel: CancellationToken,
    ) -> Result<WorkflowRunReport, WorkflowError> {
        let Self {
            lead,
            caller,
            workflow,
            inputs,
            worker_routes,
            verifier_routes,
            durable_run,
            actor_claim,
        } = self;
        let workflow = Arc::new(workflow);
        let inputs = Arc::new(inputs);
        let worker_routes: Arc<[Option<ResolvedModelRoute>]> = Arc::from(worker_routes);
        let verifier_routes: Arc<[Option<ResolvedModelRoute>]> = Arc::from(verifier_routes);

        let actor_claim = actor_claim.as_ref();

        let plan = workflow.plan();
        let name = workflow.definition().name();
        let mut reports: Vec<StageReport> = plan.stages().iter().map(pending_report).collect();
        let mut actors: BTreeMap<String, Member> = BTreeMap::new();
        let mut registered: Vec<Member> = Vec::new();
        let run_cancel = cancel.child_token();
        let mut running = FuturesUnordered::new();

        let result = async {
            let mut remaining = plan
                .stages()
                .iter()
                .map(|stage| stage.predecessor_indices().len())
                .collect::<Vec<_>>();
            let mut successors = vec![Vec::new(); reports.len()];
            for (index, stage) in plan.stages().iter().enumerate() {
                for &predecessor in stage.predecessor_indices() {
                    successors[predecessor].push(index);
                }
            }
            let mut ready = remaining
                .iter()
                .enumerate()
                .filter_map(|(index, &count)| (count == 0).then_some(index))
                .collect::<BTreeSet<_>>();
            let mut busy_actors = BTreeSet::new();
            let mut failed = false;

            loop {
                let admit = !(run_cancel.is_cancelled()
                    || failed && workflow.definition().on_failure() == FailurePolicy::FailFast);
                if admit {
                    let candidates = ready.iter().copied().collect::<Vec<_>>();
                    let mut pending_spawns = Vec::new();
                    for index in candidates {
                        if run_cancel.is_cancelled() {
                            break;
                        }
                        let stage = &plan.stages()[index];
                        if stage
                            .actor()
                            .is_some_and(|actor| busy_actors.contains(actor))
                        {
                            continue;
                        }
                        ready.remove(&index);
                        if stage
                            .predecessor_indices()
                            .iter()
                            .any(|&predecessor| reports[predecessor].status != StageStatus::Done)
                        {
                            reports[index].status = StageStatus::Skipped;
                            if let Some(run) = durable_run {
                                append_workflow_event(
                                    runtime,
                                    actor_claim,
                                    WorkflowEvent::WorkflowStageFinished {
                                        session: lead,
                                        run,
                                        stage: stage.id().to_string(),
                                        status: WorkflowStageStatus::Skipped,
                                    },
                                )
                                .await?;
                            }
                            for &successor in &successors[index] {
                                remaining[successor] -= 1;
                                if remaining[successor] == 0 {
                                    ready.insert(successor);
                                }
                            }
                            continue;
                        }

                        let stage_evidence =
                            reports.iter().map(report_evidence).collect::<Vec<_>>();
                        let rendered = workflow.render_stage(index, &inputs, &stage_evidence)?;
                        if let Some(run) = durable_run {
                            append_workflow_event(
                                runtime,
                                actor_claim,
                                WorkflowEvent::WorkflowStageStarted {
                                    session: lead,
                                    run,
                                    stage: stage.id().to_string(),
                                },
                            )
                            .await?;
                        }

                        let existing = stage.actor().and_then(|key| actors.get(key)).cloned();
                        let member_handle = if let Some(handle) = existing {
                            handle
                        } else {
                            let label = match stage.actor() {
                                Some(key) => format!("Workflow {name} resident actor `{key}`"),
                                None => format!("Workflow {name} / stage {}", stage.id()),
                            };
                            let spawned = members::spawn(
                                runtime,
                                MemberSpawn {
                                    parent: lead,
                                    caller: caller.clone(),
                                    agent: AgentName::new(stage.agent()),
                                    label,
                                    route: worker_routes[index].clone(),
                                    system_context: Some(rendered.system_context().to_string()),
                                },
                            )
                            .await
                            .map_err(map_spawn_host_error)?;
                            registered.push(spawned.clone());
                            if let Some(key) = stage.actor() {
                                actors.insert(key.to_string(), spawned.clone());
                            }
                            spawned
                        };

                        if let Some(run) = durable_run {
                            append_workflow_event(
                                runtime,
                                actor_claim,
                                WorkflowEvent::WorkflowStageMemberLinked {
                                    session: lead,
                                    run,
                                    stage: stage.id().to_string(),
                                    member: member_handle.member,
                                    role: WorkflowMemberRole::Worker,
                                    iteration: 0,
                                },
                            )
                            .await?;
                        }
                        if let Some(key) = stage.actor() {
                            busy_actors.insert(key);
                        }

                        pending_spawns.push((index, member_handle, rendered));
                    }

                    for (index, member_handle, rendered) in pending_spawns {
                        let workflow = Arc::clone(&workflow);
                        let caller = caller.clone();
                        let worker_route = worker_routes[index].clone();
                        let verifier_route = verifier_routes[index].clone();
                        let stage_cancel = run_cancel.child_token();

                        running.push(async move {
                            let name = workflow.definition().name();
                            let stage = &workflow.plan().stages()[index];
                            let result = async {
                                let mut report = activate_stage(
                                    runtime,
                                    lead,
                                    stage,
                                    &member_handle,
                                    rendered.directive().to_string(),
                                    rendered.system_context().to_string(),
                                    worker_route.clone(),
                                    durable_run,
                                    actor_claim,
                                    stage_cancel.clone(),
                                )
                                .await?;

                                if let Some(verify) = stage.verify()
                                    && report.status == StageStatus::Done
                                {
                                    match drive_loop_stage(
                                        runtime,
                                        lead,
                                        &caller,
                                        name,
                                        stage,
                                        verify,
                                        rendered.directive(),
                                        rendered.system_context(),
                                        rendered
                                            .verification_condition()
                                            .unwrap_or_else(|| verify.until()),
                                        &member_handle,
                                        worker_route,
                                        verifier_route,
                                        report.clone(),
                                        durable_run,
                                        actor_claim,
                                        stage_cancel.clone(),
                                    )
                                    .await
                                    {
                                        Ok(completed) => report = completed,
                                        Err(error @ WorkflowError::CapacityExceeded(_)) => {
                                            return Err(error);
                                        }
                                        Err(WorkflowError::Host(err))
                                            if matches!(
                                                err.code,
                                                STATUS_INTERNAL | STATUS_UNAVAILABLE
                                            ) =>
                                        {
                                            return Err(WorkflowError::Host(err));
                                        }
                                        Err(error) => {
                                            report.status = if stage_cancel.is_cancelled() {
                                                StageStatus::Cancelled
                                            } else {
                                                StageStatus::Failed
                                            };
                                            report.output =
                                                clamp(format!("loop Stage failed: {error}"));
                                        }
                                    }
                                }
                                Ok::<_, WorkflowError>((index, report))
                            }
                            .await;

                            if stage.actor().is_none() {
                                members::end(runtime, lead, &member_handle).await?;
                            }
                            result
                        });
                    }
                }

                let Some(joined) = running.next().await else {
                    if admit && !ready.is_empty() {
                        continue;
                    }
                    break;
                };
                let (index, report) = joined?;
                if let Some(key) = plan.stages()[index].actor() {
                    busy_actors.remove(key);
                }
                failed |= report.status == StageStatus::Failed;

                if let Some(run) = durable_run {
                    append_workflow_event(
                        runtime,
                        actor_claim,
                        WorkflowEvent::WorkflowStageFinished {
                            session: lead,
                            run,
                            stage: report.stage.clone(),
                            status: protocol_stage_status(report.status),
                        },
                    )
                    .await?;
                }
                reports[index] = report;
                for &successor in &successors[index] {
                    remaining[successor] -= 1;
                    if remaining[successor] == 0 {
                        ready.insert(successor);
                    }
                }
            }

            for report in &mut reports {
                if report.status == StageStatus::Pending {
                    report.status = StageStatus::Skipped;
                    if let Some(run) = durable_run {
                        append_workflow_event(
                            runtime,
                            actor_claim,
                            WorkflowEvent::WorkflowStageFinished {
                                session: lead,
                                run,
                                stage: report.stage.clone(),
                                status: WorkflowStageStatus::Skipped,
                            },
                        )
                        .await?;
                    }
                }
            }
            if run_cancel.is_cancelled() {
                return Ok(WorkflowRunReport {
                    status: WorkflowStatus::Cancelled,
                    stages: reports,
                });
            }
            let status = if reports
                .iter()
                .any(|report| report.status == StageStatus::Failed)
            {
                WorkflowStatus::Failed
            } else {
                WorkflowStatus::Completed
            };
            Ok(WorkflowRunReport {
                status,
                stages: reports,
            })
        }
        .await;

        if result.is_err() {
            run_cancel.cancel();
            while running.next().await.is_some() {}
        }
        let settled = if matches!(&result, Ok(report) if report.status == WorkflowStatus::Completed)
        {
            // Resident actors stay parked for reuse; the run no longer waits on them.
            let mut released = Ok(());
            for member in actors.values() {
                released = released.and(members::release(runtime, lead, member).await);
            }
            released
        } else {
            futures::future::join_all(
                registered
                    .iter()
                    .map(|member| members::end(runtime, lead, member)),
            )
            .await
            .into_iter()
            .collect::<Result<(), CallError>>()
        };
        settled?;
        result
    }
}

/// Preflight and validate one compiled Workflow before any child or durable side effects.
///
/// # Errors
/// Returns validation, authorization, route, capacity, or host failures.
pub async fn prepare_workflow_run(
    runtime: &CallContext<'_>,
    lead: SessionId,
    caller: AgentName,
    workflow: &CompiledWorkflow,
    inputs: BTreeMap<String, String>,
    durable_run: Option<WorkflowRunId>,
    actor_claim: Option<w::SessionFence>,
) -> Result<PreparedWorkflowRun, WorkflowError> {
    workflow.validate_inputs(&inputs)?;
    let plan = workflow.plan();
    let name = workflow.definition().name();
    let wanted = worst_case_admission_units(plan.stages());

    let mut worker_routes = Vec::with_capacity(plan.stages().len());
    let mut verifier_routes = Vec::with_capacity(plan.stages().len());

    for stage in plan.stages() {
        authorize_stage_agent(runtime, lead, &caller, stage.agent()).await?;
        let worker_route =
            resolve_optional_route(runtime, name, stage.agent(), "worker", stage.model()).await?;
        worker_routes.push(worker_route);

        let verifier_route = if let Some(verify) = stage.verify() {
            authorize_stage_agent(runtime, lead, &caller, verify.agent()).await?;
            resolve_optional_route(runtime, name, verify.agent(), "verifier", verify.model())
                .await?
        } else {
            None
        };
        verifier_routes.push(verifier_route);
    }

    validate_resolved_semantics(name, plan.stages(), &worker_routes)?;
    members::preflight(runtime, lead, wanted)
        .await
        .map_err(|error| map_preflight_capacity_error(name, error))?;

    Ok(PreparedWorkflowRun {
        lead,
        caller,
        workflow: workflow.clone(),
        inputs,
        worker_routes,
        verifier_routes,
        durable_run,
        actor_claim,
    })
}

async fn authorize_stage_agent(
    runtime: &CallContext<'_>,
    lead: SessionId,
    caller: &AgentName,
    agent_id: &str,
) -> Result<(), WorkflowError> {
    runtime
        .host()
        .call(
            catalog_reader::AUTHORIZE_AGENT_RUN,
            Packet::new(h::AuthorizeAgentRunRequest {
                session: lead.to_string(),
                caller: caller.to_string(),
                agent: agent_id.into(),
            }),
        )
        .await
        .map(drop)
        .map_err(|error| match error.code {
            STATUS_PERMISSION_DENIED | STATUS_NOT_FOUND => WorkflowError::Unauthorized {
                caller: caller.to_string(),
                agent_id: agent_id.to_string(),
                detail: error.message,
            },
            _ => WorkflowError::Host(error),
        })
}

async fn resolve_optional_route(
    runtime: &CallContext<'_>,
    workflow: &str,
    stage: &str,
    role: &str,
    assignment: Option<&WorkflowModelAssignment>,
) -> Result<Option<ResolvedModelRoute>, WorkflowError> {
    let Some(assignment) = assignment else {
        return Ok(None);
    };
    let mut entries = Vec::with_capacity(1 + assignment.fallback().len());
    entries.push(h::ModelRouteEntry {
        model: Some(model(&ModelRef::new(assignment.id()))),
        reasoning: assignment.reasoning().map(str::to_string),
    });
    for candidate in assignment.fallback() {
        entries.push(h::ModelRouteEntry {
            model: Some(model(&ModelRef::new(candidate.id()))),
            reasoning: candidate.reasoning().map(str::to_string),
        });
    }
    for (index, entry) in entries.iter().enumerate() {
        let id = entry.model.as_ref().map(model_ref).unwrap_or_default();
        if id.as_str().contains('#') || id.as_str().trim().is_empty() {
            return Err(WorkflowError::Invalid {
                workflow: workflow.to_string(),
                detail: format!(
                    "Stage `{stage}` {role} route has invalid model id at index {index}"
                ),
            });
        }
    }
    let resolved = runtime
        .host()
        .call(
            model_caller::RESOLVE_MODEL_ROUTE,
            Packet::new(h::ResolveModelRouteRequest {
                candidates: entries,
            }),
        )
        .await
        .map_err(|error| match error.code {
            STATUS_INVALID_ARGUMENT | STATUS_NOT_FOUND => WorkflowError::Invalid {
                workflow: workflow.to_string(),
                detail: format!("Stage `{stage}` {role} route: {}", error.message),
            },
            _ => WorkflowError::Host(error),
        })?
        .message;
    let resolved = ResolvedModelRoute::try_from(resolved)?;
    if resolved.selected().is_none() {
        return Err(WorkflowError::Invalid {
            workflow: workflow.to_string(),
            detail: format!("Stage `{stage}` {role} route selected no candidate"),
        });
    }
    Ok(Some(resolved))
}

fn validate_resolved_semantics(
    workflow: &str,
    stages: &[WorkflowStage],
    worker_routes: &[Option<ResolvedModelRoute>],
) -> Result<(), WorkflowError> {
    let mut actor_routes: BTreeMap<&str, Option<&ResolvedModelRoute>> = BTreeMap::new();
    for (stage, route) in stages.iter().zip(worker_routes) {
        if let Some(actor) = stage.actor() {
            if let Some(existing) = actor_routes.get(actor) {
                if *existing != route.as_ref() {
                    return Err(WorkflowError::Invalid {
                        workflow: workflow.to_string(),
                        detail: format!(
                            "Stages sharing actor `{actor}` must use an identical effective worker route"
                        ),
                    });
                }
            } else {
                actor_routes.insert(actor, route.as_ref());
            }
        }
        if stage.actor().is_some() && stage.mode() == StageMode::Loop {
            return Err(WorkflowError::Invalid {
                workflow: workflow.to_string(),
                detail: format!("Stage `{}` cannot combine actor and loop modes", stage.id()),
            });
        }
    }
    Ok(())
}

fn worst_case_admission_units(stages: &[WorkflowStage]) -> u64 {
    stages.iter().fold(0_u64, |total, stage| {
        let units = match stage.verify() {
            Some(verify) => u64::from(verify.max_iterations()).saturating_mul(2),
            None => 1,
        };
        total.saturating_add(units)
    })
}

fn map_preflight_capacity_error(workflow: &str, error: CallError) -> WorkflowError {
    match error.code {
        STATUS_INVALID_ARGUMENT if error.message.contains("depth") => WorkflowError::MaxDepth,
        STATUS_INVALID_ARGUMENT => WorkflowError::Invalid {
            workflow: workflow.to_string(),
            detail: error.message,
        },
        STATUS_UNAVAILABLE | STATUS_ABORTED => WorkflowError::CapacityExceeded(error.message),
        _ => WorkflowError::Host(error),
    }
}

fn map_spawn_host_error(error: CallError) -> WorkflowError {
    match error.code {
        STATUS_UNAVAILABLE | STATUS_ABORTED => WorkflowError::CapacityExceeded(error.message),
        _ => WorkflowError::Host(error),
    }
}

#[allow(clippy::too_many_arguments)]
async fn activate_stage(
    runtime: &CallContext<'_>,
    lead: SessionId,
    stage: &WorkflowStage,
    member: &Member,
    directive: String,
    system_context: String,
    route: Option<ResolvedModelRoute>,
    durable_run: Option<WorkflowRunId>,
    actor_claim: Option<&w::SessionFence>,
    cancel: CancellationToken,
) -> Result<StageReport, WorkflowError> {
    if cancel.is_cancelled() {
        return Ok(StageReport {
            stage: stage.id().to_string(),
            agent: stage.agent().to_string(),
            status: StageStatus::Cancelled,
            session: Some(member.session.to_string()),
            output: "Workflow activation cancelled".into(),
        });
    }
    let outcome = members::activate(
        runtime,
        MemberActivation {
            parent: lead,
            member: member.clone(),
            directive,
            system_context,
            route,
        },
        cancel,
    )
    .await;
    match outcome {
        Ok(outcome) => {
            if let Some(run) = durable_run {
                persist_route_outcomes(
                    runtime,
                    actor_claim,
                    lead,
                    run,
                    stage.id(),
                    member.member,
                    WorkflowMemberRole::Worker,
                    0,
                    &outcome.route_outcomes,
                )
                .await?;
            }
            let status = match outcome.status {
                ActivationStatus::Done => StageStatus::Done,
                ActivationStatus::Failed => StageStatus::Failed,
                ActivationStatus::Cancelled => StageStatus::Cancelled,
            };
            let output = if status == StageStatus::Cancelled && outcome.output_text.is_empty() {
                "Workflow activation cancelled".to_string()
            } else {
                clamp(outcome.output_text)
            };
            Ok(StageReport {
                stage: stage.id().to_string(),
                agent: stage.agent().to_string(),
                status,
                session: Some(member.session.to_string()),
                output,
            })
        }
        Err(err) if err.code == STATUS_CANCELLED => Ok(StageReport {
            stage: stage.id().to_string(),
            agent: stage.agent().to_string(),
            status: StageStatus::Cancelled,
            session: Some(member.session.to_string()),
            output: "Workflow activation cancelled".into(),
        }),
        Err(error) if matches!(error.code, STATUS_INTERNAL | STATUS_UNAVAILABLE) => {
            Err(WorkflowError::Host(error))
        }
        Err(error) => Ok(StageReport {
            stage: stage.id().to_string(),
            agent: stage.agent().to_string(),
            status: StageStatus::Failed,
            session: Some(member.session.to_string()),
            output: clamp(error.to_string()),
        }),
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_loop_stage(
    runtime: &CallContext<'_>,
    lead: SessionId,
    caller: &AgentName,
    workflow_name: &str,
    stage: &WorkflowStage,
    verify: &VerifySpec,
    directive: &str,
    system_context: &str,
    verification_condition: &str,
    worker: &Member,
    worker_route: Option<ResolvedModelRoute>,
    verifier_route: Option<ResolvedModelRoute>,
    mut report: StageReport,
    durable_run: Option<WorkflowRunId>,
    actor_claim: Option<&w::SessionFence>,
    cancel: CancellationToken,
) -> Result<StageReport, WorkflowError> {
    let max_iterations = verify.max_iterations().max(1);
    let mut latest_output = report.output.clone();
    let mut next_directive =
        format!("{directive}\nContinue working toward the verified condition.");
    let label = format!("Workflow {workflow_name} / {}", stage.id());

    for iteration in 0..max_iterations {
        if cancel.is_cancelled() {
            report.status = StageStatus::Cancelled;
            report.output = format!("{}\n\n[loop cancelled]", clamp(latest_output));
            return Ok(report);
        }

        if iteration > 0 {
            if let Some(run) = durable_run {
                append_workflow_event(
                    runtime,
                    actor_claim,
                    WorkflowEvent::WorkflowStageMemberLinked {
                        session: lead,
                        run,
                        stage: stage.id().to_string(),
                        member: worker.member,
                        role: WorkflowMemberRole::Worker,
                        iteration,
                    },
                )
                .await?;
            }
            let worker_outcome = members::activate(
                runtime,
                MemberActivation {
                    parent: lead,
                    member: worker.clone(),
                    directive: next_directive.clone(),
                    system_context: system_context.to_string(),
                    route: worker_route.clone(),
                },
                cancel.clone(),
            )
            .await?;
            if let Some(run) = durable_run {
                persist_route_outcomes(
                    runtime,
                    actor_claim,
                    lead,
                    run,
                    stage.id(),
                    worker.member,
                    WorkflowMemberRole::Worker,
                    iteration,
                    &worker_outcome.route_outcomes,
                )
                .await?;
            }
            match worker_outcome.status {
                ActivationStatus::Done => {
                    latest_output = worker_outcome.output_text;
                }
                ActivationStatus::Cancelled => {
                    report.status = StageStatus::Cancelled;
                    report.output = format!("{}\n\n[loop cancelled]", clamp(latest_output));
                    return Ok(report);
                }
                ActivationStatus::Failed => {
                    report.status = StageStatus::Failed;
                    report.output = clamp(worker_outcome.output_text);
                    return Ok(report);
                }
            }
        }

        // Independent verifier judgment: spawn a fresh verifier member, run it, and end it.
        if cancel.is_cancelled() {
            report.status = StageStatus::Cancelled;
            report.output = format!("{}\n\n[loop cancelled]", clamp(latest_output));
            return Ok(report);
        }
        let verifier_handle = members::spawn(
            runtime,
            MemberSpawn {
                parent: lead,
                caller: caller.clone(),
                agent: AgentName::new(verify.agent()),
                label: format!("{label} verify"),
                route: verifier_route.clone(),
                system_context: Some(system_context.to_string()),
            },
        )
        .await
        .map_err(map_spawn_host_error)?;

        let verifier_result = async {
            if let Some(run) = durable_run {
                append_workflow_event(
                    runtime,
                    actor_claim,
                    WorkflowEvent::WorkflowStageMemberLinked {
                        session: lead,
                        run,
                        stage: stage.id().to_string(),
                        member: verifier_handle.member,
                        role: WorkflowMemberRole::Verifier,
                        iteration,
                    },
                )
                .await?;
            }
            // The worker's output is its own account of the work and may be cut
            // short here, so the verifier is told to check the workspace itself.
            let judge_directive = format!(
                "You are an independent verifier with no stake in the work. Decide whether \
                 the condition below holds now.\n\
                 CONDITION: {verification_condition}\n\n\
                 The worker's latest output follows. It is a claim, not evidence, and it may \
                 be truncated. Inspect the workspace yourself and run the checks the condition \
                 names. Do not modify anything.\n\nLATEST WORKER OUTPUT:\n{}\n\n\
                 End your reply with one JSON object: {{\"met\": true|false, \"reason\": \"...\"}}. \
                 Name in `reason` what you checked. If you could not confirm the condition, \
                 answer met=false.",
                clamp(latest_output.clone())
            );
            let outcome = members::activate(
                runtime,
                MemberActivation {
                    parent: lead,
                    member: verifier_handle.clone(),
                    directive: judge_directive,
                    system_context: system_context.to_string(),
                    route: verifier_route.clone(),
                },
                cancel.clone(),
            )
            .await?;
            if let Some(run) = durable_run {
                persist_route_outcomes(
                    runtime,
                    actor_claim,
                    lead,
                    run,
                    stage.id(),
                    verifier_handle.member,
                    WorkflowMemberRole::Verifier,
                    iteration,
                    &outcome.route_outcomes,
                )
                .await?;
            }
            Ok::<_, WorkflowError>(outcome)
        }
        .await;

        members::end(runtime, lead, &verifier_handle).await?;

        let verifier_outcome = verifier_result?;
        match verifier_outcome.status {
            ActivationStatus::Cancelled => {
                report.status = StageStatus::Cancelled;
                report.output = format!("{}\n\n[loop cancelled]", clamp(latest_output));
                return Ok(report);
            }
            ActivationStatus::Failed => {
                report.status = StageStatus::Failed;
                report.output = clamp(verifier_outcome.output_text);
                return Ok(report);
            }
            ActivationStatus::Done => {}
        }

        let verdict = parse_verdict(&verifier_outcome.output_text);
        if verdict.met {
            report.output = format!("{}\n\n[verified: {}]", clamp(latest_output), verdict.reason);
            return Ok(report);
        }
        next_directive = format!(
            "{verification_condition}\n\nThe verifier reports the condition is not yet met: {}\n\
             Continue working toward it.",
            verdict.reason
        );
    }

    // The condition was never verified, so the stage did not succeed.
    report.status = StageStatus::Failed;
    report.output = format!(
        "{}\n\n[loop capped after {max_iterations} iterations without verification]",
        clamp(latest_output)
    );
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
async fn persist_route_outcomes(
    runtime: &CallContext<'_>,
    actor_claim: Option<&w::SessionFence>,
    session: SessionId,
    run: WorkflowRunId,
    stage: &str,
    member: hya_bus::MemberId,
    role: WorkflowMemberRole,
    iteration: u32,
    outcomes: &[TurnRouteOutcome],
) -> Result<(), WorkflowError> {
    for outcome in outcomes {
        append_workflow_event(
            runtime,
            actor_claim,
            WorkflowEvent::WorkflowStageRouteOutcome {
                session,
                run,
                stage: stage.to_string(),
                member,
                role,
                iteration,
                step: outcome.step,
                candidate_index: outcome.candidate_index,
                model: outcome.model.clone(),
                reasoning: outcome.reasoning.clone(),
                failure_class: outcome.failure_class,
            },
        )
        .await?;
    }
    Ok(())
}

async fn append_workflow_event(
    runtime: &CallContext<'_>,
    actor_claim: Option<&w::SessionFence>,
    event: WorkflowEvent,
) -> Result<(), WorkflowError> {
    let (session, bundle, kind, payload) = extension_event_parts(event)?;
    crate::rpc::append_workflow(runtime, session, bundle, kind, payload, actor_claim).await?;
    Ok(())
}

const fn protocol_stage_status(status: StageStatus) -> WorkflowStageStatus {
    match status {
        StageStatus::Pending => WorkflowStageStatus::Pending,
        StageStatus::Done => WorkflowStageStatus::Completed,
        StageStatus::Failed => WorkflowStageStatus::Failed,
        StageStatus::Cancelled => WorkflowStageStatus::Cancelled,
        StageStatus::Skipped => WorkflowStageStatus::Skipped,
    }
}

fn pending_report(stage: &WorkflowStage) -> StageReport {
    StageReport {
        stage: stage.id().to_string(),
        agent: stage.agent().to_string(),
        status: StageStatus::Pending,
        session: None,
        output: String::new(),
    }
}

fn report_evidence(report: &StageReport) -> Option<StageEvidence<'_>> {
    (report.status == StageStatus::Done).then_some(StageEvidence::new(&report.output))
}

/// Clamp predecessor/transcript output to `MAX_PREDECESSOR_OUTPUT_BYTES` on a UTF-8 boundary.
pub(crate) fn clamp(mut text: String) -> String {
    if text.len() <= MAX_PREDECESSOR_OUTPUT_BYTES {
        return text;
    }
    let mut end = MAX_PREDECESSOR_OUTPUT_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}

struct Verdict {
    met: bool,
    reason: String,
}

fn parse_verdict(text: &str) -> Verdict {
    let verdict = hya_bundle_native_v3::session::parse_final_verdict(text, |json| {
        serde_json::from_str::<serde_json::Value>(json)
            .ok()
            .filter(|value| value.get("met").is_some_and(serde_json::Value::is_boolean))
    });
    match verdict {
        Some(value) => Verdict {
            met: value["met"].as_bool().unwrap_or(false),
            reason: value
                .get("reason")
                .and_then(|v| v.as_str())
                .unwrap_or("no reason given")
                .to_string(),
        },
        None => Verdict {
            met: false,
            reason: "verifier returned malformed output".to_string(),
        },
    }
}

/// The `hya/multi-agent` member endpoints Workflow drives its stages
/// through (session scope = the lead; the lead's fence is its own claim).
pub(crate) mod members {
    use super::{ResolvedModelRoute, TurnRouteOutcome};
    use hya_bundle_native_v3::{error, session::invoke_bundle_api};
    use hya_bus::status::*;
    use hya_bus::wire::HttpMethod;
    use hya_bus::{AgentName, CallContext, CallError, MemberId, SessionId};
    use serde::Deserialize;
    use serde_json::{Value, json};
    use tokio_util::sync::CancellationToken;

    const MULTI_AGENT: &str = "hya.api/multi-agent";

    /// A parked member `POST /members/spawn` created under the lead.
    #[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
    pub(crate) struct Member {
        /// Member session.
        pub(crate) session: SessionId,
        /// Team handle.
        pub(crate) handle: String,
        /// Member row on the lead's log.
        pub(crate) member: MemberId,
    }

    /// `POST /members/spawn` inputs.
    pub(crate) struct MemberSpawn {
        pub(crate) parent: SessionId,
        pub(crate) caller: AgentName,
        pub(crate) agent: AgentName,
        pub(crate) label: String,
        pub(crate) route: Option<ResolvedModelRoute>,
        pub(crate) system_context: Option<String>,
    }

    /// `POST /members/{member}/activate` inputs.
    pub(crate) struct MemberActivation {
        pub(crate) parent: SessionId,
        pub(crate) member: Member,
        pub(crate) directive: String,
        pub(crate) system_context: String,
        pub(crate) route: Option<ResolvedModelRoute>,
    }

    /// How one activation ended.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub(crate) enum ActivationStatus {
        Done,
        Failed,
        Cancelled,
    }

    /// `POST /members/{member}/activate` reply.
    #[derive(Debug, Deserialize)]
    pub(crate) struct ActivationOutcome {
        pub(crate) status: ActivationStatus,
        pub(crate) output_text: String,
        pub(crate) route_outcomes: Vec<TurnRouteOutcome>,
    }

    async fn call(
        runtime: &CallContext<'_>,
        lead: SessionId,
        method: HttpMethod,
        path: String,
        body: Value,
    ) -> Result<Value, CallError> {
        let (status, body) =
            invoke_bundle_api(runtime, MULTI_AGENT, method, lead, path, body).await?;
        if (200..300).contains(&status) {
            return Ok(body);
        }
        let message = body
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("hya/multi-agent refused the request");
        let code = match status {
            400 => STATUS_INVALID_ARGUMENT,
            403 => STATUS_PERMISSION_DENIED,
            404 => STATUS_NOT_FOUND,
            409 => STATUS_ABORTED,
            499 => STATUS_CANCELLED,
            503 => STATUS_UNAVAILABLE,
            _ => STATUS_INTERNAL,
        };
        Err(error(code, message))
    }

    fn decode<T: serde::de::DeserializeOwned>(body: Value) -> Result<T, CallError> {
        serde_json::from_value(body).map_err(|err| {
            error(
                STATUS_INTERNAL,
                format!("hya/multi-agent member reply: {err}"),
            )
        })
    }

    /// `POST /members/preflight`: depth and capacity for `wanted` members.
    pub(crate) async fn preflight(
        runtime: &CallContext<'_>,
        lead: SessionId,
        wanted: u64,
    ) -> Result<(), CallError> {
        call(
            runtime,
            lead,
            HttpMethod::Post,
            "/members/preflight".into(),
            json!({ "wanted": wanted }),
        )
        .await
        .map(drop)
    }

    pub(crate) async fn release_root_activity(
        runtime: &CallContext<'_>,
        lead: SessionId,
        id: &str,
    ) -> Result<(), CallError> {
        call(
            runtime,
            lead,
            HttpMethod::Delete,
            format!("/members/root-activity/{id}"),
            Value::Null,
        )
        .await
        .map(drop)
    }

    /// Reserve root progress until all workflow events and members settle.
    pub(crate) async fn root_activity(
        runtime: &CallContext<'_>,
        lead: SessionId,
    ) -> Result<String, CallError> {
        let reply = call(
            runtime,
            lead,
            HttpMethod::Post,
            "/members/root-activity".into(),
            Value::Null,
        )
        .await?;
        reply
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| error(STATUS_INTERNAL, "root-activity reply without `id`"))
    }

    /// `POST /members/spawn`: a parked member under the lead.
    pub(crate) async fn spawn(
        runtime: &CallContext<'_>,
        request: MemberSpawn,
    ) -> Result<Member, CallError> {
        let body = json!({
            "caller": request.caller,
            "agent": request.agent,
            "label": request.label,
            "route": request.route,
            "system_context": request.system_context,
        });
        decode(
            call(
                runtime,
                request.parent,
                HttpMethod::Post,
                "/members/spawn".into(),
                body,
            )
            .await?,
        )
    }

    /// `POST /members/{member}/activate`: run one episode and wait for its
    /// result; a cancel ends the member.
    pub(crate) async fn activate(
        runtime: &CallContext<'_>,
        request: MemberActivation,
        cancel: CancellationToken,
    ) -> Result<ActivationOutcome, CallError> {
        let cancelled = || ActivationOutcome {
            status: ActivationStatus::Cancelled,
            output_text: String::new(),
            route_outcomes: Vec::new(),
        };
        if cancel.is_cancelled() {
            return Ok(cancelled());
        }
        let path = format!("/members/{}/activate", request.member.session);
        let body = json!({
            "directive": request.directive,
            "system_context": request.system_context,
            "route": request.route,
        });
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                end(runtime, request.parent, &request.member).await?;
                Ok(cancelled())
            }
            reply = call(runtime, request.parent, HttpMethod::Post, path, body) => decode(reply?),
        }
    }

    /// `DELETE /members/{member}`: end a member and its descendants.
    pub(crate) async fn end(
        runtime: &CallContext<'_>,
        lead: SessionId,
        member: &Member,
    ) -> Result<(), CallError> {
        call(
            runtime,
            lead,
            HttpMethod::Delete,
            format!("/members/{}", member.session),
            Value::Null,
        )
        .await
        .map(drop)
    }

    /// `POST /members/{member}/release`: a finished run no longer needs the
    /// parked member, so a headless lead does not wait on it.
    pub(crate) async fn release(
        runtime: &CallContext<'_>,
        lead: SessionId,
        member: &Member,
    ) -> Result<(), CallError> {
        call(
            runtime,
            lead,
            HttpMethod::Post,
            format!("/members/{}/release", member.session),
            Value::Null,
        )
        .await
        .map(drop)
    }
}
