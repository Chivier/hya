//! Viewer counts, delayed checks and the guard against reaping a reopened session.
use super::{lock, with_lock};
use hya_domain::domain::SessionId;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EphemeralGrace {
    pub unwatched: Duration,
    pub unclaimed: Duration,
    pub startup: Duration,
}
impl Default for EphemeralGrace {
    fn default() -> Self {
        let unwatched = std::env::var("HYA_EPHEMERAL_UNWATCHED_GRACE_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&ms| ms > 0)
            .map_or(Duration::from_secs(5), Duration::from_millis);
        Self {
            unwatched,
            unclaimed: Duration::from_secs(30),
            startup: Duration::from_secs(30),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Wait {
    Unwatched,
    Unclaimed,
    Startup,
}
#[derive(Clone, Copy, Debug)]
pub(super) struct Check {
    pub(super) session: SessionId,
    generation: u64,
    pub(super) wait: Wait,
}
#[derive(Default)]
struct Watch {
    count: usize,
    deleting: bool,
    generation: u64,
}
struct WatchInner {
    watches: Mutex<HashMap<SessionId, Watch>>,
    generations: AtomicU64,
    checks: mpsc::UnboundedSender<Check>,
    receiver: Mutex<Option<mpsc::UnboundedReceiver<Check>>>,
    reaper: AtomicBool,
}
#[derive(Clone)]
pub(crate) struct SessionWatchers(Arc<WatchInner>);
impl Default for SessionWatchers {
    fn default() -> Self {
        let (checks, rx) = mpsc::unbounded_channel();
        Self(Arc::new(WatchInner {
            watches: Mutex::default(),
            generations: AtomicU64::new(0),
            checks,
            receiver: Mutex::new(Some(rx)),
            reaper: AtomicBool::new(false),
        }))
    }
}
pub(crate) struct WatchGuard(SessionWatchers, SessionId);
impl Drop for WatchGuard {
    fn drop(&mut self) {
        self.0.release(self.1);
    }
}
pub(super) struct ReapGuard(SessionWatchers, SessionId, bool);
impl ReapGuard {
    pub(super) fn mark_removed(&mut self) {
        self.2 = true;
    }
}
impl Drop for ReapGuard {
    fn drop(&mut self) {
        let mut w = lock(&self.0.0.watches);
        if self.2 {
            w.remove(&self.1);
        } else if let Some(e) = w.get_mut(&self.1) {
            e.deleting = false;
            if e.generation == 0 && e.count == 0 {
                w.remove(&self.1);
            }
        }
    }
}
impl SessionWatchers {
    fn matches(w: Option<&Watch>, c: &Check) -> bool {
        w.map_or(c.generation == 0, |w| {
            !w.deleting && w.count == 0 && w.generation == c.generation
        })
    }
    pub(super) fn claim_receiver(&self) -> Option<mpsc::UnboundedReceiver<Check>> {
        (!self.0.reaper.swap(true, Ordering::AcqRel))
            .then(|| lock(&self.0.receiver).take())
            .flatten()
    }
}
with_lock!(SessionWatchers, |s| &s.0.watches => {
    pub(crate) fn try_watch(&self, sid: SessionId) -> Option<WatchGuard> |w| {
        let e = w.entry(sid).or_default();
        if e.deleting { return None; }
        e.count += 1;
        Some(WatchGuard(self.clone(), sid))
    }
    pub(super) fn begin_reap(&self, c: &Check) -> Option<ReapGuard> |w| {
        if !Self::matches(w.get(&c.session), c) { return None; }
        w.entry(c.session).or_default().deleting = true;
        Some(ReapGuard(self.clone(), c.session, false))
    }
    pub(crate) fn schedule(&self, session: SessionId, wait: Wait) |w| {
        let _ = self.0.checks.send(Check { session, generation: w.get(&session).map_or(0, |w| w.generation), wait });
    }
    fn release(&self, session: SessionId) |w| {
        let Some(e) = w.get_mut(&session) else { return };
        e.count = e.count.saturating_sub(1);
        if e.count > 0 { return; }
        let generation = self.0.generations.fetch_add(1, Ordering::Relaxed) + 1;
        e.generation = generation;
        drop(w);
        let _ = self.0.checks.send(Check { session, generation, wait: Wait::Unwatched });
    }
    pub(super) fn current(&self, c: &Check) -> bool |w| { Self::matches(w.get(&c.session), c) }
    pub(super) fn forget(&self, c: &Check) |w| {
        if w.get(&c.session).is_some_and(|e| Self::matches(Some(e), c)) { w.remove(&c.session); }
    }
});
