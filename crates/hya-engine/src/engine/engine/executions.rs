//! Execution ownership, observation controls and cross-batch reservations.
use crate::tool::effects::ToolCallEffects;
use hya_domain::domain::{SessionId, ToolCallId};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ExecutionStatus {
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Lost,
}

impl ExecutionStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Lost => "lost",
        }
    }
    fn finished(self) -> bool {
        !matches!(self, Self::Running)
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ExecutionInfo {
    pub(crate) id: String,
    pub(crate) session: SessionId,
    pub(crate) call_id: ToolCallId,
    pub(crate) tool: String,
    pub(crate) status: ExecutionStatus,
    pub(crate) detached: bool,
    pub(crate) started_ms: u64,
    pub(crate) finished_ms: Option<u64>,
}

struct Entry {
    info: ExecutionInfo,
    cancel: CancellationToken,
}

#[derive(Clone)]
struct Footprint {
    owner: String,
    session: SessionId,
    workspace: PathBuf,
    original: Option<ToolCallEffects>,
    current: Option<ToolCallEffects>,
}

const RECENT_FINISHED_LIMIT: usize = 256;

#[derive(Default)]
struct SupervisorState {
    entries: HashMap<String, Entry>,
    recent_finished: VecDeque<ExecutionInfo>,
    footprints: HashMap<u64, Footprint>,
    next_footprint: u64,
}

/// Per-engine-instance, per-session execution registry shared by clones.
#[derive(Default)]
pub(crate) struct ExecutionSupervisor {
    state: Mutex<SupervisorState>,
    changed: watch::Sender<u64>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis()),
    )
    .unwrap_or(u64::MAX)
}

fn workspace_key(wd: &Path) -> PathBuf {
    std::fs::canonicalize(wd).unwrap_or_else(|_| wd.to_path_buf())
}

impl ExecutionSupervisor {
    fn bump(&self) {
        self.changed.send_modify(|v| *v = v.wrapping_add(1));
    }

    pub(in crate::engine::engine) fn changes(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// Generate a collision-free execution id. Executions are independent of
    /// tool call ids and always carry the `exec-` prefix.
    pub(in crate::engine::engine) fn new_id(&self) -> String {
        let state = lock(&self.state);
        loop {
            let id = format!("exec-{}", ToolCallId::new());
            if !state.entries.contains_key(&id) && !state.recent_finished.iter().any(|e| e.id == id)
            {
                return id;
            }
        }
    }

    pub(in crate::engine::engine) fn create(
        self: &Arc<Self>,
        id: String,
        session: SessionId,
        call_id: ToolCallId,
        tool: String,
        cancel: CancellationToken,
    ) -> ExecutionGuard {
        let info = ExecutionInfo {
            id: id.clone(),
            session,
            call_id,
            tool,
            status: ExecutionStatus::Running,
            detached: false,
            started_ms: now_ms(),
            finished_ms: None,
        };
        {
            let mut state = lock(&self.state);
            state.entries.insert(id.clone(), Entry { info, cancel });
        }
        self.bump();
        ExecutionGuard {
            supervisor: Arc::clone(self),
            session,
            id,
            finished: false,
        }
    }

    pub(in crate::engine::engine) fn mark_detached(&self, session: SessionId, id: &str) {
        let mut state = lock(&self.state);
        if let Some(entry) = state.entries.get_mut(id)
            && entry.info.session == session
        {
            entry.info.detached = true;
        }
        drop(state);
        self.bump();
    }

    fn finish(&self, session: SessionId, id: &str, status: ExecutionStatus) {
        {
            let mut state = lock(&self.state);
            let live = state
                .entries
                .get(id)
                .is_some_and(|e| e.info.session == session && !e.info.status.finished());
            if live && let Some(mut entry) = state.entries.remove(id) {
                entry.info.status = status;
                entry.info.finished_ms = Some(now_ms());
                if entry.info.detached {
                    if state.recent_finished.len() >= RECENT_FINISHED_LIMIT {
                        state.recent_finished.pop_front();
                    }
                    state.recent_finished.push_back(entry.info);
                }
            }
        }
        self.bump();
    }

    /// Cancel a single execution without affecting siblings in the same batch.
    pub(crate) fn stop(&self, session: SessionId, id: &str) -> bool {
        let cancel = {
            let state = lock(&self.state);
            state
                .entries
                .get(id)
                .filter(|e| e.info.session == session && !e.info.status.finished())
                .map(|e| e.cancel.clone())
        };
        match cancel {
            Some(c) => {
                c.cancel();
                true
            }
            None => false,
        }
    }

    pub(crate) fn cancel_session(&self, session: SessionId) {
        let tokens: Vec<_> = {
            let state = lock(&self.state);
            state
                .entries
                .values()
                .filter(|e| e.info.session == session && !e.info.status.finished())
                .map(|e| e.cancel.clone())
                .collect()
        };
        for c in tokens {
            c.cancel();
        }
    }

    pub(crate) fn list(&self, session: SessionId) -> Vec<ExecutionInfo> {
        let state = lock(&self.state);
        let mut out: Vec<_> = state
            .entries
            .values()
            .filter(|e| e.info.session == session)
            .map(|e| e.info.clone())
            .chain(
                state
                    .recent_finished
                    .iter()
                    .filter(|e| e.session == session)
                    .cloned(),
            )
            .collect();
        out.sort_unstable_by_key(|e| (e.started_ms, e.id.clone()));
        out
    }

    pub(crate) async fn wait(&self, session: SessionId, id: &str) -> Option<ExecutionInfo> {
        // Subscribe before the first check so a completion racing this call
        // cannot be missed between the lookup and the wait.
        let mut rx = self.changed.subscribe();
        loop {
            {
                let state = lock(&self.state);
                let entry = state.entries.get(id).filter(|e| e.info.session == session);
                if let Some(entry) = entry {
                    if entry.info.status.finished() {
                        return Some(entry.info.clone());
                    }
                } else {
                    return state
                        .recent_finished
                        .iter()
                        .find(|e| e.id == id && e.session == session)
                        .cloned();
                }
            }
            rx.changed().await.ok()?;
        }
    }

    /// Clean up finished records and footprints for a closed session. Live
    /// executions stay tracked until their owner reports a terminal state.
    pub(crate) fn forget_session(&self, session: SessionId) {
        let mut state = lock(&self.state);
        state.recent_finished.retain(|e| e.session != session);
        // The last worker, not a session deletion, releases its write locks.
        state
            .entries
            .retain(|_, e| e.info.session != session || !e.info.status.finished());
        drop(state);
        self.bump();
    }

    pub(in crate::engine::engine) fn conflicts(
        &self,
        owner: &str,
        session: SessionId,
        wd: &Path,
        effects: Option<&ToolCallEffects>,
    ) -> bool {
        let workspace = workspace_key(wd);
        let state = lock(&self.state);
        state
            .footprints
            .values()
            .any(|fp| fp.owner != owner && fp.blocks(session, &workspace, effects, effects))
    }

    /// Atomically check conflicts with other owners and register this
    /// execution's resource footprint. Returns `None` when it must wait.
    pub(in crate::engine::engine) fn try_footprint(
        self: &Arc<Self>,
        owner: String,
        session: SessionId,
        wd: &Path,
        original: Option<ToolCallEffects>,
        current: Option<ToolCallEffects>,
    ) -> Option<FootprintGuard> {
        let workspace = workspace_key(wd);
        let mut state = lock(&self.state);
        let conflict = state.footprints.values().any(|fp| {
            fp.owner != owner && fp.blocks(session, &workspace, original.as_ref(), current.as_ref())
        });
        if conflict {
            return None;
        }
        let key = state.next_footprint;
        state.next_footprint = state.next_footprint.wrapping_add(1);
        state.footprints.insert(
            key,
            Footprint {
                owner,
                session,
                workspace,
                original,
                current,
            },
        );
        drop(state);
        self.bump();
        Some(FootprintGuard {
            supervisor: Arc::clone(self),
            key,
        })
    }
}

impl Footprint {
    fn blocks(
        &self,
        session: SessionId,
        workspace: &Path,
        original: Option<&ToolCallEffects>,
        current: Option<&ToolCallEffects>,
    ) -> bool {
        if self.session == session && self.workspace == workspace {
            return ToolCallEffects::waits_for_earlier(self.original.as_ref(), original)
                || ToolCallEffects::waits_for_earlier(self.current.as_ref(), current);
        }
        // Session control is local. Actual paths, aliases and subtree writes
        // can still conflict across sessions and different workspace roots.
        [self.original.as_ref(), self.current.as_ref()]
            .into_iter()
            .flatten()
            .any(|a| {
                [original, current]
                    .into_iter()
                    .flatten()
                    .any(|b| a.resource_conflicts_with(b))
            })
    }
}

/// Keeps cross-batch resource footprints visible until the call really ends.
pub(in crate::engine::engine) struct FootprintGuard {
    supervisor: Arc<ExecutionSupervisor>,
    key: u64,
}

impl Drop for FootprintGuard {
    fn drop(&mut self) {
        {
            let mut state = lock(&self.supervisor.state);
            state.footprints.remove(&self.key);
        }
        self.supervisor.bump();
    }
}

/// Owns one execution record. Dropping it without a terminal state records
/// `Lost`, never a silent success.
pub(in crate::engine::engine) struct ExecutionGuard {
    supervisor: Arc<ExecutionSupervisor>,
    session: SessionId,
    id: String,
    finished: bool,
}

impl ExecutionGuard {
    pub(in crate::engine::engine) fn finish(mut self, status: ExecutionStatus) {
        self.finished = true;
        self.supervisor.finish(self.session, &self.id, status);
    }
}

impl Drop for ExecutionGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.supervisor
                .finish(self.session, &self.id, ExecutionStatus::Lost);
        }
    }
}

impl crate::tool::jobs::ExecutionControl for ExecutionSupervisor {
    fn list_detached(&self, session: SessionId) -> Vec<crate::tool::jobs::ExecutionView> {
        self.list(session)
            .into_iter()
            .filter(|e| e.detached)
            .map(|e| crate::tool::jobs::ExecutionView {
                id: e.id,
                tool: e.tool,
                status: e.status.as_str().into(),
            })
            .collect()
    }

    fn request_stop(&self, session: SessionId, id: &str) -> bool {
        self.list(session).iter().any(|e| e.id == id && e.detached) && self.stop(session, id)
    }

    fn wait_detached<'a>(
        &'a self,
        session: SessionId,
        id: &'a str,
    ) -> futures::future::BoxFuture<'a, ()> {
        Box::pin(async move {
            self.wait(session, id).await;
        })
    }
}
