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

type WorkMap = Arc<Mutex<HashMap<Sid, (usize, CancellationToken, CancellationToken)>>>;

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
}
impl Drop for SessionWork {
    fn drop(&mut self) {
        let done = {
            let mut w = mlock(&self.work);
            let e = w
                .get_mut(&self.session)
                .unwrap_or_else(|| unreachable!("work admitted"));
            e.0 -= 1;
            (e.0 == 0).then(|| e.2.clone()).inspect(|_| {
                w.remove(&self.session);
            })
        };
        if let Some(f) = done {
            f.cancel();
        }
    }
}
impl ScopeInvalidations {
    pub(super) fn admitted(&self, s: Sid) -> bool {
        mlock(&self.admitted_work).contains_key(&s)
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
            let d = mlock(&self.admitted_work).get(&s).map(|e| e.2.clone());
            let Some(d) = d else { return };
            d.cancelled().await;
        }
    }
    pub(super) fn sessions(&self) -> HashSet<Sid> {
        mlock(&self.admitted_work).keys().copied().collect()
    }
    pub(super) fn cancel(&self, s: Sid) -> bool {
        let tok = mlock(&self.admitted_work).get(&s).map(|e| e.1.clone());
        tok.inspect(CancellationToken::cancel).is_some()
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
            },
            _bundle_work: bw,
        }
    }
}
