//! Credit-windowed stdio JSON-RPC streaming and reverse bus RPC support for JS `ProcessBus` v2.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc};

use crate::plugin::child_io::{StdioTransport, lock};
use crate::plugin::protocol::JsonRpcError;
use hya_plugin_wire::PluginError;
pub use hya_plugin_wire::messages::{
    DEFAULT_BUS_STREAM_CREDIT_WINDOW as BUS_STREAM_CREDIT_WINDOW, METHOD_BUS_DISCOVER,
    METHOD_BUS_INVOKE, METHOD_BUS_INVOKE_NEXT, METHOD_BUS_STREAM_CLOSE, METHOD_BUS_STREAM_CREDIT,
    METHOD_BUS_STREAM_FRAME, METHOD_BUS_STREAM_OPEN,
};

/// Reverse handler attached to a [`PluginClient`] for JS -> host `bus/*` requests.
#[async_trait]
pub trait BusReverseHandler: Send + Sync {
    async fn handle_bus(&self, method: &str, params: Value) -> Result<Value, JsonRpcError>;
}

/// One frame delivered over a JS `ProcessBus` stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BusStreamEvent {
    /// Binary payload frame.
    Data(Vec<u8>),
    /// Stream closed normally or with an error message.
    Closed(Option<String>),
}

pub(crate) struct ActiveBusStream {
    tx: mpsc::Sender<BusStreamEvent>,
    send_credits: Arc<Semaphore>,
}

impl ActiveBusStream {
    pub(crate) fn deliver_frame(&self, payload: Vec<u8>) -> Result<(), &'static str> {
        self.tx
            .try_send(BusStreamEvent::Data(payload))
            .map_err(|_| "bus stream receive window exceeded")
    }

    pub(crate) fn grant_send_credits(&self, credits: u32) {
        self.send_credits.add_permits(credits as usize);
    }

    pub(crate) fn close(self, reason: Option<String>) {
        // Release a sender waiting for credit that can no longer arrive.
        self.send_credits.close();
        let _ = self.tx.try_send(BusStreamEvent::Closed(reason));
    }
}

pub(crate) type BusStreams = Arc<StdMutex<Option<HashMap<String, ActiveBusStream>>>>;

/// Bidirectional credit-windowed stream handle connected to a JS `ProcessBus` v2 child.
pub struct BusStreamHandle {
    stream_id: String,
    io: Arc<StdioTransport<PluginError>>,
    bus_streams: BusStreams,
    rx: mpsc::Receiver<BusStreamEvent>,
    send_credits: Arc<Semaphore>,
    unacked_recv: u32,
    window: u32,
    sent: u64,
    closed: bool,
}

impl BusStreamHandle {
    pub(crate) fn new(
        stream_id: String,
        io: Arc<StdioTransport<PluginError>>,
        bus_streams: BusStreams,
        window: u32,
    ) -> (Self, ActiveBusStream) {
        let window = window.max(1);
        let (tx, rx) = mpsc::channel((window as usize).saturating_add(1));
        let send_credits = Arc::new(Semaphore::new(0));
        let active = ActiveBusStream {
            tx,
            send_credits: Arc::clone(&send_credits),
        };
        let handle = Self {
            stream_id,
            io,
            bus_streams,
            rx,
            send_credits,
            unacked_recv: 0,
            window,
            sent: 0,
            closed: false,
        };
        (handle, active)
    }

    #[must_use]
    pub fn stream_id(&self) -> &str {
        &self.stream_id
    }

    /// Receive the next frame from the JS child, automatically replenishing
    /// the 64-frame sliding credit window via `bus/stream_credit`.
    pub async fn recv(&mut self) -> Option<BusStreamEvent> {
        let ev = self.rx.recv().await?;
        match &ev {
            BusStreamEvent::Data(_) => {
                self.unacked_recv = self.unacked_recv.saturating_add(1);
                let threshold = (self.window / 2).max(1);
                if self.unacked_recv >= threshold {
                    let grant = std::mem::take(&mut self.unacked_recv);
                    let _ = self
                        .io
                        .notify(
                            METHOD_BUS_STREAM_CREDIT,
                            json!({
                                "stream_id": self.stream_id,
                                "credit": grant,
                            }),
                        )
                        .await;
                }
            }
            BusStreamEvent::Closed(_) => {
                self.closed = true;
            }
        }
        Some(ev)
    }

    /// Admit the frames the child granted in its `bus/stream_open` reply.
    pub(crate) fn grant_initial_send_credit(&self, credit: u32) {
        self.send_credits.add_permits(credit as usize);
    }

    /// Send one frame to the JS child, awaiting send credit if its window is full.
    pub async fn send(&mut self, payload: &[u8]) -> Result<(), PluginError> {
        if self.closed {
            return Err(PluginError::Closed);
        }
        let permit = self
            .send_credits
            .acquire()
            .await
            .map_err(|_| PluginError::Closed)?;
        permit.forget();
        self.sent += 1;
        let encoded = encode_base64(payload);
        self.io
            .notify(
                METHOD_BUS_STREAM_FRAME,
                json!({
                    "stream_id": self.stream_id,
                    "seq": self.sent,
                    "payload_base64": encoded,
                }),
            )
            .await
    }

    /// Gracefully close the stream and notify the JS peer.
    pub async fn close(mut self, reason: Option<&str>) -> Result<(), PluginError> {
        self.closed = true;
        let _ = lock(&self.bus_streams)
            .as_mut()
            .and_then(|m| m.remove(&self.stream_id));
        self.io
            .notify(
                METHOD_BUS_STREAM_CLOSE,
                json!({
                    "stream_id": self.stream_id,
                    "reason": reason,
                }),
            )
            .await
    }
}

impl Drop for BusStreamHandle {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        let removed = lock(&self.bus_streams)
            .as_mut()
            .and_then(|m| m.remove(&self.stream_id))
            .is_some();
        if removed && !self.io.is_closed() {
            let io = Arc::clone(&self.io);
            let stream_id = self.stream_id.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = io
                        .notify(
                            METHOD_BUS_STREAM_CLOSE,
                            json!({ "stream_id": stream_id, "reason": "dropped" }),
                        )
                        .await;
                });
            }
        }
    }
}

/// Raw bytes travel as `payload_base64`. Any other `payload` is a JSON value,
/// which reaches the consumer in its JSON encoding.
pub(crate) fn decode_frame_payload(params: &Value) -> Result<Vec<u8>, String> {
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
