//! Count cancellable work per session and broadcast catalog invalidations.
//! A lease retains its binding and admission tokens, independently of the engine.
use super::bundle_sessions::BundleWork;
use super::locks::lock as mlock;
use crate::engine::catalog_scope::ScopeKey;
use crate::engine::runtime_registry::TurnBinding;
use hya_domain::domain::SessionId as Sid;
use std::collections::{HashMap, HashSet};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

type WorkMap = Arc<Mutex<Work>>;

#[derive(Default)]
struct Work {
    /// Count, cancellation and end of each busy session's work.
    admitted: HashMap<Sid, (usize, CancellationToken, CancellationToken)>,
    /// Work that no longer keeps its session busy, by a number of its own.
    released: HashMap<u64, (Sid, CancellationToken)>,
    next: u64,
}
impl Work {
    /// Returns the token to cancel when this was the session's last work.
    fn end(&mut self, session: Sid) -> Option<CancellationToken> {
        let e = self
            .admitted
            .get_mut(&session)
            .unwrap_or_else(|| unreachable!("work admitted"));
        e.0 -= 1;
        (e.0 == 0).then(|| e.2.clone()).inspect(|_| {
            self.admitted.remove(&session);
        })
    }
}

pub(super) struct ScopeInvalidations {
    invalidated: broadcast::Sender<ScopeKey>,
    inputs: AtomicU64,
    pub(super) service_waiters: Arc<Mutex<HashSet<(Sid, ScopeKey)>>>,
    admitted_work: WorkMap,
}
#[must_use = "dropping the lease ends the work's scope and busy admission"]
pub struct SessionScopeWorkLease {
    binding: TurnBinding,
    work: SessionWork,
    _bundle_work: BundleWork,
}
/// Cancellable work that counts for its session but pins no catalog.
#[must_use = "dropping the guard ends the work's busy admission"]
pub struct SessionWork {
    session: Sid,
    work: WorkMap,
    cancel: CancellationToken,
    released: Option<u64>,
}
impl ScopeInvalidations {
    pub(crate) fn new() -> Self {
        Self {
            invalidated: broadcast::channel(64).0,
            inputs: AtomicU64::new(0),
            service_waiters: Arc::default(),
            admitted_work: Arc::default(),
        }
    }
}
impl SessionScopeWorkLease {
    pub(crate) fn binding(&self) -> &TurnBinding {
        &self.binding
    }
    pub fn cancellation(&self) -> &CancellationToken {
        self.work.cancellation()
    }
    /// Release the binding, so that its generations can retire.
    pub(super) fn into_work(self) -> SessionWork {
        self.work
    }
}
impl SessionWork {
    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancel
    }
    /// Stop counting for the session, so that it can become idle and start new
    /// turns. Until the guard drops, cancelling the session's work or deleting
    /// the session still cancels the token.
    pub fn release(&mut self) {
        if self.released.is_some() {
            return;
        }
        let done = {
            let mut w = mlock(&self.work);
            let id = w.next;
            w.next += 1;
            w.released.insert(id, (self.session, self.cancel.clone()));
            self.released = Some(id);
            w.end(self.session)
        };
        if let Some(f) = done {
            f.cancel();
        }
    }
}
impl Drop for SessionWork {
    fn drop(&mut self) {
        let done = {
            let mut w = mlock(&self.work);
            match self.released {
                Some(id) => {
                    w.released.remove(&id);
                    None
                }
                None => w.end(self.session),
            }
        };
        if let Some(f) = done {
            f.cancel();
        }
    }
}
impl ScopeInvalidations {
    pub(super) fn admitted(&self, s: Sid) -> bool {
        mlock(&self.admitted_work).admitted.contains_key(&s)
    }
}

impl ScopeInvalidations {
    pub(super) fn subscribe(&self) -> broadcast::Receiver<ScopeKey> {
        self.invalidated.subscribe()
    }

    pub(super) fn notify(&self, key: ScopeKey) {
        let _ = self.invalidated.send(key);
    }

    pub(super) fn generation(&self) -> u64 {
        self.inputs.load(Ordering::Acquire)
    }

    pub(super) fn advance(&self) {
        self.inputs.fetch_add(1, Ordering::Release);
    }

    pub(super) async fn wait_admitted(&self, s: Sid) {
        loop {
            let d = mlock(&self.admitted_work)
                .admitted
                .get(&s)
                .map(|e| e.2.clone());
            let Some(d) = d else { return };
            d.cancelled().await;
        }
    }
    pub(super) fn sessions(&self) -> HashSet<Sid> {
        mlock(&self.admitted_work)
            .admitted
            .keys()
            .copied()
            .collect()
    }
    /// Tells whether the session was busy. Released work is cancelled too.
    pub(super) fn cancel(&self, s: Sid) -> bool {
        let (admitted, released) = {
            let w = mlock(&self.admitted_work);
            let released: Vec<_> = w
                .released
                .values()
                .filter(|(session, _)| *session == s)
                .map(|(_, token)| token.clone())
                .collect();
            (w.admitted.get(&s).map(|e| e.1.clone()), released)
        };
        released.iter().for_each(CancellationToken::cancel);
        admitted.inspect(CancellationToken::cancel).is_some()
    }
    pub(super) fn admit(
        &self,
        session: Sid,
        binding: TurnBinding,
        bw: BundleWork,
    ) -> SessionScopeWorkLease {
        let work = &self.admitted_work;
        let cancel = {
            let mut m = mlock(work);
            let e = m
                .admitted
                .entry(session)
                .or_insert_with(|| (0, CancellationToken::new(), CancellationToken::new()));
            e.0 += 1;
            e.1.clone()
        };
        SessionScopeWorkLease {
            binding,
            work: SessionWork {
                session,
                work: Arc::clone(work),
                cancel,
                released: None,
            },
            _bundle_work: bw,
        }
    }
}
