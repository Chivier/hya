use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Mutex};

use hashlink::LinkedHashMap;
use hya_native_v3_wire::domain::SessionId;
use tokio::sync::Notify;
use tokio_util::task::TaskTracker;

use hya_native_v3_wire::ffi::*;

use crate::payload::{EMPTY, Slab, Slabs};

async fn wait_notify<T>(notify: &tokio::sync::Notify, mut ready: impl FnMut() -> Option<T>) -> T {
    loop {
        let n = notify.notified();
        if let Some(v) = ready() {
            return v;
        }
        n.await;
    }
}

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// One record and its host-owned payload. Header extensions are skipped by the transport.
#[derive(Debug)]
pub struct ConduitItem {
    /// Record metadata. The transport fills in the size and slab fields.
    pub header: ConduitRecordHeader,
    /// Payload allocation, or no payload for a header-only record.
    pub payload: Option<Slab>,
}

/// The host endpoint of a generation-scoped ABI v3 conduit.
pub struct Conduit {
    pub id: ConduitHandle,
    owner: Arc<Conduits>,
    queue: Arc<ConduitQueue>,
}

impl Conduit {
    /// Generation-local ID passed to the peer for this endpoint.
    pub fn id(&self) -> ConduitHandle {
        self.id
    }
    /// The configuration selected at open.
    pub fn config(&self) -> ConduitConfig {
        self.queue.config
    }

    pub fn push_batch(
        &self,
        items: &mut VecDeque<ConduitItem>,
    ) -> (StatusCode, ConduitPushBatchResult) {
        let len = items.len();
        let mut res = ConduitPushBatchResult::default();
        let status = self.queue.write(HOST_TO_BUNDLE, &mut res, |state| {
            let cands: Vec<_> = items
                .iter()
                .map(|i| {
                    self.queue
                        .candidate(i.header, i.payload.as_ref().map_or(0, |s| s.data.len()))
                })
                .collect::<Result<_, _>>()?;
            Ok(self
                .queue
                .push(state, cands.into_iter().map(|c| (c, ())), |()| {
                    let Some(mut item) = items.pop_front() else {
                        unreachable!("one candidate per input record");
                    };
                    item.header.header_size = size_of::<ConduitRecordHeader>() as u32;
                    item.header.slab_id = 0;
                    item.header.slab_offset = item.payload.as_ref().map_or(0, |s| s.range.start);
                    item.header.payload_len = item.payload.as_ref().map_or(0, |s| s.range.len());
                    item
                }))
        });
        (
            if status == STATUS_OK && res.consumed != len {
                STATUS_TRY_AGAIN
            } else {
                status
            },
            res,
        )
    }

    /// Enqueue a hook observation directly in its dedicated host-to-bundle queue.
    pub fn push_observation(
        &self,
        session: Option<SessionId>,
        interest: u64,
        payload: Slab,
    ) -> StatusCode {
        let mut res = ConduitPushBatchResult::default();
        let status = self.queue.write(HOST_TO_BUNDLE, &mut res, |state| {
            let route = match session {
                None => 1,
                Some(s) => match state.observation_routes.get(&s) {
                    Some(&r) => r,
                    None => state
                        .next_observation_route
                        .checked_add(1)
                        .ok_or(STATUS_RESOURCE_EXHAUSTED)?
                        .max(2),
                },
            };
            let header = ConduitRecordHeader {
                header_size: size_of::<ConduitRecordHeader>() as u32,
                kind: CONDUIT_RECORD_DATA,
                flags: 0,
                session_id: route,
                stream_id: 0,
                conflation_key: interest,
                seq: state.observation_sequence + 1,
                slab_id: 0,
                slab_offset: payload.range.start,
                payload_len: payload.range.len(),
            };
            let cand = self.queue.candidate(header, payload.data.len())?;
            let r = self.queue.push(state, [(cand, payload)], |p| ConduitItem {
                header,
                payload: Some(p),
            });
            if r.consumed > r.dropped {
                state.observation_sequence = header.seq;
                if let Some(s) = session
                    && let std::collections::hash_map::Entry::Vacant(e) =
                        state.observation_routes.entry(s)
                {
                    e.insert(route);
                    state.next_observation_route = route;
                    let Some(q) = state.sessions.get_mut(&route) else {
                        unreachable!("accepted observation has a queue");
                    };
                    q.observation_session = Some(s);
                }
            }
            Ok(r)
        });
        if status == STATUS_OK && res.consumed == 0 {
            STATUS_TRY_AGAIN
        } else {
            status
        }
    }

    /// Drain bundle-to-host data. Zero selects all sessions in round-robin order.
    pub fn drain_batch(
        &self,
        session_id: u64,
        capacity: usize,
    ) -> Result<Vec<ConduitItem>, StatusCode> {
        self.queue.drain(BUNDLE_TO_HOST, session_id, capacity)
    }

    /// Wait until data can be drained, even when another session already has data.
    pub async fn wait_readable(&self, session_id: u64) -> Result<(), StatusCode> {
        self.queue
            .wait(BUNDLE_TO_HOST, |s| {
                if session_id == 0 {
                    s.records != 0
                } else {
                    s.sessions.contains_key(&session_id)
                }
            })
            .await
    }

    pub fn wait_writable(
        &self,
        item: &ConduitItem,
    ) -> impl std::future::Future<Output = Result<(), StatusCode>> + Send + use<'_> {
        let cand = self.queue.candidate(
            item.header,
            item.payload.as_ref().map_or(0, |s| s.data.len()),
        );
        async move {
            let cand = cand?;
            self.queue
                .wait(HOST_TO_BUNDLE, |s| self.queue.fits(s, cand))
                .await
        }
    }

    /// Move records to `to`, a host-to-bundle conduit, until one of the two
    /// closes, and return the one that did. Records go from queue to queue,
    /// so a full session holds back its own sender and no other session.
    pub async fn forward_to(&self, to: &Self) -> ConduitEnd {
        loop {
            let readable = self.queue.changed.notified();
            let writable = to.queue.changed.notified();
            match self.queue.transfer(&to.queue) {
                Err(end) => return end,
                Ok(FORWARD_BATCH) => {
                    tokio::task::yield_now().await;
                    continue;
                }
                Ok(_) => {}
            }
            tokio::select! {
                () = readable => {}
                () = writable => {}
            }
        }
    }

    /// Wait until the bundle has read every record, or either side closed.
    pub async fn wait_drained(&self) {
        let _ = self.queue.wait(HOST_TO_BUNDLE, |s| s.records == 0).await;
    }

    /// Wait until the bundle reads, and return the session it asked for last.
    /// Zero means that it reads all sessions.
    pub async fn wait_reader(&self) -> Result<u64, StatusCode> {
        self.queue
            .wait(HOST_TO_BUNDLE, |s| s.reader.is_some())
            .await?;
        lock(&self.queue.state).reader.ok_or(STATUS_CLOSED)
    }

    /// Whether the bundle itself ended its writing. Accepted records may still
    /// be queued. False once the host has closed the conduit.
    pub fn is_finished(&self) -> bool {
        lock(&self.queue.state).finished
    }

    pub async fn wait_closed(&self) {
        wait_notify(&self.queue.changed, || {
            lock(&self.queue.state).closed.then_some(())
        })
        .await;
    }

    pub fn close(&self) -> u64 {
        self.owner.close(self.id).unwrap_or(0)
    }
}

impl Drop for Conduit {
    fn drop(&mut self) {
        self.close();
    }
}

/// Which conduit ended [`Conduit::forward_to`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConduitEnd {
    /// The conduit that records are read from.
    Source,
    /// The conduit that records are written to.
    Target,
}

/// Records moved before other tasks get a turn.
const FORWARD_BATCH: usize = 64;

#[derive(Clone, Copy)]
struct Peer {
    ctx: usize,
    notify: ConduitNotifyFn,
}

#[derive(Default)]
pub struct Conduits {
    state: Mutex<Registry>,
    workers: TaskTracker,
}

#[derive(Default)]
struct Registry {
    next: ConduitHandle,
    peer: Option<Peer>,
    queues: HashMap<ConduitHandle, Arc<ConduitQueue>>,
}

impl Conduits {
    pub fn is_closed(&self) -> bool {
        self.workers.is_closed()
    }

    pub fn activate(&self, table: BundleTable, rt: &tokio::runtime::Handle) {
        let mut st = lock(&self.state);
        st.peer = table.conduit_notify.map(|notify| Peer {
            ctx: table.ctx as usize,
            notify,
        });
        if let Some(peer) = st.peer {
            for (&id, q) in &st.queues {
                self.workers
                    .spawn_on(Arc::clone(q).notify_peer(peer, id), rt);
            }
        }
    }

    pub fn reserve(&self, cfg: ConduitConfig) -> Result<ConduitHandle, StatusCode> {
        self.insert(cfg, None, false)
    }

    pub fn open(
        &self,
        cfg: ConduitConfig,
        rt: &tokio::runtime::Handle,
    ) -> Result<ConduitHandle, StatusCode> {
        self.insert(cfg, Some(rt), false)
    }

    fn insert(
        &self,
        cfg: ConduitConfig,
        rt: Option<&tokio::runtime::Handle>,
        drains: bool,
    ) -> Result<ConduitHandle, StatusCode> {
        if !matches!(cfg.direction, HOST_TO_BUNDLE | BUNDLE_TO_HOST)
            || !matches!(
                cfg.delivery_class,
                DELIVERY_LOSSLESS_ORDERED | DELIVERY_CONFLATABLE | DELIVERY_DROPPABLE
            )
            || cfg.record_kind == 0
            || cfg.session_byte_cap < size_of::<ConduitRecordHeader>() as u64
            || cfg.session_byte_cap > cfg.global_byte_cap / 2
            || cfg.session_record_cap == 0
            || cfg.session_record_cap > cfg.global_record_cap / 2
        {
            return Err(STATUS_INVALID_ARGUMENT);
        }
        let mut st = lock(&self.state);
        let worker = rt
            .map(|r| {
                st.peer.map(|p| (p, r)).ok_or(if self.workers.is_closed() {
                    STATUS_CLOSED
                } else {
                    STATUS_FAILED_PRECONDITION
                })
            })
            .transpose()?;
        let id = st.next.checked_add(1).ok_or(STATUS_RESOURCE_EXHAUSTED)?;
        st.next = id;
        let q = Arc::new(ConduitQueue {
            config: cfg,
            drains: drains && cfg.direction == BUNDLE_TO_HOST,
            state: Mutex::default(),
            changed: Notify::new(),
            pending: Notify::new(),
        });
        if let Some((peer, r)) = worker {
            self.workers
                .spawn_on(Arc::clone(&q).notify_peer(peer, id), r);
        }
        st.queues.insert(id, q);
        Ok(id)
    }

    /// Open a bus stream's conduit on an activated generation and take its host
    /// endpoint. When the bundle closes its sending direction, the endpoint
    /// still drains every accepted record before it sees the end.
    pub fn open_host(
        self: &Arc<Self>,
        cfg: ConduitConfig,
        rt: &tokio::runtime::Handle,
    ) -> Result<(ConduitHandle, Conduit), StatusCode> {
        let id = self.insert(cfg, Some(rt), true)?;
        Ok((id, self.take(id)?))
    }

    pub fn spawn_host<F, Fut>(
        self: &Arc<Self>,
        cfg: ConduitConfig,
        rt: &tokio::runtime::Handle,
        produce: F,
    ) -> Result<ConduitHandle, StatusCode>
    where
        F: FnOnce(Conduit) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let id = self.open(cfg, rt)?;
        let conduit = self.take(id)?;
        self.workers.spawn_on(produce(conduit), rt);
        Ok(id)
    }

    fn get(&self, id: ConduitHandle) -> Result<Arc<ConduitQueue>, StatusCode> {
        lock(&self.state)
            .queues
            .get(&id)
            .cloned()
            .ok_or(STATUS_CLOSED)
    }

    pub fn take(self: &Arc<Self>, id: ConduitHandle) -> Result<Conduit, StatusCode> {
        let queue = self.get(id)?;
        let mut st = lock(&queue.state);
        if st.closed {
            return Err(STATUS_CLOSED);
        }
        if st.claimed {
            return Err(STATUS_ALREADY_EXISTS);
        }
        st.claimed = true;
        drop(st);
        Ok(Conduit {
            id,
            owner: Arc::clone(self),
            queue,
        })
    }

    pub fn close(&self, id: ConduitHandle) -> Result<u64, StatusCode> {
        Ok(lock(&self.state)
            .queues
            .remove(&id)
            .ok_or(STATUS_CLOSED)?
            .close())
    }

    /// Close requested by the bundle. The registry keeps a queue that still
    /// drains, so that retirement can discard it.
    fn close_by_bundle(&self, id: ConduitHandle) -> Result<u64, StatusCode> {
        let queue = self.get(id)?;
        if queue.drains {
            queue.finish()
        } else {
            self.close(id)
        }
    }

    pub fn close_all(&self) {
        let mut st = lock(&self.state);
        st.peer = None;
        for (_, q) in st.queues.drain() {
            q.close();
        }
        self.workers.close();
    }

    pub async fn drained(&self) {
        self.workers.wait().await;
    }
}

struct ConduitQueue {
    config: ConduitConfig,
    /// A close by the bundle keeps its accepted records.
    drains: bool,
    state: Mutex<State>,
    changed: Notify,
    pending: Notify,
}

#[derive(Default)]
struct State {
    sessions: LinkedHashMap<u64, Session>,
    observation_routes: HashMap<SessionId, u64>,
    next_observation_route: u64,
    observation_sequence: u64,
    bytes: u64,
    records: usize,
    blocked: HashMap<u64, Candidate>,
    edge: bool,
    closed: bool,
    /// The bundle writes no more. Closed for the host once empty.
    finished: bool,
    claimed: bool,
    /// Session named by the bundle's last read.
    reader: Option<u64>,
}

struct Session {
    observation_session: Option<SessionId>,
    records: Records,
    bytes: u64,
}

type Buffered = (ConduitItem, u64);

enum Records {
    Ordered(VecDeque<Buffered>),
    Conflatable(LinkedHashMap<u64, Buffered>),
}

impl Records {
    fn len(&self) -> usize {
        match self {
            Self::Ordered(r) => r.len(),
            Self::Conflatable(r) => r.len(),
        }
    }
    fn front(&self) -> Option<(u64, u64)> {
        match self {
            Self::Ordered(r) => r.front().map(|(i, b)| (i.header.conflation_key, *b)),
            Self::Conflatable(r) => r.front().map(|(&k, (_, b))| (k, *b)),
        }
    }
    fn prev_bytes(&self, key: u64) -> Option<u64> {
        match self {
            Self::Ordered(_) => None,
            Self::Conflatable(r) => r.get(&key).map(|(_, b)| *b),
        }
    }
    fn push(&mut self, key: u64, rec: Buffered) -> Option<Buffered> {
        match self {
            Self::Ordered(r) => {
                r.push_back(rec);
                None
            }
            Self::Conflatable(r) => r.insert(key, rec),
        }
    }
    fn pop(&mut self) -> Option<Buffered> {
        match self {
            Self::Ordered(r) => r.pop_front(),
            Self::Conflatable(r) => r.pop_front().map(|(_, v)| v),
        }
    }
}

#[derive(Clone, Copy)]
struct Candidate {
    session: u64,
    key: u64,
    bytes: u64,
}

impl ConduitQueue {
    fn candidate(
        &self,
        header: ConduitRecordHeader,
        slab_len: usize,
    ) -> Result<Candidate, StatusCode> {
        let bytes = (size_of::<ConduitRecordHeader>() as u64)
            .checked_add(slab_len as u64)
            .ok_or(STATUS_INVALID_ARGUMENT)?;
        if header.session_id == 0 || header.kind == 0 || bytes > self.config.session_byte_cap {
            return Err(STATUS_INVALID_ARGUMENT);
        }
        Ok(Candidate {
            session: header.session_id,
            key: header.conflation_key,
            bytes,
        })
    }

    fn fits(&self, st: &State, next: Candidate) -> bool {
        let (bytes, recs, prev) = st.sessions.get(&next.session).map_or((0, 0, None), |s| {
            (s.bytes, s.records.len(), s.records.prev_bytes(next.key))
        });
        let reclaim = prev.unwrap_or(0);
        next.bytes <= self.config.session_byte_cap - (bytes - reclaim)
            && next.bytes <= self.config.global_byte_cap - (st.bytes - reclaim)
            && (prev.is_some()
                || (recs < self.config.session_record_cap
                    && st.records < self.config.global_record_cap))
    }

    fn check(&self, st: &State, dir: u32) -> Result<(), StatusCode> {
        if st.closed || (st.finished && st.records == 0) {
            Err(STATUS_CLOSED)
        } else if self.config.direction != dir {
            Err(STATUS_FAILED_PRECONDITION)
        } else {
            Ok(())
        }
    }

    fn write(
        &self,
        dir: u32,
        out: &mut ConduitPushBatchResult,
        push: impl FnOnce(&mut State) -> Result<ConduitPushBatchResult, StatusCode>,
    ) -> StatusCode {
        let mut st = lock(&self.state);
        if let Err(code) = self.check(&st, dir) {
            return code;
        }
        if st.finished {
            return STATUS_CLOSED;
        }
        match push(&mut st) {
            Ok(res) => {
                *out = res;
                STATUS_OK
            }
            Err(code) => code,
        }
    }

    fn push<T>(
        &self,
        st: &mut State,
        inputs: impl IntoIterator<Item = (Candidate, T)>,
        mut take: impl FnMut(T) -> ConduitItem,
    ) -> ConduitPushBatchResult {
        let (mut res, mut became_ready, mut released) =
            (ConduitPushBatchResult::default(), false, false);
        let conflatable = self.config.delivery_class == DELIVERY_CONFLATABLE;
        for (next, input) in inputs {
            if !self.fits(st, next) {
                if self.config.delivery_class != DELIVERY_DROPPABLE {
                    if self.config.direction == BUNDLE_TO_HOST {
                        st.blocked.insert(next.session, next);
                    }
                    break;
                }
                drop(take(input));
                res.dropped += 1;
            } else {
                let item = take(input);
                let s = st.sessions.entry(next.session).or_insert_with(|| {
                    became_ready = true;
                    Session {
                        observation_session: None,
                        records: if conflatable {
                            Records::Conflatable(LinkedHashMap::new())
                        } else {
                            Records::Ordered(VecDeque::new())
                        },
                        bytes: 0,
                    }
                });
                if let Some((_, old)) = s.records.push(next.key, (item, next.bytes)) {
                    released |= next.bytes < old;
                    s.bytes -= old;
                    st.bytes -= old;
                    res.conflated += 1;
                } else {
                    st.records += 1;
                }
                s.bytes += next.bytes;
                st.bytes += next.bytes;
            }
            res.consumed += 1;
        }
        if self.config.direction == BUNDLE_TO_HOST {
            if became_ready {
                self.changed.notify_waiters();
            }
            if released {
                self.capacity_edge(st);
            }
        } else {
            // READABLE follows a session going empty -> nonempty.
            if became_ready {
                self.edge(st);
            }
            if released {
                self.changed.notify_waiters();
            }
        }
        res
    }

    /// Take the oldest record of a session. `rotate` moves on to the next one.
    fn pop(st: &mut State, id: u64, rotate: bool) -> Option<ConduitItem> {
        let s = st.sessions.get_mut(&id)?;
        let Some((item, bytes)) = s.records.pop() else {
            unreachable!("ready session has a record")
        };
        s.bytes -= bytes;
        if s.records.len() == 0 {
            if let Some(obs) = s.observation_session {
                st.observation_routes.remove(&obs);
            }
            st.sessions.remove(&id);
        } else if rotate {
            st.sessions.to_back(&id);
        }
        st.records -= 1;
        st.bytes -= bytes;
        Some(item)
    }

    /// Move records that fit to `to`, at most [`FORWARD_BATCH`]. The two locks
    /// are always taken in the direction of travel, bundle-to-host first.
    fn transfer(&self, to: &Self) -> Result<usize, ConduitEnd> {
        let mut src = lock(&self.state);
        self.check(&src, BUNDLE_TO_HOST)
            .map_err(|_| ConduitEnd::Source)?;
        let mut dst = lock(&to.state);
        to.check(&dst, HOST_TO_BUNDLE)
            .map_err(|_| ConduitEnd::Target)?;
        let (mut moved, mut blocked) = (0, 0);
        while moved < FORWARD_BATCH && blocked < src.sessions.len() {
            let Some((&session, s)) = src.sessions.front() else {
                break;
            };
            let Some((key, bytes)) = s.records.front() else {
                unreachable!("ready session has a record")
            };
            let next = Candidate {
                session,
                key,
                bytes,
            };
            if !to.fits(&dst, next) {
                src.sessions.to_back(&session);
                blocked += 1;
                continue;
            }
            blocked = 0;
            let item = Self::pop(&mut src, session, true);
            to.push(&mut dst, item.map(|i| (next, i)), |i| i);
            moved += 1;
        }
        if moved != 0 {
            self.capacity_edge(&mut src);
        }
        // Nothing would wake the caller after the last record.
        self.check(&src, BUNDLE_TO_HOST)
            .map_err(|_| ConduitEnd::Source)?;
        Ok(moved)
    }

    fn drain(&self, dir: u32, session_id: u64, cap: usize) -> Result<Vec<ConduitItem>, StatusCode> {
        let mut st = lock(&self.state);
        self.check(&st, dir)?;
        if dir == HOST_TO_BUNDLE && st.reader.replace(session_id).is_none() {
            self.changed.notify_waiters();
        }
        let mut items = Vec::with_capacity(cap.min(st.records));
        for _ in 0..cap {
            let id = if session_id == 0 {
                let Some((&id, _)) = st.sessions.front() else {
                    break;
                };
                id
            } else {
                session_id
            };
            let Some(item) = Self::pop(&mut st, id, session_id == 0) else {
                break;
            };
            items.push(item);
        }
        if !items.is_empty() {
            if dir == BUNDLE_TO_HOST {
                self.capacity_edge(&mut st);
            } else {
                self.changed.notify_waiters();
            }
        }
        Ok(items)
    }

    fn capacity_edge(&self, st: &mut State) {
        let mut blocked = std::mem::take(&mut st.blocked);
        let before = blocked.len();
        blocked.retain(|_, next| !self.fits(st, *next));
        if blocked.len() != before {
            self.edge(st);
        }
        st.blocked = blocked;
    }

    fn edge(&self, st: &mut State) {
        if !st.edge {
            st.edge = true;
            self.pending.notify_one();
        }
    }

    async fn wait(&self, dir: u32, ready: impl Fn(&State) -> bool) -> Result<(), StatusCode> {
        wait_notify(&self.changed, || {
            let st = lock(&self.state);
            match self.check(&st, dir) {
                Err(e) => Some(Err(e)),
                Ok(()) if ready(&st) => Some(Ok(())),
                Ok(()) => st.finished.then_some(Err(STATUS_CLOSED)),
            }
        })
        .await
    }

    /// End the bundle's writing. Nothing is discarded, so nothing is undelivered.
    fn finish(&self) -> Result<u64, StatusCode> {
        let mut st = lock(&self.state);
        if st.closed || st.finished {
            return Err(STATUS_CLOSED);
        }
        st.finished = true;
        st.blocked.clear();
        self.pending.notify_one();
        self.changed.notify_waiters();
        Ok(0)
    }

    fn close(&self) -> u64 {
        let mut st = lock(&self.state);
        let undelivered = if self.config.delivery_class == DELIVERY_LOSSLESS_ORDERED {
            st.records as u64
        } else {
            0
        };
        *st = State {
            closed: true,
            ..State::default()
        };
        self.pending.notify_one();
        self.changed.notify_waiters();
        undelivered
    }

    async fn notify_peer(self: Arc<Self>, peer: Peer, id: ConduitHandle) {
        loop {
            self.pending.notified().await;
            let edge = {
                let mut st = lock(&self.state);
                if st.closed || st.finished {
                    CONDUIT_CLOSED
                } else if !std::mem::take(&mut st.edge) {
                    continue;
                } else if self.config.direction == HOST_TO_BUNDLE {
                    CONDUIT_READABLE
                } else {
                    CONDUIT_WRITABLE
                }
            };
            // SAFETY: shutdown joins this worker before finishing the peer.
            unsafe { (peer.notify)(peer.ctx as *mut c_void, id, edge) };
            if edge == CONDUIT_CLOSED {
                return;
            }
        }
    }
}

pub mod raw {
    use super::*;

    /// Open a generation-scoped conduit from raw FFI pointers.
    ///
    /// # Safety
    /// `config` and `out` must be valid pointers when non-null.
    pub unsafe fn open_batch(
        conduits: &Conduits,
        runtime: &tokio::runtime::Handle,
        has_scope: bool,
        config: *const ConduitConfig,
        out: *mut ConduitHandle,
    ) -> StatusCode {
        if out.is_null()
            || config.is_null()
            || (unsafe { config.cast::<u32>().read() } as usize) < size_of::<ConduitConfig>()
        {
            return STATUS_INVALID_ARGUMENT;
        }
        unsafe { out.write(0) };
        if conduits.is_closed() {
            return STATUS_CLOSED;
        }
        if !has_scope {
            return STATUS_PERMISSION_DENIED;
        }
        match conduits.open(unsafe { config.read() }, runtime) {
            Ok(id) => {
                unsafe { out.write(id) };
                STATUS_OK
            }
            Err(code) => code,
        }
    }

    /// Push a batch of conduit records from raw FFI pointers.
    ///
    /// # Safety
    /// `headers` and `out` must be valid for the supplied count and stride.
    pub unsafe fn push_batch(
        conduits: &Conduits,
        slabs: &Slabs,
        id: ConduitHandle,
        headers: *const c_void,
        len: usize,
        stride: usize,
        out: *mut ConduitPushBatchResult,
    ) -> StatusCode {
        let Some(out) = (unsafe { out.as_mut() }) else {
            return STATUS_INVALID_ARGUMENT;
        };
        *out = ConduitPushBatchResult::default();
        let Ok(queue) = conduits.get(id) else {
            return STATUS_CLOSED;
        };
        let base = size_of::<ConduitRecordHeader>();
        if len != 0 && (headers.is_null() || stride < base || len > isize::MAX as usize / stride) {
            return STATUS_INVALID_ARGUMENT;
        }
        let status = queue.write(BUNDLE_TO_HOST, out, |state| {
            slabs.with_entries(|slabs| {
                let (mut seen, mut parsed) = (HashSet::new(), Vec::with_capacity(len));
                for i in 0..len {
                    let h = unsafe {
                        headers
                            .cast::<u8>()
                            .add(i * stride)
                            .cast::<ConduitRecordHeader>()
                            .read_unaligned()
                    };
                    if !(base..=stride).contains(&(h.header_size as usize)) {
                        return Err(STATUS_INVALID_ARGUMENT);
                    }
                    let backing = if h.slab_id == 0 {
                        if h.slab_offset != 0 || h.payload_len != 0 {
                            return Err(STATUS_INVALID_ARGUMENT);
                        }
                        0
                    } else {
                        let slab = slabs.get(&h.slab_id).ok_or(STATUS_INVALID_ARGUMENT)?;
                        if !seen.insert(h.slab_id)
                            || h.slab_offset > slab.len()
                            || h.payload_len > slab.len() - h.slab_offset
                        {
                            return Err(STATUS_INVALID_ARGUMENT);
                        }
                        slab.len()
                    };
                    parsed.push((queue.candidate(h, backing)?, h));
                }
                Ok(queue.push(state, parsed, |mut header| {
                    let payload = slabs.remove(&header.slab_id).map(|data| Slab {
                        media: MEDIA_OPAQUE,
                        data,
                        range: header.slab_offset..header.slab_offset + header.payload_len,
                    });
                    (header.header_size, header.slab_id) = (base as u32, 0);
                    ConduitItem { header, payload }
                }))
            })
        });
        if status == STATUS_OK && out.consumed != len {
            STATUS_TRY_AGAIN
        } else {
            status
        }
    }

    /// Drain a batch of conduit records into raw FFI buffers.
    ///
    /// # Safety
    /// `out` and `out_len` must be valid for writes up to `cap` entries.
    pub unsafe fn drain_batch(
        conduits: &Conduits,
        slabs: &Slabs,
        id: ConduitHandle,
        session_id: u64,
        out: *mut ConduitRead,
        cap: usize,
        out_len: *mut usize,
    ) -> StatusCode {
        if out_len.is_null()
            || (cap != 0 && out.is_null())
            || cap > isize::MAX as usize / size_of::<ConduitRead>()
        {
            return STATUS_INVALID_ARGUMENT;
        }
        unsafe { out_len.write(0) };
        let items = match conduits
            .get(id)
            .and_then(|q| q.drain(HOST_TO_BUNDLE, session_id, cap))
        {
            Ok(items) => items,
            Err(code) => return code,
        };
        let (mut allocs, mut rows) = (Vec::new(), Vec::with_capacity(items.len()));
        for ConduitItem { header, payload } in items {
            let has_slab = payload.is_some();
            let payload = payload.map_or(EMPTY, |slab| {
                let b = Bytes {
                    ptr: slab.data.ptr().wrapping_add(slab.range.start),
                    len: slab.range.len(),
                };
                allocs.push(slab.data);
                b
            });
            rows.push((has_slab, ConduitRead { header, payload }));
        }
        let Some(ids) = slabs.insert_batch(allocs) else {
            conduits.close_all();
            return STATUS_RESOURCE_EXHAUSTED;
        };
        let (count, mut slab_id) = (rows.len(), ids.start);
        for (i, (has_slab, mut row)) in rows.into_iter().enumerate() {
            if has_slab {
                row.header.slab_id = slab_id;
                slab_id += 1;
            }
            unsafe { out.add(i).write(row) };
        }
        unsafe { out_len.write(count) };
        STATUS_OK
    }

    /// Close a conduit handle and report discarded lossless records.
    ///
    /// # Safety
    /// `out` must be valid for writes when non-null.
    pub unsafe fn close(
        conduits: &Conduits,
        id: Handle,
        out: *mut ConduitCloseResult,
    ) -> StatusCode {
        if out.is_null() {
            return STATUS_INVALID_ARGUMENT;
        }
        match conduits.close_by_bundle(id) {
            Ok(undelivered_lossless) => {
                unsafe {
                    ptr::write(
                        out,
                        ConduitCloseResult {
                            undelivered_lossless,
                        },
                    )
                };
                STATUS_OK
            }
            Err(code) => code,
        }
    }
}

#[cfg(test)]
mod tests;
