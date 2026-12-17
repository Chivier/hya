//! A single generation's terminal-record pump, waiters and counters.
use std::collections::HashMap;
use std::sync::{
    Arc, Mutex as StdMutex,
    atomic::{AtomicU64, Ordering::Relaxed},
};

use hya_native_v3_wire::{ffi::*, rpc::CallError, wire::bundle as b};
use tokio::sync::oneshot;

use super::conduit::ConduitItem;
use super::rpc::{Outbound, lock};

pub(super) const MAX_CALLS: usize = 128;
const COMPLETION_BYTES: u64 = 16 * 1024 * 1024;
const TERMINAL: u32 = b::ToolCompletionRecord::Terminal as u32;

#[derive(Default)]
pub(in crate::tool_loader::v3) struct CompletionHub {
    pub(super) metrics: Metrics,
    active: StdMutex<Option<Arc<SharedCompletionConduit>>>,
}

pub(super) struct SharedCompletionConduit {
    pub(super) id: u64,
    pub(super) waiters: StdMutex<HashMap<u64, oneshot::Sender<Result<ConduitItem, StatusCode>>>>,
    pub(super) closed: std::sync::atomic::AtomicBool,
}

pub(super) struct WaiterGuard {
    pub(super) conduit: Arc<SharedCompletionConduit>,
    pub(super) tokens: Vec<u64>,
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        if !self.tokens.is_empty() {
            let mut waiters = lock(&self.conduit.waiters);
            for tok in &self.tokens {
                waiters.remove(tok);
            }
        }
    }
}

impl CompletionHub {
    pub(super) fn acquire(
        self: &Arc<Self>,
        outbound: &Arc<Outbound>,
    ) -> Result<Arc<SharedCompletionConduit>, CallError> {
        let mut slot = lock(&self.active);
        if let Some(existing) = slot.as_ref()
            && !existing.closed.load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(Arc::clone(existing));
        }
        let cfg = ConduitConfig {
            struct_size: size_of::<ConduitConfig>() as u32,
            direction: BUNDLE_TO_HOST,
            delivery_class: DELIVERY_LOSSLESS_ORDERED,
            record_kind: TERMINAL,
            session_byte_cap: COMPLETION_BYTES * 2,
            global_byte_cap: COMPLETION_BYTES * 4,
            session_record_cap: MAX_CALLS * 8,
            global_record_cap: MAX_CALLS * 16,
        };
        let id = outbound.conduits.open(cfg, &outbound.runtime)?;
        let conduit = outbound.conduits.take(id)?;
        let shared = Arc::new(SharedCompletionConduit {
            id: conduit.id,
            waiters: StdMutex::default(),
            closed: std::sync::atomic::AtomicBool::new(false),
        });
        *slot = Some(Arc::clone(&shared));
        drop(slot);
        let hub = Arc::clone(self);
        let pump_shared = Arc::clone(&shared);
        outbound.runtime.spawn(async move {
            let err_code = loop {
                if let Err(code) = conduit.wait_readable(0).await {
                    break code;
                }
                let recs = match conduit.drain_batch(0, MAX_CALLS) {
                    Ok(r) => r,
                    Err(code) => break code,
                };
                if !recs.is_empty() {
                    hub.metrics.drains.fetch_add(1, Relaxed);
                }
                let mut invalid = false;
                for rec in recs {
                    if rec.header.kind != TERMINAL || rec.header.session_id != 1 {
                        invalid = true;
                        break;
                    }
                    // A late terminal for a call whose waiter already left is dropped.
                    let waiter = lock(&pump_shared.waiters).remove(&rec.header.stream_id);
                    if let Some(tx) = waiter {
                        let _ = tx.send(Ok(rec));
                    }
                }
                if invalid {
                    break STATUS_INVALID_ARGUMENT;
                }
            };
            pump_shared
                .closed
                .store(true, std::sync::atomic::Ordering::Release);
            {
                let mut active = lock(&hub.active);
                if active
                    .as_ref()
                    .is_some_and(|cur| Arc::ptr_eq(cur, &pump_shared))
                {
                    *active = None;
                }
            }
            for (_, tx) in std::mem::take(&mut *lock(&pump_shared.waiters)) {
                let _ = tx.send(Err(err_code));
            }
            drop(conduit);
        });
        Ok(shared)
    }
}

macro_rules! metrics_fields {
    ($($(#[$doc:meta])* $f:ident),+ $(,)?) => {
        /// Counters for the native tool transport in one generation.
        #[derive(Debug, Default, PartialEq, Eq)]
        pub struct ToolBatchMetrics { $( $(#[$doc])* pub $f: u64, )+ }
        #[derive(Default)]
        pub(in crate::tool_loader::v3) struct Metrics { $( pub $f: AtomicU64, )+ }
        impl Metrics {
            pub(crate) fn snapshot(&self) -> ToolBatchMetrics {
                ToolBatchMetrics { $( $f: self.$f.load(Relaxed), )+ }
            }
        }
    };
}

metrics_fields!(
    /// Effects requests sent.
    effects,
    /// Batch submissions acknowledged.
    submits,
    /// Nonempty host completion drains.
    drains,
    /// CancelBatch requests acknowledged.
    cancels,
    /// Argument attachments encoded from a host JSON value.
    argument_encodes,
);
