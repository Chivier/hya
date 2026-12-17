//! Session policy snapshots used by tool calls and grouped approvals.
use super::locks::{lock as mlock, rlock, wlock};
use crate::engine::{TurnBinding, hooks::HookChain};
use crate::tool::permission_batch::{BatchSnapshot, GroupedAsk};
use crate::tool::{GrantScope, PermissionPlane, ProjectScope};
use hya_domain::domain::SessionId;
use std::collections::{HashMap, hash_map::Entry};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

#[derive(Clone, PartialEq)]
pub(crate) struct SessionWorkspace {
    pub(crate) roots: Vec<PathBuf>,
    pub(crate) grant_scope: GrantScope,
    pub(crate) grant_base: Vec<PathBuf>,
    pub(crate) additional_roots: Vec<PathBuf>,
}

pub(super) type StepView = (u64, PermissionPlane, Arc<dyn BatchSnapshot>);
type ScanView = Arc<dyn Fn() -> Arc<dyn BatchSnapshot> + Send + Sync>;
pub(super) type SessionPolicyCell = Arc<RwLock<SessionPolicy>>;

#[derive(Default)]
pub(super) struct SessionPermissions {
    pub(super) recorded: super::recorded_modes::RecordedModes,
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

pub(super) struct SessionPolicy {
    pub(super) root: SessionId,
    pub(super) binding: TurnBinding,
    pub(super) scope: ProjectScope,
    pub(super) external_dirs: Vec<PathBuf>,
    pub(super) workspace: SessionWorkspace,
    pub(super) view: Arc<dyn Fn() -> StepView + Send + Sync>,
    pub(super) scan: ScanView,
    pub(super) ask_hooks: Option<Arc<HookChain>>,
}
impl SessionPermissions {
    pub(super) fn remove(&self, sessions: &[SessionId]) {
        self.grants.remove(sessions);
        let mut cached = mlock(&self.sessions);
        self.recorded.remove(sessions);
        for s in sessions {
            cached.remove(s);
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct ModeRevisions(Arc<Mutex<HashMap<SessionId, Arc<tokio::sync::Mutex<u64>>>>>);
impl ModeRevisions {
    pub(super) fn for_root(&self, root: SessionId) -> Arc<tokio::sync::Mutex<u64>> {
        mlock(&self.0).entry(root).or_default().clone()
    }
}

impl SessionPermissions {
    pub(super) fn with_policy<T>(
        &self,
        session: SessionId,
        read: impl FnOnce(&SessionPolicy) -> T,
    ) -> Option<T> {
        let sessions = mlock(&self.sessions);
        let cell = sessions.get(&session)?;
        Some(read(&rlock(cell)))
    }

    pub(super) fn cached_root(&self, session: SessionId) -> Option<SessionId> {
        self.with_policy(session, |policy| policy.root)
    }

    pub(super) fn attach_step_approvals(&self) -> mpsc::UnboundedReceiver<StepApprovalBatch> {
        let (tx, rx) = mpsc::unbounded_channel();
        *wlock(&self.step_approvals) = Some(tx);
        rx
    }

    pub(super) fn step_approvals(&self) -> Option<mpsc::UnboundedSender<StepApprovalBatch>> {
        rlock(&self.step_approvals).clone()
    }

    pub(super) fn bind(
        &self,
        session: SessionId,
        binding: &TurnBinding,
        workspace: &SessionWorkspace,
        external_dirs: &[PathBuf],
        activation_hooks: Option<&Arc<HookChain>>,
        make_policy: impl FnOnce() -> SessionPolicy,
    ) -> SessionPolicyCell {
        match mlock(&self.sessions).entry(session) {
            Entry::Occupied(e) => {
                let cell = e.get();
                let mut cur = wlock(cell);
                if cur.binding.generation() <= binding.generation()
                    && (cur.binding.generation() != binding.generation()
                        || cur.binding.workdir() != binding.workdir()
                        || &cur.workspace != workspace
                        || cur.external_dirs != external_dirs)
                {
                    *cur = make_policy();
                } else if cur.binding.generation() == binding.generation() {
                    cur.ask_hooks = activation_hooks.cloned();
                }
                cell.clone()
            }
            Entry::Vacant(e) => e.insert(Arc::new(RwLock::new(make_policy()))).clone(),
        }
    }
}
