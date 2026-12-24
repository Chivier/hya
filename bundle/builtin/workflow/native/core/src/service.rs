//! Workflow admission, execution on the bundle executor, and restart recovery.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::dag::ResolvedModelRoute;
use crate::rpc::{
    acquire_busy, append_workflow, owner, read_events, read_state, read_workflow,
    recoverable_sessions, release_busy,
};
use futures::{FutureExt, StreamExt, stream::FuturesUnordered};
use hya_bundle_native_v3::session::{ScopeCatalog, resolve_scope_catalog};
use hya_bus::{AgentName, OwnerRunId, SessionId};
use hya_bus::{CallContext, CallError, OperationId, ServiceTask, wire::SessionFence};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::catalog::{WorkflowCatalog, WorkflowCatalogRoots};
use crate::compile::CompiledWorkflow;
use crate::dag::{PreparedWorkflowRun, WorkflowStatus, prepare_workflow_run};
use crate::error::{
    WorkflowControlError, bounded_error, map_workflow_error_with_detail,
    map_workflow_preflight_error,
};
use crate::events::WorkflowEvent;
use crate::model::{
    WorkflowCommand, WorkflowCommandResult, WorkflowDelivery, WorkflowIdentity,
    WorkflowModelResolvedCandidate, WorkflowProjection, WorkflowRevision, WorkflowRunId,
    WorkflowRunProjection, WorkflowRunResult, WorkflowRunStatus, WorkflowStagePlan,
    WorkflowSummary,
};
use crate::reducer::{decode_workflow_projection, extension_event_parts, historical_run};

/// Canonical bundle identity for `hya/workflow`.
pub const WORKFLOW_BUNDLE_ID: &str = "hya/workflow";

/// Service identifier registered by `hya/workflow`.
pub const WORKFLOW_SERVICE_ID: &str = "workflow-supervisor";

/// Invocation metadata retained when executing a workflow command.
#[derive(Clone, Debug)]
pub struct WorkflowInvocation {
    /// Optional caller Agent id override.
    pub caller: Option<String>,
    /// Optional Tool operation for idempotent run id & actor claim fencing.
    pub operation: Option<OperationId>,
    /// Live fence attached to a tool invocation, if any.
    pub actor_claim: Option<SessionFence>,
    /// Whether `run` waits for terminal completion (`Finished`) or returns
    /// immediately after durable admission (`Started`).
    pub delivery: WorkflowDelivery,
}

impl Default for WorkflowInvocation {
    fn default() -> Self {
        Self {
            caller: None,
            operation: None,
            actor_claim: None,
            delivery: WorkflowDelivery::Finished,
        }
    }
}

struct ActiveWorkflowRun {
    run: WorkflowRunId,
    cancel: CancellationToken,
    done: CancellationToken,
}

struct WorkflowAdmissionGuard {
    active: Arc<Mutex<BTreeMap<SessionId, ActiveWorkflowRun>>>,
    session: SessionId,
    run: WorkflowRunId,
    done: CancellationToken,
}

impl Drop for WorkflowAdmissionGuard {
    fn drop(&mut self) {
        let Ok(mut active) = self.active.lock() else {
            return;
        };
        if active.get(&self.session).map(|entry| entry.run) == Some(self.run) {
            active.remove(&self.session);
        }
        self.done.cancel();
    }
}

/// Maximum cached compiled [`WorkflowCatalog`] entries retained by a
/// [`WorkflowService`].
const MAX_CACHED_CATALOGS: usize = 32;

/// Long-lived workflow control and execution service owned by `hya/workflow`.
pub struct WorkflowService {
    worker: Mutex<Option<Worker>>,
    catalog_cache: Mutex<HashMap<[u8; 32], Arc<WorkflowCatalog>>>,
    active_runs: Arc<Mutex<BTreeMap<SessionId, ActiveWorkflowRun>>>,
    session_locks: Mutex<BTreeMap<SessionId, Arc<tokio::sync::Mutex<()>>>>,
    tasks: TaskTracker,
    stop: CancellationToken,
}

struct Worker {
    tasks: mpsc::UnboundedSender<RunJob>,
    service: ServiceTask,
}

struct RunJob {
    session: SessionId,
    run: WorkflowRunId,
    prepared: PreparedWorkflowRun,
    cancel: CancellationToken,
    busy: u64,
    admission: WorkflowAdmissionGuard,
    completion: oneshot::Sender<Result<WorkflowRunResult, WorkflowControlError>>,
}

impl Default for WorkflowService {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkflowService {
    /// Construct a new stopped [`WorkflowService`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            worker: Mutex::new(None),
            catalog_cache: Mutex::new(HashMap::new()),
            active_runs: Arc::new(Mutex::new(BTreeMap::new())),
            session_locks: Mutex::new(BTreeMap::new()),
            tasks: TaskTracker::new(),
            stop: CancellationToken::new(),
        }
    }

    /// Whether the workflow worker is ready to execute runs.
    #[must_use]
    pub fn is_started(&self) -> bool {
        self.worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|worker| !worker.service.is_finished())
    }

    /// Whether `session` currently owns an in-flight workflow run.
    #[must_use]
    pub fn has_active_run(&self, session: SessionId) -> bool {
        self.active_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&session)
    }

    /// Whether the `workflow` model tool should be offered in `session`'s workspace.
    ///
    /// # Errors
    /// Propagates host configuration or session-store errors.
    pub async fn should_expose_tool(
        &self,
        runtime: &CallContext<'_>,
        session: Option<&str>,
    ) -> Result<bool, CallError> {
        let cfg = hya_bundle_native_v3::bundle_config(runtime, WORKFLOW_BUNDLE_ID).await?;
        if cfg.get("enabled").and_then(serde_json::Value::as_bool) == Some(false)
            || cfg.get("tool").and_then(serde_json::Value::as_bool) == Some(false)
        {
            return Ok(false);
        }
        if cfg.get("tool").and_then(serde_json::Value::as_bool) == Some(true) {
            return Ok(true);
        }
        let Some(raw) = session.filter(|s| !s.is_empty()) else {
            return Ok(false);
        };
        let session = crate::rpc::parse_session(raw)?;
        if self.has_active_run(session) {
            return Ok(true);
        }
        if let Some(raw_state) = read_state(runtime, session).await? {
            let proj = decode_workflow_projection(Some(raw_state));
            if proj.selection.is_some() || proj.run.is_some() {
                return Ok(true);
            }
        }
        let Some(meta) = hya_bundle_native_v3::session::session_metadata(runtime, session).await?
        else {
            return Ok(false);
        };
        let workdir = meta
            .workdir
            .filter(|bytes| !bytes.is_empty())
            .map(hya_bundle_native_v3::decode_path);
        if WorkflowCatalogRoots::for_scope(workdir.as_deref(), &[]).has_filesystem_workflows() {
            return Ok(true);
        }
        if meta.project.is_some_and(|p| !p.is_empty()) {
            let scope = resolve_scope_catalog(runtime, Some(session), workdir.as_deref()).await?;
            if WorkflowCatalogRoots::for_scope(workdir.as_deref(), &scope.project_roots)
                .has_filesystem_workflows()
            {
                return Ok(true);
            }
            if scope.bundles.iter().any(|bundle| {
                bundle.identity().id != crate::catalog::FIRST_PARTY_BUNDLE_ID
                    && bundle
                        .extensions()
                        .iter()
                        .any(crate::catalog::is_workflow_asset)
            }) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Return a cached compiled [`WorkflowCatalog`] keyed by the digest of
    /// `roots` and workflow-carrying `bundles`, compiling only on cache miss.
    pub(crate) fn cached_catalog(
        &self,
        roots: WorkflowCatalogRoots,
        bundles: &[hya_bus::bundle::Bundle],
    ) -> Arc<WorkflowCatalog> {
        let digest = WorkflowCatalog::cache_digest(&roots, bundles);
        if let Some(hit) = self
            .catalog_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&digest)
            .cloned()
        {
            return hit;
        }
        let compiled = Arc::new(WorkflowCatalog::from_bundles(roots, bundles));
        let mut cache = self
            .catalog_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.len() >= MAX_CACHED_CATALOGS {
            cache.clear();
        }
        cache.insert(digest, Arc::clone(&compiled));
        compiled
    }

    fn session_lock(&self, session: SessionId) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .session_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(
            locks
                .entry(session)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    /// List discovered workflows for an optional directory scope.
    ///
    /// # Errors
    /// Returns [`WorkflowControlError`] on runtime unavailability or invalid prepared bundle workflow.
    pub async fn list(
        &self,
        runtime: &CallContext<'_>,
        directory: Option<&Path>,
    ) -> Result<Vec<WorkflowSummary>, WorkflowControlError> {
        let scope = resolve_scope_catalog(runtime, None, directory).await?;
        let dir = if scope.workdir.as_os_str().is_empty() {
            directory
        } else {
            Some(scope.workdir.as_path())
        };
        let roots = WorkflowCatalogRoots::for_scope(dir, &scope.project_roots);
        let catalog = self.cached_catalog(roots, &scope.bundles);
        Ok(catalog.summaries())
    }

    /// The scope `hya workflow list|info` show for the client's `cwd`.
    pub(crate) async fn cli_scope(
        &self,
        runtime: &CallContext<'_>,
        cwd: &Path,
    ) -> Result<ScopeCatalog, WorkflowControlError> {
        Ok(resolve_scope_catalog(runtime, None, Some(cwd)).await?)
    }

    /// Execute one typed [`WorkflowCommand`] against `session`.
    ///
    /// # Errors
    /// Returns a machine-coded [`WorkflowControlError`] on validation,
    /// authorization, revision, busy, or runtime failures.
    pub async fn execute(
        self: &Arc<Self>,
        runtime: &CallContext<'_>,
        session: SessionId,
        invocation: WorkflowInvocation,
        command: WorkflowCommand,
        cancel: CancellationToken,
    ) -> Result<WorkflowCommandResult, WorkflowControlError> {
        let _token = self.tasks.token();
        if self.stop.is_cancelled() {
            return Err(WorkflowControlError::RuntimeUnavailable);
        }
        let execution = async {
            match command {
                WorkflowCommand::List => {
                    let catalog = self.session_catalog(runtime, session).await?;
                    Ok(WorkflowCommandResult::List {
                        workflows: catalog.summaries(),
                    })
                }
                WorkflowCommand::Info { name } => {
                    let catalog = self.session_catalog(runtime, session).await?;
                    Ok(WorkflowCommandResult::Info {
                        workflow: catalog.describe(&name)?,
                    })
                }
                WorkflowCommand::Select {
                    name,
                    expected_revision,
                } => Ok(WorkflowCommandResult::Selected {
                    state: self
                        .select_inner(
                            runtime,
                            session,
                            &name,
                            expected_revision.as_ref(),
                            invocation.actor_claim.as_ref(),
                        )
                        .await?,
                }),
                WorkflowCommand::State => Ok(WorkflowCommandResult::State {
                    state: self.state_inner(runtime, session).await?,
                }),
                WorkflowCommand::Run {
                    name,
                    expected_revision,
                    inputs,
                    run,
                } => Ok(WorkflowCommandResult::Run {
                    result: self
                        .run_inner(
                            runtime,
                            session,
                            invocation,
                            name,
                            expected_revision,
                            inputs,
                            run,
                            cancel.clone(),
                        )
                        .await?,
                }),
            }
        };
        tokio::pin!(execution);
        tokio::select! {
            biased;
            () = self.stop.cancelled() => {
                cancel.cancel();
                execution.await
            }
            result = &mut execution => result,
        }
    }

    async fn session_catalog(
        &self,
        runtime: &CallContext<'_>,
        session: SessionId,
    ) -> Result<Arc<WorkflowCatalog>, WorkflowControlError> {
        let (scope, _) = self.resolve_session_scope(runtime, session).await?;
        let roots =
            WorkflowCatalogRoots::for_scope(Some(scope.workdir.as_path()), &scope.project_roots);
        Ok(self.cached_catalog(roots, &scope.bundles))
    }

    async fn resolve_session_scope(
        &self,
        runtime: &CallContext<'_>,
        session: SessionId,
    ) -> Result<(ScopeCatalog, AgentName), WorkflowControlError> {
        let projection = read_workflow(runtime, session).await?;
        if projection.session.id.is_none() || projection.session.workdir.is_none() {
            return Err(WorkflowControlError::SessionNotFound { session });
        }
        let caller = projection
            .session
            .agent
            .clone()
            .ok_or(WorkflowControlError::SessionNotFound { session })?;
        let workdir = projection
            .session
            .workdir
            .as_deref()
            .map(Path::new)
            .ok_or(WorkflowControlError::SessionNotFound { session })?;
        let scope = resolve_scope_catalog(runtime, Some(session), Some(workdir)).await?;
        Ok((scope, caller))
    }

    async fn state_inner(
        &self,
        runtime: &CallContext<'_>,
        session: SessionId,
    ) -> Result<WorkflowProjection, WorkflowControlError> {
        let projection = read_workflow(runtime, session).await?;
        if projection.session.id.is_none() || projection.session.workdir.is_none() {
            return Err(WorkflowControlError::SessionNotFound { session });
        }
        let mut state =
            decode_workflow_projection(projection.extensions.get(WORKFLOW_BUNDLE_ID).cloned());
        if state.selection.is_none() {
            return Ok(state);
        }
        let workdir = projection
            .session
            .workdir
            .as_deref()
            .map(Path::new)
            .ok_or(WorkflowControlError::SessionNotFound { session })?;
        let scope = resolve_scope_catalog(runtime, Some(session), Some(workdir)).await?;
        let roots =
            WorkflowCatalogRoots::for_scope(Some(scope.workdir.as_path()), &scope.project_roots);
        let catalog = self.cached_catalog(roots, &scope.bundles);
        decorate_projection(&catalog, &mut state);
        Ok(state)
    }

    async fn select_inner(
        &self,
        runtime: &CallContext<'_>,
        session: SessionId,
        name: &str,
        expected_revision: Option<&WorkflowRevision>,
        actor_claim: Option<&SessionFence>,
    ) -> Result<WorkflowProjection, WorkflowControlError> {
        let lock = self.session_lock(session);
        let _guard = lock.lock().await;

        let catalog = self.session_catalog(runtime, session).await?;
        let entry = catalog.resolve(name)?;
        if let Some(run) = self.active_run(session)? {
            return Err(WorkflowControlError::Busy { session, run });
        }
        if let Some(expected) = expected_revision
            && *expected != entry.identity().revision
        {
            return Err(WorkflowControlError::StaleRevision {
                expected: *expected,
                actual: entry.identity().revision,
            });
        }

        // Check durable active run before mutating selection.
        let current = decode_workflow_projection(read_state(runtime, session).await?);
        if let Some(active) = current
            .run
            .filter(|r| r.status == WorkflowRunStatus::Running)
        {
            return Err(WorkflowControlError::Busy {
                session,
                run: active.id,
            });
        }

        let (target_session, bundle, kind, payload) =
            extension_event_parts(WorkflowEvent::WorkflowSelected {
                session,
                workflow: entry.identity().clone(),
            })?;
        append_workflow(runtime, target_session, bundle, kind, payload, actor_claim).await?;
        let mut state = decode_workflow_projection(read_state(runtime, session).await?);
        decorate_projection(&catalog, &mut state);
        Ok(state)
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_inner(
        self: &Arc<Self>,
        runtime: &CallContext<'_>,
        session: SessionId,
        invocation: WorkflowInvocation,
        workflow: Option<String>,
        expected_revision: Option<WorkflowRevision>,
        inputs: BTreeMap<String, String>,
        requested_run: Option<WorkflowRunId>,
        cancel: CancellationToken,
    ) -> Result<WorkflowRunResult, WorkflowControlError> {
        let projection = read_workflow(runtime, session).await?;
        if projection.session.id.is_none() || projection.session.workdir.is_none() {
            return Err(WorkflowControlError::SessionNotFound { session });
        }
        let Some(session_caller) = projection.session.agent.clone() else {
            return Err(WorkflowControlError::SessionNotFound { session });
        };
        let workflow_proj =
            decode_workflow_projection(projection.extensions.get(WORKFLOW_BUNDLE_ID).cloned());
        let selected = workflow_proj.selection.clone();
        let active_run = workflow_proj
            .run
            .as_ref()
            .filter(|run| run.status == WorkflowRunStatus::Running)
            .map(|run| run.id);
        let workdir = projection
            .session
            .workdir
            .as_deref()
            .map(Path::new)
            .ok_or(WorkflowControlError::SessionNotFound { session })?;
        let scope = resolve_scope_catalog(runtime, Some(session), Some(workdir)).await?;
        drop(projection);

        let workflow_name = workflow
            .as_deref()
            .or_else(|| selected.as_ref().map(|selection| selection.name.as_str()))
            .ok_or(WorkflowControlError::MissingSelection { session })?;
        let roots =
            WorkflowCatalogRoots::for_scope(Some(scope.workdir.as_path()), &scope.project_roots);
        let catalog = self.cached_catalog(roots, &scope.bundles);
        let entry = catalog.resolve(workflow_name)?;

        let selected_same_name = selected
            .as_ref()
            .filter(|selection| selection.name == workflow_name);
        if selected_same_name.is_some_and(|selection| selection.source != entry.identity().source) {
            return Err(WorkflowControlError::NotFound {
                name: workflow_name.to_string(),
            });
        }
        let expected_revision = expected_revision
            .as_ref()
            .or_else(|| selected_same_name.map(|selection| &selection.revision));
        if let Some(expected) = expected_revision
            && *expected != entry.identity().revision
        {
            return Err(WorkflowControlError::StaleRevision {
                expected: *expected,
                actual: entry.identity().revision,
            });
        }
        entry.workflow().validate_inputs(&inputs).map_err(|error| {
            WorkflowControlError::InvalidInput(bounded_error(&error.to_string()))
        })?;

        if scope.runtime_fingerprint.is_empty() {
            return Err(WorkflowControlError::RuntimeUnavailable);
        }
        let caller = invocation
            .caller
            .as_deref()
            .map(AgentName::new)
            .unwrap_or(session_caller);
        let request_hash = workflow_request_hash(
            entry.identity(),
            caller.as_str(),
            &inputs,
            &scope.runtime_fingerprint,
        );

        let sender = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|worker| worker.tasks.clone())
            .ok_or(WorkflowControlError::RuntimeUnavailable)?;
        let operation = invocation.operation;
        let run = match (operation, requested_run) {
            (Some(operation), _) => WorkflowRunId::from_operation(operation),
            (None, Some(run)) => run,
            (None, None) => WorkflowRunId::new(),
        };

        let admission_guard = self.claim_run(session, run, cancel.clone())?;
        if let Some(existing) = self
            .existing_run(runtime, session, run, &request_hash)
            .await?
        {
            if existing.status == WorkflowRunStatus::Running {
                return Err(WorkflowControlError::Busy { session, run });
            }
            return Ok(WorkflowRunResult {
                run: existing,
                replayed: true,
            });
        }
        if let Some(active) = active_run {
            return Err(WorkflowControlError::Busy {
                session,
                run: active,
            });
        }

        let actor_claim = invocation.actor_claim;
        let prepared = prepare_workflow_run(
            runtime,
            session,
            caller,
            entry.workflow(),
            inputs,
            Some(run),
            actor_claim.clone(),
        )
        .await
        .map_err(map_workflow_preflight_error)?;

        let stages = workflow_stage_plan(entry.workflow(), &prepared);
        let owner = owner(runtime).await?.unwrap_or_else(OwnerRunId::new);

        // Atomic admission check + durable WorkflowRunStarted append under per-session lock.
        {
            let lock = self.session_lock(session);
            let _guard = lock.lock().await;
            if let Some(existing) = self
                .existing_run(runtime, session, run, &request_hash)
                .await?
            {
                if existing.status == WorkflowRunStatus::Running {
                    return Err(WorkflowControlError::Busy { session, run });
                }
                return Ok(WorkflowRunResult {
                    run: existing,
                    replayed: true,
                });
            }
            let current = decode_workflow_projection(read_state(runtime, session).await?);
            if let Some(active) = current
                .run
                .filter(|r| r.status == WorkflowRunStatus::Running)
            {
                return Err(WorkflowControlError::Busy {
                    session,
                    run: active.id,
                });
            }
            let (target_session, bundle, kind, payload) =
                extension_event_parts(WorkflowEvent::WorkflowRunStarted {
                    session,
                    run,
                    workflow: entry.identity().clone(),
                    request_hash: request_hash.clone(),
                    owner,
                    stages,
                })?;
            append_workflow(
                runtime,
                target_session,
                bundle,
                kind,
                payload,
                actor_claim.as_ref(),
            )
            .await?;
        }

        let busy = acquire_busy(runtime, session).await?;
        let (completion, finished) = oneshot::channel();
        let job = RunJob {
            session,
            run,
            prepared,
            cancel: cancel.clone(),
            busy,
            admission: admission_guard,
            completion,
        };
        if sender.send(job).is_err() {
            release_busy(runtime, busy).await?;
            return Err(WorkflowControlError::RuntimeUnavailable);
        }
        if invocation.delivery == WorkflowDelivery::Started {
            let state = decode_workflow_projection(read_state(runtime, session).await?);
            let current = state
                .run
                .filter(|current| current.id == run)
                .ok_or_else(|| {
                    WorkflowControlError::Execution(
                        "admitted Workflow run missing from Session projection".into(),
                    )
                })?;
            return Ok(WorkflowRunResult {
                run: current,
                replayed: false,
            });
        }
        tokio::pin!(finished);
        tokio::select! {
            result = &mut finished => result.map_err(|_| WorkflowControlError::RuntimeUnavailable)?,
            () = runtime.cancellation().cancelled() => {
                cancel.cancel();
                finished.await.map_err(|_| WorkflowControlError::RuntimeUnavailable)?
            }
        }
    }

    async fn finish_prepared_run(
        &self,
        runtime: &CallContext<'_>,
        session: SessionId,
        run: WorkflowRunId,
        prepared: PreparedWorkflowRun,
        cancel: CancellationToken,
    ) -> Result<WorkflowRunResult, WorkflowControlError> {
        let activity = crate::dag::members::root_activity(runtime, session).await;
        let (result, release) = match activity {
            Ok(id) => {
                let result = self
                    .finish_driven_run(runtime, session, run, prepared, cancel)
                    .await;
                let release =
                    crate::dag::members::release_root_activity(runtime, session, &id).await;
                (result, release)
            }
            Err(err) => {
                let (target, bundle, kind, payload) =
                    extension_event_parts(WorkflowEvent::WorkflowRunFinished {
                        session,
                        run,
                        status: WorkflowRunStatus::Failed,
                        error: Some(bounded_error(&err.to_string())),
                    })?;
                append_workflow(runtime, target, bundle, kind, payload, None).await?;
                return Err(err.into());
            }
        };
        let run = result?;
        release?;
        Ok(run)
    }

    /// [`Self::finish_prepared_run`] while the run holds root progress.
    async fn finish_driven_run(
        &self,
        runtime: &CallContext<'_>,
        session: SessionId,
        run: WorkflowRunId,
        prepared: PreparedWorkflowRun,
        cancel: CancellationToken,
    ) -> Result<WorkflowRunResult, WorkflowControlError> {
        let report = match prepared.execute(runtime, cancel.clone()).await {
            Ok(report) => report,
            Err(error) => {
                let detail = bounded_error(&error.to_string());
                let (target_session, bundle, kind, payload) =
                    extension_event_parts(WorkflowEvent::WorkflowRunFinished {
                        session,
                        run,
                        status: if cancel.is_cancelled() {
                            WorkflowRunStatus::Cancelled
                        } else {
                            WorkflowRunStatus::Failed
                        },
                        error: Some(detail.clone()),
                    })?;
                append_workflow(runtime, target_session, bundle, kind, payload, None).await?;
                return Err(map_workflow_error_with_detail(error, detail));
            }
        };
        let status = match report.status {
            WorkflowStatus::Completed => WorkflowRunStatus::Completed,
            WorkflowStatus::Failed => WorkflowRunStatus::Failed,
            WorkflowStatus::Cancelled => WorkflowRunStatus::Cancelled,
        };
        let (target_session, bundle, kind, payload) =
            extension_event_parts(WorkflowEvent::WorkflowRunFinished {
                session,
                run,
                status,
                error: None,
            })?;
        append_workflow(runtime, target_session, bundle, kind, payload, None).await?;
        let run_projection = self
            .state_inner(runtime, session)
            .await?
            .run
            .filter(|current| current.id == run)
            .ok_or_else(|| {
                WorkflowControlError::Execution(
                    "terminal Workflow run missing from Session projection".to_string(),
                )
            })?;
        Ok(WorkflowRunResult {
            run: run_projection,
            replayed: false,
        })
    }

    fn claim_run(
        &self,
        session: SessionId,
        run: WorkflowRunId,
        cancel: CancellationToken,
    ) -> Result<WorkflowAdmissionGuard, WorkflowControlError> {
        let mut active = self.active_runs.lock().map_err(|_| {
            WorkflowControlError::Execution("Workflow run registry is poisoned".to_string())
        })?;
        if let Some(existing) = active.get(&session) {
            return Err(WorkflowControlError::Busy {
                session,
                run: existing.run,
            });
        }
        let done = CancellationToken::new();
        active.insert(
            session,
            ActiveWorkflowRun {
                run,
                cancel,
                done: done.clone(),
            },
        );
        Ok(WorkflowAdmissionGuard {
            active: Arc::clone(&self.active_runs),
            session,
            run,
            done,
        })
    }

    fn active_run(
        &self,
        session: SessionId,
    ) -> Result<Option<WorkflowRunId>, WorkflowControlError> {
        self.active_runs
            .lock()
            .map(|active| active.get(&session).map(|entry| entry.run))
            .map_err(|_| {
                WorkflowControlError::Execution("Workflow run registry is poisoned".to_string())
            })
    }

    async fn existing_run(
        &self,
        runtime: &CallContext<'_>,
        session: SessionId,
        run: WorkflowRunId,
        request_hash: &str,
    ) -> Result<Option<WorkflowRunProjection>, WorkflowControlError> {
        let events = read_events(runtime, session).await?;
        let Some(existing_hash) = events.iter().find_map(
            |envelope| match WorkflowEvent::from_event(&envelope.event) {
                Some(WorkflowEvent::WorkflowRunStarted {
                    run: existing,
                    request_hash,
                    ..
                }) if existing == run => Some(request_hash),
                _ => None,
            },
        ) else {
            return Ok(None);
        };
        if existing_hash != request_hash {
            return Err(WorkflowControlError::OperationConflict { run });
        }
        Ok(historical_run(&events, run))
    }

    async fn recover_nonterminal_workflows(runtime: &CallContext<'_>) -> Result<(), CallError> {
        let Some(current_owner) = owner(runtime).await? else {
            return Ok(());
        };
        let sessions = recoverable_sessions(runtime).await?;
        for session in sessions {
            let state = decode_workflow_projection(read_state(runtime, session).await?);
            let Some(run) = state.run else {
                continue;
            };
            if run.status != WorkflowRunStatus::Running || run.owner == current_owner {
                continue;
            }
            let (target_session, bundle, kind, payload) =
                extension_event_parts(WorkflowEvent::WorkflowRunFinished {
                    session,
                    run: run.id,
                    status: WorkflowRunStatus::Interrupted,
                    error: Some("backend startup recovery".to_string()),
                })?;
            append_workflow(runtime, target_session, bundle, kind, payload, None).await?;
        }
        Ok(())
    }
}

impl WorkflowService {
    pub(crate) async fn start(
        self: &Arc<Self>,
        runtime: &CallContext<'_>,
    ) -> Result<(), CallError> {
        Self::recover_nonterminal_workflows(runtime).await?;
        let (tasks, mut receiver) = mpsc::unbounded_channel();
        let service = self.clone();
        let worker = runtime.spawn_service(move |runtime| {
            Box::pin(async move {
                let mut running = FuturesUnordered::new();
                loop {
                    tokio::select! {
                        biased;
                        () = runtime.cancellation().cancelled() => break,
                        Some(()) = running.next() => {}
                        task = receiver.recv() => {
                            let Some(task) = task else { break };
                            running.push(service.run_job(runtime, task).map(drop));
                        }
                    }
                }
                receiver.close();
                while let Some(task) = receiver.recv().await {
                    running.push(service.run_job(runtime, task).map(drop));
                }
                while running.next().await.is_some() {}
                Ok(())
            })
        })?;
        *self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Worker {
            tasks,
            service: worker,
        });
        Ok(())
    }

    async fn run_job(&self, runtime: &CallContext<'_>, job: RunJob) {
        let RunJob {
            session,
            run,
            prepared,
            cancel,
            busy,
            admission,
            completion,
        } = job;
        let execution = self.finish_prepared_run(runtime, session, run, prepared, cancel.clone());
        tokio::pin!(execution);
        let result = tokio::select! {
            biased;
            () = self.stop.cancelled() => {
                cancel.cancel();
                execution.await
            }
            result = &mut execution => result,
        };
        let released = release_busy(runtime, busy).await;
        drop(admission);
        let _ = completion.send(result.and_then(|result| {
            released?;
            Ok(result)
        }));
    }

    pub(crate) async fn stop(&self) -> Result<(), CallError> {
        self.stop.cancel();
        self.tasks.close();
        self.tasks.wait().await;
        let worker = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(worker) = worker {
            worker.service.stop().await?;
        }
        Ok(())
    }

    pub(crate) fn cancel_session(&self, session: SessionId) -> bool {
        let cancel = self
            .active_runs
            .lock()
            .ok()
            .and_then(|active| active.get(&session).map(|entry| entry.cancel.clone()));
        cancel.is_some_and(|cancel| {
            cancel.cancel();
            true
        })
    }

    pub(crate) async fn wait_session_idle(&self, session: SessionId) -> Result<(), CallError> {
        let done = self
            .active_runs
            .lock()
            .map_err(|_| {
                hya_bundle_native_v3::error(
                    hya_bus::status::STATUS_INTERNAL,
                    "workflow active_runs lock poisoned",
                )
            })?
            .get(&session)
            .map(|entry| entry.done.clone());
        if let Some(done) = done {
            done.cancelled().await;
        }
        Ok(())
    }
}

/// Hash immutable Workflow request data without persisting input values.
#[must_use]
pub fn workflow_request_hash(
    workflow: &WorkflowIdentity,
    caller: &str,
    inputs: &BTreeMap<String, String>,
    runtime_fingerprint: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"hya.workflow.request/v2\0");
    hash_field(&mut hasher, workflow.source.as_str());
    hash_field(&mut hasher, &workflow.name);
    hasher.update(workflow.revision.as_bytes());
    hash_field(&mut hasher, caller);
    hash_field(&mut hasher, runtime_fingerprint);
    hasher.update(
        u64::try_from(inputs.len())
            .unwrap_or(u64::MAX)
            .to_be_bytes(),
    );
    for (key, value) in inputs {
        hash_field(&mut hasher, key);
        hash_field(&mut hasher, value);
    }
    let digest = hasher.finalize();
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn hash_field(hasher: &mut Sha256, value: &str) {
    hasher.update(u64::try_from(value.len()).unwrap_or(u64::MAX).to_be_bytes());
    hasher.update(value.as_bytes());
}

fn workflow_stage_plan(
    workflow: &CompiledWorkflow,
    prepared: &PreparedWorkflowRun,
) -> Vec<WorkflowStagePlan> {
    workflow
        .plan()
        .stages()
        .iter()
        .enumerate()
        .map(|(index, stage)| WorkflowStagePlan {
            id: stage.id().to_string(),
            title: stage.title().map(str::to_string),
            agent: AgentName::new(stage.agent()),
            mode: stage.mode().to_string(),
            level: stage.level(),
            worker_model: stage.model().cloned(),
            selected_worker_model: prepared
                .worker_route(index)
                .and_then(workflow_selected_candidate),
            verifier_model: stage.verify().and_then(|verify| verify.model()).cloned(),
            selected_verifier_model: prepared
                .verifier_route(index)
                .and_then(workflow_selected_candidate),
        })
        .collect()
}

fn workflow_selected_candidate(
    route: &ResolvedModelRoute,
) -> Option<WorkflowModelResolvedCandidate> {
    let selected = route.selected()?;
    Some(WorkflowModelResolvedCandidate {
        index: u32::try_from(route.selected_index).unwrap_or(u32::MAX),
        id: selected.model.to_string(),
        reasoning: selected.reasoning.clone(),
    })
}

fn decorate_projection(catalog: &WorkflowCatalog, state: &mut WorkflowProjection) {
    state.availability = state
        .selection
        .as_ref()
        .map(|selection| catalog.availability(selection));
}
