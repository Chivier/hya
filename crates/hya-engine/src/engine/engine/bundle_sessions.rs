use super::SessionEngine;
use crate::core_kernel::CoreError;
use crate::engine::generation::RuntimeGeneration;
use crate::engine::runtime_registry::BundleSelection;
use hya_native_v3_wire::domain::SessionId;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

pub(crate) const DEFAULT_IDLE_SECS: u64 = 3600;
type RotatedGeneration = (Arc<RuntimeGeneration>, Vec<SessionId>);

#[derive(Default)]
pub(super) struct BundleSessions(Mutex<Sessions>);

#[derive(Default)]
struct Sessions {
    lineage: HashMap<SessionId, SessionId>,
    roots: HashMap<SessionId, Root>,
}

struct Root {
    generation: Option<Arc<RuntimeGeneration>>,
    pin: Option<Arc<BundleSelection>>,
    pending: bool,
    active: usize,
    quiescent_since: Instant,
    admission: Option<bool>,
}

impl Default for Root {
    fn default() -> Self {
        Self {
            generation: None,
            pin: None,
            pending: false,
            active: 0,
            quiescent_since: Instant::now(),
            admission: None,
        }
    }
}

impl Sessions {
    fn tree_members(&self, root: SessionId) -> Vec<SessionId> {
        let mut members = vec![root];
        for (&child, &r) in &self.lineage {
            if r == root && child != root {
                members.push(child);
            }
        }
        members
    }
}

impl BundleSessions {
    fn lock(&self) -> MutexGuard<'_, Sessions> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn known_root(&self, s: SessionId) -> Option<SessionId> {
        self.lock().lineage.get(&s).copied()
    }

    pub(super) fn register(&self, s: SessionId, root: SessionId) {
        self.lock().lineage.insert(s, root);
    }

    pub(super) fn pin(&self, root: SessionId) -> Option<Arc<BundleSelection>> {
        self.lock().roots.get(&root)?.pin.clone()
    }

    pub(super) fn pinned_generation(&self, root: SessionId) -> Option<Arc<RuntimeGeneration>> {
        self.lock().roots.get(&root)?.generation.clone()
    }

    pub(super) fn pin_generation(&self, root: SessionId, gen_: Arc<RuntimeGeneration>) {
        let mut st = self.lock();
        let entry = st.roots.entry(root).or_default();
        if entry.generation.is_none() {
            entry.generation = Some(gen_);
        }
    }

    pub(super) fn generation_state(&self, s: SessionId) -> Option<(u64, bool)> {
        let st = self.lock();
        let root = st.lineage.get(&s).copied().unwrap_or(s);
        let entry = st.roots.get(&root)?;
        let gen_id = entry.generation.as_ref()?.id;
        let pending = entry.pending || entry.admission == Some(true);
        Some((gen_id, pending))
    }

    pub(super) fn active_roots(&self) -> HashSet<SessionId> {
        self.lock()
            .roots
            .iter()
            .filter_map(|(&root, entry)| (entry.active > 0).then_some(root))
            .collect()
    }

    pub(super) fn mark_rebind_on_next_start(&self, s: SessionId) {
        let mut st = self.lock();
        let root = st.lineage.get(&s).copied().unwrap_or(s);
        if let Some(entry) = st.roots.get_mut(&root) {
            entry.pending = true;
        }
    }

    pub(super) fn rebind_generation(
        &self,
        s: SessionId,
        latest: Arc<RuntimeGeneration>,
    ) -> Option<(u64, u64, Vec<SessionId>)> {
        let (prev_id, new_id, members, retired) = {
            let mut st = self.lock();
            let root = st.lineage.get(&s).copied().unwrap_or(s);
            let entry = st.roots.entry(root).or_default();
            if entry.active > 0 {
                entry.pending = true;
                return None;
            }
            let prev_id = entry.generation.as_ref().map_or(latest.id, |g| g.id);
            let new_id = latest.id;
            entry.pending = false;
            entry.admission = None;
            let old_gen = entry.generation.replace(latest);
            let old_pin = entry.pin.take();
            let members = st.tree_members(root);
            (prev_id, new_id, members, (old_gen, old_pin))
        };
        drop(retired);
        Some((prev_id, new_id, members))
    }

    pub(super) fn forget(&self, sessions: &[SessionId]) {
        let removed: Vec<_> = {
            let mut st = self.lock();
            sessions
                .iter()
                .filter_map(|s| {
                    st.lineage.remove(s);
                    st.roots.remove(s)
                })
                .collect()
        };
        drop(removed);
    }

    pub(super) fn start(self: &Arc<Self>, session: SessionId, turn: bool) -> BundleWork {
        let mut st = self.lock();
        let root = st.lineage.get(&session).copied().unwrap_or(session);
        let root_turn = turn && session == root;
        let entry = st.roots.entry(root).or_default();
        if root_turn && entry.active == 0 {
            // Strict generation isolation: only rotate when explicitly armed
            // (by interrupt+restart or `/reload` while busy), never on idle timeout.
            entry.admission = Some(std::mem::take(&mut entry.pending));
        }
        entry.active += 1;
        BundleWork {
            sessions: Arc::clone(self),
            root,
            root_turn,
        }
    }

    /// Select (or rotate) the pinned [`BundleSelection`] and [`RuntimeGeneration`]
    /// for `root`. Returns `(selection, Some((generation, members)))` when a new
    /// pin or rotation occurred so the caller updates per-session reducer pins.
    pub(super) fn select_or_rotate(
        &self,
        root: SessionId,
        root_turn: bool,
        current_gen: impl FnOnce() -> Arc<RuntimeGeneration>,
        build_selection: impl FnOnce() -> BundleSelection,
    ) -> (Arc<BundleSelection>, Option<RotatedGeneration>) {
        let (sel, rotated, retired) = {
            let mut st = self.lock();
            let entry = st.roots.entry(root).or_default();
            let rotating = root_turn && entry.admission.take().unwrap_or(false);
            if !rotating && let Some(pin) = &entry.pin {
                return (Arc::clone(pin), None);
            }
            let sel = Arc::new(build_selection());
            let gen_ = if rotating {
                current_gen()
            } else {
                entry.generation.clone().unwrap_or_else(current_gen)
            };
            let old_gen = entry.generation.replace(Arc::clone(&gen_));
            let old_pin = entry.pin.replace(Arc::clone(&sel));
            let members = st.tree_members(root);
            (sel, Some((gen_, members)), (old_gen, old_pin))
        };
        drop(retired);
        (sel, rotated)
    }

    pub(super) fn commit_selection(
        &self,
        root: SessionId,
        gen_: Arc<RuntimeGeneration>,
        sel: BundleSelection,
    ) -> Vec<SessionId> {
        let (members, retired) = {
            let mut st = self.lock();
            let entry = st.roots.entry(root).or_default();
            let old_gen = entry.generation.replace(gen_);
            let old_pin = entry.pin.replace(Arc::new(sel));
            let members = st.tree_members(root);
            (members, (old_gen, old_pin))
        };
        drop(retired);
        members
    }

    pub(super) fn request_reload_generation(
        &self,
        root: SessionId,
        latest: impl FnOnce() -> (Arc<RuntimeGeneration>, BundleSelection),
    ) -> Option<Vec<SessionId>> {
        let (members, retired) = {
            let mut st = self.lock();
            let entry = st.roots.entry(root).or_default();
            if entry.active == 0 {
                entry.pending = false;
                entry.admission = None;
                let (gen_, sel) = latest();
                let old_gen = entry.generation.replace(gen_);
                let old_pin = entry.pin.replace(Arc::new(sel));
                let members = st.tree_members(root);
                (Some(members), (old_gen, old_pin))
            } else {
                entry.pending = true;
                (None, (None, None))
            }
        };
        drop(retired);
        members
    }
}

pub(crate) struct BundleWork {
    sessions: Arc<BundleSessions>,
    root: SessionId,
    root_turn: bool,
}

impl Drop for BundleWork {
    fn drop(&mut self) {
        let mut st = self.sessions.lock();
        if let Some(e) = st.roots.get_mut(&self.root) {
            if self.root_turn
                && let Some(p) = e.admission.take()
            {
                e.pending |= p;
            }
            e.active = e.active.saturating_sub(1);
            if e.active == 0 {
                e.quiescent_since = Instant::now();
            }
        }
    }
}

impl SessionEngine {
    pub(super) async fn bundle_root(&self, s: SessionId) -> Result<SessionId, CoreError> {
        if let Some(r) = self.turn_gate.bundle_sessions.known_root(s) {
            return Ok(r);
        }
        let (r, _) = self.session_lineage(s).await?;
        self.turn_gate.bundle_sessions.register(s, r);
        Ok(r)
    }

    pub fn bundle_session_idle_secs(&self) -> u64 {
        self.current_generation().bundle_session_idle().as_secs()
    }

    pub fn with_bundle_session_idle(self, idle: Duration) -> Self {
        self.generation.rcu(|cur| {
            Arc::new(RuntimeGeneration {
                bundle_session_idle: idle,
                ..cur.as_ref().clone()
            })
        });
        self
    }
}
