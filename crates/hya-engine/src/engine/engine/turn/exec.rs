use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::ops::Deref;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use futures::FutureExt as _;
use futures::stream::{FuturesUnordered, StreamExt as _};
use hya_domain::domain::event::FileStamp;
use hya_domain::domain::permission::{
    PermissionAttribution, PermissionBatch, PermissionGrantRef, PermissionGroup,
    PermissionOrdinalRun, PermissionOutcome as AuditOutcome, PermissionSource, ToolAuthorization,
};
use hya_domain::domain::{
    Event, PartId, SessionId, ToolCallId, ToolName, ToolPartState, ToolSchema,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, OwnedMutexGuard, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::super::executions::{ExecutionGuard, ExecutionStatus, FootprintGuard};
use super::super::locks::lock;
use super::super::steering::Detached;
use super::super::tool_completion::StagedEventsGuard;
use super::super::tool_error::{plugin_blocked, unknown_tool};
use super::super::{permissions::ToolPermission, scoped_grants::LiveParentRoots};
use super::execution::{StepCtx, store_artifact};
use super::invocation::{ExecutionContext, TurnContext, execute_body, prepare_capture};
use super::messages::hidden_behind;
use crate::core_kernel::CoreError;
use crate::core_kernel::kernel::file_snapshot::{BatchBlobBudget, FileCapture, observation};
use crate::core_kernel::kernel::{ToolCall, ToolFileCheckpoint, WorkspaceWatches};
use crate::core_kernel::output_cap::{cap_tool_output_spilling, cap_tool_output_with_policy};
use crate::engine::hooks::{
    HookChain, HookPoint, ToolVisibilityOutcome, TurnHookGrants, activation_hook_for,
};
use crate::engine::store_bridge::{SessionStoreExt as _, ToolResultBatch};
use crate::tool::effects::{
    Candidate, EffectClass, EffectQuery, Exclusivity, ReportedEffects, ToolCallEffects,
};
use crate::tool::permission_batch::{
    ApprovalGroupKey, BatchInvocation, CallApproval, CallConsent, GrantId, GroupedAsk,
    ParkedApproval,
};
use crate::tool::{
    Invocation, NestedToolPlane, Notices, PermissionError, PermissionPlane, PermissionToolCall,
    ResolvedTool, ToolCtx, ToolError, ToolOperation, ToolResultPolicy, deadline, tool_host as th,
};
use hya_domain::domain::tool_error::{FailureKind, ToolFailure};

struct OwnedArtifact {
    path: PathBuf,
    output_path: String,
    remove_parent: bool,
    #[cfg(unix)]
    dev_ino: (u64, u64),
}

struct BashArtifactGuard {
    bash: bool,
    artifact: Option<OwnedArtifact>,
}

impl BashArtifactGuard {
    async fn capture(tool: &str, output: Option<&Value>, wd: &Path) -> Self {
        let bash = matches!(tool, "bash" | "shell");
        let out = output.filter(|_| bash);
        let output_path = out
            .and_then(|o| o["metadata"]["outputPath"].as_str())
            .map(str::to_owned);
        let artifact = match output_path {
            Some(path) => {
                let wd = wd.to_path_buf();
                tokio::task::spawn_blocking(move || validate_artifact_path(path, &wd))
                    .await
                    .ok()
                    .flatten()
            }
            None => None,
        };
        Self { bash, artifact }
    }

    fn retained_by(&self, o: &Value) -> bool {
        self.artifact
            .as_ref()
            .is_some_and(|a| o["metadata"]["outputPath"].as_str() == Some(a.output_path.as_str()))
    }

    fn remove_unowned_path(&self, o: &mut Value) {
        if self.bash
            && !self.retained_by(o)
            && let Some(Value::Object(m)) = o.get_mut("metadata")
        {
            m.remove("outputPath");
        }
    }

    async fn discard(&mut self) -> Result<(), CoreError> {
        let Some(a) = self.artifact.take() else {
            return Ok(());
        };
        let res = tokio::task::spawn_blocking(move || remove_artifact(&a))
            .await
            .map_err(|e| ToolError::Other(format!("artifact cleanup task failed: {e}")))?;
        match res {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(ToolError::Io(e).into()),
        }
    }

    fn disarm(&mut self) {
        self.artifact = None;
    }
}

impl Drop for BashArtifactGuard {
    fn drop(&mut self) {
        if let Some(a) = self.artifact.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || {
                    let _ = remove_artifact(&a);
                });
            } else {
                let _ = remove_artifact(&a);
            }
        }
    }
}

fn validate_artifact_path(output_path: String, wd: &Path) -> Option<OwnedArtifact> {
    let p = Path::new(&output_path);
    let (name, parent) = (
        p.is_absolute().then(|| p.file_name()?.to_str())??,
        p.parent()?,
    );
    let meta = std::fs::symlink_metadata(p).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    #[cfg(unix)]
    if meta.nlink() != 1 {
        return None;
    }
    let is_tmp = name == "output"
        && parent
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("hya-bash-"));
    let remove_parent = if is_tmp {
        let pm = std::fs::symlink_metadata(parent).ok()?;
        #[cfg(unix)]
        let mode_ok = pm.mode() & 0o077 == 0;
        #[cfg(not(unix))]
        let mode_ok = true;
        if !pm.file_type().is_dir()
            || !mode_ok
            || std::fs::canonicalize(parent.parent()?).ok()?
                != std::fs::canonicalize(std::env::temp_dir()).ok()?
        {
            return None;
        }
        true
    } else if name.starts_with("tool_") && name.ends_with(".txt") {
        #[cfg(unix)]
        let mode_ok = meta.mode() & 0o077 == 0;
        #[cfg(not(unix))]
        let mode_ok = true;
        if !mode_ok
            || std::fs::canonicalize(parent).ok()?
                != std::fs::canonicalize(wd.join(".hya/tool-output")).ok()?
        {
            return None;
        }
        false
    } else {
        return None;
    };
    Some(OwnedArtifact {
        path: p.to_path_buf(),
        output_path,
        remove_parent,
        #[cfg(unix)]
        dev_ino: (meta.dev(), meta.ino()),
    })
}

fn remove_artifact(a: &OwnedArtifact) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(&a.path)?;
    if !meta.file_type().is_file() {
        return Err(io::Error::other(
            "Bash output artifact is no longer a regular file",
        ));
    }
    #[cfg(unix)]
    if (meta.dev(), meta.ino()) != a.dev_ino {
        return Err(io::Error::other(
            "Bash output artifact identity changed before cleanup",
        ));
    }
    std::fs::remove_file(&a.path).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("remove unpublished Bash output artifact: {e}"),
        )
    })?;
    if a.remove_parent
        && let Some(p) = a.path.parent()
    {
        let _ = std::fs::remove_dir(p);
    }
    Ok(())
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct AuditDecision {
    generation: u64,
    outcome: AuditOutcome,
    source: PermissionSource,
    rules: Vec<String>,
    groups: Vec<String>,
    grants: Vec<PermissionGrantRef>,
}

impl AuditDecision {
    fn new(
        generation: u64,
        approval: Option<&CallApproval>,
        perm: Option<&ToolPermission>,
        outcome: AuditOutcome,
    ) -> Self {
        let mut rules: Vec<_> = approval
            .into_iter()
            .flat_map(CallApproval::rule_ids)
            .map(|(t, s)| format!("{t}:{s}"))
            .collect();
        rules.sort_unstable();
        rules.dedup();
        let grants = match (approval, perm) {
            (Some(a), Some(p)) => p.grant_audit_refs(a.grants()),
            _ => Vec::new(),
        };
        let source = if !grants.is_empty() {
            PermissionSource::User
        } else if !rules.is_empty() {
            PermissionSource::Rule
        } else {
            PermissionSource::Mode
        };
        Self {
            generation,
            outcome,
            source,
            rules,
            groups: Vec::new(),
            grants,
        }
    }

    fn authorization(&self) -> ToolAuthorization {
        ToolAuthorization {
            snapshot_generation: self.generation,
            outcome: self.outcome,
            source: self.source,
            rule_ids: self.rules.clone(),
            grants: self.grants.clone(),
        }
    }
}

fn empty_batch(
    generation: u64,
    step: u32,
    first_call: ToolCallId,
    groups: Vec<PermissionGroup>,
    settled: bool,
    closes_step: bool,
) -> PermissionBatch {
    PermissionBatch {
        snapshot_generation: generation,
        step,
        first_call,
        settled,
        closes_step,
        allowed_count: 0,
        denied_count: 0,
        pending_count: 0,
        denied_calls: Vec::new(),
        attribution: Vec::new(),
        groups,
        closed_groups: Vec::new(),
    }
}

struct BatchAudit {
    order: Vec<ToolCallId>,
    initial: HashMap<ToolCallId, AuditDecision>,
    actual: HashMap<ToolCallId, AuditDecision>,
    groups: HashMap<ApprovalGroupKey, String>,
    /// A mixed step's stash: the generation of the last chunk merged into it.
    generation: Option<u64>,
}

impl BatchAudit {
    fn for_order(order: Vec<ToolCallId>) -> Self {
        Self {
            order,
            initial: HashMap::new(),
            actual: HashMap::new(),
            groups: HashMap::new(),
            generation: None,
        }
    }

    /// Record the authorization a call ran under. Returns it for the call's
    /// result when the batch did not already announce it.
    fn ran(
        &mut self,
        call: ToolCallId,
        ev: AuditDecision,
        mixed: bool,
    ) -> Option<Box<ToolAuthorization>> {
        let auth =
            (mixed || self.initial.get(&call) != Some(&ev)).then(|| Box::new(ev.authorization()));
        self.actual.insert(call, ev);
        auth
    }

    fn new_groups(&mut self, asks: &[GroupedAsk]) -> Vec<PermissionGroup> {
        let mut out = Vec::new();
        for ask in asks {
            self.groups.entry(ask.key.clone()).or_insert_with(|| {
                let key = ask.key.id();
                out.push(PermissionGroup {
                    key: key.clone(),
                    pattern: ask.key.pattern.clone(),
                });
                key
            });
        }
        out
    }

    fn event(
        &self,
        tc: &TurnContext,
        step: u32,
        generation: u64,
        groups: Vec<PermissionGroup>,
        settled: bool,
        closes_step: bool,
    ) -> Event {
        let mut batch = empty_batch(
            generation,
            step,
            self.order[0],
            groups,
            settled,
            closes_step,
        );
        if settled {
            batch.closed_groups.extend(self.groups.values().cloned());
            batch.closed_groups.sort_unstable();
        }
        let mut by_auth = HashMap::new();
        for (ord, id) in self.order.iter().enumerate() {
            let init = self.initial.get(id);
            let Some(dec) = (if settled {
                self.actual.get(id).filter(|a| init != Some(*a))
            } else {
                init
            }) else {
                continue;
            };
            match dec.outcome {
                AuditOutcome::Allowed => batch.allowed_count += 1,
                AuditOutcome::Denied => batch.denied_count += 1,
                AuditOutcome::Pending => batch.pending_count += 1,
            }
            let next = batch.attribution.len();
            let idx = *by_auth.entry(dec).or_insert(next);
            if idx == next {
                batch.attribution.push(PermissionAttribution {
                    start: ord,
                    count: 1,
                    stride: None,
                    additional_runs: Vec::new(),
                    bitset_b64: None,
                    outcome: dec.outcome,
                    groups: dec.groups.clone(),
                    rule_ids: dec.rules.clone(),
                    grants: dec.grants.clone(),
                    source: Some(dec.source),
                    generation: (dec.generation != generation).then_some(dec.generation),
                });
            } else {
                let a = &mut batch.attribution[idx];
                match a.additional_runs.last_mut() {
                    Some(r) if r.start + r.count == ord => r.count += 1,
                    None if a.start + a.count == ord => a.count += 1,
                    _ => a.additional_runs.push(PermissionOrdinalRun {
                        start: ord,
                        count: 1,
                        stride: 1,
                    }),
                }
            }
        }
        batch.denied_calls.extend(
            batch
                .attribution
                .iter()
                .filter(|r| {
                    r.outcome == AuditOutcome::Denied
                        && r.count == 1
                        && r.additional_runs.is_empty()
                })
                .map(|r| self.order[r.start]),
        );
        Event::PermissionBatchDecided {
            session: tc.session,
            message: tc.message,
            batch: Box::new(batch),
        }
    }

    fn changed(&self) -> bool {
        !self.groups.is_empty()
            || self
                .actual
                .iter()
                .any(|(id, a)| self.initial.get(id) != Some(a))
    }
}

#[derive(Clone, Copy)]
pub(super) struct GateCtx<'a> {
    pub(super) tc: &'a Arc<TurnContext>,
    pub(super) parent_session: Option<SessionId>,
    pub(super) offered: &'a [ToolSchema],
    pub(super) own_call: bool,
    pub(super) preview: Option<&'a crate::core_kernel::output_cap::ModelResults>,
}

impl Deref for GateCtx<'_> {
    type Target = TurnContext;
    fn deref(&self) -> &TurnContext {
        self.tc
    }
}

#[derive(Default)]
pub(super) struct ToolState {
    pub(super) done: bool,
    pub(super) overloaded: bool,
    pub(super) shell_jobs: TaskTracker,
    pub(super) defer_notices: bool,
    pub(super) last_outcome: (bool, Option<String>),
    hook_grants: TurnHookGrants,
    step_lifetime: Option<super::super::scoped_grants::GrantLifetime>,
    step_number: u32,
    mixed_audit: Option<BatchAudit>,
}

impl ToolState {
    fn take_for_worker(&mut self) -> Self {
        Self {
            done: self.done,
            overloaded: self.overloaded,
            shell_jobs: self.shell_jobs.clone(),
            defer_notices: self.defer_notices,
            last_outcome: self.last_outcome.clone(),
            hook_grants: self.hook_grants.clone(),
            step_lifetime: None,
            step_number: self.step_number,
            mixed_audit: self.mixed_audit.take(),
        }
    }

    fn apply_from_worker(&mut self, worker: Self, close_step: bool) {
        self.done = worker.done;
        self.overloaded = worker.overloaded;
        self.defer_notices = worker.defer_notices;
        self.last_outcome = worker.last_outcome;
        self.mixed_audit = worker.mixed_audit;
        if close_step {
            self.step_lifetime = None;
        }
    }
}

enum BatchMsg {
    Done {
        result: Result<(), CoreError>,
        state: Box<ToolState>,
        close_step: bool,
    },
    Detached,
}

/// Serializes the dispatch handoff with Steer. A call either starts before the
/// detach decision (and becomes a running receipt) or never runs at all.
struct DetachGate {
    inner: std::sync::Mutex<DetachState>,
}

#[derive(Default)]
struct DetachState {
    preempted: bool,
    /// Each started call with the authorization it runs under.
    dispatched: BTreeMap<ToolCallId, Option<AuditDecision>>,
}

impl DetachGate {
    fn new() -> Self {
        Self {
            inner: std::sync::Mutex::default(),
        }
    }

    fn try_dispatch(&self, call: ToolCallId, actual: Option<&AuditDecision>) -> bool {
        let mut state = lock(&self.inner);
        if state.preempted {
            return false;
        }
        state.dispatched.insert(call, actual.cloned());
        true
    }

    fn detach(&self) -> BTreeMap<ToolCallId, Option<AuditDecision>> {
        let mut state = lock(&self.inner);
        state.preempted = true;
        state.dispatched.clone()
    }

    fn detached(&self) -> bool {
        lock(&self.inner).preempted
    }
}

pub(super) struct TurnToolGate<'a> {
    pub(super) ctx: GateCtx<'a>,
    pub(super) state: &'a mut ToolState,
}

#[derive(Clone)]
struct PathFence {
    fs_gen: u64,
    revs: Vec<(PathBuf, Option<(u64, u64)>)>,
}

impl PathFence {
    fn new(dec: &CallApproval, wd: &Path, w: &WorkspaceWatches, fs_gen: u64) -> Self {
        let revs = dec
            .watched_paths(wd)
            .map(|p| (p.clone(), w.path_revision(&p)))
            .collect();
        Self { fs_gen, revs }
    }

    fn current(&self, w: &WorkspaceWatches, fs_gen: u64) -> bool {
        self.revs.is_empty()
            || (self.fs_gen == fs_gen && self.revs.iter().all(|(p, r)| w.path_revision(p) == *r))
    }
}

#[derive(Default)]
struct StepEnv {
    permission: Option<ToolPermission>,
    generation: u64,
    fs_gen: AtomicU64,
    act_hooks: Option<Arc<HookChain>>,
    tool_hooks: Option<Arc<HookChain>>,
}

struct DetachedCall {
    id: String,
    detached: Option<Detached>,
    name: String,
    started: std::time::Instant,
}

struct PreparedCall {
    input: Value,
    tool: Result<(ResolvedTool, Invocation), ToolError>,
    /// Place of the tool's provider among those that may serve the call.
    place: usize,
    /// Grants given while another provider was to serve the call.
    void: Vec<GrantId>,
    effects: Option<ToolCallEffects>,
    reported: Option<Arc<ReportedEffects>>,
    approval: Option<(u64, CallApproval, PathFence)>,
}

impl PreparedCall {
    fn new(
        ctx: &StepCtx,
        c: &ToolCall,
        input: Value,
        serving: Option<(usize, ResolvedTool)>,
    ) -> Self {
        let (place, tool) = serving.map_or((0, None), |(place, tool)| (place, Some(tool)));
        let tool = Self::check(ctx, c, &input, tool);
        let effects = tool.as_ref().ok();
        let effects = effects.map(|(r, _)| ctx.effects(r, &input, None));
        Self {
            input,
            tool,
            place,
            void: Vec::new(),
            effects,
            reported: None,
            approval: None,
        }
    }

    fn check(
        ctx: &StepCtx,
        c: &ToolCall,
        input: &Value,
        tool: Option<ResolvedTool>,
    ) -> Result<(ResolvedTool, Invocation), ToolError> {
        if ctx.engine.action_mode.is_some() {
            crate::core_kernel::kernel::tools::check_action(&ctx.offered, &c.name, input)?;
        }
        let r = tool.ok_or_else(|| unknown_tool(&c.name))?;
        if !ctx.own_call
            && let Some(code) = hidden_behind(
                &ctx.offered,
                ctx.engine
                    .generation_for_session(Some(ctx.session))
                    .code_tool
                    .as_ref(),
                &c.name,
                r.is_code_only(),
            )
        {
            return Err(ToolError::Other(format!(
                "`{}` is not offered here: call it from a `{code}` program",
                c.name
            )));
        }
        let invocation = r.invocation(input)?;
        Ok((r, invocation))
    }

    /// Prepare a call again, for the next provider that can take it.
    async fn reroute(
        ctx: &StepCtx,
        c: &ToolCall,
        perm: &ToolPermission,
        cancel: &CancellationToken,
    ) -> Result<Self, String> {
        let serving = ctx.serving_tool(&c.name, cancel).await;
        let serving = serving.map_err(|e| e.to_string())?;
        let mut call = Self::new(ctx, c, c.input.clone(), serving);
        call.void = perm.one_time_grants();
        if let Ok((r, _)) = &call.tool
            && let Some(query) = &r.effect_query
        {
            let candidate = Candidate {
                input: &call.input,
                raw: c.raw_input.as_deref(),
            };
            let reported = query.query(ctx.wd(), &[candidate]).await;
            let reported = reported.map_err(|e| format!("v3 tool effects query: {e}"))?;
            call.reported = reported.into_iter().next().map(Arc::new);
            call.effects = Some(ctx.effects(r, &call.input, call.reported.as_deref()));
        }
        Ok(call)
    }
}

struct DeferredApproval {
    asks: Vec<GroupedAsk>,
    wait: ParkedApproval,
    consent: CallConsent,
    generation: u64,
}

struct Slot {
    call: ToolCall,
    prepared: Result<PreparedCall, String>,
    consent: Option<Result<CallConsent, PermissionError>>,
    /// The decision a user's own call was refused under before it was scheduled.
    refused: Option<AuditDecision>,
}

impl Slot {
    fn effects(&self) -> Option<&ToolCallEffects> {
        self.prepared.as_ref().ok()?.effects.as_ref()
    }
}

struct RunningFootprint {
    original: Option<ToolCallEffects>,
    current: Option<ToolCallEffects>,
    input: Option<(ResolvedTool, Value, Option<Arc<ReportedEffects>>)>,
}

enum Progress {
    Done(DoneCall),
    Parked(Box<(ToolCall, PreparedCall, DeferredApproval)>),
    /// The provider became unavailable before the call was handed to it. The
    /// next one needs its own checks, approval and reservations.
    Rerouted(Box<(ToolCall, Result<PreparedCall, String>)>),
    /// A steer stopped the call before any side effect started. The call is
    /// what Stop would commit; the gate decides whether the steer or Stop
    /// took the batch.
    Skipped(DoneCall),
}

enum DoneCall {
    Blocked(ToolCall, String),
    Ran(Box<RanCall>),
}

struct RanCall {
    call: ToolCall,
    result: Result<Value, ToolError>,
    policy: ToolResultPolicy,
    notices: Notices,
    ends_turn: bool,
    overloaded: bool,
    act_hooks: Option<Arc<HookChain>>,
    after_hooks: Option<Arc<HookChain>>,
    input_for_after: Option<Value>,
    effect: Option<EffectClass>,
    par_rep: Option<Result<Value, ToolError>>,
    capture: FileCapture,
    artifact: BashArtifactGuard,
    staged: StagedEventsGuard,
    stamps: BTreeMap<String, FileStamp>,
    time_ms: u64,
    actual: Option<AuditDecision>,
    execution: Option<ExecutionGuard>,
    footprint: Option<FootprintGuard>,
}

struct AuthGrant {
    plane: PermissionPlane,
    gen_id: u64,
    paths: Option<PathFence>,
    grants: Vec<GrantId>,
    parent_roots: Option<LiveParentRoots>,
}

fn batch_inv<'a>(
    call: ToolCallId,
    r: &'a ResolvedTool,
    inv: &'a Invocation,
    own: bool,
    input: &'a Value,
) -> BatchInvocation<'a> {
    BatchInvocation {
        call,
        invocation: inv,
        tool: r.tool.name(),
        permission: r.permission,
        own_call: own,
        input: Some(input),
    }
}

impl StepEnv {
    fn perm(&self) -> &ToolPermission {
        self.permission
            .as_ref()
            .unwrap_or_else(|| unreachable!("resolved call has a permission view"))
    }

    #[allow(clippy::too_many_arguments)]
    async fn authorize(
        &self,
        ctx: &StepCtx,
        call_id: ToolCallId,
        resolved: &ResolvedTool,
        inv: &Invocation,
        input: &Value,
        prepared: &mut Option<(u64, CallApproval, PathFence)>,
        void: &[GrantId],
        consent: &mut CallConsent,
        deferred: &mut Option<DeferredApproval>,
        audit: &mut Option<AuditDecision>,
        cancel: &CancellationToken,
        preempt: &CancellationToken,
        preempted: &mut bool,
    ) -> Result<AuthGrant, ToolError> {
        let call = batch_inv(call_id, resolved, inv, ctx.own_call, input);
        let tool_call = Arc::new(PermissionToolCall {
            call_id,
            tool: resolved.tool.name().into(),
            input: input.clone(),
        });
        let (perm, wd, w) = (self.perm(), ctx.wd(), &ctx.engine.workspace_watches);
        let run = async {
            loop {
                let (gen_id, plane, snap) = perm.step_view();
                let mut plane = plane.for_tool_call(ctx.message, tool_call.clone());
                if call.own_call {
                    plane = plane.approving_own_call();
                }
                let fs_gen = self.fs_gen.load(Ordering::Relaxed);
                let cached = match prepared.as_ref() {
                    Some(r) if gen_id == r.0 && r.2.current(w, fs_gen) => r,
                    _ => {
                        let dec = snap
                            .decide_step(std::slice::from_ref(&call), wd)
                            .into_iter()
                            .next()
                            .unwrap_or_else(|| unreachable!("one decision"))
                            .1;
                        prepared.insert((gen_id, dec.clone(), PathFence::new(&dec, wd, w, fs_gen)))
                    }
                };
                let (mut dec, paths) = (cached.1.clone(), cached.2.clone());
                let parent_roots = perm.live_parent_roots().await;
                perm.apply_grants(call.call, &mut dec, parent_roots.as_ref(), void);
                let mut ev =
                    AuditDecision::new(gen_id, Some(&dec), Some(perm), AuditOutcome::Denied);
                if !consent.is_empty() && ev.grants.is_empty() {
                    ev.source = PermissionSource::User;
                }
                *audit = Some(ev);
                let mut grants: Vec<_> = dec.grants().collect();
                grants.sort_unstable_by_key(|id| id.0);
                grants.dedup();
                if !call.own_call {
                    let (asks, wait, accepted) = dec
                        .park_with_consent(&plane, std::mem::take(consent))
                        .await?;
                    if !wait.is_empty() {
                        *deferred = Some(DeferredApproval {
                            asks,
                            wait,
                            consent: accepted,
                            generation: gen_id,
                        });
                        return Err(ToolError::Cancelled);
                    }
                    *consent = accepted;
                }
                let model = plane.invocation_model();
                if let Some(plane) = perm
                    .approve_step_call(
                        &mut dec,
                        plane,
                        call.invocation,
                        model,
                        gen_id,
                        consent,
                        !call.own_call,
                    )
                    .await?
                    && perm.generation() == gen_id
                {
                    if let Some(e) = audit {
                        e.outcome = AuditOutcome::Allowed;
                    }
                    return Ok(AuthGrant {
                        plane,
                        gen_id,
                        paths: Some(paths),
                        grants,
                        parent_roots,
                    });
                }
            }
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(ToolError::Cancelled),
            () = preempt.cancelled() => {
                *preempted = true;
                Err(ToolError::Cancelled)
            }
            r = run => r,
        }
    }
}

struct CommitAcc {
    results: Vec<ToolResultBatch>,
    artifacts: Vec<Box<dyn FnOnce() + Send>>,
    callbacks: Vec<Box<dyn FnOnce() + Send>>,
    has_staged: bool,
    budget: BatchBlobBudget,
    cp_file: Option<ToolFileCheckpoint>,
    outcome: (bool, Option<String>),
    failure: Option<CoreError>,
}

impl CommitAcc {
    fn new(cap: usize) -> Self {
        Self {
            results: Vec::with_capacity(cap),
            artifacts: Vec::new(),
            callbacks: Vec::new(),
            has_staged: false,
            budget: BatchBlobBudget::default(),
            cp_file: None,
            outcome: (false, None),
            failure: None,
        }
    }

    async fn publish(
        &mut self,
        tc: &TurnContext,
        comp: OwnedMutexGuard<()>,
    ) -> Result<(), CoreError> {
        tc.engine
            .publish_tool_results(
                tc.claim(),
                tc.session,
                std::mem::take(&mut self.results),
                std::mem::take(&mut self.artifacts),
                std::mem::take(&mut self.callbacks),
                comp,
            )
            .await?;
        (self.has_staged, self.budget, self.cp_file) = (false, BatchBlobBudget::default(), None);
        Ok(())
    }
}

impl TurnToolGate<'_> {
    pub(super) fn begin_step(&mut self, step: u32, mixed_order: Option<Vec<ToolCallId>>) {
        self.state.step_number = step;
        self.state.mixed_audit = mixed_order.map(BatchAudit::for_order);
        self.state.step_lifetime = Some(
            self.ctx
                .engine
                .session_permissions
                .grants
                .begin_step(self.ctx.session),
        );
    }

    pub(super) async fn end_step(&mut self) -> Result<(), CoreError> {
        // A mixed step that ended between its chunks (steer, cancel or error)
        // still owes the settled record of the chunks that ran.
        let mut settled = Ok(());
        if let Some(audit) = self.state.mixed_audit.take()
            && let Some(g) = audit.generation
        {
            settled = settle_audit(self.ctx.tc, self.state.step_number, &audit, g).await;
        }
        let cp = self
            .ctx
            .engine
            .flush_permission_budget(self.ctx.session, self.ctx.claim())
            .await;
        self.state.step_lifetime = None;
        settled.and(cp)
    }

    pub(super) async fn execute_step(
        &mut self,
        calls: Vec<ToolCall>,
        before: Vec<Event>,
        last_batch: bool,
    ) -> Result<(), CoreError> {
        let step = StepCtx::new(
            Arc::clone(self.ctx.tc),
            self.ctx.parent_session,
            self.ctx.offered,
            self.ctx.own_call,
            self.ctx.preview,
        );
        let state = self.state.take_for_worker();
        let session = step.session;
        let (tx, rx) = oneshot::channel();
        let act = activation_hook_for(session);
        let worker = async move {
            let mut tx = Some(tx);
            let mut gate = OwnedGate { ctx: step, state };
            let out = gate.run(calls, before, last_batch, &mut tx).await;
            if let Some(tx) = tx.take() {
                let (result, close_step) = match out {
                    Ok(close) => (Ok(()), close.unwrap_or(false)),
                    Err(e) => (Err(e), false),
                };
                let OwnedGate { state, .. } = gate;
                let _ = tx.send(BatchMsg::Done {
                    result,
                    state: Box::new(state),
                    close_step,
                });
            }
        };
        let worker = crate::tool::deadline::inherit(worker);
        let worker = crate::engine::hooks::scope_optional_activation_hooks(session, act, worker);
        tokio::spawn(super::super::turn_gate::scope_held_turn(session, worker));
        match rx.await {
            Ok(BatchMsg::Done {
                result,
                state,
                close_step,
            }) => {
                self.state.apply_from_worker(*state, close_step);
                result
            }
            Ok(BatchMsg::Detached) => Ok(()),
            Err(_) => Err(CoreError::Tool(Arc::new(ToolError::Other(
                "tool execution worker failed".into(),
            )))),
        }
    }
}

struct OwnedGate {
    ctx: StepCtx,
    state: ToolState,
}

impl OwnedGate {
    async fn prepare(
        &self,
        calls: &[ToolCall],
        events: &mut Vec<Event>,
    ) -> Result<(StepEnv, HashMap<ToolCallId, Result<PreparedCall, String>>), CoreError> {
        let ctx = &self.ctx;
        ctx.validate().await?;
        let act_hooks = activation_hook_for(ctx.session);
        let tool_hooks = ctx.engine.active_hook_dispatcher(ctx.session);
        // Everything below applies to the provider that will run.
        let mut serving = HashMap::new();
        for c in calls {
            if !ctx.resources.tool_layers(&c.name).is_empty()
                && !serving.contains_key(c.name.as_str())
                && let Some(found) = ctx
                    .serving_tool(&c.name, &ctx.cancel)
                    .await
                    .map_err(|_| CoreError::Cancelled)?
            {
                serving.insert(c.name.as_str(), found);
            }
        }
        let serving = |name: &str| match serving.get(name) {
            Some(found) => Some(found.clone()),
            None => ctx.resources.resolve_tool(name).map(|tool| (0, tool)),
        };
        let inputs = if let Some(hooks) = tool_hooks
            .as_ref()
            .filter(|h| h.handles(HookPoint::ToolExecuteBefore))
        {
            let (mut out, mut wave) = (Vec::with_capacity(calls.len()), Vec::new());
            let cap = ctx
                .engine
                .stream_governor
                .step_tool_capacity(ctx.depth, false);
            for c in calls {
                let ef = hooks
                    .needs_before_effects(&c.name, calls.len() > 1)
                    .then(|| serving(&c.name).map(|(_, t)| ctx.effects(&t, &c.input, None)))
                    .flatten();
                if wave.len() == cap
                    || wave
                        .iter()
                        .any(|(_, p): &(&ToolCall, Option<ToolCallEffects>)| {
                            ToolCallEffects::waits_for_earlier(p.as_ref(), ef.as_ref())
                        })
                {
                    out.extend(self.intercept_wave(hooks, &act_hooks, &wave).await?);
                    wave.clear();
                }
                wave.push((c, ef));
            }
            out.extend(self.intercept_wave(hooks, &act_hooks, &wave).await?);
            out
        } else {
            if ctx.cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            calls.iter().map(|c| (c, Ok(c.input.clone()))).collect()
        };
        events.extend(inputs.iter().filter_map(|(c, i)| {
            let input = i.as_ref().ok()?;
            (!ctx.own_call && *input != c.input).then(|| Event::ToolPartUpdated {
                session: ctx.session,
                message: ctx.message,
                part: c.part,
                state: ToolPartState::Running {
                    input: input.clone(),
                },
            })
        }));
        let mut prepared = HashMap::with_capacity(calls.len());
        for (c, inp) in inputs {
            prepared.insert(
                c.call,
                inp.map(|input| PreparedCall::new(ctx, c, input, serving(&c.name))),
            );
        }
        let mut queries =
            BTreeMap::<usize, (Arc<dyn EffectQuery>, Vec<(ToolCallId, Candidate<'_>)>)>::new();
        for c in calls {
            if let Ok(p) = &prepared[&c.call]
                && let Ok((r, _)) = &p.tool
                && let Some(q) = &r.effect_query
            {
                let raw = (p.input == c.input)
                    .then_some(c.raw_input.as_deref())
                    .flatten();
                queries
                    .entry(Arc::as_ptr(q).cast::<()>() as usize)
                    .or_insert_with(|| (q.clone(), Vec::new()))
                    .1
                    .push((
                        c.call,
                        Candidate {
                            input: &p.input,
                            raw,
                        },
                    ));
            }
        }
        let wd = ctx.wd();
        let reported = tokio::select! {
            biased;
            () = ctx.cancel.cancelled() => return Err(CoreError::Cancelled),
            r = futures::future::join_all(queries.into_values().map(|(q, g)| async move {
                let (ids, cands): (Vec<_>, Vec<_>) = g.into_iter().unzip();
                (ids, q.query(wd, &cands).await)
            })) => r,
        };
        for (ids, res) in reported {
            match res {
                Ok(efs) => {
                    for (id, ef) in ids.into_iter().zip(efs) {
                        if let Some(Ok(p)) = prepared.get_mut(&id)
                            && let Ok((r, _)) = &p.tool
                        {
                            p.effects = Some(ctx.effects(r, &p.input, Some(&ef)));
                            p.reported = Some(Arc::new(ef));
                        }
                    }
                }
                Err(e) => {
                    let msg = format!("v3 tool effects query: {e}");
                    for id in ids {
                        if let Some(slot) = prepared.get_mut(&id) {
                            *slot = Err(msg.clone());
                        }
                    }
                }
            }
        }
        let batch: Vec<_> = calls
            .iter()
            .filter_map(|c| {
                let p = prepared[&c.call].as_ref().ok()?;
                let (r, inv) = p.tool.as_ref().ok()?;
                Some(batch_inv(c.call, r, inv, ctx.own_call, &p.input))
            })
            .collect();
        let mut env = StepEnv {
            act_hooks,
            tool_hooks,
            ..StepEnv::default()
        };
        if !batch.is_empty() {
            let perm = ctx.perm(env.act_hooks.as_ref()).await?;
            let (gen_id, _, snap) = perm.step_view();
            for (call, appr) in snap.decide_step(&batch, wd) {
                if let Some(Ok(p)) = prepared.get_mut(&call) {
                    let pf = PathFence::new(&appr, wd, &ctx.engine.workspace_watches, 0);
                    p.approval = Some((gen_id, appr, pf));
                }
            }
            (env.permission, env.generation) = (Some(perm), gen_id);
        }
        Ok((env, prepared))
    }

    async fn intercept_wave<'a>(
        &self,
        hooks: &HookChain,
        act: &Option<Arc<HookChain>>,
        wave: &[(&'a ToolCall, Option<ToolCallEffects>)],
    ) -> Result<Vec<(&'a ToolCall, Result<Value, String>)>, CoreError> {
        let wd = self.ctx.wd();
        let futs = futures::future::join_all(wave.iter().map(|(c, ef)| async move {
            let hc = self
                .ctx
                .hook_ctx(c.call, &c.name, ef.as_ref().map(|e| e.effect_class));
            (
                *c,
                hc.before(hooks, c.input.clone(), &self.state.hook_grants, wd)
                    .await,
            )
        }));
        let out = tokio::select! {
            biased;
            () = self.ctx.cancel.cancelled() => return Err(CoreError::Cancelled),
            r = futs => r,
        };
        if act.as_ref().is_some_and(|h| !h.is_healthy()) {
            return Err(CoreError::Cancelled);
        }
        Ok(out)
    }

    async fn run(
        &mut self,
        calls: Vec<ToolCall>,
        mut before: Vec<Event>,
        last_batch: bool,
        tx: &mut Option<oneshot::Sender<BatchMsg>>,
    ) -> Result<Option<bool>, CoreError> {
        let ctx = self.ctx.clone();
        let preempt = ctx.preempt.clone().unwrap_or_default();
        let has_preempt = ctx.preempt.is_some();
        let ordered: Vec<(PartId, ToolCallId, String)> = calls
            .iter()
            .map(|c| (c.part, c.call, c.name.clone()))
            .collect();
        let exec_ids: Vec<String> = calls
            .iter()
            .map(|_| ctx.engine.executions().new_id())
            .collect();
        let detach_gate = Arc::new(DetachGate::new());
        let batch_started = std::time::Instant::now();
        // A steer takes the batch over only while the turn is not stopped: a
        // stopped turn awaits every call it started and commits its result.
        let prepared_res = if has_preempt {
            tokio::select! {
                biased;
                () = preempt.cancelled() => {
                    ctx.cancel.is_cancelled().then_some(Err(CoreError::Cancelled))
                }
                r = self.prepare(&calls, &mut before) => Some(r),
            }
        } else {
            Some(self.prepare(&calls, &mut before).await)
        };
        let (env, mut prepared) = match prepared_res {
            Some(Ok(v)) => v,
            Some(Err(e)) => {
                if !before.is_empty() {
                    ctx.emit_batch(before).await?;
                }
                return Err(e);
            }
            None => {
                if !before.is_empty() {
                    ctx.emit_batch(before).await?;
                }
                let empty = BTreeMap::new();
                let all: BTreeSet<usize> = (0..ordered.len()).collect();
                emit_steer_receipts(&ctx, &ordered, &exec_ids, &empty, &all, batch_started).await?;
                return Ok(None);
            }
        };
        let env = Arc::new(env);
        let mut audit = BatchAudit::for_order(calls.iter().map(|c| c.call).collect());
        let mixed = self.state.mixed_audit.is_some();
        if let Some(m) = &self.state.mixed_audit {
            audit.groups.clone_from(&m.groups);
        }
        let mut slots: Vec<_> = calls
            .into_iter()
            .map(|call| {
                Some(Slot {
                    prepared: prepared
                        .remove(&call.call)
                        .unwrap_or_else(|| unreachable!("prepared call")),
                    call,
                    consent: Some(Ok(CallConsent::default())),
                    refused: None,
                })
            })
            .collect();
        let finished = ctx.cancel.child_token();
        let _finish = finished.clone().drop_guard();
        let mut preempt_early = false;
        let (mut parked, mut asks, mut groups) = (FuturesUnordered::new(), Vec::new(), Vec::new());
        if !ctx.own_call
            && let Some(perm) = &env.permission
        {
            let (plane, parent_roots) = (perm.plane(), perm.live_parent_roots().await);
            for (idx, slot) in slots.iter_mut().enumerate() {
                let slot = slot
                    .as_mut()
                    .unwrap_or_else(|| unreachable!("undispatched call"));
                let Some((prep, (resolved, _), appr)) = slot
                    .prepared
                    .as_ref()
                    .ok()
                    .and_then(|p| Some((p, p.tool.as_ref().ok()?, p.approval.as_ref()?)))
                else {
                    continue;
                };
                let mut dec = appr.1.clone();
                perm.apply_grants(slot.call.call, &mut dec, parent_roots.as_ref(), &[]);
                let cp = plane.for_tool_call(
                    ctx.message,
                    Arc::new(PermissionToolCall {
                        call_id: slot.call.call,
                        tool: resolved.tool.name().into(),
                        input: prep.input.clone(),
                    }),
                );
                let res = tokio::select! {
                    biased;
                    () = ctx.cancel.cancelled() => break,
                    () = preempt.cancelled(), if has_preempt => {
                        preempt_early = true;
                        break;
                    }
                    r = dec.park(&cp) => r,
                };
                if let Ok((p, _, _)) = &res {
                    groups.append(&mut audit.new_groups(p));
                }
                let outcome = match &res {
                    Err(_) => AuditOutcome::Denied,
                    Ok((_, w, _)) if !w.is_empty() => AuditOutcome::Pending,
                    Ok(_) => AuditOutcome::Allowed,
                };
                let mut ev = AuditDecision::new(env.generation, Some(&dec), Some(perm), outcome);
                if let Ok((p, _, _)) = &res {
                    ev.groups
                        .extend(p.iter().map(|a| audit.groups[&a.key].clone()));
                    ev.groups.sort_unstable();
                    ev.groups.dedup();
                }
                audit.initial.insert(slot.call.call, ev);
                match res {
                    Ok((_, w, c)) if w.is_empty() => slot.consent = Some(Ok(c)),
                    Ok((p, w, c)) => {
                        asks.extend(p);
                        slot.consent = None;
                        parked.push(wait_for_approval(idx, w, c));
                    }
                    Err(e) => slot.consent = Some(Err(e)),
                }
            }
        }
        if ctx.own_call {
            // A user's own call is announced and settles its permission, prompt
            // included, before it waits for other calls: a refusal becomes its
            // consent error, as the approval pass makes it for the model's calls.
            for slot in slots.iter_mut().flatten() {
                let Ok(p) = &mut slot.prepared else { continue };
                if ctx.cancel.is_cancelled() {
                    break;
                }
                ctx.commit_durable(vec![Event::ToolCallRequested {
                    session: ctx.session,
                    message: ctx.message,
                    part: slot.call.part,
                    call: slot.call.call,
                    name: ToolName::new(slot.call.name.as_str()),
                    input: p.input.clone(),
                    provider_data: None,
                }])
                .await?;
                let (Ok((resolved, inv)), Some(Ok(consent))) = (&p.tool, &mut slot.consent) else {
                    continue;
                };
                let mut decided = None;
                if let Err(ToolError::Permission(e)) = env
                    .authorize(
                        &ctx,
                        slot.call.call,
                        resolved,
                        inv,
                        &p.input,
                        &mut p.approval,
                        &p.void,
                        consent,
                        &mut None,
                        &mut decided,
                        &ctx.cancel,
                        &preempt,
                        &mut false,
                    )
                    .await
                {
                    (slot.consent, slot.refused) = (Some(Err(e)), decided);
                }
            }
        }
        if preempt_early || (has_preempt && preempt.is_cancelled() && !ctx.cancel.is_cancelled()) {
            if !before.is_empty() {
                ctx.commit_durable(before).await?;
            }
            let empty = BTreeMap::new();
            let all: BTreeSet<usize> = (0..ordered.len()).collect();
            emit_steer_receipts(&ctx, &ordered, &exec_ids, &empty, &all, batch_started).await?;
            finished.cancel();
            return Ok(None);
        }
        let gen_id = env.generation;
        if !ctx.own_call && ((!mixed && !audit.initial.is_empty()) || !groups.is_empty()) {
            before.push(audit.event(&ctx, self.state.step_number, gen_id, groups, false, false));
        }
        if !before.is_empty() {
            ctx.commit_durable(before).await?;
        }
        if !asks.is_empty() {
            let p = env.perm();
            ctx.engine
                .publish_step_approvals(p, &p.plane(), gen_id, asks, finished.clone())
                .await;
        }
        let hashline = slots.iter().flatten().any(|s| {
            s.prepared
                .as_ref()
                .ok()
                .and_then(|p| p.tool.as_ref().ok())
                .is_some_and(|(t, _)| t.is_hashline_reader())
        });
        let cap = ctx
            .engine
            .stream_governor
            .step_tool_capacity(ctx.depth, hashline);
        let (jobs, cancel) = (self.state.shell_jobs.clone(), ctx.cancel.clone());
        let mut pending: BTreeSet<_> = (0..slots.len()).collect();
        let mut running = FuturesUnordered::new();
        let subs = Arc::new(th::Batch::default());
        let mut r_ef = BTreeMap::<usize, RunningFootprint>::new();
        let mut ready = Vec::with_capacity(cap);
        let (mut failure, mut seen_gen) = (None, Some(0));
        let mut call_tokens: BTreeMap<usize, CancellationToken> = BTreeMap::new();
        // Calls a steer stopped, until the steer or Stop takes the batch.
        let mut held = Vec::new();
        let mut changes = ctx.engine.executions().changes();
        let steer_won = || !cancel.is_cancelled() && has_preempt && preempt.is_cancelled();
        // Only a steer leaves the loop with calls running; the detach branch
        // then owns them, even if the turn is stopped afterwards.
        let mut steered = false;
        while !pending.is_empty() {
            if ready.is_empty() && steer_won() {
                steered = true;
                break;
            }
            let mut external_wait = false;
            let generation = env.fs_gen.load(Ordering::Relaxed);
            if Some(generation) != seen_gen {
                // Earlier mutations can change the resolution of a queued path.
                for slot in slots.iter_mut().flatten() {
                    if let Ok(p) = &mut slot.prepared
                        && let Ok((r, _)) = &p.tool
                    {
                        let ef = ctx.effects(r, &p.input, p.reported.as_deref());
                        if p.effects.as_ref() != Some(&ef) {
                            p.approval = None;
                        }
                        p.effects = Some(ef);
                    }
                }
                for fp in r_ef.values_mut() {
                    if let Some((r, i, rep)) = &fp.input {
                        let c = ctx.effects(r, i, rep.as_deref());
                        fp.current = (fp.original.as_ref() != Some(&c)).then_some(c);
                    }
                }
                seen_gen = Some(generation);
            }
            if failure.is_none()
                && !cancel.is_cancelled()
                && !(has_preempt && preempt.is_cancelled())
                && !self.state.done
            {
                // A later disjoint call may have started while an earlier
                // call waited for approval. Check every running destination,
                // including executions from older detached batches.
                let mut dependencies = Vec::new();
                for fp in r_ef.values() {
                    dependencies.push(fp.original.clone());
                    if let Some(c) = &fp.current {
                        dependencies.push(Some(c.clone()));
                    }
                }
                for &idx in &pending {
                    if r_ef.len() == cap {
                        break;
                    }
                    let Some(slot) = &slots[idx] else { continue };
                    let ef = slot.effects();
                    // Only a call that will run its tool waits for other calls. An
                    // unknown tool, rejected input or a hook veto fails its preparation,
                    // and every refusal (policy, hook or user) is a consent error.
                    let runs = slot.consent.as_ref().is_some_and(Result::is_ok)
                        && slot.prepared.as_ref().is_ok_and(|p| p.tool.is_ok());
                    let local_conflict = runs
                        && dependencies
                            .iter()
                            .any(|p| ToolCallEffects::waits_for_earlier(p.as_ref(), ef));
                    let controller = slot.prepared.as_ref().is_ok_and(|p| {
                        p.tool
                            .as_ref()
                            .is_ok_and(|(r, _)| r.controls_executions(&p.input))
                    });
                    let external_conflict = runs
                        && !controller
                        && ctx.engine.executions().conflicts(
                            &exec_ids[idx],
                            ctx.session,
                            ctx.wd(),
                            ef,
                        );
                    let blocked = slot.consent.is_none() || local_conflict || external_conflict;
                    if blocked {
                        if external_conflict {
                            external_wait = true;
                        }
                        dependencies.push(ef.cloned());
                        continue;
                    }
                    let slot = slots[idx]
                        .take()
                        .unwrap_or_else(|| unreachable!("ready call"));
                    dependencies.push(slot.effects().cloned());
                    let input = slot.prepared.as_ref().ok().and_then(|p| {
                        let (r, _) = p.tool.as_ref().ok()?;
                        (r.has_declared_effects() || p.reported.is_some())
                            .then(|| (r.clone(), p.input.clone(), p.reported.clone()))
                    });
                    r_ef.insert(
                        idx,
                        RunningFootprint {
                            original: slot.effects().cloned(),
                            current: None,
                            input,
                        },
                    );
                    let defer = self.state.defer_notices || self.state.done;
                    let grants = self.state.hook_grants.clone();
                    // An attached tool may explicitly cancel its turn. Only
                    // steerable calls need their own independently stoppable ID.
                    let call_cancel = if has_preempt {
                        cancel.child_token()
                    } else {
                        cancel.clone()
                    };
                    call_tokens.insert(idx, call_cancel.clone());
                    let body_ctx = ctx.clone();
                    let body_env = Arc::clone(&env);
                    let body_jobs = jobs.clone();
                    let gate = Arc::clone(&detach_gate);
                    let body_preempt = preempt.clone();
                    let exec_id = exec_ids[idx].clone();
                    running.push(Box::pin(async move {
                        (
                            idx,
                            Self::call_body(
                                body_ctx,
                                call_cancel,
                                body_preempt,
                                exec_id,
                                gate,
                                defer,
                                grants,
                                slot,
                                body_env,
                                body_jobs,
                            )
                            .await,
                        )
                    }));
                }
            }
            // With calls held here Stop has taken the batch: commit them now.
            if ready.is_empty() && held.is_empty() {
                if running.is_empty()
                    && (parked.is_empty() || cancel.is_cancelled() || self.state.done)
                    && !external_wait
                {
                    break;
                }
                tokio::select! {
                    biased;
                    Some(r) = poll_running(&subs, &mut running) => ready.push(r),
                    Some((idx, consent)) = parked.next(), if !cancel.is_cancelled() && !self.state.done && !(has_preempt && preempt.is_cancelled()) => {
                        let slot = slots[idx].as_mut().unwrap_or_else(|| unreachable!("parked call"));
                        if let Ok(p) = &mut slot.prepared {
                            p.approval = None;
                            seen_gen = None;
                        }
                        slot.consent = Some(consent);
                        continue;
                    }
                    () = preempt.cancelled(), if has_preempt && !cancel.is_cancelled() => {
                        if steer_won() {
                            steered = true;
                            break;
                        }
                    }
                    _ = changes.changed(), if external_wait => {}
                    () = ctx.cancel.cancelled(), if running.is_empty() => break,
                    else => break,
                }
            }
            while let Some(Some(r)) = poll_running(&subs, &mut running).now_or_never() {
                ready.push(r);
            }
            let stopped = cancel.is_cancelled();
            if stopped {
                ready.extend(held.drain(..).map(|(i, c)| (i, Ok(Progress::Skipped(c)))));
            }
            ready.sort_unstable_by_key(|(i, _)| *i);
            let (mut done_calls, mut approvals) = (Vec::with_capacity(ready.len()), Vec::new());
            for (idx, res) in ready.drain(..) {
                r_ef.remove(&idx);
                match res {
                    Ok(Progress::Skipped(call)) if !stopped => held.push((idx, call)),
                    // Once Stop took the batch, a call a steer stopped commits as under Stop alone.
                    Ok(Progress::Done(call) | Progress::Skipped(call)) => {
                        pending.remove(&idx);
                        done_calls.push(call);
                    }
                    Ok(Progress::Parked(parked_call)) => {
                        let (call, prep, appr) = *parked_call;
                        approvals.push((call.call, appr.generation, appr.asks));
                        parked.push(wait_for_approval(idx, appr.wait, appr.consent));
                        slots[idx] = Some(Slot {
                            call,
                            prepared: Ok(prep),
                            consent: None,
                            refused: None,
                        });
                    }
                    Ok(Progress::Rerouted(call)) => {
                        let (call, prepared) = *call;
                        seen_gen = None;
                        slots[idx] = Some(Slot {
                            call,
                            prepared,
                            consent: Some(Ok(CallConsent::default())),
                            refused: None,
                        });
                    }
                    Err(e) => {
                        pending.remove(&idx);
                        failure.get_or_insert(e);
                        cancel.cancel();
                    }
                }
            }
            if !done_calls.is_empty() {
                let aud = (!ctx.own_call).then_some(&mut audit);
                let cp = last_batch && pending.is_empty();
                match drive_while(
                    &subs,
                    Self::commit_calls(&ctx, &mut self.state, done_calls, aud, cp),
                    &mut running,
                    &mut ready,
                )
                .await
                {
                    Ok(o) => self.state.last_outcome = o,
                    Err(e) => {
                        failure.get_or_insert(e);
                        cancel.cancel();
                    }
                }
            }
            for (call, g, asks) in approvals {
                let grps = audit.new_groups(&asks);
                if !grps.is_empty() {
                    let mut batch =
                        empty_batch(g, self.state.step_number, call, grps, false, false);
                    batch.pending_count = 1;
                    let ev = Event::PermissionBatchDecided {
                        session: ctx.session,
                        message: ctx.message,
                        batch: Box::new(batch),
                    };
                    if let Err(e) = drive_while(
                        &subs,
                        ctx.commit_durable(vec![ev]),
                        &mut running,
                        &mut ready,
                    )
                    .await
                    {
                        failure.get_or_insert(e);
                        cancel.cancel();
                        break;
                    }
                }
                let (p, pl) = (env.perm(), env.perm().plane());
                drive_while(
                    &subs,
                    ctx.engine
                        .publish_step_approvals(p, &pl, g, asks, finished.clone()),
                    &mut running,
                    &mut ready,
                )
                .await;
            }
            if ready.is_empty() && steer_won() {
                steered = true;
                break;
            }
        }
        // The other exits leave nothing running; a steer they did not see
        // still skips the calls that are left.
        if !pending.is_empty() && (steered || steer_won()) {
            finished.cancel();
            drop((parked, held));
            // A detached call reports no result here, so record its authorization now.
            let mixed = self.state.mixed_audit.is_some();
            let dispatched: BTreeMap<_, _> = detach_gate
                .detach()
                .into_iter()
                .map(|(call, actual)| (call, actual.and_then(|ev| audit.ran(call, ev, mixed))))
                .collect();
            let steering = ctx.steering.clone();
            let mut detached_calls: HashMap<usize, DetachedCall> = HashMap::new();
            for &idx in &pending {
                let id = exec_ids[idx].clone();
                if dispatched.contains_key(&ordered[idx].1) {
                    ctx.engine.executions().mark_detached(ctx.session, &id);
                    let detached = steering.as_ref().map(|s| s.detached(id.clone()));
                    detached_calls.insert(
                        idx,
                        DetachedCall {
                            id,
                            detached,
                            name: ordered[idx].2.clone(),
                            started: batch_started,
                        },
                    );
                } else if let Some(t) = call_tokens.get(&idx) {
                    t.cancel();
                }
            }
            emit_steer_receipts(
                &ctx,
                &ordered,
                &exec_ids,
                &dispatched,
                &pending,
                batch_started,
            )
            .await?;
            let _ = finish_audit(&ctx, &mut self.state, &mut audit, gen_id, true).await?;
            if let Some(t) = tx.take() {
                let _ = t.send(BatchMsg::Detached);
            }
            while !detached_calls.is_empty() || !running.is_empty() {
                if running.is_empty() {
                    break;
                }
                tokio::select! {
                    biased;
                    Some((idx, res)) = poll_running(&subs, &mut running) => {
                        let Some(dc) = detached_calls.remove(&idx) else {
                            continue;
                        };
                        match res {
                            Ok(Progress::Done(DoneCall::Ran(r))) => {
                                finish_detached_call(&ctx, *r, dc).await;
                            }
                            Ok(Progress::Done(DoneCall::Blocked(call, reason))) => {
                                finish_detached_blocked(&ctx, call, reason, dc).await;
                            }
                            Ok(Progress::Parked(_) | Progress::Rerouted(_) | Progress::Skipped(_)) => {}
                            Err(e) => finish_detached_error(&ctx, e, dc).await,
                        }
                    }
                }
            }
            return Ok(None);
        }
        if ctx.own_call {
            return failure.map_or(Ok(Some(false)), Err);
        }
        let last_batch = last_batch || self.state.done || cancel.is_cancelled();
        let close_step =
            finish_audit(&ctx, &mut self.state, &mut audit, gen_id, last_batch).await?;
        failure.map_or(Ok(Some(close_step)), Err)
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_body(
        ctx: StepCtx,
        cancel: CancellationToken,
        preempt: CancellationToken,
        exec_id: String,
        gate: Arc<DetachGate>,
        defer_notices: bool,
        hook_grants: TurnHookGrants,
        Slot {
            mut call,
            prepared,
            consent,
            refused,
        }: Slot,
        env: Arc<StepEnv>,
        jobs: TaskTracker,
    ) -> Result<Progress, CoreError> {
        let consent = consent.unwrap_or_else(|| unreachable!("ready call has consent"));
        ctx.validate().await?;
        let (act_hooks, disp) = (&env.act_hooks, &env.tool_hooks);
        let before_hooks = disp
            .as_ref()
            .filter(|h| h.handles(HookPoint::ToolExecuteBefore));
        let tool_hooks = disp
            .as_ref()
            .filter(|h| h.handles(HookPoint::ToolExecuteAfter))
            .cloned();
        let PreparedCall {
            input,
            tool,
            place,
            void,
            effects,
            reported,
            mut approval,
        } = match prepared {
            Ok(p) => p,
            Err(r) => return Ok(Progress::Done(DoneCall::Blocked(call, r))),
        };
        if call.raw_input.is_some() && call.input != input {
            call.raw_input = None;
        }
        call.input = input;
        let effect = effects.as_ref().map(|e| e.effect_class);
        let mut after_hooks = tool_hooks
            .as_deref()
            .filter(|h| h.has_tool_after(&call.name, effect));
        let mut input_for_after = after_hooks.map(|_| call.input.clone());
        let staged = ctx.engine.open_staged_events(ctx.session, call.call);
        let started = std::time::Instant::now();
        let execution = ExecutionContext::new(call.raw_input.clone());
        let nested_stamps = Arc::new(Mutex::new(BTreeMap::new()));
        let nested_overload = Arc::new(AtomicBool::new(false));
        let mut fcap = FileCapture::default();
        let (mut ends_turn, mut notices, mut ran_mutating) = (false, Notices::Allowed, false);
        let (mut deferred, mut actual) = (None, refused);
        let (mut result, mut policy) = (Err(ToolError::Cancelled), ToolResultPolicy::Default);
        let mut dispatched = false;
        let mut preempt_skipped = false;
        let mut unavailable = false;
        let mut exec_guard: Option<ExecutionGuard> = None;
        let mut footprint_guard: Option<FootprintGuard> = None;
        if let Ok((resolved, inv)) = &tool {
            policy = resolved.tool.result_policy();
            let (mut consent, rejected) = match consent {
                Ok(c) => (c, None),
                Err(e) => (CallConsent::default(), Some(e)),
            };
            let auth = if let Some(e) = rejected {
                Err(ToolError::Permission(e))
            } else {
                env.authorize(
                    &ctx,
                    call.call,
                    resolved,
                    inv,
                    &call.input,
                    &mut approval,
                    &void,
                    &mut consent,
                    &mut deferred,
                    &mut actual,
                    &cancel,
                    &preempt,
                    &mut preempt_skipped,
                )
                .await
            };
            result = match auth {
                Err(e) => Err(e),
                Ok(mut auth) => {
                    let mut tctx = ToolCtx {
                        workdir: ctx.wd().to_path_buf(),
                        roots: ctx.workspace.roots.clone(),
                        cancel: cancel.clone(),
                        session: Some(ctx.session),
                        operation: ToolOperation::from_tool_call(call.call)
                            .with_actor_claim(ctx.actor_claim),
                        permission: auth.plane.clone(),
                        interaction: ctx.engine.interaction.for_session(ctx.session),
                        skills: ctx.resources.skill_plane(),
                        artifacts: ctx.engine.artifacts,
                        schemas: ctx.binding.uri_plane().clone(),
                        nested: NestedToolPlane::disconnected(),
                        parent_session: ctx.parent_session,
                        agents: Some(ctx.agents.clone()),
                        post_write: (!ctx.binding.post_write().is_empty())
                            .then(|| ctx.binding.post_write().clone()),
                        guidance: ctx.guidance.clone(),
                        job_hub: ctx.engine.job_hub().clone(),
                        jobs: ctx.engine.job_sink(),
                    };
                    let vis = if ctx.own_call {
                        ToolVisibilityOutcome::Preserve
                    } else {
                        ctx.engine
                            .tool_visibility_outcome(
                                ctx.session,
                                Some(&ctx.agent.name),
                                &ctx.resources,
                                ctx.depth,
                            )
                            .await
                    };
                    let leaf = Arc::new(std::sync::Mutex::new(None));
                    tctx.nested = NestedToolPlane::new(Arc::new_cyclic(|me| {
                        super::nested_tools::TurnNestedTools {
                            me: me.clone(),
                            tc: Arc::clone(&ctx.tc),
                            calls: Default::default(),
                            overloaded: nested_overload.clone(),
                            leaf: Arc::downgrade(&leaf),
                            activation_hooks: act_hooks.clone(),
                            before_hooks: before_hooks.cloned(),
                            after_hooks: tool_hooks.clone(),
                            hook_grants: hook_grants.clone(),
                            shell_jobs: jobs.clone(),
                            caller: resolved.tool.name().to_string(),
                            stamps: Arc::clone(&nested_stamps),
                            base: tctx.clone(),
                            visibility: vis,
                            supervisor: ctx.engine.executions().clone(),
                            execution_owner: exec_id.clone(),
                        }
                    }));
                    let perm = env.perm();
                    let mut stale = false;
                    let r = loop {
                        let fs_g = env.fs_gen.load(Ordering::Relaxed);
                        if stale
                            || auth
                                .paths
                                .as_ref()
                                .is_some_and(|p| !p.current(&ctx.engine.workspace_watches, fs_g))
                        {
                            ctx.validate().await?;
                            match env
                                .authorize(
                                    &ctx,
                                    call.call,
                                    resolved,
                                    inv,
                                    &call.input,
                                    &mut approval,
                                    &void,
                                    &mut consent,
                                    &mut deferred,
                                    &mut actual,
                                    &cancel,
                                    &preempt,
                                    &mut preempt_skipped,
                                )
                                .await
                            {
                                Ok(next) => {
                                    tctx.permission = next.plane.clone();
                                    (auth, stale) = (next, false);
                                    continue;
                                }
                                Err(e) => {
                                    fcap = FileCapture::default();
                                    break Err(e);
                                }
                            }
                        }
                        let (slot, cap, queried) = tokio::select! {
                            biased;
                            () = cancel.cancelled() => break Err(ToolError::Cancelled),
                            () = preempt.cancelled() => {
                                preempt_skipped = true;
                                break Err(ToolError::Cancelled);
                            }
                            r = prepare_capture(
                                &ctx.binding,
                                resolved,
                                &call.input,
                                &tctx,
                                reported.as_deref(),
                            ) => match r {
                                Ok(v) => v,
                                Err(e) => break Err(e),
                            },
                        };
                        let fs_g = env.fs_gen.load(Ordering::Relaxed);
                        if auth
                            .paths
                            .as_ref()
                            .is_some_and(|p| !p.current(&ctx.engine.workspace_watches, fs_g))
                        {
                            stale = true;
                            continue;
                        }
                        let run_in = call.input.clone();
                        let disp = perm
                            .dispatch_granted(
                                &ctx.engine,
                                ctx.claim(),
                                auth.gen_id,
                                &auth.grants,
                                auth.parent_roots.as_ref(),
                                async {
                                    if cancel.is_cancelled() {
                                        return Err(ToolError::Cancelled);
                                    }
                                    if preempt.is_cancelled() {
                                        preempt_skipped = true;
                                        return Err(ToolError::Cancelled);
                                    }
                                    let supervisor = ctx.engine.executions().clone();
                                    if !resolved.controls_executions(&run_in) {
                                        let mut changes = supervisor.changes();
                                        let footprint = loop {
                                            if cancel.is_cancelled() {
                                                return Err(ToolError::Cancelled);
                                            }
                                            if preempt.is_cancelled() {
                                                preempt_skipped = true;
                                                return Err(ToolError::Cancelled);
                                            }
                                            if let Some(fp) = supervisor.try_footprint(
                                                exec_id.clone(),
                                                ctx.session,
                                                ctx.wd(),
                                                effects.clone(),
                                                effects.clone(),
                                            ) {
                                                break fp;
                                            }
                                            tokio::select! {
                                                biased;
                                                () = cancel.cancelled() => {
                                                    return Err(ToolError::Cancelled);
                                                }
                                                () = preempt.cancelled() => {
                                                    preempt_skipped = true;
                                                    return Err(ToolError::Cancelled);
                                                }
                                                _ = changes.changed() => {}
                                            }
                                        };
                                        *lock(&leaf) = ctx
                                            .engine
                                            .stream_governor
                                            .acquire_leaf(resolved, ctx.session, ctx.depth, &cancel)
                                            .await?;
                                        footprint_guard = Some(footprint);
                                    }
                                    // The last chance to fall back: from here on
                                    // the provider may have run.
                                    if !ctx.can_serve(&call.name, place, &cancel).await? {
                                        unavailable = true;
                                        lock(&leaf).take();
                                        return Err(ToolError::Cancelled);
                                    }
                                    if cancel.is_cancelled()
                                        || preempt.is_cancelled()
                                        || !gate.try_dispatch(call.call, actual.as_ref())
                                    {
                                        lock(&leaf).take();
                                        if !cancel.is_cancelled() {
                                            preempt_skipped = true;
                                        }
                                        return Err(ToolError::Cancelled);
                                    }
                                    let guard = supervisor.create(
                                        exec_id.clone(),
                                        ctx.session,
                                        call.call,
                                        resolved.tool.name().to_string(),
                                        cancel.clone(),
                                    );
                                    dispatched = true;
                                    exec_guard = Some(guard);
                                    fcap = cap;
                                    // Opaque and session-control calls can change path resolution too.
                                    ran_mutating = effects.as_ref().is_some_and(|e| {
                                        e.effect_class != EffectClass::ReadOnly
                                            || e.exclusivity == Exclusivity::Exclusive
                                            || !e.write_set.is_empty()
                                    });
                                    let body = staged.scope(execute_body(
                                        ctx.tc.as_ref(),
                                        perm,
                                        resolved,
                                        &tctx,
                                        run_in,
                                        queried.as_ref().or(effects.as_ref()),
                                        &jobs,
                                        &execution,
                                        slot,
                                    ));
                                    let r = match (resolved.tool.name(), ctx.preview.as_ref()) {
                                        ("bash", Some(model)) => {
                                            crate::core_kernel::output_cap::BASH_PREVIEW
                                                .scope(model.preview.clone(), body)
                                                .await
                                        }
                                        ("read", Some(model)) => {
                                            crate::core_kernel::output_cap::RECENT_ARTIFACTS
                                                .scope(model.recent.clone(), body)
                                                .await
                                        }
                                        _ => body.await,
                                    };
                                    lock(&leaf).take();
                                    // A tool that cancelled its call stops the turn, unless the
                                    // gate gave the call to the steer.
                                    if cancel.is_cancelled() && !gate.detached() {
                                        ctx.cancel.cancel();
                                    }
                                    r
                                },
                            )
                            .await?;
                        if let Some(r) = disp {
                            break r;
                        }
                        (approval, stale) = (None, true);
                    };
                    ends_turn = r.is_ok() && resolved.tool.ends_turn();
                    if let Ok(o) = &r {
                        notices = execution
                            .notices
                            .get()
                            .copied()
                            .unwrap_or_else(|| resolved.tool.notices(o));
                    }
                    r
                }
            };
        }
        if unavailable {
            drop(footprint_guard.take());
            let next = PreparedCall::reroute(&ctx, &call, env.perm(), &cancel).await;
            return Ok(Progress::Rerouted(Box::new((call, next))));
        }
        if let Some(def) = deferred {
            let prep = PreparedCall {
                input: call.input.clone(),
                tool,
                place,
                void,
                effects,
                reported,
                approval: None,
            };
            return Ok(Progress::Parked(Box::new((call, prep, def))));
        }
        let result = match tool {
            Err(e) if !cancel.is_cancelled() => Err(e),
            _ => result,
        };
        execution.finish_capture(&mut fcap, effects.as_ref()).await;
        let overloaded = matches!(&result, Err(ToolError::Overloaded(_)))
            || nested_overload.load(Ordering::Relaxed);
        if ran_mutating {
            env.fs_gen.fetch_add(1, Ordering::Relaxed);
        }
        let artifact =
            BashArtifactGuard::capture(call.name.as_str(), result.as_ref().ok(), ctx.wd()).await;
        let time_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let may_notify =
            !(ctx.own_call || ends_turn || notices != Notices::Allowed || defer_notices);
        let hc = ctx.hook_ctx(call.call, &call.name, effect);
        let par_rep = hc
            .after_parallel(
                &mut after_hooks,
                &mut input_for_after,
                &result,
                time_ms,
                may_notify,
                &cancel,
            )
            .await;
        let after_hooks = after_hooks.and_then(|_| tool_hooks.clone());
        let stamps = std::mem::take(&mut *nested_stamps.lock().await);
        let done = DoneCall::Ran(Box::new(RanCall {
            call,
            result,
            policy,
            notices,
            ends_turn,
            overloaded,
            act_hooks: act_hooks.clone(),
            after_hooks,
            input_for_after,
            effect,
            par_rep,
            capture: fcap,
            artifact,
            staged,
            stamps,
            time_ms,
            actual,
            execution: exec_guard,
            footprint: footprint_guard,
        }));
        // A call the steer stopped hands back what Stop commits: the gate
        // decides which of them took the batch.
        Ok(if preempt_skipped {
            Progress::Skipped(done)
        } else {
            Progress::Done(done)
        })
    }

    async fn commit_calls(
        ctx: &StepCtx,
        state: &mut ToolState,
        calls: Vec<DoneCall>,
        mut audit: Option<&mut BatchAudit>,
        checkpoint: bool,
    ) -> Result<(bool, Option<String>), CoreError> {
        ctx.validate().await?;
        // Calls that ran commit their results even after a stop; the other
        // holders of this lock are bounded by the turn's cancellation.
        let uncancelled = CancellationToken::new();
        let mut comp = ctx
            .engine
            .lock_tool_completion(ctx.session, &uncancelled)
            .await?;
        let mut acc = CommitAcc::new(calls.len());
        for call in calls {
            if acc.has_staged && matches!(&call, DoneCall::Ran(c) if c.after_hooks.is_some()) {
                acc.publish(ctx, comp).await?;
                comp = ctx
                    .engine
                    .lock_tool_completion(ctx.session, &uncancelled)
                    .await?;
            }
            match call {
                DoneCall::Blocked(tc, reason) => {
                    let failure = plugin_blocked(&reason);
                    let msg = failure.to_string();
                    let ev = tc.error_event(ctx.session, ctx.message, failure);
                    acc.results.push(ToolResultBatch {
                        blobs: Vec::new(),
                        events: vec![ev],
                        staged: Vec::new(),
                    });
                    acc.outcome = (false, Some(msg));
                }
                DoneCall::Ran(c) => {
                    if let Err(e) =
                        Self::finish_call(ctx, state, *c, audit.as_deref_mut(), &mut acc).await
                    {
                        acc.failure.get_or_insert(e);
                    }
                }
            }
        }
        if checkpoint
            && !ctx.cancel.is_cancelled()
            && let Some(result) = acc.results.last_mut()
            && let Some(cp) = ctx.engine.permission_budget_checkpoint(ctx.session).await
        {
            result.staged.extend(cp.events);
            acc.artifacts.push(cp.on_commit);
        }
        acc.publish(ctx, comp).await?;
        acc.failure.map_or(Ok(acc.outcome), Err)
    }

    async fn finish_call(
        ctx: &StepCtx,
        state: &mut ToolState,
        mut r: RanCall,
        audit: Option<&mut BatchAudit>,
        acc: &mut CommitAcc,
    ) -> Result<(), CoreError> {
        let (mut own_audit, mut final_auth) = (None, None);
        if let Some(audit) = audit {
            if let Some(ev) = r.actual {
                final_auth = audit.ran(r.call.call, ev, state.mixed_audit.is_some());
            } else if matches!(r.result, Err(ToolError::Permission(_)))
                && let Some(init) = audit.initial.get(&r.call.call)
                && init.outcome != AuditOutcome::Allowed
            {
                // Refused before dispatch: by the decision it was denied under, or
                // by the answer to its prompt.
                let mut d = init.clone();
                if d.outcome == AuditOutcome::Pending {
                    (d.outcome, d.source) = (AuditOutcome::Denied, PermissionSource::User);
                    d.groups.clear();
                }
                final_auth = audit.ran(r.call.call, d, state.mixed_audit.is_some());
            }
        } else if ctx.own_call
            && let Some(ev) = r.actual
        {
            let g = ev.generation;
            let mut a = BatchAudit::for_order(vec![r.call.call]);
            a.initial.insert(r.call.call, ev);
            own_audit = Some(a.event(ctx, state.step_number, g, Vec::new(), false, false));
        }
        state.overloaded |= r.overloaded;
        let hc = ctx.hook_ctx(r.call.call, &r.call.name, r.effect);
        let rep = match (r.after_hooks.as_deref(), r.input_for_after) {
            (Some(h), Some(i)) => {
                let n = !(ctx.own_call
                    || r.ends_turn
                    || r.notices != Notices::Allowed
                    || state.done
                    || state.defer_notices);
                hc.after(h, Some(&r.staged), i, &r.result, r.time_ms, n, &ctx.cancel)
                    .await
            }
            _ => r.par_rep,
        };
        let staged_ok = r.result.is_ok();
        if r.after_hooks.is_some() {
            acc.cp_file = None;
        }
        let (blobs, changed, stamps) = Box::pin(r.capture.finish_in_wave(
            ctx.engine.store(),
            ctx.session,
            ctx.message,
            Some(r.call.call),
            r.result.as_ref().ok(),
            (&ctx.engine.workspace_watches, ctx.wd()),
            &mut acc.budget,
            &mut acc.cp_file,
        ))
        .await?;
        let mut events: Vec<_> = changed.into_iter().chain(own_audit).collect();
        let replaced = rep.is_some();
        let mut result = rep.unwrap_or(r.result);
        if r.act_hooks.as_ref().is_some_and(|h| !h.is_healthy()) {
            if let Some(g) = r.execution.take() {
                g.finish(ExecutionStatus::Cancelled);
            }
            acc.results.push(ToolResultBatch {
                blobs,
                events,
                staged: Vec::new(),
            });
            acc.outcome = (false, None);
            acc.failure.get_or_insert(CoreError::Cancelled);
            return Ok(());
        }
        if let Ok(o) = &mut result {
            r.artifact.remove_unowned_path(o);
        }
        r.stamps
            .extend(stamps.into_iter().map(|f| (f.path.clone(), f)));
        let withheld = r.notices != Notices::Allowed;
        state.defer_notices |= r.notices == Notices::NotInRound || (withheld && replaced);
        let result = match result {
            Ok(o) if ctx.own_call => Ok(cap_tool_output_with_policy(o, r.policy)),
            Ok(o) => {
                let mcp = r.call.name.as_str().starts_with("mcp__")
                    && r.policy == ToolResultPolicy::Default
                    && !replaced
                    && o.get("attachments").is_none()
                    && o.get("output")
                        .and_then(Value::as_str)
                        .is_some_and(|s| crate::tool::preview::Preview::eligible(s.len() as u64));
                let store = ctx.engine.artifacts.store(ctx.wd());
                // Capping may spill to disk, so keep it off the async workers.
                let policy = r.policy;
                let name = r.call.name.clone();
                let preview = ctx
                    .preview
                    .as_ref()
                    .filter(|_| mcp)
                    .map(|model| model.preview.clone());
                let capped = tokio::task::spawn_blocking(move || {
                    if let Some(mut preview) = preview {
                        preview.tokens = preview.tokens.min(1500);
                        if let Some(result) = crate::core_kernel::output_cap::mcp_preview(
                            &o,
                            &store,
                            name.as_str(),
                            &preview,
                        ) {
                            return result;
                        }
                    }
                    cap_tool_output_spilling(o, policy, &store, name.as_str())
                })
                .await
                .map_err(|e| {
                    CoreError::Tool(Arc::new(ToolError::Other(format!(
                        "tool output spill task failed: {e}"
                    ))))
                })?;
                Ok(capped)
            }
            Err(e) => Err(e),
        };
        let retains = result.as_ref().is_ok_and(|o| r.artifact.retained_by(o));
        let cleanup_err = if retains {
            None
        } else {
            r.artifact.discard().await.err()
        };
        let ok = result.is_ok() && cleanup_err.is_none();
        let status = match (&cleanup_err, &result) {
            (Some(_), _) => ExecutionStatus::Failed,
            (None, r) => crate::engine::engine::turn::execution::execution_status(r),
        };
        let err_text = result.as_ref().err().map(ToString::to_string);
        state.done |= r.ends_turn && ok;
        let mut event = match (cleanup_err.as_ref(), result) {
            (Some(e), _) => r.call.error_event(
                ctx.session,
                ctx.message,
                match e {
                    CoreError::Tool(t) => t.failure(),
                    _ => ToolFailure::new(
                        FailureKind::Internal,
                        "ARTIFACT_CLEANUP_FAILED",
                        e.to_string(),
                    ),
                },
            ),
            (None, Ok(mut o)) => {
                if !state.done
                    && let Some(n) = ctx.engine.job_hub().take_notices(ctx.session).await
                {
                    append_steer_notice(&mut o, &format!("\n\n{n}"));
                }
                if !state.done
                    && let Some(dl) = deadline::current()
                {
                    if let Some(st) = dl.take_notice(ctx.session) {
                        let dtool = super::messages::delivery_tool(&ctx.resources, &ctx.offered);
                        append_steer_notice(&mut o, &format!("\n\n{}", dl.notice(st, dtool)));
                    } else if let Some(clk) = dl.take_clock(ctx.session) {
                        append_steer_notice(&mut o, &format!("\n\n{clk}"));
                    }
                }
                r.call.result_event(ctx.session, ctx.message, o, r.time_ms)
            }
            (None, Err(e)) => r.call.error_event(ctx.session, ctx.message, e.failure()),
        };
        let staged = if staged_ok && ok && !(withheld && replaced) && !ctx.cancel.is_cancelled() {
            r.staged.take()
        } else {
            drop(r.staged);
            Vec::new()
        };
        match &mut event {
            Event::ToolResult { authorization, .. } | Event::ToolError { authorization, .. } => {
                *authorization = final_auth;
            }
            _ => unreachable!(),
        }
        events.push(event);
        events.extend(observation(
            ctx.session,
            false,
            r.stamps.into_values().collect(),
        ));
        let mut batch = ToolResultBatch {
            blobs,
            events,
            staged: Vec::new(),
        };
        acc.has_staged |= !staged.is_empty();
        for s in staged {
            batch.staged.push(s.event);
            acc.callbacks.extend(s.on_commit);
        }
        if retains {
            acc.artifacts.push(Box::new(move || r.artifact.disarm()));
        }
        acc.results.push(batch);
        acc.outcome = (ok, err_text);
        if acc.failure.is_none() {
            acc.failure = cleanup_err;
        }
        if let Some(g) = r.execution.take() {
            g.finish(status);
        }
        drop(r.footprint.take());
        Ok(())
    }
}

/// Writes the step's settled record when its last chunk ends or a chunk
/// detaches. An earlier chunk of a mixed step merges into the step's stash,
/// which `end_step` writes if no later chunk takes it.
async fn finish_audit(
    tc: &TurnContext,
    state: &mut ToolState,
    audit: &mut BatchAudit,
    gen_id: u64,
    last_batch: bool,
) -> Result<bool, CoreError> {
    if let Some(m) = &mut state.mixed_audit {
        m.actual.extend(std::mem::take(&mut audit.initial));
        m.actual.extend(std::mem::take(&mut audit.actual));
        m.groups = std::mem::take(&mut audit.groups);
        m.generation = Some(gen_id);
        if !last_batch {
            return Ok(false);
        }
        *audit = state
            .mixed_audit
            .take()
            .unwrap_or_else(|| unreachable!("mixed step"));
    }
    settle_audit(tc, state.step_number, audit, gen_id).await?;
    Ok(true)
}

/// Writes a step's settled record, once per step.
async fn settle_audit(
    tc: &TurnContext,
    step: u32,
    audit: &BatchAudit,
    gen_id: u64,
) -> Result<(), CoreError> {
    tc.engine
        .flush_permission_budget(tc.session, tc.claim())
        .await?;
    let ledger = &tc.engine.session_permissions.grants;
    let step_end = ledger.mutation_for(tc.session).lock_owned().await;
    let closes_step = ledger.has_step_grant(tc.session);
    if closes_step || audit.changed() {
        let ev = audit.event(tc, step, gen_id, Vec::new(), true, closes_step);
        let envs = tc
            .engine
            .store
            .commit_durable(tc.claim(), tc.session, vec![ev])
            .await?;
        drop(step_end);
        tc.engine.emit_committed(envs).await;
    }
    Ok(())
}

async fn emit_steer_receipts(
    ctx: &StepCtx,
    ordered: &[(PartId, ToolCallId, String)],
    exec_ids: &[String],
    dispatched: &BTreeMap<ToolCallId, Option<Box<ToolAuthorization>>>,
    pending: &BTreeSet<usize>,
    started: std::time::Instant,
) -> Result<(), CoreError> {
    if pending.is_empty() {
        return Ok(());
    }
    let time_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let mut events = Vec::with_capacity(pending.len() * 2);
    for &idx in pending {
        let (part, call, _) = &ordered[idx];
        if let Some(authorization) = dispatched.get(call) {
            let id = &exec_ids[idx];
            events.push(Event::Extension {
                session: ctx.session,
                bundle: "hya.steer".into(),
                kind: "detached".into(),
                payload: json!({ "executionId": id, "callId": call.to_string() }),
            });
            events.push(Event::ToolResult {
                session: ctx.session,
                message: ctx.message,
                part: *part,
                call: *call,
                output: json!({
                    "status": "running",
                    "executionId": id,
                    "notification": "automatic"
                }),
                time_ms,
                authorization: authorization.clone(),
            });
        } else {
            events.push(Event::ToolResult {
                session: ctx.session,
                message: ctx.message,
                part: *part,
                call: *call,
                output: json!({ "status": "skipped", "reason": "steered" }),
                time_ms,
                authorization: None,
            });
        }
    }
    let uncancelled = CancellationToken::new();
    let comp = ctx
        .engine
        .lock_tool_completion(ctx.session, &uncancelled)
        .await?;
    let batch = ToolResultBatch {
        blobs: Vec::new(),
        events,
        staged: Vec::new(),
    };
    ctx.engine
        .publish_tool_results(
            ctx.claim(),
            ctx.session,
            vec![batch],
            Vec::new(),
            Vec::new(),
            comp,
        )
        .await
}

async fn finish_detached_artifact(
    ctx: &StepCtx,
    result: &Result<Value, ToolError>,
    dc: DetachedCall,
) {
    let delivery = store_artifact(
        ctx.engine.artifacts.store(ctx.wd()),
        dc.name.clone(),
        result,
    )
    .await;
    publish_delivery(ctx, dc, delivery).await;
}

async fn publish_delivery(
    ctx: &StepCtx,
    dc: DetachedCall,
    delivery: super::execution::ArtifactDelivery,
) {
    let duration_ms = u64::try_from(dc.started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if let Some(mut detached) = dc.detached {
        let notice = delivery.notice(&dc.id, &dc.name, duration_ms);
        let ev = super::super::steering::event(
            ctx.session,
            "finished",
            json!({
                "turnId": ctx.steering.as_ref().map(|s|s.turn.to_string()), "executionId":dc.id,
                "status":delivery.status.as_str(), "tool":dc.name,"durationMs":duration_ms,
                "artifact":delivery.handle, "notice":notice
            }),
        );
        if let Err(e) = ctx.engine.emit(ctx.session, ev).await {
            tracing::warn!(error = %e, execution = %dc.id, "cannot record execution completion");
        }
        detached.publish(notice);
    }
}

async fn finish_detached_blocked(ctx: &StepCtx, _call: ToolCall, reason: String, dc: DetachedCall) {
    let failure = plugin_blocked(&reason);
    let result: Result<Value, ToolError> = Err(ToolError::Other(failure.to_string()));
    finish_detached_artifact(ctx, &result, dc).await;
}

async fn finish_detached_error(ctx: &StepCtx, error: CoreError, dc: DetachedCall) {
    let result: Result<Value, ToolError> = Err(ToolError::Other(error.to_string()));
    finish_detached_artifact(ctx, &result, dc).await;
}

async fn finish_detached_call(ctx: &StepCtx, mut r: RanCall, dc: DetachedCall) {
    let tool = r.call.name.clone();
    let hc = ctx.hook_ctx(r.call.call, &tool, r.effect);
    let rep = match (r.after_hooks.as_deref(), r.input_for_after) {
        (Some(h), Some(i)) => {
            hc.after(
                h,
                Some(&r.staged),
                i,
                &r.result,
                r.time_ms,
                false,
                &ctx.cancel,
            )
            .await
        }
        _ => r.par_rep,
    };
    let mut result = rep.unwrap_or(r.result);
    if let Ok(output) = &mut result {
        r.artifact.remove_unowned_path(output);
        if r.artifact.retained_by(output) {
            // A large Bash response contains a handle to the full capture.
            // Do not invalidate that handle when storing the outer result.
            r.artifact.disarm();
        }
    }
    let mut budget = BatchBlobBudget::default();
    let mut cp_file = None;
    let finished = Box::pin(r.capture.finish_in_wave(
        ctx.engine.store(),
        ctx.session,
        ctx.message,
        Some(r.call.call),
        result.as_ref().ok(),
        (&ctx.engine.workspace_watches, ctx.wd()),
        &mut budget,
        &mut cp_file,
    ))
    .await;
    let (blobs, changed, stamps) = match finished {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(%e, call = %r.call.call, "detached tool capture finish failed");
            (Vec::new(), None, Vec::new())
        }
    };
    r.stamps
        .extend(stamps.into_iter().map(|f| (f.path.clone(), f)));
    let mut events: Vec<Event> = changed.into_iter().collect();
    events.extend(observation(
        ctx.session,
        false,
        r.stamps.into_values().collect(),
    ));
    let staged_ok = result.is_ok() && !ctx.cancel.is_cancelled();
    let staged = if staged_ok {
        r.staged.take()
    } else {
        drop(r.staged);
        Vec::new()
    };
    let delivery =
        store_artifact(ctx.engine.artifacts.store(ctx.wd()), tool.clone(), &result).await;
    let _ = r.artifact.discard().await;
    if !events.is_empty() || !blobs.is_empty() || !staged.is_empty() {
        let uncancelled = CancellationToken::new();
        match ctx
            .engine
            .lock_tool_completion(ctx.session, &uncancelled)
            .await
        {
            Ok(comp) => {
                let mut callbacks = Vec::new();
                let mut batch = ToolResultBatch {
                    blobs,
                    events,
                    staged: Vec::new(),
                };
                for s in staged {
                    batch.staged.push(s.event);
                    callbacks.extend(s.on_commit);
                }
                if let Err(e) = ctx
                    .engine
                    .publish_tool_results(
                        ctx.claim(),
                        ctx.session,
                        vec![batch],
                        Vec::new(),
                        callbacks,
                        comp,
                    )
                    .await
                {
                    tracing::warn!(%e, call = %r.call.call, "detached tool side-effect commit failed");
                }
            }
            Err(e) => {
                tracing::warn!(%e, call = %r.call.call, "detached tool completion lock failed");
            }
        }
    }
    if let Some(g) = r.execution.take() {
        g.finish(delivery.status);
    }
    drop(r.footprint.take());
    publish_delivery(ctx, dc, delivery).await;
}

async fn wait_for_approval(
    idx: usize,
    wait: ParkedApproval,
    consent: CallConsent,
) -> (usize, Result<CallConsent, PermissionError>) {
    let res = match deadline::current() {
        Some(run) => {
            let dl = tokio::time::Instant::now() + run.remaining().saturating_sub(run.grace());
            wait.wait_until(consent, dl).await
        }
        None => wait.wait(consent).await,
    };
    (idx, res)
}

async fn poll_running<T>(
    sub: &Arc<th::Batch>,
    running: &mut FuturesUnordered<impl Future<Output = T>>,
) -> Option<T> {
    use futures::Stream as _;
    std::future::poll_fn(|cx| sub.poll(|| std::pin::Pin::new(&mut *running).poll_next(cx))).await
}

async fn drive_while<T, O>(
    sub: &Arc<th::Batch>,
    work: impl Future<Output = O>,
    running: &mut FuturesUnordered<impl Future<Output = T>>,
    completed: &mut Vec<T>,
) -> O {
    tokio::pin!(work);
    loop {
        tokio::select! {
            biased;
            r = &mut work => return r,
            Some(r) = poll_running(sub, running) => completed.push(r),
        }
    }
}

fn append_steer_notice(output: &mut Value, notice: &str) {
    let Value::Object(obj) = output else {
        *output =
            serde_json::json!({ "result": std::mem::take(output), "steer": notice.trim_start() });
        return;
    };
    let (k, v) = match (obj.get("output"), obj.get("steer")) {
        (Some(Value::String(t)), _) => ("output", format!("{t}{notice}")),
        (_, Some(Value::String(t))) => ("steer", format!("{t}{notice}")),
        _ => ("steer", notice.trim_start().to_string()),
    };
    obj.insert(k.to_string(), Value::String(v));
}
