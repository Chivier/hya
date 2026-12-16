use super::SessionEngine;
use crate::core_kernel::CoreError;
use crate::engine::TurnBinding;
use crate::engine::hooks::HookChain;
use crate::engine::permission_mode::{
    ModeApprover, PublishedPermissionMode, SessionPermissionMode, builtin_permission_modes,
    derive_plane, effective_model,
};
use crate::engine::store_bridge::commit_permission_change;
use crate::tool::permission_batch::{
    ApprovalGroupKey, ApprovalScope, BatchSnapshot, CallApproval, CallConsent, GrantId, GroupedAsk,
    ScopedGrant,
};
use crate::tool::{
    Action, AskOutcome, Decision, GrantScope, Invocation, Mode, PermissionInterceptor,
    PermissionModel, PermissionPlane, PermissionToolCall, ProjectScope, Resource,
};
use futures::future::BoxFuture;
use hya_domain::domain::{
    ActorClaim, AgentName, Event, ProjectId, Role, SessionId, ToolCallId,
    permission::{PermissionGrantRef, PermissionRevocation},
};
use std::collections::{HashMap, hash_map::Entry};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

type PolicyView = Arc<dyn Fn() -> (u64, PermissionPlane) + Send + Sync>;
type StepView = (u64, PermissionPlane, Arc<dyn BatchSnapshot>);
type ScanView = Arc<dyn Fn() -> Arc<dyn BatchSnapshot> + Send + Sync>;
type SessionPolicyCell = Arc<RwLock<SessionPolicy>>;
type ModeEntry = (u64, u64, Option<SessionPermissionMode>);

fn with_builtin_modes(extra: Vec<PublishedPermissionMode>) -> Vec<PublishedPermissionMode> {
    let mut modes = builtin_permission_modes();
    modes.extend(extra);
    modes
}
fn mlock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
fn rlock<T>(m: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(PoisonError::into_inner)
}
fn wlock<T>(m: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
pub(super) struct SessionPermissions {
    modes: RwLock<HashMap<SessionId, ModeEntry>>,
    changes: AtomicU64,
    sessions: Mutex<HashMap<SessionId, SessionPolicyCell>>,
    pub(super) grants: Arc<super::scoped_grants::ScopedGrants>,
    step_approvals: RwLock<Option<mpsc::UnboundedSender<StepApprovalBatch>>>,
}
pub struct StepApprovalBatch {
    pub asks: Vec<GroupedAsk>,
    pub finished: CancellationToken,
    pub published: oneshot::Sender<()>,
    pub policy_current: Box<dyn Fn() -> bool + Send>,
}

#[derive(Default)]
struct CanonicalPathCache(HashMap<OsString, (u64, u64)>);
impl CanonicalPathCache {
    fn resolve(
        &mut self,
        path: &Path,
        watches: &crate::core_kernel::kernel::WorkspaceWatches,
    ) -> Result<PathBuf, crate::tool::project_scope::Unresolved> {
        let (raw, rev) = (path.as_os_str(), watches.path_revision(path));
        if rev.is_some() && self.0.get(raw).copied() == rev {
            return Ok(path.to_owned());
        }
        let canon = crate::tool::project_scope::resolve_path(path);
        if let Some(r) = rev
            && canon.as_ref().ok().map(|p| p.as_os_str()) == Some(raw)
            && !path.components().any(|c| c == Component::ParentDir)
        {
            if self.0.len() == 1024 {
                self.0.clear();
            }
            self.0.insert(raw.to_owned(), r);
        } else {
            self.0.remove(raw);
        }
        canon
    }
}

struct SessionPolicy {
    root: SessionId,
    binding: TurnBinding,
    workdir: PathBuf,
    roots: Vec<PathBuf>,
    scope: ProjectScope,
    external_dirs: Vec<PathBuf>,
    grant_base: Vec<PathBuf>,
    additional_roots: Vec<PathBuf>,
    grant_scope: GrantScope,
    view: Arc<dyn Fn() -> StepView + Send + Sync>,
    scan: ScanView,
    ask_hooks: Option<Arc<HookChain>>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct LiveParentRoots {
    pub(super) project: Option<ProjectId>,
    pub(super) roots: Vec<PathBuf>,
    pub(super) workdir: Option<PathBuf>,
}
pub(super) struct ToolPermission {
    current: PolicyView,
    step: Arc<dyn Fn() -> StepView + Send + Sync>,
    approver: Arc<LiveModeApprover>,
    store: Arc<dyn crate::store::ports::ProjectionRead>,
    projects: Arc<dyn crate::store::ports::ProjectCatalog>,
}
pub(super) struct PermissionBudgetCheckpoint {
    pub(super) events: Vec<Event>,
    pub(super) on_commit: Box<dyn FnOnce() + Send>,
}

impl ToolPermission {
    pub(super) fn generation(&self) -> u64 {
        (self.current)().0
    }
    pub(super) fn view(&self) -> (u64, PermissionPlane) {
        let (g, p, _) = self.step_view();
        (g, p)
    }
    pub(super) fn plane(&self) -> PermissionPlane {
        self.view().1
    }
    pub(super) fn step_view(&self) -> StepView {
        let (g, p, s) = (self.step)();
        (
            g,
            p.append_interceptor(self.approver.clone())
                .prepend_interceptor(Arc::new(LivePermissionAsk(
                    Arc::clone(&self.approver.policy),
                    self.approver.agent.clone(),
                ))),
            s,
        )
    }
    pub(super) async fn execute_tool(
        &self,
        tool: &dyn crate::tool::Tool,
        ctx: &crate::tool::ToolCtx,
        input: serde_json::Value,
    ) -> Result<serde_json::Value, crate::tool::ToolError> {
        if tool.name() == "grep" {
            let cell = self.approver.policy.clone();
            crate::core_kernel::kernel::tools::with_grep_policy(
                move || (rlock(&cell).scan)(),
                tool.execute(ctx, input),
            )
            .await
        } else {
            tool.execute(ctx, input).await
        }
    }
    pub(super) async fn dispatch<T>(
        &self,
        generation: u64,
        execution: impl Future<Output = T>,
    ) -> Option<T> {
        let (mut execution, mut admitted) = (std::pin::pin!(execution), false);
        std::future::poll_fn(|cx| {
            if !admitted {
                if self.generation() != generation {
                    return std::task::Poll::Ready(None);
                }
                admitted = true;
            }
            execution.as_mut().poll(cx).map(Some)
        })
        .await
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn approve_step_call(
        &self,
        approval: &mut CallApproval,
        plane: PermissionPlane,
        inv: &Invocation,
        model: PermissionModel,
        generation: u64,
        consent: &mut CallConsent,
        parked: bool,
    ) -> Result<Option<PermissionPlane>, crate::tool::PermissionError> {
        approval
            .authorize_next(
                plane,
                inv,
                model,
                generation,
                self.current.clone(),
                consent,
                parked,
            )
            .await
    }
    pub(super) async fn live_parent_roots(&self) -> Option<LiveParentRoots> {
        let root = self.approver.root;
        if self.approver.session == root {
            return None;
        }
        if !self.approver.modes.grants.has_inheritable_grants(root) {
            return None;
        }
        let proj = match self.store.read_projection_core(root).await {
            Ok(proj) => proj,
            Err(error) => {
                tracing::warn!(%root, %error, "could not refresh inherited grant roots");
                return None;
            }
        };
        let canon = |r: PathBuf| crate::tool::project_scope::resolve_path(&r).unwrap_or(r);
        let project = proj.session.project;
        let mut roots: Vec<_> = match project {
            Some(project) => match self.projects.get_project(project).await {
                Ok(Some(f)) if !f.archived => {
                    f.roots.into_iter().map(PathBuf::from).map(canon).collect()
                }
                Ok(_) => Vec::new(),
                Err(error) => {
                    tracing::warn!(%project, %error, "could not refresh inherited project roots");
                    Vec::new()
                }
            },
            None => Vec::new(),
        };
        roots.extend(super::roots::intact_session_roots(
            &proj.session.additional_roots,
        ));
        let workdir = super::session_state::projection_workdir(&proj).map(canon);
        Some(LiveParentRoots {
            project,
            roots,
            workdir,
        })
    }
    pub(super) fn apply_grants(
        &self,
        call: ToolCallId,
        approval: &mut CallApproval,
        parent_roots: Option<&LiveParentRoots>,
    ) {
        let policy = rlock(&self.approver.policy);
        self.approver.modes.grants.apply(
            self.approver.session,
            self.approver.root,
            &policy.scope,
            call,
            approval,
            parent_roots,
        );
    }
    pub(super) fn grant_audit_refs(
        &self,
        ids: impl Iterator<Item = GrantId>,
    ) -> Vec<PermissionGrantRef> {
        self.approver
            .modes
            .grants
            .audit_refs(ids, self.approver.session, self.approver.root)
    }
    pub(super) async fn dispatch_granted<T>(
        &self,
        engine: &SessionEngine,
        claim: Option<&ActorClaim>,
        generation: u64,
        grants: &[GrantId],
        parent_roots: Option<&LiveParentRoots>,
        execution: impl Future<Output = T>,
    ) -> Result<Option<T>, CoreError> {
        if grants.is_empty() {
            return Ok(self.dispatch(generation, execution).await);
        }
        let ledger = &self.approver.modes.grants;
        let (session, root) = (self.approver.session, self.approver.root);
        let locks = ledger.lock_grant_owners(session, root).await;
        if self.live_parent_roots().await.as_ref() != parent_roots
            || self.generation() != generation
        {
            return Ok(None);
        }
        let Some(staged) = ledger.charge_plan(grants, session, root) else {
            return Ok(None);
        };
        let charged = if staged.is_empty() {
            let ok = ledger.charge(grants, session, root);
            drop(locks);
            ok
        } else {
            let (ids, modes) = (grants.to_vec(), self.approver.modes.clone());
            engine
                .commit_grant_tx(claim, session, staged, move || {
                    let ok = modes.grants.charge(&ids, session, root);
                    drop(locks);
                    ok
                })
                .await?
        };
        // The charge under the owner locks is the admission: a committed charge cannot be undone.
        Ok(if charged { Some(execution.await) } else { None })
    }
    pub(super) fn follow_approval(
        &self,
        plane: PermissionPlane,
        generation: u64,
    ) -> PermissionPlane {
        plane.follow_session_approval(generation, self.current.clone())
    }
}

impl SessionPermissions {
    pub(super) fn record_mode(&self, s: SessionId, seq: u64, value: Option<&str>) {
        let mut modes = wlock(&self.modes);
        if modes.get(&s).is_none_or(|m| m.0 < seq) {
            let rev = self.changes.fetch_add(1, Ordering::Relaxed) + 1;
            modes.insert(
                s,
                (seq, rev, value.map(SessionPermissionMode::from_recorded)),
            );
        }
    }
    fn mode(&self, s: SessionId, root: SessionId) -> (u64, Option<SessionPermissionMode>) {
        let modes = rlock(&self.modes);
        let (own, inh) = (modes.get(&s), modes.get(&root));
        (
            own.map_or(0, |m| m.1).max(inh.map_or(0, |m| m.1)),
            inh.and_then(|m| m.2.as_ref())
                .or_else(|| own.and_then(|m| m.2.as_ref()))
                .cloned(),
        )
    }
    pub(super) fn remove(&self, sessions: &[SessionId]) {
        self.grants.remove(sessions);
        let (mut cached, mut modes) = (mlock(&self.sessions), wlock(&self.modes));
        for s in sessions {
            cached.remove(s);
            modes.remove(s);
        }
    }
}

/// A recorded mode this release cannot parse runs as `default`.
struct LivePermissionAsk(SessionPolicyCell, AgentName);
impl LivePermissionAsk {
    fn interceptor(&self) -> Option<crate::engine::bundle_hooks::BundlePermissionInterceptor> {
        Some(
            crate::engine::bundle_hooks::BundlePermissionInterceptor::new(
                rlock(&self.0).ask_hooks.clone()?,
                self.1.to_string(),
            ),
        )
    }
}
impl PermissionInterceptor for LivePermissionAsk {
    fn semantic_identity_v1(&self) -> Option<[u8; 32]> {
        self.interceptor()?.semantic_identity_v1()
    }
    fn intercept<'a>(
        &'a self,
        s: Option<SessionId>,
        c: Option<&'a Arc<PermissionToolCall>>,
        a: Action,
        r: &'a Resource,
    ) -> BoxFuture<'a, Option<Decision>> {
        Box::pin(async move { self.interceptor()?.intercept(s, c, a, r).await })
    }
    fn intercept_with_expiry<'a>(
        &'a self,
        s: Option<SessionId>,
        c: Option<&'a Arc<PermissionToolCall>>,
        a: Action,
        r: &'a Resource,
    ) -> BoxFuture<'a, AskOutcome> {
        Box::pin(async move {
            match self.interceptor() {
                Some(i) => i.intercept_with_expiry(s, c, a, r).await,
                None => (None, None),
            }
        })
    }
}

struct LiveModeApprover {
    modes: Arc<SessionPermissions>,
    session: SessionId,
    root: SessionId,
    policy: SessionPolicyCell,
    agent: AgentName,
}
impl PermissionInterceptor for LiveModeApprover {
    fn intercept<'a>(
        &'a self,
        _: Option<SessionId>,
        c: Option<&'a Arc<PermissionToolCall>>,
        a: Action,
        r: &'a Resource,
    ) -> BoxFuture<'a, Option<Decision>> {
        Box::pin(async move {
            // An "Always" approval under a session-only root is a Session grant on the exact ask.
            if self
                .modes
                .grants
                .allows_exact(self.session, &ApprovalGroupKey::exact(&a, r))
            {
                return Some(Decision::AllowOnce);
            }
            let (_, Some(SessionPermissionMode::Bundle { bundle, mode })) =
                self.modes.mode(self.session, self.root)
            else {
                return None;
            };
            let hooks = rlock(&self.policy)
                .binding
                .permission_mode_hooks(&bundle, &mode)?;
            ModeApprover::new(hooks, self.root, Some(self.agent.clone()), bundle, mode)
                .intercept(Some(self.session), c, a, r)
                .await
        })
    }
}

#[derive(Clone, Default)]
pub(super) struct ModeRevisions(Arc<Mutex<HashMap<SessionId, Arc<tokio::sync::Mutex<u64>>>>>);
impl ModeRevisions {
    fn for_root(&self, root: SessionId) -> Arc<tokio::sync::Mutex<u64>> {
        mlock(&self.0).entry(root).or_default().clone()
    }
}

impl SessionEngine {
    pub fn permission_mode_revision(&self, root: SessionId) -> Option<u64> {
        self.permission_mode_revisions
            .for_root(root)
            .try_lock()
            .ok()
            .map(|g| *g)
    }
    pub fn with_permission_mode_revision(&self, root: SessionId, rev: u64, apply: impl FnOnce()) {
        let st = self.permission_mode_revisions.for_root(root);
        if let Ok(cur) = st.try_lock()
            && *cur == rev
        {
            apply();
        }
    }
    async fn recorded_permission_mode(
        &self,
        s: SessionId,
    ) -> Result<(SessionId, Option<String>), CoreError> {
        let (root, _) = self.session_lineage(s).await?;
        Ok((
            root,
            self.store
                .read_projection_core(root)
                .await?
                .session
                .permission_mode
                .as_deref()
                .map(|m| SessionPermissionMode::from_recorded(m).as_wire()),
        ))
    }
    pub async fn permission_mode(&self, s: SessionId) -> Result<String, CoreError> {
        self.permission_mode_for_binding(s, None).await
    }
    pub async fn permission_mode_for_binding(
        &self,
        session: SessionId,
        binding: Option<&TurnBinding>,
    ) -> Result<String, CoreError> {
        if let Some(mode) = self.recorded_permission_mode(session).await?.1 {
            return Ok(mode);
        }
        let refreshed = if binding.is_none()
            && self
                .catalog_refresh
                .as_ref()
                .is_some_and(|r| r.enforces_project_trust())
        {
            Some(self.acquire_session_catalog(session).await?)
        } else {
            None
        };
        let plane = binding
            .or(refreshed.as_ref())
            .and_then(TurnBinding::scoped_permission)
            .unwrap_or(&self.permission);
        Ok(plane.invocation_model().as_str().into())
    }
    pub async fn reevaluate_permission_ask(
        &self,
        session: SessionId,
        action: Action,
        resource: &Resource,
        tool: Option<&str>,
    ) -> Result<Option<Decision>, CoreError> {
        let (_, rec) = self.recorded_permission_mode(session).await?;
        if !matches!(
            rec.as_deref().map(SessionPermissionMode::from_recorded),
            Some(SessionPermissionMode::Builtin(
                PermissionModel::Bypass | PermissionModel::AcceptEdits | PermissionModel::DontAsk
            ))
        ) {
            return Ok(None);
        }
        let binding = self.acquire_session_catalog(session).await?;
        let mut plane = self.mode_permission_plane(&binding, session, None).await?;
        let model = plane.invocation_model();
        if !matches!(
            model,
            PermissionModel::Bypass | PermissionModel::AcceptEdits | PermissionModel::DontAsk
        ) {
            return Ok(None);
        }
        if model == PermissionModel::AcceptEdits
            && (action == Action::Edit || action.as_str() == "write")
            && let Resource::Path(path) = resource
            && !path.contains("://")
        {
            let proj = self.store.read_projection_core(session).await?;
            let wd = binding.workdir();
            let ws = self.session_workspace(session, &proj, wd).await?;
            if !ProjectScope::new(wd, &ws.roots)
                .contains(&crate::tool::path::resolve_file(wd, path))
            {
                plane = plane.with_invocation_model(PermissionModel::Default);
            }
        }
        let inv = match (&action, resource) {
            (Action::Tool, Resource::Tool(n)) => Some(Invocation::tool(n, Mode::Ask)),
            (Action::Mcp, Resource::Command(n)) => Some(Invocation::mcp(n)),
            (Action::Bash, Resource::Command(c)) => {
                Some(Invocation::command(tool.unwrap_or("bash"), c))
            }
            _ => tool.map(|n| {
                Invocation::tool(n, Mode::Ask).with_resource(action.clone(), resource.clone())
            }),
        };
        let outcome = match inv {
            Some(i) => plane.evaluate_invocation(&i).mode,
            None if plane
                .check_non_interactive(action, resource, None)
                .await
                .is_ok() =>
            {
                Mode::Allow
            }
            None if matches!(model, PermissionModel::Bypass | PermissionModel::DontAsk) => {
                Mode::Deny
            }
            None => Mode::Ask,
        };
        Ok(match outcome {
            Mode::Allow => Some(Decision::AllowOnce),
            Mode::Ask => None,
            Mode::Deny => Some(Decision::Reject { feedback: None }),
        })
    }
    pub async fn permission_modes(&self) -> Vec<PublishedPermissionMode> {
        self.refresh_catalog_for_bundle_api().await;
        with_builtin_modes(self.runtime.published_permission_modes())
    }
    pub async fn session_permission_modes(
        &self,
        session: SessionId,
    ) -> Result<Vec<PublishedPermissionMode>, CoreError> {
        Ok(with_builtin_modes(
            self.acquire_session_catalog(session)
                .await?
                .published_permission_modes(),
        ))
    }
    pub async fn set_permission_mode(
        &self,
        session: SessionId,
        mode: &str,
    ) -> Result<SessionId, CoreError> {
        let parsed = SessionPermissionMode::parse(mode)
            .ok_or_else(|| CoreError::Invalid(format!("unknown permission mode: {mode:?}")))?;
        if matches!(&parsed, SessionPermissionMode::Bundle { .. }) {
            let wire = parsed.as_wire();
            let avail = match self.session_permission_modes(session).await {
                Ok(m) => m,
                Err(_) => self.permission_modes().await,
            };
            if !avail.iter().any(|p| p.id == wire) {
                return Err(CoreError::Invalid(format!(
                    "permission mode is not available: {mode:?}"
                )));
            }
        }
        if !self.session_exists(session).await? {
            return Err(CoreError::Invalid(format!("session not found: {session}")));
        }
        let (root, _) = self.session_lineage(session).await?;
        if !self.session_exists(root).await? {
            return Err(CoreError::Invalid(format!(
                "session root not found: {root}"
            )));
        }
        let (state, store) = (
            self.permission_mode_revisions.for_root(root),
            Arc::clone(&self.store),
        );
        let envs = tokio::spawn(async move {
            let mut rev = state.lock().await;
            *rev += 1;
            store
                .append_interactive_event(
                    root,
                    Event::SessionPermissionModeSet {
                        session: root,
                        mode: parsed.as_wire(),
                    },
                )
                .await
        })
        .await
        .map_err(CoreError::runtime_refresh)??;
        self.emit_committed(envs).await;
        Ok(root)
    }
    async fn permission_root(&self, session: SessionId) -> Result<SessionId, CoreError> {
        if let Some(root) = mlock(&self.session_permissions.sessions)
            .get(&session)
            .map(|e| rlock(e).root)
        {
            return Ok(root);
        }
        let (root, _) = self.session_lineage(session).await?;
        for id in [root, session]
            .into_iter()
            .take(if root == session { 1 } else { 2 })
        {
            let p = self.store.read_projection_core(id).await?;
            let (seq, mode) = (p.last_seq, p.session.permission_mode.clone());
            self.session_permissions
                .record_mode(id, seq, mode.as_deref());
        }
        Ok(root)
    }
    async fn mode_permission_plane(
        &self,
        binding: &TurnBinding,
        session: SessionId,
        agent: Option<&AgentName>,
    ) -> Result<PermissionPlane, CoreError> {
        let (root, recorded) = self.recorded_permission_mode(session).await?;
        let plane = binding
            .scoped_permission()
            .unwrap_or(&self.permission)
            .with_permission_workdir(binding.workdir().to_path_buf());
        let Some(recorded) = recorded else {
            return Ok(plane);
        };
        let mode = SessionPermissionMode::from_recorded(&recorded);
        let approver = match &mode {
            SessionPermissionMode::Bundle { bundle, mode } => {
                binding.permission_mode_hooks(bundle, mode).map(|h| {
                    Arc::new(ModeApprover::new(
                        h,
                        root,
                        agent.cloned(),
                        bundle.clone(),
                        mode.clone(),
                    )) as Arc<dyn PermissionInterceptor>
                })
            }
            _ => None,
        };
        Ok(derive_plane(&plane, &mode, approver))
    }
    pub fn attach_step_approvals(&self) -> mpsc::UnboundedReceiver<StepApprovalBatch> {
        let (tx, rx) = mpsc::unbounded_channel();
        *wlock(&self.session_permissions.step_approvals) = Some(tx);
        rx
    }
    pub(super) async fn publish_step_approvals(
        &self,
        perm: &ToolPermission,
        plane: &PermissionPlane,
        generation: u64,
        asks: Vec<GroupedAsk>,
        finished: CancellationToken,
    ) {
        let send = rlock(&self.session_permissions.step_approvals).clone();
        if let Some(send) = send {
            let ((published, ack), current) = (oneshot::channel(), perm.current.clone());
            if send
                .send(StepApprovalBatch {
                    asks,
                    finished: finished.clone(),
                    published,
                    policy_current: Box::new(move || current().0 == generation),
                })
                .is_ok()
            {
                tokio::select! { _ = finished.cancelled() => {} _ = ack => {} }
            }
        } else {
            for ask in asks {
                plane.send_grouped_ask(ask);
            }
        }
    }
    pub async fn issue_scoped_grant(
        &self,
        session: SessionId,
        mut grant: ScopedGrant,
        call: Option<ToolCallId>,
    ) -> Result<Option<GrantId>, CoreError> {
        if (grant.scope == ApprovalScope::Call) != call.is_some() {
            return Ok(None);
        }
        let msg_guard = self.turn_gate.message_guard(session).await;
        let turn = if grant.scope != ApprovalScope::Session {
            let Some((msg, lt)) = msg_guard
                .as_ref()
                .and_then(|g| self.turn_gate.grant_turn(session, g))
            else {
                return Ok(None);
            };
            let p = self.store.read_projection_core(session).await?;
            if !p
                .session
                .messages
                .iter()
                .any(|r| r.id == msg && r.role == Role::Assistant && r.finish.is_none())
            {
                return Ok(None);
            }
            lt
        } else {
            std::sync::Weak::new()
        };
        self.load_session_grants(session).await?;
        let ledger = &self.session_permissions.grants;
        let lock = ledger.mutation_for(session).lock_owned().await;
        let entry = {
            let sessions = mlock(&self.session_permissions.sessions);
            let Some(cell) = sessions.get(&session) else {
                return Ok(None);
            };
            let policy = rlock(cell);
            grant.issued_at_generation = (policy.view)().0;
            let project = match &policy.grant_scope {
                GrantScope::Project(p)
                    if !grant
                        .selector()
                        .file_target()
                        .is_some_and(|path| (policy.view)().1.is_session_root_path(path)) =>
                {
                    p.parse().ok()
                }
                _ => None,
            };
            ledger.prepare_issue(
                session,
                grant,
                call,
                turn,
                policy.scope.roots().to_vec(),
                project,
            )
        };
        let Some(entry) = entry else {
            return Ok(None);
        };
        let (id, grants, event) = (
            entry.id,
            Arc::clone(&self.session_permissions.grants),
            Event::PermissionGrantIssued {
                session,
                grant: entry.issued(),
            },
        );
        self.commit_grant_tx(None, session, vec![event], move || {
            grants.commit_issue(session, entry);
            drop((lock, msg_guard));
        })
        .await?;
        Ok(Some(id))
    }
    pub async fn revoke_session_grant(
        &self,
        session: SessionId,
        id: GrantId,
    ) -> Result<bool, CoreError> {
        self.load_session_grants(session).await?;
        let ledger = &self.session_permissions.grants;
        let lock = ledger.mutation_for(session).lock_owned().await;
        let Some(grant) = ledger.revocation(session, id, false) else {
            return Ok(false);
        };
        let (grants, event) = (
            Arc::clone(ledger),
            Event::PermissionGrantRevoked {
                session,
                grant,
                reason: PermissionRevocation::Revoked,
            },
        );
        self.commit_grant_tx(None, session, vec![event], move || {
            let ok = grants.revoke(session, id, false);
            drop(lock);
            ok
        })
        .await
    }
    async fn commit_grant_tx<T: Send + 'static>(
        &self,
        claim: Option<&ActorClaim>,
        session: SessionId,
        events: Vec<Event>,
        finish: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, CoreError> {
        let publish = self.clone();
        commit_permission_change(&self.store, claim, session, events, move |envs| {
            let out = finish();
            publish.publish_envelopes(envs);
            out
        })
        .await
    }
    pub(super) async fn permission_budget_checkpoint(
        &self,
        session: SessionId,
    ) -> Option<PermissionBudgetCheckpoint> {
        let modes = self.session_permissions.clone();
        let root = modes.grants.pending_budget_root(session)?;
        let locks = modes.grants.lock_grant_owners(session, root).await;
        let (root, events) = modes.grants.budget_checkpoint(session)?;
        if events.is_empty() {
            modes.grants.finish_budget_checkpoint(session, root);
            return None;
        }
        Some(PermissionBudgetCheckpoint {
            events,
            on_commit: Box::new(move || {
                modes.grants.finish_budget_checkpoint(session, root);
                drop(locks);
            }),
        })
    }
    pub(super) async fn flush_permission_budget(
        &self,
        session: SessionId,
        claim: Option<&ActorClaim>,
    ) -> Result<(), CoreError> {
        if let Some(cp) = self.permission_budget_checkpoint(session).await {
            self.commit_grant_tx(claim, session, cp.events, cp.on_commit)
                .await?;
        }
        Ok(())
    }
    async fn load_session_grants(&self, session: SessionId) -> Result<(), CoreError> {
        let ledger = &self.session_permissions.grants;
        if !ledger.loaded(session) {
            let _lock = ledger.mutation_for(session).lock_owned().await;
            if !ledger.loaded(session) {
                ledger.restore(
                    session,
                    self.store
                        .read_projection_core(session)
                        .await?
                        .session
                        .active_grants
                        .values()
                        .cloned(),
                );
            }
        }
        Ok(())
    }
    pub async fn list_session_grants(
        &self,
        session: SessionId,
    ) -> Result<Vec<(GrantId, ScopedGrant)>, CoreError> {
        self.load_session_grants(session).await?;
        Ok(self.session_permissions.grants.list(session))
    }
    pub fn subscribe_session_grants(
        &self,
    ) -> tokio::sync::broadcast::Receiver<super::SessionGrantChange> {
        self.session_permissions.grants.subscribe()
    }
    pub(super) async fn tool_call_permission(
        &self,
        binding: &TurnBinding,
        session: SessionId,
        agent: &AgentName,
        external_dirs: &[PathBuf],
        workspace: &super::roots::SessionWorkspace,
        activation_hooks: Option<&Arc<HookChain>>,
    ) -> Result<ToolPermission, CoreError> {
        let root = self.permission_root(session).await?;
        self.load_session_grants(session).await?;
        if root != session {
            self.load_session_grants(root).await?;
        }
        let source = binding.scoped_permission().unwrap_or(&self.permission);
        let make_policy = || {
            let src = source
                .with_permission_workdir(binding.workdir().to_path_buf())
                .for_session(session)
                .with_grant_scope(workspace.grant_scope.clone())
                .with_session_root_scopes(
                    binding.workdir(),
                    &workspace.grant_base,
                    &workspace.additional_roots,
                );
            let (modes, watches, paths) = (
                Arc::downgrade(&self.session_permissions),
                self.workspace_watches.clone(),
                Mutex::new(CanonicalPathCache::default()),
            );
            let resolve = move |p: &Path| mlock(&paths).resolve(p, &watches);
            let (compiled, scan) = src.compile_batch_with_scan(
                &workspace.roots,
                external_dirs,
                move |proc_m| {
                    let (rev, mode) = modes.upgrade().map_or((0, None), |m| m.mode(session, root));
                    let approver = match &mode {
                        Some(SessionPermissionMode::Bundle { bundle, mode }) => {
                            Some((bundle.clone(), mode.clone()))
                        }
                        _ => None,
                    };
                    (rev, effective_model(proc_m, mode.as_ref()), approver)
                },
                resolve,
            );
            let view: Arc<dyn Fn() -> StepView + Send + Sync> = Arc::new(move || {
                let (s, p) = compiled();
                (s.generation(), p, s)
            });
            SessionPolicy {
                root,
                binding: binding.clone(),
                workdir: binding.workdir().to_path_buf(),
                roots: workspace.roots.clone(),
                scope: ProjectScope::new(binding.workdir(), &workspace.roots),
                external_dirs: external_dirs.to_vec(),
                grant_base: workspace.grant_base.clone(),
                additional_roots: workspace.additional_roots.clone(),
                grant_scope: workspace.grant_scope.clone(),
                view,
                scan,
                ask_hooks: activation_hooks.cloned(),
            }
        };
        let cell = match mlock(&self.session_permissions.sessions).entry(session) {
            Entry::Occupied(e) => {
                let cell = e.get();
                let mut cur = wlock(cell);
                if cur.binding.generation() <= binding.generation()
                    && (cur.binding.generation() != binding.generation()
                        || cur.workdir != binding.workdir()
                        || cur.roots != workspace.roots
                        || cur.external_dirs != external_dirs
                        || cur.grant_scope != workspace.grant_scope
                        || cur.grant_base != workspace.grant_base
                        || cur.additional_roots != workspace.additional_roots)
                {
                    *cur = make_policy();
                } else if cur.binding.generation() == binding.generation() {
                    cur.ask_hooks = activation_hooks.cloned();
                }
                cell.clone()
            }
            Entry::Vacant(e) => e.insert(Arc::new(RwLock::new(make_policy()))).clone(),
        };
        let c1 = Arc::clone(&cell);
        let step: Arc<dyn Fn() -> StepView + Send + Sync> = Arc::new(move || (rlock(&c1).view)());
        let s1 = Arc::clone(&step);
        let current: PolicyView = Arc::new(move || {
            let (g, p, _) = s1();
            (g, p)
        });
        Ok(ToolPermission {
            store: self.store.clone(),
            projects: Arc::clone(&self.projects),
            current,
            step,
            approver: Arc::new(LiveModeApprover {
                modes: Arc::clone(&self.session_permissions),
                session,
                root,
                policy: cell,
                agent: agent.clone(),
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use hya_domain::domain::PermissionRequestId;
    use hya_domain::domain::permission::{
        PermissionGrant, PermissionGrantBinding, PermissionGrantScope, PermissionSource,
    };
    use std::sync::atomic::AtomicUsize;

    #[tokio::test]
    async fn charged_grant_dispatches_even_if_the_generation_moves_after_the_charge() {
        let (engine, session) = (
            super::super::read_in_code_tests::engine().await,
            SessionId::new(),
        );
        let dir = tempfile::tempdir().unwrap();
        let created = crate::events::project_session(
            session,
            None,
            "hya-main",
            "fake/model",
            dir.path().display().to_string(),
        );
        let granted = Event::PermissionGrantIssued {
            session,
            grant: PermissionGrant {
                id: PermissionRequestId::new().to_string(),
                source: PermissionSource::User,
                scope: PermissionGrantScope::Session,
                pattern: "printf *".into(),
                snapshot_generation: 1,
                budget: Some(1),
                binding: Some(PermissionGrantBinding {
                    selector: serde_json::json!({
                        "tool": "Bash", "pattern": "printf *", "effect": "process_exec",
                        "shell_prefix": true, "operation": null, "directory": null,
                    }),
                    roots: vec![],
                    project: None,
                }),
            },
        };
        engine
            .store
            .append_events(session, vec![created, granted])
            .await
            .unwrap();
        let binding = engine.bind_root_runtime(dir.path()).await.unwrap();
        let workspace = super::super::roots::SessionWorkspace {
            roots: vec![dir.path().to_path_buf()],
            grant_base: vec![dir.path().to_path_buf()],
            additional_roots: Vec::new(),
            grant_scope: GrantScope::Session(session),
        };
        let mut perm = engine
            .tool_call_permission(
                &binding,
                session,
                &AgentName::new("hya-main"),
                &[],
                &workspace,
                None,
            )
            .await
            .unwrap();
        let grants: Vec<_> = engine
            .list_session_grants(session)
            .await
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(grants.len(), 1);
        // The policy moves on right after the admission check under the grant-owner locks.
        let (inner, checks) = (perm.current.clone(), Arc::new(AtomicUsize::new(0)));
        let generation = perm.generation();
        perm.current = Arc::new(move || {
            let (g, p) = inner();
            (g + checks.fetch_add(1, Ordering::SeqCst) as u64, p)
        });
        let ran = perm
            .dispatch_granted(&engine, None, generation, &grants, None, async { "ran" })
            .await
            .unwrap();
        assert_eq!(ran, Some("ran"));
        assert!(
            engine
                .list_session_grants(session)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
