//! The host task waiting for a session driver can service one reverse call.
//! Only the host polls it. A plugin callback just posts work and returns.
//! Concurrent requests, calls without a waiter and other runtimes use spawn.

use futures::future::BoxFuture;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use tokio::runtime::Handle;

type Job = BoxFuture<'static, ()>;
enum Slot {
    Listening(Waker),
    Queued(Job),
}

#[derive(Default)]
pub(super) struct Waiters(Mutex<HashMap<u64, Slot>>);

impl Waiters {
    fn slots(&self) -> MutexGuard<'_, HashMap<u64, Slot>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn schedule(&self, parent: u64, job: Job, runtime: &Handle) {
        let mut slots = self.slots();
        if let Some(slot @ Slot::Listening(_)) = slots.get_mut(&parent) {
            let Slot::Listening(waker) = std::mem::replace(slot, Slot::Queued(job)) else {
                unreachable!()
            };
            drop(slots);
            waker.wake();
        } else {
            drop(slots);
            runtime.spawn(job);
        }
    }
}

pub(super) struct DriverWait {
    pub(super) parent: u64,
    pub(super) waiters: Arc<Waiters>,
    pub(super) runtime: Handle,
    pub(super) running: Option<Job>,
}

impl DriverWait {
    /// Called after polling the terminal reply. Do not accept another call
    /// while one is pending: a sibling may be needed to make progress.
    pub(super) fn poll(&mut self, cx: &mut Context<'_>) {
        if self.running.is_none() {
            let mut slots = self.waiters.slots();
            match slots.remove(&self.parent) {
                Some(Slot::Queued(job)) => self.running = Some(job),
                _ => {
                    slots.insert(self.parent, Slot::Listening(cx.waker().clone()));
                    return;
                }
            }
        }
        if let Some(job) = &mut self.running
            && job.as_mut().poll(cx) == Poll::Ready(())
        {
            self.running = None;
            self.waiters
                .slots()
                .insert(self.parent, Slot::Listening(cx.waker().clone()));
        }
    }
}

impl Drop for DriverWait {
    fn drop(&mut self) {
        // A cancelled waiter (or an early terminal) must not drop an admitted
        // call. The same pinned future owns the original callback and lease.
        let slot = self.waiters.slots().remove(&self.parent);
        if let Some(Slot::Queued(job)) = slot {
            self.runtime.spawn(job);
        }
        if let Some(job) = self.running.take() {
            self.runtime.spawn(job);
        }
    }
}
