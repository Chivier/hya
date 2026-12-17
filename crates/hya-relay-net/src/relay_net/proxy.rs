//! Binding-independent relay proxy core: room registration, limits, and stream splicing.

use std::collections::HashMap;
use std::sync::{
    Arc, Mutex, MutexGuard, PoisonError,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::{fmt, future::Future, time::Duration};

use ed25519_dalek::{Signature, VerifyingKey};
use futures::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use subtle::ConstantTimeEq as _;
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio::time::{Instant, sleep, timeout};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::relay_net::keys::{open_token_hash, random_bytes};
use crate::relay_net::link_types::RoomId;
use crate::relay_net::proto::{
    Challenge, Chunk, Close, Heartbeat, Incoming, OpenTokenUpdated, Opened, ProxyToHost, Register,
    Registered, RelayError, RelayErrorCode as E, UpdateOpenToken, chunk::Frame as CF,
    host_frame::Frame as HF, proxy_to_host::Frame as PF, register_signing_message,
    update_open_token_signing_message,
};
use crate::relay_net::transport::{
    BoxedTransport, ChunkTransport, ProxyControlTransport, TransportError,
};

const ERR_SEND_TIMEOUT: Duration = Duration::from_secs(5);
pub const STREAM_IDLE_MESSAGE: &str = "stream idle";

macro_rules! proxy_limits {
    ($($f:ident : $t:ty = $c:ident => $v:expr),* $(,)?) => {
        $(pub const $c: $t = $v;)*
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub struct ProxyLimits { $(pub $f: $t,)* }
        impl Default for ProxyLimits {
            fn default() -> Self { Self { $($f: $c,)* } }
        }
    };
}
proxy_limits!(
    max_rooms: usize = DEFAULT_MAX_ROOMS => 1024,
    max_streams_per_room: usize = DEFAULT_MAX_STREAMS_PER_ROOM => 64,
    max_streams_per_peer: usize = DEFAULT_MAX_STREAMS_PER_PEER => 256,
    max_streams: usize = DEFAULT_MAX_STREAMS => 8192,
    max_rooms_per_peer: usize = DEFAULT_MAX_ROOMS_PER_PEER => 16,
    max_pending_registrations_per_peer: usize = DEFAULT_MAX_PENDING_REGISTRATIONS_PER_PEER => 8,
    max_pending_registrations: usize = DEFAULT_MAX_PENDING_REGISTRATIONS => 256,
    idle_timeout: Duration = DEFAULT_IDLE_TIMEOUT => Duration::from_secs(120),
    stream_rate_bytes_per_sec: u64 = DEFAULT_STREAM_RATE_BYTES_PER_SEC => 8 * 1024 * 1024,
    stream_rate_burst_bytes: u64 = DEFAULT_STREAM_RATE_BURST_BYTES => 1024 * 1024,
    max_chunk_data: usize = DEFAULT_MAX_CHUNK_DATA => 256 * 1024,
    early_data_limit: usize = DEFAULT_EARLY_DATA_LIMIT => 64 * 1024,
    max_early_data_bytes: usize = DEFAULT_MAX_EARLY_DATA_BYTES => 64 * 1024 * 1024,
    accept_timeout: Duration = DEFAULT_ACCEPT_TIMEOUT => Duration::from_secs(10),
    handshake_timeout: Duration = DEFAULT_HANDSHAKE_TIMEOUT => Duration::from_secs(10),
);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PeerInfo(String);
impl PeerInfo {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }
    getters!(self; as_str -> &str : &self.0);
}
impl fmt::Display for PeerInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProxyStats {
    pub rooms: usize,
    pub streams: usize,
    pub pending_streams: usize,
    pub pending_registrations: usize,
    pub early_data_bytes: usize,
}

#[derive(Clone)]
pub struct ProxyCore {
    inner: Arc<Inner>,
}
impl fmt::Debug for ProxyCore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyCore")
            .field("limits", &self.inner.limits)
            .field("stats", &self.stats())
            .finish()
    }
}
impl ProxyCore {
    pub fn new(limits: ProxyLimits) -> Self {
        Self {
            inner: Arc::new(Inner {
                limits,
                early_data: AtomicUsize::new(0),
                state: Mutex::default(),
                shutdown: CancellationToken::new(),
                tracker: TaskTracker::new(),
            }),
        }
    }
    getters!(self; limits -> &ProxyLimits : &self.inner.limits);
    pub fn stats(&self) -> ProxyStats {
        let s = self.inner.state();
        ProxyStats {
            rooms: s.rooms.len(),
            streams: s.streams,
            pending_streams: s.pending.len(),
            pending_registrations: s.pending_regs,
            early_data_bytes: self.inner.early_data.load(Ordering::SeqCst),
        }
    }
    pub fn serve_host(
        &self,
        t: ProxyControlTransport,
        p: PeerInfo,
    ) -> impl Future<Output = ()> + Send + 'static + use<> {
        self.inner
            .tracker
            .track_future(run_host(self.inner.clone(), t, p))
    }
    pub fn serve_open(
        &self,
        t: ChunkTransport,
        p: PeerInfo,
    ) -> impl Future<Output = ()> + Send + 'static + use<> {
        self.inner
            .tracker
            .track_future(run_open(self.inner.clone(), t, p))
    }
    pub fn serve_accept(
        &self,
        t: ChunkTransport,
        p: PeerInfo,
    ) -> impl Future<Output = ()> + Send + 'static + use<> {
        self.inner
            .tracker
            .track_future(run_accept(self.inner.clone(), t, p))
    }
    pub async fn shutdown(&self) {
        self.inner.shutdown.cancel();
        self.inner.tracker.close();
        self.inner.tracker.wait().await;
    }
}

struct Inner {
    limits: ProxyLimits,
    early_data: AtomicUsize,
    state: Mutex<State>,
    shutdown: CancellationToken,
    tracker: TaskTracker,
}
#[derive(Default)]
struct State {
    rooms: HashMap<String, Arc<Room>>,
    pending: HashMap<String, oneshot::Sender<ChunkTransport>>,
    peer_streams: HashMap<PeerInfo, usize>,
    peer_rooms: HashMap<PeerInfo, usize>,
    peer_pending_regs: HashMap<PeerInfo, usize>,
    pending_regs: usize,
    streams: usize,
    next_gen: u64,
}
struct Room {
    id: String,
    generation: u64,
    peer: PeerInfo,
    token: CancellationToken,
    replaced: AtomicBool,
    incoming: mpsc::Sender<String>,
    streams: AtomicUsize,
    open_token_hash: Mutex<[u8; 32]>,
}
struct Defer<F: FnOnce()>(Option<F>);
impl<F: FnOnce()> Drop for Defer<F> {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}
fn defer<F: FnOnce()>(f: F) -> Defer<F> {
    Defer(Some(f))
}
fn dec(map: &mut HashMap<PeerInfo, usize>, peer: &PeerInfo) {
    if let Some(c) = map.get_mut(peer) {
        *c = c.saturating_sub(1);
        if *c == 0 {
            map.remove(peer);
        }
    }
}
fn err(code: E, msg: impl Into<String>) -> RelayError {
    RelayError::new(code, msg)
}
fn cap(cur: usize, max: usize, msg: &str) -> Result<(), Option<RelayError>> {
    if cur >= max {
        Err(Some(err(E::ResourceExhausted, msg)))
    } else {
        Ok(())
    }
}
fn offline() -> RelayError {
    err(E::NotFound, "room is offline")
}
fn shutting_down() -> RelayError {
    err(E::Unavailable, "the proxy is shutting down")
}
fn mk_c(f: CF) -> Chunk {
    Chunk { frame: Some(f) }
}
fn mk_p(f: PF) -> ProxyToHost {
    ProxyToHost { frame: Some(f) }
}
async fn fail_tx<Tx: Send + 'static, Rx>(t: &mut BoxedTransport<Tx, Rx>, msg: Tx) {
    let _ = timeout(ERR_SEND_TIMEOUT, async {
        t.send(msg).await?;
        t.close().await
    })
    .await;
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
    fn room_err(&self) -> RelayError {
        if self.shutdown.is_cancelled() {
            shutting_down()
        } else {
            err(E::Unavailable, "room went offline")
        }
    }
    fn host_err(&self, room: &Room) -> RelayError {
        if self.shutdown.is_cancelled() {
            shutting_down()
        } else if room.replaced.load(Ordering::SeqCst) {
            err(E::AlreadyExists, "room replaced")
        } else {
            err(E::Unavailable, "room closed")
        }
    }
}

struct TokenBucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
}
impl TokenBucket {
    fn new(rate: u64, burst: u64) -> Option<Self> {
        let b = burst as f64;
        (rate > 0).then(|| Self {
            rate: rate as f64,
            burst: b,
            tokens: b,
            last: Instant::now(),
        })
    }
    fn charge(&mut self, bytes: usize) -> Duration {
        let now = Instant::now();
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + dt * self.rate).min(self.burst) - bytes as f64;
        if self.tokens >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(-self.tokens / self.rate)
        }
    }
}

fn verify_sig(vk: &VerifyingKey, msg: &[u8], sig: &[u8]) -> Result<(), Option<RelayError>> {
    let sig: [u8; 64] = sig
        .try_into()
        .map_err(|_| Some(err(E::Unauthenticated, "bad sig len")))?;
    vk.verify_strict(msg, &Signature::from_bytes(&sig))
        .map_err(|_| Some(err(E::Unauthenticated, "bad sig")))
}
fn parse_hash(b: &[u8]) -> Result<[u8; 32], Option<RelayError>> {
    b.try_into()
        .map_err(|_| Some(err(E::InvalidArgument, "open_token_hash must be 32 bytes")))
}
async fn first_frame<Tx: Send + 'static, Rx>(
    inner: &Inner,
    t: &mut BoxedTransport<Tx, Rx>,
    what: &str,
) -> Result<Rx, Option<RelayError>> {
    let next = tokio::select! {
        biased;
        () = inner.shutdown.cancelled() => return Err(Some(shutting_down())),
        n = timeout(inner.limits.handshake_timeout, t.next()) => n,
    };
    match next {
        Err(_) => Err(Some(err(E::DeadlineExceeded, what))),
        Ok(None | Some(Err(_))) => Err(None),
        Ok(Some(Ok(v))) => Ok(v),
    }
}
async fn send_host(
    inner: &Inner,
    t: &mut ProxyControlTransport,
    f: PF,
) -> Result<(), Option<RelayError>> {
    match timeout(inner.limits.idle_timeout, t.send(mk_p(f))).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(None),
        Err(_) => Err(Some(err(E::DeadlineExceeded, "host control stalled"))),
    }
}

async fn run_host(inner: Arc<Inner>, mut t: ProxyControlTransport, peer: PeerInfo) {
    if let Err(Some(e)) = run_host_inner(&inner, &mut t, peer).await {
        fail_tx(&mut t, mk_p(PF::Error(e))).await;
    }
}
async fn run_host_inner(
    inner: &Arc<Inner>,
    t: &mut ProxyControlTransport,
    peer: PeerInfo,
) -> Result<(), Option<RelayError>> {
    if inner.shutdown.is_cancelled() {
        return Err(Some(shutting_down()));
    }
    {
        let mut s = inner.state();
        cap(
            s.pending_regs,
            inner.limits.max_pending_registrations,
            "pending reg limit",
        )?;
        cap(
            s.peer_pending_regs.get(&peer).copied().unwrap_or(0),
            inner.limits.max_pending_registrations_per_peer,
            "peer pending reg limit",
        )?;
        *s.peer_pending_regs.entry(peer.clone()).or_default() += 1;
        s.pending_regs += 1;
    }
    let (in_p, peer_p) = (inner.clone(), peer.clone());
    let pending = defer(move || {
        let mut s = in_p.state();
        dec(&mut s.peer_pending_regs, &peer_p);
        s.pending_regs = s.pending_regs.saturating_sub(1);
    });
    let nonce = random_bytes::<32>();
    if send_host(
        inner,
        t,
        PF::Challenge(Challenge {
            nonce: nonce.to_vec(),
        }),
    )
    .await
    .is_err()
    {
        return Err(None);
    }
    let Register {
        ed25519_pubkey,
        signature,
        open_token_hash,
    } = match first_frame(inner, t, "registration timed out").await?.frame {
        Some(HF::Register(r)) => r,
        _ => return Err(Some(err(E::InvalidArgument, "expected `register`"))),
    };
    let hash = parse_hash(&open_token_hash)?;
    let pk: [u8; 32] = ed25519_pubkey
        .as_slice()
        .try_into()
        .map_err(|_| Some(err(E::Unauthenticated, "bad pubkey")))?;
    let vk =
        VerifyingKey::from_bytes(&pk).map_err(|_| Some(err(E::Unauthenticated, "invalid key")))?;
    verify_sig(&vk, &register_signing_message(&nonce, &hash), &signature)?;
    let room_id = RoomId::from_ed25519(&pk);
    let (room, mut incoming) = {
        let mut s = inner.state();
        if inner.shutdown.is_cancelled() {
            return Err(Some(shutting_down()));
        }
        let prev = s.rooms.get(room_id.as_str()).cloned();
        if prev.is_none() {
            cap(s.rooms.len(), inner.limits.max_rooms, "max rooms")?;
        }
        if !prev.as_ref().is_some_and(|r| r.peer == peer) {
            cap(
                s.peer_rooms.get(&peer).copied().unwrap_or(0),
                inner.limits.max_rooms_per_peer,
                "peer rooms",
            )?;
        }
        s.next_gen += 1;
        let (tx, rx) = mpsc::channel(inner.limits.max_streams_per_room.max(1));
        let room = Arc::new(Room {
            id: room_id.as_str().into(),
            generation: s.next_gen,
            peer: peer.clone(),
            token: inner.shutdown.child_token(),
            replaced: AtomicBool::new(false),
            incoming: tx,
            streams: AtomicUsize::new(0),
            open_token_hash: Mutex::new(hash),
        });
        s.rooms.insert(room.id.clone(), room.clone());
        if let Some(old) = &prev {
            dec(&mut s.peer_rooms, &old.peer);
        }
        *s.peer_rooms.entry(peer.clone()).or_default() += 1;
        drop(s);
        if let Some(old) = prev {
            old.replaced.store(true, Ordering::SeqCst);
            old.token.cancel();
        }
        (room, rx)
    };
    drop(pending);
    let (in_r, rm_r) = (inner.clone(), room.clone());
    let _reg = defer(move || {
        {
            let mut s = in_r.state();
            if s.rooms
                .get(&rm_r.id)
                .is_some_and(|r| r.generation == rm_r.generation)
            {
                s.rooms.remove(&rm_r.id);
                dec(&mut s.peer_rooms, &rm_r.peer);
            }
        }
        rm_r.token.cancel();
    });
    if send_host(
        inner,
        t,
        PF::Registered(Registered {
            room_id: room.id.clone(),
        }),
    )
    .await
    .is_err()
    {
        return Err(None);
    }
    let idle = sleep(inner.limits.idle_timeout);
    tokio::pin!(idle);
    loop {
        let reply = tokio::select! {
            biased;
            () = room.token.cancelled() => return Err(Some(inner.host_err(&room))),
            () = &mut idle => return Err(Some(err(E::DeadlineExceeded, "host control idle"))),
            Some(stream_id) = incoming.recv() => Some(PF::Incoming(Incoming { stream_id })),
            next = t.next() => {
                let Some(Ok(msg)) = next else { return Err(None) };
                idle.as_mut().reset(Instant::now() + inner.limits.idle_timeout);
                match msg.frame {
                    Some(HF::Heartbeat(Heartbeat { seq, pong: false })) => Some(PF::Heartbeat(Heartbeat { seq, pong: true })),
                    Some(HF::Heartbeat(_)) => None,
                    Some(HF::UpdateOpenToken(UpdateOpenToken { open_token_hash, signature })) => {
                        let h = parse_hash(&open_token_hash)?;
                        verify_sig(&vk, &update_open_token_signing_message(&nonce, &h), &signature)?;
                        let _s = inner.state();
                        *room.open_token_hash.lock().unwrap_or_else(PoisonError::into_inner) = h;
                        Some(PF::OpenTokenUpdated(OpenTokenUpdated {}))
                    }
                    Some(HF::Register(_)) => return Err(Some(err(E::FailedPrecondition, "already registered"))),
                    None => return Err(Some(err(E::InvalidArgument, "empty host frame"))),
                }
            }
        };
        if let Some(f) = reply {
            send_host(inner, t, f).await?;
        }
    }
}

async fn first_chunk(inner: &Inner, t: &mut ChunkTransport) -> Result<CF, Option<RelayError>> {
    first_frame(inner, t, "handshake timed out")
        .await?
        .frame
        .ok_or_else(|| Some(err(E::InvalidArgument, "empty handshake frame")))
}

async fn run_accept(inner: Arc<Inner>, mut t: ChunkTransport, _peer: PeerInfo) {
    let e = if inner.shutdown.is_cancelled() {
        Some(shutting_down())
    } else {
        match first_chunk(&inner, &mut t).await {
            Ok(CF::Accept(a)) => match inner.state().pending.remove(&a.stream_id) {
                Some(tx) => match tx.send(t) {
                    Ok(()) => return,
                    Err(back) => {
                        t = back;
                        Some(err(E::NotFound, "unknown stream id"))
                    }
                },
                None => Some(err(E::NotFound, "unknown stream id")),
            },
            Ok(_) => Some(err(E::InvalidArgument, "expected `accept`")),
            Err(e) => e,
        }
    };
    if let Some(e) = e {
        fail_tx(&mut t, mk_c(CF::Error(e))).await;
    }
}

async fn run_open(inner: Arc<Inner>, opener: ChunkTransport, peer: PeerInfo) {
    let mut opener_opt = Some(opener);
    if let Err(Some(e)) = run_open_inner(&inner, &mut opener_opt, peer).await
        && let Some(mut op) = opener_opt
    {
        fail_tx(&mut op, mk_c(CF::Error(e))).await;
    }
}

async fn run_open_inner(
    inner: &Arc<Inner>,
    opener_opt: &mut Option<ChunkTransport>,
    peer: PeerInfo,
) -> Result<(), Option<RelayError>> {
    if inner.shutdown.is_cancelled() {
        return Err(Some(shutting_down()));
    }
    let Some(opener) = opener_opt.as_mut() else {
        return Err(None);
    };
    let (room_id, token) = match first_chunk(inner, opener).await? {
        CF::Open(o) => (o.room_id, o.open_token),
        _ => return Err(Some(err(E::InvalidArgument, "expected `open`"))),
    };
    if RoomId::parse(&room_id).is_err() {
        return Err(Some(err(E::InvalidArgument, "malformed room id")));
    }
    let (room, sid, mut arrival) = {
        let mut s = inner.state();
        if inner.shutdown.is_cancelled() {
            return Err(Some(shutting_down()));
        }
        let room = s
            .rooms
            .get(&room_id)
            .filter(|r| {
                let exp = *r
                    .open_token_hash
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                bool::from(open_token_hash(&token).ct_eq(&exp))
            })
            .cloned()
            .ok_or_else(|| Some(offline()))?;
        cap(
            room.streams.load(Ordering::Relaxed),
            inner.limits.max_streams_per_room,
            "room streams",
        )?;
        cap(
            s.peer_streams.get(&peer).copied().unwrap_or(0),
            inner.limits.max_streams_per_peer,
            "peer streams",
        )?;
        cap(s.streams, inner.limits.max_streams, "proxy streams")?;
        let sid = loop {
            let id = data_encoding::HEXLOWER.encode(&random_bytes::<16>());
            if !s.pending.contains_key(&id) {
                break id;
            }
        };
        room.incoming.try_send(sid.clone()).map_err(|e| {
            Some(match e {
                mpsc::error::TrySendError::Full(_) => err(E::ResourceExhausted, "room queue full"),
                mpsc::error::TrySendError::Closed(_) => offline(),
            })
        })?;
        let (tx, rx) = oneshot::channel();
        s.pending.insert(sid.clone(), tx);
        room.streams.fetch_add(1, Ordering::Relaxed);
        *s.peer_streams.entry(peer.clone()).or_default() += 1;
        s.streams += 1;
        (room, sid, rx)
    };
    let (in_s, rm_s, sid_s, peer_s) = (inner.clone(), room.clone(), sid.clone(), peer.clone());
    let _slot = defer(move || {
        let mut s = in_s.state();
        s.pending.remove(&sid_s);
        rm_s.streams.fetch_sub(1, Ordering::Relaxed);
        s.streams = s.streams.saturating_sub(1);
        dec(&mut s.peer_streams, &peer_s);
    });
    let (mut early, eb) = (Vec::new(), Arc::new(AtomicUsize::new(0)));
    let (in_e, eb_e) = (inner.clone(), eb.clone());
    let early_guard = defer(move || {
        in_e.early_data
            .fetch_sub(eb_e.load(Ordering::SeqCst), Ordering::SeqCst);
    });
    let (mut opener_closed, mut expired) = (false, false);
    let dl = sleep(inner.limits.accept_timeout);
    tokio::pin!(dl);
    let host_leg = loop {
        let can_read = !opener_closed
            && eb.load(Ordering::SeqCst) < inner.limits.early_data_limit
            && inner.early_data.load(Ordering::SeqCst) < inner.limits.max_early_data_bytes;
        tokio::select! {
            biased;
            () = room.token.cancelled() => return Err(Some(inner.room_err())),
            leg = &mut arrival => match leg { Ok(leg) => break leg, Err(_) => return Err(Some(inner.room_err())) },
            () = &mut dl, if !expired => {
                expired = true;
                if inner.state().pending.remove(&sid).is_some() { return Err(Some(err(E::Unavailable, "accept timed out"))); }
            }
            next = opener.next(), if can_read => match next {
                None => { opener_closed = true; early.push(mk_c(CF::Close(Close {}))); }
                Some(Err(_)) => return Err(None),
                Some(Ok(Chunk { frame })) => match frame {
                    Some(CF::Data(b)) if b.len() > inner.limits.max_chunk_data => return Err(Some(err(E::ResourceExhausted, "oversized chunk"))),
                    Some(CF::Data(b)) => {
                        // Charge the buffered frame too, so empty frames stay bounded.
                        let cost = b.len() + size_of::<Chunk>();
                        eb.fetch_add(cost, Ordering::SeqCst);
                        inner.early_data.fetch_add(cost, Ordering::SeqCst);
                        early.push(mk_c(CF::Data(b)));
                    }
                    Some(CF::Close(_)) => { opener_closed = true; early.push(mk_c(CF::Close(Close {}))); }
                    Some(CF::Heartbeat(Heartbeat { seq, pong: false })) => {
                        let p = mk_c(CF::Heartbeat(Heartbeat { seq, pong: true }));
                        if timeout(inner.limits.idle_timeout, opener.send(p)).await.is_err() { return Err(None); }
                    }
                    Some(CF::Heartbeat(_)) => {}
                    Some(CF::Error(_)) => return Err(None),
                    _ => return Err(Some(err(E::InvalidArgument, "bad frame"))),
                },
            }
        }
    };
    if !matches!(
        timeout(
            inner.limits.idle_timeout,
            opener.send(mk_c(CF::Opened(Opened {})))
        )
        .await,
        Ok(Ok(()))
    ) {
        let mut h = host_leg;
        fail_tx(
            &mut h,
            mk_c(CF::Error(err(E::Unavailable, "opener went away"))),
        )
        .await;
        return Err(None);
    }
    let Some(opener) = opener_opt.take() else {
        return Err(None);
    };
    splice(
        inner,
        &room,
        opener,
        host_leg,
        early,
        early_guard,
        opener_closed,
    )
    .await;
    Ok(())
}

struct SharedSink {
    sink: AsyncMutex<SplitSink<ChunkTransport, Chunk>>,
    closed: AtomicBool,
}
impl SharedSink {
    fn new(sink: SplitSink<ChunkTransport, Chunk>) -> Self {
        Self {
            sink: AsyncMutex::new(sink),
            closed: AtomicBool::new(false),
        }
    }
    async fn send(&self, lim: Duration, frame: Chunk) -> Result<(), bool> {
        match timeout(lim, async { self.sink.lock().await.send(frame).await }).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(false),
            Err(_) => Err(true),
        }
    }
    async fn finish(&self, error: Option<RelayError>) {
        self.closed.store(true, Ordering::SeqCst);
        let _ = timeout(ERR_SEND_TIMEOUT, async {
            let mut s = self.sink.lock().await;
            if let Some(e) = error {
                s.send(mk_c(CF::Error(e))).await?;
            }
            s.close().await
        })
        .await;
    }
}

type Outcome = (Option<RelayError>, Option<RelayError>);
fn both(e: RelayError) -> Outcome {
    (Some(e.clone()), Some(e))
}
async fn forward(inner: &Inner, dst: &SharedSink, frame: Chunk) -> Result<(), Outcome> {
    dst.send(inner.limits.idle_timeout, frame)
        .await
        .map_err(|stalled| {
            if stalled {
                both(err(E::DeadlineExceeded, "peer stalled"))
            } else {
                (Some(err(E::Unavailable, "peer went away")), None)
            }
        })
}

async fn pump(
    inner: &Inner,
    mut src: SplitStream<ChunkTransport>,
    src_sink: &SharedSink,
    dst: &SharedSink,
) -> Result<(), Outcome> {
    let l = &inner.limits;
    let mut bucket = TokenBucket::new(l.stream_rate_bytes_per_sec, l.stream_rate_burst_bytes);
    loop {
        let next = timeout(l.idle_timeout, src.next())
            .await
            .map_err(|_| both(err(E::DeadlineExceeded, STREAM_IDLE_MESSAGE)))?;
        let frame = match next {
            None => None,
            Some(Err(TransportError::Status { code, message })) => {
                return Err((None, Some(err(code, message))));
            }
            Some(Err(_)) => return Err((None, Some(err(E::Unavailable, "peer went away")))),
            Some(Ok(Chunk { frame })) => frame,
        };
        match frame {
            Some(CF::Data(b)) if b.len() > l.max_chunk_data => {
                return Err(both(err(E::ResourceExhausted, "oversized")));
            }
            Some(CF::Data(b)) => {
                if let Some(w) = bucket
                    .as_mut()
                    .map(|tk| tk.charge(b.len()))
                    .filter(|w| !w.is_zero())
                {
                    sleep(w).await;
                }
                forward(inner, dst, mk_c(CF::Data(b))).await?;
            }
            None | Some(CF::Close(_)) => {
                forward(inner, dst, mk_c(CF::Close(Close {}))).await?;
                dst.finish(None).await;
                return Ok(());
            }
            Some(CF::Heartbeat(Heartbeat { seq, pong: false })) => {
                let p = mk_c(CF::Heartbeat(Heartbeat { seq, pong: true }));
                if !src_sink.closed.load(Ordering::SeqCst)
                    && matches!(src_sink.send(l.idle_timeout, p).await, Err(true))
                {
                    return Err(both(err(E::DeadlineExceeded, "peer stalled")));
                }
            }
            Some(CF::Heartbeat(_)) => {}
            Some(CF::Error(e)) => return Err((None, Some(e))),
            Some(_) => {
                return Err(both(err(
                    E::InvalidArgument,
                    "handshake frame on spliced stream",
                )));
            }
        }
    }
}

async fn splice<G>(
    inner: &Inner,
    room: &Room,
    opener: ChunkTransport,
    host_leg: ChunkTransport,
    early: Vec<Chunk>,
    early_guard: G,
    opener_closed: bool,
) {
    let ((os, or), (hs, hr)) = (opener.split(), host_leg.split());
    let (opener_sink, host_sink) = (SharedSink::new(os), SharedSink::new(hs));
    let mut outcome: Option<Outcome> = None;
    for f in early {
        let is_close = matches!(f.frame, Some(CF::Close(_)));
        if let Err(out) = forward(inner, &host_sink, f).await {
            outcome = Some(out);
            break;
        }
        if is_close {
            host_sink.finish(None).await;
        }
    }
    drop(early_guard);
    if outcome.is_none() {
        let mut up = Box::pin(pump(inner, or, &opener_sink, &host_sink));
        let mut down = Box::pin(pump(inner, hr, &host_sink, &opener_sink));
        let (mut up_done, mut down_done) = (opener_closed, false);
        while outcome.is_none() && !(up_done && down_done) {
            tokio::select! {
                biased;
                () = room.token.cancelled() => outcome = Some(both(inner.room_err())),
                r = &mut up, if !up_done => match r { Ok(()) => up_done = true, Err(o) => outcome = Some(o) },
                r = &mut down, if !down_done => match r { Ok(()) => down_done = true, Err((h, o)) => outcome = Some((o, h)) },
            }
        }
        drop((up, down));
    }
    let (to_opener, to_host) = outcome.unwrap_or((None, None));
    opener_sink.finish(to_opener).await;
    host_sink.finish(to_host).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn token_bucket_burst_and_unlimited() {
        assert!(TokenBucket::new(0, 10).is_none());
        let Some(mut b) = TokenBucket::new(1_000, 500) else {
            panic!("rate > 0 gives a bucket");
        };
        assert_eq!(b.charge(500), Duration::ZERO);
        assert_eq!(b.charge(250), Duration::from_millis(250));
        tokio::time::advance(Duration::from_millis(1_250)).await;
        assert_eq!(b.charge(500), Duration::ZERO);
        assert_eq!(b.charge(1_000), Duration::from_secs(1));
    }
}
