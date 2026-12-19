//! Immutable state reducer for `hya/workflow` extension events.

use hya_bus::{Envelope, Event, SessionId};
use std::sync::Arc;

use hya_bundle_native_v3::error;
use hya_bus::reducer::{Fold, Reducer};
use hya_bus::status::{STATUS_INTERNAL, STATUS_INVALID_ARGUMENT};
use hya_bus::{CallError, wire};
use serde_json::Value;

use crate::events::WorkflowEvent;
use crate::model::{
    WorkflowMemberProjection, WorkflowProjection, WorkflowRunId, WorkflowRunProjection,
    WorkflowRunStatus, WorkflowStageProjection, WorkflowStageRouteOutcome, WorkflowStageStatus,
};
use crate::service::WORKFLOW_BUNDLE_ID;

/// Deterministic event-log projection reducer for `hya/workflow`.
#[derive(Clone, Debug, Default)]
pub struct WorkflowProjectionReducer;

impl WorkflowProjectionReducer {
    /// Fold one decoded [`WorkflowEvent`] into a [`WorkflowProjection`].
    pub fn fold_event(wf: &mut WorkflowProjection, ext: WorkflowEvent) {
        match ext {
            WorkflowEvent::WorkflowSelected { workflow, .. } => {
                wf.selection = Some(workflow);
            }
            WorkflowEvent::WorkflowRunStarted {
                run,
                workflow,
                request_hash,
                owner,
                stages,
                ..
            } => {
                if Arc::make_mut(&mut wf.seen_runs).insert(run) {
                    wf.selection = Some(workflow.clone());
                    wf.run = Some(WorkflowRunProjection {
                        id: run,
                        workflow,
                        request_hash,
                        owner,
                        status: WorkflowRunStatus::Running,
                        stages: stages
                            .into_iter()
                            .map(|plan| WorkflowStageProjection {
                                plan,
                                status: WorkflowStageStatus::Pending,
                                members: Vec::new(),
                                route_outcomes: Vec::new(),
                            })
                            .collect(),
                        error: None,
                    });
                }
            }
            WorkflowEvent::WorkflowStageStarted { run, stage, .. } => {
                if let Some(current) = wf.run.as_mut().filter(|r| r.id == run)
                    && current.status == WorkflowRunStatus::Running
                    && let Some(existing) =
                        current.stages.iter_mut().find(|row| row.plan.id == stage)
                    && !existing.status.is_terminal()
                {
                    existing.status = WorkflowStageStatus::Running;
                }
            }
            WorkflowEvent::WorkflowStageMemberLinked {
                run,
                stage,
                member,
                role,
                iteration,
                ..
            } => {
                if let Some(current) = wf.run.as_mut().filter(|r| r.id == run)
                    && current.status == WorkflowRunStatus::Running
                    && let Some(stage_row) =
                        current.stages.iter_mut().find(|row| row.plan.id == stage)
                    && !stage_row.members.iter().any(|row| {
                        row.member == member && row.role == role && row.iteration == iteration
                    })
                {
                    stage_row.members.push(WorkflowMemberProjection {
                        member,
                        role,
                        iteration,
                    });
                }
            }
            WorkflowEvent::WorkflowStageRouteOutcome {
                session,
                run,
                stage,
                member,
                role,
                iteration,
                step,
                candidate_index,
                model,
                reasoning,
                failure_class,
            } => {
                if let Some(current) = wf.run.as_mut().filter(|r| r.id == run)
                    && current.status == WorkflowRunStatus::Running
                    && let Some(stage_row) =
                        current.stages.iter_mut().find(|row| row.plan.id == stage)
                    && stage_row.status == WorkflowStageStatus::Running
                    && !stage_row.route_outcomes.iter().any(|outcome| {
                        outcome.stage == stage
                            && outcome.member == member
                            && outcome.role == role
                            && outcome.iteration == iteration
                            && outcome.step == step
                    })
                {
                    stage_row.route_outcomes.push(WorkflowStageRouteOutcome {
                        session,
                        run,
                        stage,
                        member,
                        role,
                        iteration,
                        step,
                        candidate_index,
                        model,
                        reasoning,
                        failure_class,
                    });
                }
            }
            WorkflowEvent::WorkflowStageFinished {
                run, stage, status, ..
            } => {
                if status.is_terminal()
                    && let Some(current) = wf.run.as_mut().filter(|r| r.id == run)
                    && current.status == WorkflowRunStatus::Running
                    && let Some(stage_row) =
                        current.stages.iter_mut().find(|row| row.plan.id == stage)
                    && !stage_row.status.is_terminal()
                {
                    stage_row.status = status;
                }
            }
            WorkflowEvent::WorkflowRunFinished {
                run, status, error, ..
            } => {
                if status.is_terminal()
                    && let Some(current) = wf.run.as_mut().filter(|r| r.id == run)
                    && !current.status.is_terminal()
                {
                    current.status = status;
                    current.error = error;
                    if status != WorkflowRunStatus::Completed {
                        for stage in &mut current.stages {
                            if stage.status == WorkflowStageStatus::Pending {
                                stage.status = WorkflowStageStatus::Skipped;
                            } else if stage.status == WorkflowStageStatus::Running {
                                stage.status = if status == WorkflowRunStatus::Cancelled {
                                    WorkflowStageStatus::Cancelled
                                } else {
                                    WorkflowStageStatus::Failed
                                };
                            }
                        }
                    }
                }
            }
        }
    }
}

impl Reducer for WorkflowProjectionReducer {
    type State = Option<WorkflowProjection>;

    fn init(
        &self,
        _: u64,
        _: SessionId,
        snapshot: Option<Value>,
    ) -> Result<Self::State, CallError> {
        snapshot
            .filter(|value| !value.is_null())
            .map(serde_json::from_value)
            .transpose()
            .map_err(|err| error(STATUS_INVALID_ARGUMENT, err.to_string()))
    }

    fn apply(
        &self,
        _: u64,
        base: Arc<Self::State>,
        events: &[Envelope],
    ) -> Result<Fold<Self::State>, CallError> {
        let mut next = None;
        for event in events
            .iter()
            .filter_map(|row| WorkflowEvent::from_event(&row.event))
        {
            Self::fold_event(
                next.get_or_insert_with(|| base.as_ref().clone().unwrap_or_default()),
                event,
            );
        }
        let state = next
            .filter(|next| {
                base.as_ref()
                    .as_ref()
                    .is_none_or(|base| next != base || next.seen_runs != base.seen_runs)
            })
            .map(Some);
        Ok(Fold {
            state,
            tool_output_overrides: Vec::new(),
        })
    }

    fn retained_bytes(&self, state: &Self::State) -> u64 {
        let mut bytes = size_of::<Self::State>();
        if let Some(state) = state {
            if let Some(selection) = &state.selection {
                bytes += selection.name.capacity() + selection.source.as_str().len();
            }
            bytes += state.seen_runs.len() * size_of::<WorkflowRunId>();
            if let Some(run) = &state.run {
                bytes += run.workflow.name.capacity()
                    + run.workflow.source.as_str().len()
                    + run.request_hash.capacity()
                    + run.error.as_ref().map_or(0, String::capacity)
                    + run.stages.capacity() * size_of::<WorkflowStageProjection>();
                for stage in &run.stages {
                    bytes += stage.plan.id.capacity()
                        + stage.plan.title.as_ref().map_or(0, String::capacity)
                        + stage.plan.agent.as_str().len()
                        + stage.plan.mode.capacity()
                        + stage.members.capacity() * size_of::<WorkflowMemberProjection>()
                        + stage.route_outcomes.capacity() * size_of::<WorkflowStageRouteOutcome>();
                    for assignment in [&stage.plan.worker_model, &stage.plan.verifier_model]
                        .into_iter()
                        .flatten()
                    {
                        bytes += assignment.id.capacity()
                            + assignment.reasoning.as_ref().map_or(0, String::capacity);
                        bytes += assignment.fallback.capacity()
                            * size_of::<crate::model::WorkflowModelCandidate>();
                        for candidate in &assignment.fallback {
                            bytes += candidate.id.capacity()
                                + candidate.reasoning.as_ref().map_or(0, String::capacity);
                        }
                    }
                    for assignment in [
                        &stage.plan.selected_worker_model,
                        &stage.plan.selected_verifier_model,
                    ]
                    .into_iter()
                    .flatten()
                    {
                        bytes += assignment.id.capacity() + assignment.reasoning.capacity();
                    }
                    for outcome in &stage.route_outcomes {
                        bytes += outcome.stage.capacity()
                            + outcome.model.as_str().len()
                            + outcome.reasoning.capacity();
                    }
                }
            }
        }
        bytes as u64
    }

    fn read(
        &self,
        state: &Self::State,
        fields: Option<&wire::FieldMask>,
    ) -> Result<Value, CallError> {
        let mut view =
            serde_json::to_value(state).map_err(|err| error(STATUS_INTERNAL, err.to_string()))?;
        if let Some(fields) = fields
            && !fields.paths.is_empty()
            && let Some(object) = view.as_object_mut()
        {
            object.retain(|key, _| fields.paths.contains(key));
        }
        Ok(view)
    }
}

/// Return the Workflow run identity carried by one lifecycle event.
#[must_use]
pub fn workflow_event_run(event: &Event) -> Option<WorkflowRunId> {
    WorkflowEvent::from_event(event)?.run()
}

/// Reconstruct one historical run from only the durable events owned by `run`.
#[must_use]
pub fn historical_run(events: &[Envelope], run: WorkflowRunId) -> Option<WorkflowRunProjection> {
    let mut projection = WorkflowProjection::default();
    for envelope in events {
        if workflow_event_run(&envelope.event) != Some(run) {
            continue;
        }
        if let Some(ext) = WorkflowEvent::from_event(&envelope.event) {
            WorkflowProjectionReducer::fold_event(&mut projection, ext);
        }
    }
    projection.run
}

/// Decode [`WorkflowProjection`] from an optional JSON extension value.
#[must_use]
pub fn decode_workflow_projection(value: Option<Value>) -> WorkflowProjection {
    value
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

/// Extract `(session, bundle, kind, payload)` from a [`WorkflowEvent`] for `append_extension_event`.
///
/// # Errors
/// Returns [`CallError`] if the payload cannot be serialized.
pub fn extension_event_parts(
    event: WorkflowEvent,
) -> Result<(SessionId, String, String, Value), CallError> {
    let session = event.session();
    let kind = event.kind().to_owned();
    let payload = event.payload().map_err(|error| {
        hya_bundle_native_v3::error(
            STATUS_INTERNAL,
            format!("serialize workflow event: {error}"),
        )
    })?;
    Ok((session, WORKFLOW_BUNDLE_ID.to_owned(), kind, payload))
}

#[cfg(test)]
#[tokio::test]
async fn replay_matches_v2_snapshot_and_override_bytes() -> Result<(), CallError> {
    hya_bundle_native_v3::replay::assert_v2_replay(
        "hya/workflow",
        WorkflowProjectionReducer,
        include_str!("../tests/fixtures/v2_replay.json"),
    )
    .await
}
