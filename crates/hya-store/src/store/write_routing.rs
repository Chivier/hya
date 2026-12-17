//! Route each write to the local queue or to a successor after handoff.
use super::StoreError;
use hya_session::store::DelegatedWriteTransport;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::Notify;

enum HandoffPhase {
    Direct,
    Quiescing,
    Delegated(Arc<dyn DelegatedWriteTransport>),
}

/// Lock-free steady-state gate controlling local vs delegated SQLite writes.
pub(crate) struct WriterHandoffState {
    active: AtomicBool,
    phase: Mutex<HandoffPhase>,
    settled: Notify,
}

impl WriterHandoffState {
    pub(crate) fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
            phase: Mutex::new(HandoffPhase::Direct),
            settled: Notify::new(),
        }
    }

    /// Fast-path check: returns `None` immediately with one atomic load in steady state.
    /// If quiescing for handoff, waits until commit (returns `Some(transport)`) or abort
    /// (returns `None`).
    #[inline]
    pub(crate) async fn delegated_or_wait(&self) -> Option<Arc<dyn DelegatedWriteTransport>> {
        if !self.active.load(Ordering::Acquire) {
            return None;
        }
        loop {
            let notified = self.settled.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let guard = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
                match &*guard {
                    HandoffPhase::Direct => return None,
                    HandoffPhase::Delegated(transport) => return Some(Arc::clone(transport)),
                    HandoffPhase::Quiescing => {}
                }
            }
            notified.await;
        }
    }

    pub(crate) fn is_delegated(&self) -> bool {
        if !self.active.load(Ordering::Acquire) {
            return false;
        }
        matches!(
            *self.phase.lock().unwrap_or_else(PoisonError::into_inner),
            HandoffPhase::Delegated(_)
        )
    }

    pub(super) fn begin_quiesce(&self) -> Result<(), StoreError> {
        let mut guard = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        match *guard {
            HandoffPhase::Direct => {
                *guard = HandoffPhase::Quiescing;
                self.active.store(true, Ordering::Release);
                Ok(())
            }
            HandoffPhase::Quiescing | HandoffPhase::Delegated(_) => {
                Err(StoreError::RuntimeOwnerBusy)
            }
        }
    }

    pub(super) fn commit(&self, transport: Arc<dyn DelegatedWriteTransport>) {
        let mut guard = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = HandoffPhase::Delegated(transport);
        self.active.store(true, Ordering::Release);
        drop(guard);
        self.settled.notify_waiters();
    }

    pub(super) fn abort(&self) {
        let mut guard = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = HandoffPhase::Direct;
        self.active.store(false, Ordering::Release);
        drop(guard);
        self.settled.notify_waiters();
    }
}
