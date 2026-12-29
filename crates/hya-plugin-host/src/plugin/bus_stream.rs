//! Credit-windowed stdio JSON-RPC streaming, per-call scoped bus context, and
//! reverse bus RPC support for JS `ProcessBus` v2.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use hya_domain::domain::SessionId;
use serde_json::{Value, json};
use tokio::sync::{Notify, Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

use crate::plugin::child_io::{StdioTransport, codec::FrameError, lock};
use crate::plugin::messages::BusSpecWire;
use crate::plugin::protocol::{JsonRpcNotification, codes};
pub use crate::tool::host_runtime::BusStreamFrame;
use crate::tool::{NestedToolPlane, call_chain::CallChain};
use hya_plugin_wire::PluginError;
pub use hya_plugin_wire::messages::{
    DEFAULT_BUS_STREAM_BYTE_CREDIT as BUS_STREAM_BYTE_CREDIT,
    DEFAULT_BUS_STREAM_CREDIT_WINDOW as BUS_STREAM_CREDIT_WINDOW, METHOD_BUS_DISCOVER,
    METHOD_BUS_INVOKE, METHOD_BUS_INVOKE_NEXT, METHOD_BUS_STREAM_CLOSE, METHOD_BUS_STREAM_CREDIT,
    METHOD_BUS_STREAM_FRAME, METHOD_BUS_STREAM_OPEN,
};

/// Largest JSON line that carries a frame in either direction, the limit that
/// JS adapters set for their input.
const FRAME_LINE_BYTES: usize = 16 * 1024 * 1024;
/// Room in that line for everything except the payload.
const FRAME_ENVELOPE_BYTES: usize = 4096;
/// Largest payload whose base64 text fits in one line.
pub const BUS_STREAM_RECORD_BYTES: usize = (FRAME_LINE_BYTES - FRAME_ENVELOPE_BYTES) / 4 * 3;
pub(crate) const OVERSIZED_RECORD: &str = "bus stream frame exceeds the stream's record limit";

/// Line length that admits every frame with at most `record_bytes` of payload.
pub(crate) fn frame_line_bytes(record_bytes: usize) -> usize {
    record_bytes.div_ceil(3) * 4 + FRAME_ENVELOPE_BYTES
}

/// Current monotonic clock timestamp in nanoseconds, matching `CLOCK_MONOTONIC`
/// used by Native ABI v3 deadlines on Unix.
#[must_use]
pub fn monotonic_ns() -> u64 {
    #[cfg(unix)]
    {
        let mut ts = std::mem::MaybeUninit::<libc::timespec>::uninit();
        // SAFETY: `ts` is a valid out-pointer to `libc::timespec`.
        assert_eq!(
            unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, ts.as_mut_ptr()) },
            0
        );
        // SAFETY: `clock_gettime` returned 0 and initialized `ts`.
        let ts = unsafe { ts.assume_init() };
        (ts.tv_sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(ts.tv_nsec as u64)
    }
    #[cfg(not(unix))]
    {
        static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
        let elapsed = EPOCH.get_or_init(std::time::Instant::now).elapsed();
        u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
    }
}

/// Convert the currently active [`crate::tool::deadline::RunDeadline`] into a
/// monotonic deadline timestamp in nanoseconds, or `0` if unbounded.
#[must_use]
pub fn current_deadline_mono_ns() -> u64 {
    let Some(run) = crate::tool::deadline::current() else {
        return 0;
    };
    let nanos = |d: Duration| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
    let elapsed = run.elapsed();
    monotonic_ns()
        .saturating_add(nanos(run.budget().saturating_sub(elapsed)))
        .saturating_sub(nanos(elapsed.saturating_sub(run.budget())))
        .max(1)
}

/// Active mount layer bound to a host -> JS call so `bus/invoke_next` can
/// delegate down the caller's real `ExclusiveStack` position without trusting
/// JS-supplied cursors.
#[derive(Clone)]
pub enum BusCallLayer {
    Mount {
        point: String,
        cursor: u32,
        exact: Option<BusSpecWire>,
    },
    Tool {
        nested: NestedToolPlane,
    },
}

/// Host-authoritative context bound to a single-call scoped `host_capability`
/// token for an inbound host -> JS request or stream.
#[derive(Clone)]
pub struct BusCallScope {
    pub session: Option<SessionId>,
    pub call_chain: CallChain,
    pub layer: Option<BusCallLayer>,
    pub deadline_mono_ns: u64,
    pub cancel: CancellationToken,
}

impl BusCallScope {
    /// Time left before `deadline_mono_ns`, or `None` when unbounded.
    #[must_use]
    pub fn remaining(&self) -> Option<Duration> {
        (self.deadline_mono_ns != 0)
            .then(|| Duration::from_nanos(self.deadline_mono_ns.saturating_sub(monotonic_ns())))
    }
}

pub(crate) type BusScopes = Arc<StdMutex<HashMap<String, BusCallScope>>>;

/// Lease revoking a scoped `host_capability` bus token on drop.
pub struct BusScopeLease {
    scopes: BusScopes,
    token: String,
    cancel_on_drop: bool,
}

impl BusScopeLease {
    pub(crate) fn new(scopes: BusScopes, token: String, cancel_on_drop: bool) -> Self {
        Self {
            scopes,
            token,
            cancel_on_drop,
        }
    }

    #[must_use]
    pub fn token(&self) -> &str {
        &self.token
    }
}

impl Drop for BusScopeLease {
    fn drop(&mut self) {
        if let Some(scope) = lock(&self.scopes).remove(&self.token)
            && self.cancel_on_drop
        {
            scope.cancel.cancel();
        }
    }
}

/// Task-local frame propagating bus call chain, `hya.api/*` stack layer,
/// session, and deadline across host adapters (`api/request`, `hook/*`) to JS
/// `ProcessBus` v2 children. Mirrors native `BusFrame`.
#[derive(Clone)]
pub struct ProcessBusFrame {
    pub call_chain: CallChain,
    pub api_layer: Option<(String, BusCallLayer)>,
    pub session: Option<SessionId>,
    pub deadline_mono_ns: u64,
}

tokio::task_local! {
    static PROCESS_BUS_FRAME: ProcessBusFrame;
}

impl ProcessBusFrame {
    pub fn scope<F: Future>(self, future: F) -> impl Future<Output = F::Output> {
        PROCESS_BUS_FRAME.scope(self, future)
    }

    #[must_use]
    pub fn current() -> Option<Self> {
        PROCESS_BUS_FRAME.try_with(Clone::clone).ok()
    }
}

/// One event delivered over a JS `ProcessBus` stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BusStreamEvent {
    /// Binary payload frame with the child's sequence number and flags.
    Data(BusStreamFrame),
    /// The child sends no more records. The other direction stays open.
    End,
    /// Stream closed by the child, by a protocol error or with the connection.
    Closed(BusStreamClosed),
}

/// Why a stream ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BusStreamClosed {
    /// Zero for a normal close, otherwise a JSON-RPC error code.
    pub code: i64,
    pub reason: Option<String>,
}

struct ByteCreditState {
    available: u64,
    initial: u64,
    closed: bool,
}

pub(crate) struct ByteCredit {
    state: StdMutex<ByteCreditState>,
    notify: Notify,
}

impl ByteCredit {
    fn new(initial: u64) -> Self {
        Self {
            state: StdMutex::new(ByteCreditState {
                available: initial,
                initial,
                closed: false,
            }),
            notify: Notify::new(),
        }
    }

    async fn acquire(&self, amount: u64, record_bytes: usize) -> Result<(), PluginError> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut st = lock(&self.state);
                if st.closed {
                    return Err(PluginError::Closed);
                }
                if amount == 0 {
                    return Ok(());
                }
                if amount > st.initial {
                    return Err(PluginError::OversizedLine(frame_line_bytes(record_bytes)));
                }
                if st.available >= amount {
                    st.available -= amount;
                    return Ok(());
                }
            }
            notified.await;
        }
    }

    fn grant(&self, amount: u64) {
        if amount == 0 {
            return;
        }
        {
            let mut st = lock(&self.state);
            if st.closed {
                return;
            }
            st.available = st.available.saturating_add(amount);
        }
        self.notify.notify_waiters();
    }

    fn close(&self) {
        {
            let mut st = lock(&self.state);
            st.closed = true;
        }
        self.notify.notify_waiters();
    }
}

struct SendDrainState {
    in_flight_sends: usize,
    send_ended: bool,
    aborted: bool,
}

pub(crate) struct SendDrain {
    state: StdMutex<SendDrainState>,
    notify: Notify,
}

impl SendDrain {
    fn new() -> Self {
        Self {
            state: StdMutex::new(SendDrainState {
                in_flight_sends: 0,
                send_ended: false,
                aborted: false,
            }),
            notify: Notify::new(),
        }
    }

    fn enter_send(&self, send_credits: &Semaphore) -> Result<SendDrainGuard<'_>, PluginError> {
        let mut st = lock(&self.state);
        if st.aborted || st.send_ended || send_credits.is_closed() {
            return Err(PluginError::Closed);
        }
        st.in_flight_sends = st.in_flight_sends.saturating_add(1);
        Ok(SendDrainGuard { drain: self })
    }

    async fn begin_end(&self, send_credits: &Semaphore) -> Result<(), PluginError> {
        let need_drain = {
            let mut st = lock(&self.state);
            if st.aborted || st.send_ended || send_credits.is_closed() {
                return Err(PluginError::Closed);
            }
            st.send_ended = true;
            st.in_flight_sends > 0
        };
        if need_drain {
            loop {
                let notified = self.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                {
                    let st = lock(&self.state);
                    if st.aborted {
                        return Err(PluginError::Closed);
                    }
                    if st.in_flight_sends == 0 {
                        break;
                    }
                }
                notified.await;
            }
        }
        Ok(())
    }

    fn is_aborted(&self) -> bool {
        lock(&self.state).aborted
    }

    fn abort(&self) {
        {
            let mut st = lock(&self.state);
            st.aborted = true;
        }
        self.notify.notify_waiters();
    }
}

struct SendDrainGuard<'a> {
    drain: &'a SendDrain,
}

impl Drop for SendDrainGuard<'_> {
    fn drop(&mut self) {
        let should_notify = {
            let mut st = lock(&self.drain.state);
            st.in_flight_sends = st.in_flight_sends.saturating_sub(1);
            st.in_flight_sends == 0
        };
        if should_notify {
            self.drain.notify.notify_waiters();
        }
    }
}

pub(crate) struct ActiveBusStream {
    tx: mpsc::Sender<BusStreamEvent>,
    send_credits: Arc<Semaphore>,
    send_byte_credits: Arc<OnceLock<Arc<ByteCredit>>>,
    send_drain: Arc<SendDrain>,
    in_flight_bytes: Arc<AtomicU64>,
    byte_window: Option<u64>,
    record_bytes: usize,
    /// The child has sent its end frame.
    ended: bool,
    /// Optional scoped token lease kept alive for the stream's full lifetime.
    _scope_lease: Option<BusScopeLease>,
}

/// Queue slots beyond the window, for the child's end and for `close`. Neither
/// uses credit, so neither may find the queue full.
const CONTROL_SLOTS: usize = 2;

impl ActiveBusStream {
    pub(crate) fn deliver_frame(
        &mut self,
        frame: BusStreamFrame,
        end: bool,
    ) -> Result<(), &'static str> {
        if self.ended {
            return Err("bus stream frame after its sender's end");
        }
        let reserved = if end {
            if !frame.payload.is_empty() {
                return Err("bus stream end frame carries a payload");
            }
            self.ended = true;
            0
        } else {
            if frame.payload.len() > self.record_bytes {
                return Err(OVERSIZED_RECORD);
            }
            if self.tx.capacity() <= CONTROL_SLOTS {
                return Err("bus stream receive window exceeded");
            }
            let len = frame.payload.len() as u64;
            if let Some(byte_window) = self.byte_window {
                let mut cur = self.in_flight_bytes.load(Ordering::Acquire);
                loop {
                    let next = cur.saturating_add(len);
                    if next > byte_window {
                        return Err("bus stream receive byte window exceeded");
                    }
                    match self.in_flight_bytes.compare_exchange_weak(
                        cur,
                        next,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => break,
                        Err(actual) => cur = actual,
                    }
                }
                len
            } else {
                0
            }
        };
        let event = if end {
            BusStreamEvent::End
        } else {
            BusStreamEvent::Data(frame)
        };
        self.tx.try_send(event).map_err(|_| {
            if reserved > 0 {
                self.in_flight_bytes.fetch_sub(reserved, Ordering::AcqRel);
            }
            "bus stream receiver is gone"
        })
    }

    pub(crate) fn grant_send_credits(&self, credits: u32, byte_credits: Option<u64>) {
        if credits > 0 {
            self.send_credits.add_permits(credits as usize);
        }
        if let Some(bytes) = byte_credits
            && bytes > 0
            && let Some(bc) = self.send_byte_credits.get()
        {
            bc.grant(bytes);
        }
    }

    pub(crate) fn close(self, code: i64, reason: Option<String>) {
        let closed = BusStreamClosed { code, reason };
        let _ = self.tx.try_send(BusStreamEvent::Closed(closed));
    }
}

impl Drop for ActiveBusStream {
    fn drop(&mut self) {
        // Release senders waiting for credit or draining before end when the
        // stream closes, fails, or the connection drops.
        self.send_drain.abort();
        self.send_credits.close();
        if let Some(bc) = self.send_byte_credits.get() {
            bc.close();
        }
    }
}

pub(crate) type BusStreams = Arc<StdMutex<Option<HashMap<String, ActiveBusStream>>>>;

/// End one stream after a frame that it cannot accept, and return the notice
/// for the child. A stream that has already ended needs none.
pub(crate) fn fail_stream(
    streams: &BusStreams,
    stream_id: &str,
    reason: &str,
) -> Option<JsonRpcNotification> {
    let stream = lock(streams).as_mut()?.remove(stream_id)?;
    stream.close(codes::INTERNAL_ERROR, Some(reason.to_owned()));
    Some(JsonRpcNotification::new(
        METHOD_BUS_STREAM_CLOSE,
        close_params(stream_id, codes::INTERNAL_ERROR, Some(reason)),
    ))
}

/// Bidirectional credit-windowed stream handle connected to a JS `ProcessBus` v2 child.
/// Dropping it closes the stream.
pub struct BusStreamHandle {
    sender: BusStreamSender,
    receiver: BusStreamReceiver,
}

/// The sending half. Closing it ends the stream in both directions.
pub struct BusStreamSender {
    stream_id: String,
    io: Arc<StdioTransport<PluginError>>,
    bus_streams: BusStreams,
    send_credits: Arc<Semaphore>,
    send_byte_credits: Arc<OnceLock<Arc<ByteCredit>>>,
    send_drain: Arc<SendDrain>,
    record_bytes: usize,
}

/// The receiving half. It still yields queued frames after a close.
pub struct BusStreamReceiver {
    stream_id: String,
    io: Arc<StdioTransport<PluginError>>,
    rx: mpsc::Receiver<BusStreamEvent>,
    in_flight_bytes: Arc<AtomicU64>,
    unacked_frames: u32,
    unacked_bytes: u64,
    frame_window: u32,
    byte_window: Option<u64>,
}

impl BusStreamHandle {
    pub(crate) fn new(
        stream_id: String,
        io: Arc<StdioTransport<PluginError>>,
        bus_streams: BusStreams,
        frame_window: u32,
        byte_window: Option<u64>,
        record_bytes: usize,
        scope_lease: Option<BusScopeLease>,
    ) -> (Self, ActiveBusStream) {
        let frame_window = frame_window.max(1);
        let (tx, rx) = mpsc::channel((frame_window as usize).saturating_add(CONTROL_SLOTS));
        let send_credits = Arc::new(Semaphore::new(0));
        let send_byte_credits = Arc::new(OnceLock::new());
        let send_drain = Arc::new(SendDrain::new());
        let in_flight_bytes = Arc::new(AtomicU64::new(0));
        let active = ActiveBusStream {
            tx,
            send_credits: Arc::clone(&send_credits),
            send_byte_credits: Arc::clone(&send_byte_credits),
            send_drain: Arc::clone(&send_drain),
            in_flight_bytes: Arc::clone(&in_flight_bytes),
            byte_window,
            record_bytes,
            ended: false,
            _scope_lease: scope_lease,
        };
        let handle = Self {
            sender: BusStreamSender {
                stream_id: stream_id.clone(),
                io: Arc::clone(&io),
                bus_streams,
                send_credits,
                send_byte_credits,
                send_drain,
                record_bytes,
            },
            receiver: BusStreamReceiver {
                stream_id,
                io,
                rx,
                in_flight_bytes,
                unacked_frames: 0,
                unacked_bytes: 0,
                frame_window,
                byte_window,
            },
        };
        (handle, active)
    }

    #[must_use]
    pub fn stream_id(&self) -> &str {
        &self.sender.stream_id
    }

    /// Use both directions at once, so that a full window in one of them
    /// cannot stall the other.
    #[must_use]
    pub fn split(self) -> (BusStreamSender, BusStreamReceiver) {
        (self.sender, self.receiver)
    }

    /// See [`BusStreamReceiver::recv`].
    pub async fn recv(&mut self) -> Option<BusStreamEvent> {
        self.receiver.recv().await
    }

    /// Admit the frames (and optional byte budget) the child granted on open.
    pub(crate) fn grant_initial_send_credit(&self, credit: u32, byte_credit: Option<u64>) {
        if let Some(bytes) = byte_credit {
            let _ = self
                .sender
                .send_byte_credits
                .set(Arc::new(ByteCredit::new(bytes)));
        }
        self.sender.send_credits.add_permits(credit as usize);
    }

    /// See [`BusStreamSender::send`].
    pub async fn send(&self, frame: &BusStreamFrame) -> Result<(), PluginError> {
        self.sender.send(frame).await
    }

    /// See [`BusStreamSender::end`].
    pub async fn end(&self, seq: u64) -> Result<(), PluginError> {
        self.sender.end(seq).await
    }

    /// See [`BusStreamSender::close`].
    pub fn close(self, code: i64, reason: Option<&str>) {
        self.sender.close(code, reason);
    }
}

impl BusStreamReceiver {
    /// Receive the next frame from the JS child, automatically replenishing
    /// the sliding frame and byte credit windows via `bus/stream_credit`.
    /// Cancelling it loses neither a frame nor credit.
    pub async fn recv(&mut self) -> Option<BusStreamEvent> {
        let frame_threshold = (self.frame_window / 2).max(1);
        let byte_threshold = self.byte_window.map(|w| (w / 4).max(1));
        let should_replenish = self.unacked_frames >= frame_threshold
            || (self.unacked_frames > 0 && byte_threshold.is_some_and(|t| self.unacked_bytes >= t))
            || (self.byte_window.is_some() && self.unacked_bytes > 0 && self.rx.is_empty());
        if should_replenish {
            let mut params = json!({
                "stream_id": self.stream_id,
                "credit": self.unacked_frames,
            });
            if self.byte_window.is_some() {
                params["byte_credit"] = self.unacked_bytes.into();
            }
            let grant = JsonRpcNotification::new(METHOD_BUS_STREAM_CREDIT, params);
            // Done as soon as it is queued. A write that waits for its
            // acknowledgement is dropped with the waiter.
            let _ = self.io.writer.reply(&grant).await;
            self.unacked_frames = 0;
            self.unacked_bytes = 0;
        }
        let ev = self.rx.recv().await?;
        if let BusStreamEvent::Data(frame) = &ev {
            let len = frame.payload.len() as u64;
            if self.byte_window.is_some() && len > 0 {
                self.in_flight_bytes.fetch_sub(len, Ordering::AcqRel);
            }
            self.unacked_frames = self.unacked_frames.saturating_add(1);
            self.unacked_bytes = self.unacked_bytes.saturating_add(len);
        }
        Some(ev)
    }
}

impl BusStreamSender {
    #[must_use]
    pub fn stream_id(&self) -> &str {
        &self.stream_id
    }

    /// Send one frame to the JS child, awaiting send frame and byte credit if
    /// its window is full. A frame over the stream's record limit is refused
    /// and never written.
    pub async fn send(&self, frame: &BusStreamFrame) -> Result<(), PluginError> {
        if frame.payload.len() > self.record_bytes {
            return Err(PluginError::OversizedLine(frame_line_bytes(
                self.record_bytes,
            )));
        }
        let guard = self.send_drain.enter_send(&self.send_credits)?;
        let permit = self
            .send_credits
            .acquire()
            .await
            .map_err(|_| PluginError::Closed)?;
        if let Some(bc) = self.send_byte_credits.get() {
            bc.acquire(frame.payload.len() as u64, self.record_bytes)
                .await?;
        }
        if self.send_drain.is_aborted() {
            return Err(PluginError::Closed);
        }
        permit.forget();
        let mut params = json!({
            "stream_id": self.stream_id,
            "seq": frame.seq,
            "payload_base64": encode_base64(&frame.payload),
        });
        if frame.flags != 0 {
            params["flags"] = frame.flags.into();
        }
        let res = self.io.notify(METHOD_BUS_STREAM_FRAME, params).await;
        drop(guard);
        res
    }

    /// Tell the JS child that no more frames follow. It may keep sending.
    /// `seq` follows that of the last frame. Waits for any earlier admitted
    /// `send()` calls to flush before writing the end frame; later sends fail.
    pub async fn end(&self, seq: u64) -> Result<(), PluginError> {
        self.send_drain.begin_end(&self.send_credits).await?;
        self.send_credits.close();
        if let Some(bc) = self.send_byte_credits.get() {
            bc.close();
        }
        if self.send_drain.is_aborted() {
            return Err(PluginError::Closed);
        }
        let params = json!({ "stream_id": self.stream_id, "seq": seq, "end": true });
        self.io.notify(METHOD_BUS_STREAM_FRAME, params).await
    }

    /// Close both directions, and tell the JS peer unless it closed first.
    /// Not async, because a caller dropped while it waits for the child's
    /// input pipe would lose the notification.
    pub fn close(&self, code: i64, reason: Option<&str>) {
        if !self.forget() {
            return;
        }
        let params = close_params(&self.stream_id, code, reason);
        if let Err(FrameError::ReplyQueueFull) =
            self.io.try_notify(METHOD_BUS_STREAM_CLOSE, params.clone())
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let io = Arc::clone(&self.io);
            runtime.spawn(async move {
                let _ = io.notify(METHOD_BUS_STREAM_CLOSE, params).await;
            });
        }
    }

    fn forget(&self) -> bool {
        self.send_drain.abort();
        self.send_credits.close();
        if let Some(bc) = self.send_byte_credits.get() {
            bc.close();
        }
        let mut streams = lock(&self.bus_streams);
        let Some(streams) = streams.as_mut() else {
            return false;
        };
        // Another stream may use the ID, before or after this one.
        let own = |s: &ActiveBusStream| Arc::ptr_eq(&s.send_credits, &self.send_credits);
        streams.get(&self.stream_id).is_some_and(own) && streams.remove(&self.stream_id).is_some()
    }
}

pub(crate) fn close_params(stream_id: &str, code: i64, reason: Option<&str>) -> Value {
    let mut params = json!({ "stream_id": stream_id, "code": code });
    if let Some(reason) = reason {
        params["reason"] = reason.into();
    }
    params
}

impl Drop for BusStreamSender {
    fn drop(&mut self) {
        self.close(0, Some("dropped"));
    }
}

/// Raw bytes travel as `payload_base64`. Any other `payload` is a JSON value,
/// which reaches the consumer in its JSON encoding. The flag tells whether the
/// frame ends the child's direction.
pub(crate) fn decode_frame(params: &Value) -> Result<(BusStreamFrame, bool), String> {
    let flags = params["flags"].as_u64().unwrap_or(0);
    let end = match &params["end"] {
        Value::Null => false,
        end => end.as_bool().ok_or("invalid bus stream end")?,
    };
    let frame = BusStreamFrame {
        seq: params["seq"].as_u64().unwrap_or(0),
        flags: u32::try_from(flags).map_err(|_| "invalid bus stream flags")?,
        payload: decode_payload(params)?,
    };
    Ok((frame, end))
}

fn decode_payload(params: &Value) -> Result<Vec<u8>, String> {
    if let Some(b64) = params.get("payload_base64").and_then(Value::as_str) {
        return decode_base64(b64);
    }
    match params.get("payload") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(value) => serde_json::to_vec(value).map_err(|e| e.to_string()),
    }
}

fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let raw: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !raw.len().is_multiple_of(4) {
        return Err("invalid base64 stream frame length".to_owned());
    }
    let val = |b: u8| -> Result<u8, String> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(format!("invalid base64 byte {b}")),
        }
    };
    let mut out = Vec::with_capacity((raw.len() / 4) * 3);
    for chunk in raw.as_chunks::<4>().0 {
        let v0 = u32::from(val(chunk[0])?);
        let v1 = u32::from(val(chunk[1])?);
        let pad2 = chunk[2] == b'=';
        let pad3 = chunk[3] == b'=';
        let v2 = if pad2 { 0 } else { u32::from(val(chunk[2])?) };
        let v3 = if pad3 { 0 } else { u32::from(val(chunk[3])?) };
        let triple = (v0 << 18) | (v1 << 12) | (v2 << 6) | v3;
        out.push(((triple >> 16) & 0xff) as u8);
        if !pad2 {
            out.push(((triple >> 8) & 0xff) as u8);
        }
        if !pad3 {
            out.push((triple & 0xff) as u8);
        }
    }
    Ok(out)
}

pub(crate) fn register_stream(
    streams: &BusStreams,
    stream_id: String,
    active: ActiveBusStream,
) -> Result<(), PluginError> {
    let mut guard = lock(streams);
    let Some(map) = guard.as_mut() else {
        return Err(PluginError::Closed);
    };
    if map.contains_key(&stream_id) {
        return Err(PluginError::Json(format!(
            "duplicate bus stream id {stream_id}"
        )));
    }
    map.insert(stream_id, active);
    Ok(())
}
