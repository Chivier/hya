//! Credit-windowed stdio JSON-RPC streaming and reverse bus RPC support for JS `ProcessBus` v2.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc};

use crate::plugin::child_io::{StdioTransport, codec::FrameError, lock};
use crate::plugin::protocol::{JsonRpcError, JsonRpcNotification, codes};
pub use crate::tool::host_runtime::BusStreamFrame;
use hya_plugin_wire::PluginError;
pub use hya_plugin_wire::messages::{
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

/// Reverse handler attached to a [`PluginClient`] for JS -> host `bus/*` requests.
#[async_trait]
pub trait BusReverseHandler: Send + Sync {
    async fn handle_bus(&self, method: &str, params: Value) -> Result<Value, JsonRpcError>;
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

pub(crate) struct ActiveBusStream {
    tx: mpsc::Sender<BusStreamEvent>,
    send_credits: Arc<Semaphore>,
    record_bytes: usize,
    /// The child has sent its end frame.
    ended: bool,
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
        let event = if end {
            if !frame.payload.is_empty() {
                return Err("bus stream end frame carries a payload");
            }
            self.ended = true;
            BusStreamEvent::End
        } else {
            if frame.payload.len() > self.record_bytes {
                return Err(OVERSIZED_RECORD);
            }
            if self.tx.capacity() <= CONTROL_SLOTS {
                return Err("bus stream receive window exceeded");
            }
            BusStreamEvent::Data(frame)
        };
        self.tx
            .try_send(event)
            .map_err(|_| "bus stream receiver is gone")
    }

    pub(crate) fn grant_send_credits(&self, credits: u32) {
        self.send_credits.add_permits(credits as usize);
    }

    pub(crate) fn close(self, code: i64, reason: Option<String>) {
        let closed = BusStreamClosed { code, reason };
        let _ = self.tx.try_send(BusStreamEvent::Closed(closed));
    }
}

impl Drop for ActiveBusStream {
    fn drop(&mut self) {
        // Release a sender waiting for credit that can no longer arrive.
        self.send_credits.close();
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
    record_bytes: usize,
}

/// The receiving half. It still yields queued frames after a close.
pub struct BusStreamReceiver {
    stream_id: String,
    io: Arc<StdioTransport<PluginError>>,
    rx: mpsc::Receiver<BusStreamEvent>,
    unacked: u32,
    window: u32,
}

impl BusStreamHandle {
    pub(crate) fn new(
        stream_id: String,
        io: Arc<StdioTransport<PluginError>>,
        bus_streams: BusStreams,
        window: u32,
        record_bytes: usize,
    ) -> (Self, ActiveBusStream) {
        let window = window.max(1);
        let (tx, rx) = mpsc::channel((window as usize).saturating_add(CONTROL_SLOTS));
        let send_credits = Arc::new(Semaphore::new(0));
        let active = ActiveBusStream {
            tx,
            send_credits: Arc::clone(&send_credits),
            record_bytes,
            ended: false,
        };
        let handle = Self {
            sender: BusStreamSender {
                stream_id: stream_id.clone(),
                io: Arc::clone(&io),
                bus_streams,
                send_credits,
                record_bytes,
            },
            receiver: BusStreamReceiver {
                stream_id,
                io,
                rx,
                unacked: 0,
                window,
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

    /// Admit the frames the child granted in its `bus/stream_open` reply.
    pub(crate) fn grant_initial_send_credit(&self, credit: u32) {
        self.sender.send_credits.add_permits(credit as usize);
    }

    /// See [`BusStreamSender::send`].
    pub async fn send(&self, frame: &BusStreamFrame) -> Result<(), PluginError> {
        self.sender.send(frame).await
    }

    /// See [`BusStreamSender::close`].
    pub fn close(self, code: i64, reason: Option<&str>) {
        self.sender.close(code, reason);
    }
}

impl BusStreamReceiver {
    /// Receive the next frame from the JS child, automatically replenishing
    /// the sliding credit window via `bus/stream_credit`.
    /// Cancelling it loses neither a frame nor credit.
    pub async fn recv(&mut self) -> Option<BusStreamEvent> {
        if self.unacked >= (self.window / 2).max(1) {
            let params = json!({ "stream_id": self.stream_id, "credit": self.unacked });
            let grant = JsonRpcNotification::new(METHOD_BUS_STREAM_CREDIT, params);
            // Done as soon as it is queued. A write that waits for its
            // acknowledgement is dropped with the waiter.
            let _ = self.io.writer.reply(&grant).await;
            self.unacked = 0;
        }
        let ev = self.rx.recv().await?;
        if let BusStreamEvent::Data(_) = &ev {
            self.unacked = self.unacked.saturating_add(1);
        }
        Some(ev)
    }
}

impl BusStreamSender {
    #[must_use]
    pub fn stream_id(&self) -> &str {
        &self.stream_id
    }

    /// Send one frame to the JS child, awaiting send credit if its window is full.
    /// A frame over the stream's record limit is refused and never written.
    pub async fn send(&self, frame: &BusStreamFrame) -> Result<(), PluginError> {
        if frame.payload.len() > self.record_bytes {
            return Err(PluginError::OversizedLine(frame_line_bytes(
                self.record_bytes,
            )));
        }
        let permit = self
            .send_credits
            .acquire()
            .await
            .map_err(|_| PluginError::Closed)?;
        permit.forget();
        let mut params = json!({
            "stream_id": self.stream_id,
            "seq": frame.seq,
            "payload_base64": encode_base64(&frame.payload),
        });
        if frame.flags != 0 {
            params["flags"] = frame.flags.into();
        }
        self.io.notify(METHOD_BUS_STREAM_FRAME, params).await
    }

    /// Tell the JS child that no more frames follow. It may keep sending.
    /// `seq` follows that of the last frame. Later sends fail.
    pub async fn end(&self, seq: u64) -> Result<(), PluginError> {
        if self.send_credits.is_closed() {
            return Err(PluginError::Closed);
        }
        self.send_credits.close();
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
        self.send_credits.close();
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
