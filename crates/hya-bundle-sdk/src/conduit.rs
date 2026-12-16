//! Credited, batched ABI conduits with host-owned slab transfers.
use std::{
    collections::{HashMap, VecDeque},
    mem::{MaybeUninit, size_of},
    ptr,
    sync::{Arc, Mutex, Weak},
};

use crate::support::{FutureReply, Res, lock, ok, pub_struct};
use ffi::*;
pub use ffi::{
    BUNDLE_TO_HOST, CONDUIT_RECORD_DATA, ConduitPushBatchResult, DELIVERY_CONFLATABLE,
    DELIVERY_DROPPABLE, DELIVERY_LOSSLESS_ORDERED, HOST_TO_BUNDLE,
};
use ffi::{
    STATUS_INVALID_ARGUMENT as INVALID, STATUS_OK as OK, STATUS_TRY_AGAIN as TRY_AGAIN,
    STATUS_UNIMPLEMENTED as UNIMPL,
};
use hya_native_v3_wire::ffi;
use tokio::sync::Notify;

pub_struct! {
    ConduitConfig {
        direction: u32, delivery_class: u32, record_kind: u32, session_byte_cap: u64,
        global_byte_cap: u64, session_record_cap: usize, global_record_cap: usize,
    };
    #[derive(Debug, Clone, Default)]
    ConduitRecord {
        kind: u32, flags: u32, session_id: u64, stream_id: u64, conflation_key: u64, seq: u64,
        payload: Vec<u8>,
    };
}

/// Ordered records. A push removes the consumed prefix.
pub type ConduitBatch = VecDeque<ConduitRecord>;

/// The bundle side of a local conduit. Direction is fixed by the endpoint,
/// so callers cannot use it to act as the host.
pub(crate) trait LocalEndpoint: Send + Sync {
    fn push<'a>(
        &'a self,
        id: u64,
        batch: &'a mut ConduitBatch,
    ) -> FutureReply<'a, ConduitPushBatchResult>;
    fn read(&self, id: u64, session: u64, cap: usize) -> FutureReply<'_, ConduitBatch>;
    fn close(&self, id: u64) -> Res<u64>;
}

/// A generation-bound endpoint. The owning protocol decides when to close it.
pub struct Conduit<'a>(u64, Endpoint<'a>);
enum Endpoint<'a> {
    Native(&'a Conduits, Arc<Notify>),
    Memory(&'a dyn LocalEndpoint),
}

macro_rules! ffi_ok {
    ($h:expr, $slot:ident ($($arg:expr),*)) => {{
        let f = $h.0.$slot.ok_or(UNIMPL)?;
        let c = unsafe { f($h.0.ctx, $($arg),*) };
        ok(c == OK, c)?;
    }};
}
macro_rules! map_fields {
    ($($dst:ident)::+, $src:expr, [$($f:ident),*], $($k:ident : $v:expr),* $(,)?) => {
        $($dst)::+ { $($f: $src.$f,)* $($k: $v,)* }
    };
}

impl<'a> Conduit<'a> {
    pub(crate) fn memory(id: u64, host: &'a dyn LocalEndpoint) -> Self {
        Self(id, Endpoint::Memory(host))
    }
    /// Wire identity to send to the other peer.
    pub fn id(&self) -> u64 {
        self.0
    }
    /// Push the batch, waiting for readiness if backpressure blocks a suffix.
    pub async fn push(&self, batch: &mut ConduitBatch) -> Res<ConduitPushBatchResult> {
        let (h, changed) = match &self.1 {
            Endpoint::Native(h, c) => (*h, c),
            Endpoint::Memory(h) => return h.push(self.0, batch).await,
        };
        let push = h.0.conduit_push_batch.ok_or(UNIMPL)?;
        let mut slabs = VecDeque::with_capacity(batch.len());
        for i in batch.iter() {
            slabs.push_back(h.alloc(&i.payload)?);
        }
        let mut tot = ConduitPushBatchResult::default();
        let hsz = size_of::<ConduitRecordHeader>();
        while !batch.is_empty() {
            let ready = changed.notified();
            let mk = |(i, s): (&ConduitRecord, &Slab)| {
                map_fields!(
                    ConduitRecordHeader, i,
                    [kind, flags, session_id, stream_id, seq, conflation_key],
                    header_size: hsz as u32, slab_id: s.1, slab_offset: 0,
                    payload_len: i.payload.len(),
                )
            };
            let hdrs: Vec<_> = batch.iter().zip(&slabs).map(mk).collect();
            let mut r = ConduitPushBatchResult::default();
            let (p, n) = (hdrs.as_ptr().cast(), hdrs.len());
            // SAFETY: hdrs own their storage, and slabs stay live through transfer.
            let code = unsafe { push(h.0.ctx, self.0, p, n, hsz, &mut r) };
            ok(matches!(code, OK | TRY_AGAIN), code)?;
            slabs.drain(..r.consumed).for_each(|mut s| s.1 = 0);
            batch.drain(..r.consumed);
            tot.consumed += r.consumed;
            tot.dropped += r.dropped;
            tot.conflated += r.conflated;
            if code == TRY_AGAIN {
                ready.await;
            }
        }
        Ok(tot)
    }
    /// Drain a nonempty batch, waiting for a readable edge if necessary.
    pub async fn read(&self, sid: u64, cap: usize) -> Res<ConduitBatch> {
        ok(cap != 0, INVALID)?;
        let (h, changed) = match &self.1 {
            Endpoint::Native(h, c) => (*h, c),
            Endpoint::Memory(h) => return h.read(self.0, sid, cap).await,
        };
        loop {
            let ready = changed.notified();
            {
                let (mut recs, mut n) = (vec![MaybeUninit::<ConduitRead>::uninit(); cap], 0);
                let p = recs.as_mut_ptr().cast();
                // SAFETY: the host initializes the returned prefix.
                ffi_ok!(h, conduit_drain_batch(self.0, sid, p, cap, &mut n));
                if n != 0 {
                    return Ok(recs[..n].iter().map(|s| decode_read(h, s)).collect());
                }
            }
            ready.await;
        }
    }
    /// Close explicitly and return the number of undelivered lossless records.
    pub fn close(&self) -> Res<u64> {
        match self.1 {
            Endpoint::Native(h, _) => {
                let mut r = MaybeUninit::uninit();
                ffi_ok!(h, conduit_close(self.0, r.as_mut_ptr()));
                Ok(unsafe { r.assume_init() }.undelivered_lossless)
            }
            Endpoint::Memory(h) => h.close(self.0),
        }
    }
}

fn decode_read(h: &Conduits, slot: &MaybeUninit<ConduitRead>) -> ConduitRecord {
    let ConduitRead {
        header: r,
        payload: p,
    } = unsafe { slot.assume_init() };
    let _slab = Slab(h, r.slab_id);
    // SAFETY: the transferred slab remains live until _slab drops.
    let payload = if p.len != 0 {
        unsafe { std::slice::from_raw_parts(p.ptr, p.len) }.to_vec()
    } else {
        vec![]
    };
    map_fields!(
        ConduitRecord, r, [kind, flags, session_id, stream_id, conflation_key, seq],
        payload: payload,
    )
}

pub(crate) struct Conduits(HostTable, Mutex<HashMap<u64, Weak<Notify>>>);
// SAFETY: the generation owns the C pointers and the ABI permits concurrent calls.
unsafe impl Send for Conduits {}
unsafe impl Sync for Conduits {}

impl Conduits {
    pub(crate) unsafe fn from_host(host: *const HostTable) -> Self {
        let sz = unsafe { (*host).struct_size } as usize;
        macro_rules! slot {
            ($n:ident, $t:ty) => {
                if sz >= core::mem::offset_of!(HostTable, $n) + size_of::<Option<$t>>() {
                    unsafe { (*host).$n }
                } else {
                    None
                }
            };
        }
        let tbl = HostTable {
            abi_major: unsafe { (*host).abi_major },
            struct_size: sz as u32,
            ctx: unsafe { (*host).ctx },
            call: slot!(call, CallFn),
            cancel: slot!(cancel, CancelFn),
            alloc_batch_buf: slot!(alloc_batch_buf, AllocBatchBufFn),
            release_batch_buf: slot!(release_batch_buf, ReleaseBatchBufFn),
            conduit_open: slot!(conduit_open, ConduitOpenFn),
            conduit_push: slot!(conduit_push, ConduitPushFn),
            conduit_drain: slot!(conduit_drain, ConduitDrainFn),
            conduit_close: slot!(conduit_close, ConduitCloseFn),
            log: slot!(log, LogFn),
            grant: slot!(grant, GrantFn),
            release_handles: slot!(release_handles, ReleaseHandlesFn),
            release_batch_bufs: slot!(release_batch_bufs, ReleaseHandlesFn),
            invoke: slot!(invoke, InvokeFn),
            cancel_call: slot!(cancel_call, CancelCallFn),
            conduit_open_batch: slot!(conduit_open_batch, ConduitOpenBatchFn),
            conduit_push_batch: slot!(conduit_push_batch, ConduitPushBatchFn),
            conduit_drain_batch: slot!(conduit_drain_batch, ConduitDrainBatchFn),
        };
        Self(tbl, Mutex::default())
    }
    pub(crate) fn release_handles(&self, ids: &[u64]) {
        if let Some(f) = self.0.release_handles {
            unsafe { f(self.0.ctx, ids.as_ptr(), ids.len()) };
        }
    }
    pub(crate) fn notify(&self, id: u64, edge: u32) {
        let mut e = lock(&self.1);
        let hit = match edge {
            CONDUIT_CLOSED => e.remove(&id),
            _ => e.get(&id).cloned(),
        };
        if let Some(n) = hit.and_then(|w| w.upgrade()) {
            n.notify_waiters();
        }
    }
    pub(crate) fn bind(&self, id: u64) -> Conduit<'_> {
        let mut e = lock(&self.1);
        e.retain(|_, w| w.strong_count() != 0);
        let n = e.get(&id).and_then(Weak::upgrade).unwrap_or_else(|| {
            let n = Arc::new(Notify::new());
            e.insert(id, Arc::downgrade(&n));
            n
        });
        Conduit(id, Endpoint::Native(self, n))
    }
    pub(crate) fn open(&self, token: u64, c: ConduitConfig) -> Res<Conduit<'_>> {
        let cfg = map_fields!(
            ffi::ConduitConfig, c,
            [
                direction, delivery_class, record_kind, session_byte_cap, global_byte_cap,
                session_record_cap, global_record_cap
            ],
            struct_size: size_of::<ffi::ConduitConfig>() as u32,
        );
        let mut id = 0;
        ffi_ok!(self, conduit_open_batch(token, &cfg, &mut id));
        Ok(self.bind(id))
    }
    fn alloc(&self, bytes: &[u8]) -> Res<Slab<'_>> {
        let mut s = Slab(self, 0);
        if !bytes.is_empty() {
            ok(self.0.release_batch_buf.is_some(), UNIMPL)?;
            let mut out = ptr::null_mut();
            ffi_ok!(self, alloc_batch_buf(bytes.len(), &mut s.1, &mut out));
            unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len()) };
        }
        Ok(s)
    }
}

struct Slab<'a>(&'a Conduits, u64);
impl Drop for Slab<'_> {
    fn drop(&mut self) {
        if self.1 != 0
            && let Some(f) = self.0.0.release_batch_buf
        {
            unsafe { f(self.0.0.ctx, self.1) };
        }
    }
}
