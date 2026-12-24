//! Join the two sides of an accepted bus stream. Each side is a pair of native
//! conduits or a `ProcessBus` v2 stdio stream.
//!
//! The directions run independently, and every buffer between them is bounded,
//! so a peer that stops reading only stalls its own sender. A bundle closes one
//! direction at a time, and the records it had already sent still arrive.
//!
//! `ProcessBus` v2 can only close a whole stream. A child therefore hears of the
//! end once its caller has closed both directions, and one that waits for the
//! end of its input holds the stream until then or until the call ends.
use std::collections::VecDeque;

use crate::plugin::{
    BusStreamEvent, BusStreamFrame, BusStreamHandle, BusStreamReceiver, BusStreamSender,
    PluginError,
};
use crate::tool_loader::{Conduit, ConduitEnd, ConduitItem, Slab};
use hya_native_v3_wire::ffi::{
    CONDUIT_RECORD_DATA, ConduitRecordHeader, MEDIA_OPAQUE, STATUS_CLOSED, STATUS_OK, StatusCode,
};
use tokio_util::sync::CancellationToken;

/// Host ends of one bundle's conduits.
pub(crate) struct NativeSide {
    /// Records for the bundle.
    pub(crate) to_bundle: Conduit,
    /// Records from the bundle.
    pub(crate) from_bundle: Conduit,
}

/// The side of a provider that accepted the stream.
pub(crate) enum Provider {
    Native {
        side: NativeSide,
        retired: CancellationToken,
    },
    Process(BusStreamHandle),
}

impl Provider {
    /// Resolves when the provider's generation retires. A process ends its
    /// stream itself, because its connection closes.
    pub(crate) fn retired(&self) -> CancellationToken {
        match self {
            Self::Native { retired, .. } => retired.clone(),
            Self::Process(_) => CancellationToken::new(),
        }
    }
}

/// Carry records both ways until both directions have closed or `ended`
/// resolves with a reason. Every conduit is closed on return.
pub(crate) async fn run(
    stream_id: u64,
    caller: NativeSide,
    provider: Provider,
    ended: impl Future<Output = &'static str>,
) {
    match provider {
        Provider::Native { side, .. } => {
            tokio::select! {
                biased;
                _ = ended => {}
                _ = async {
                    tokio::join!(
                        forward(&caller.from_bundle, &side.to_bundle),
                        forward(&side.from_bundle, &caller.to_bundle),
                    )
                } => {}
            }
        }
        Provider::Process(stream) => {
            let (sender, mut receiver) = stream.split();
            let sent = CancellationToken::new();
            let reason = tokio::select! {
                biased;
                reason = ended => Some(reason),
                _ = async {
                    tokio::join!(
                        async {
                            send_frames(&caller, &sender).await;
                            sent.cancel();
                        },
                        receive_frames(stream_id, &caller, &sender, &mut receiver, &sent),
                    )
                } => None,
            };
            sender.close(0, reason);
        }
    }
}

/// One direction between native peers. The reader still gets the records
/// already in its queue after the writer closes.
async fn forward(from: &Conduit, to: &Conduit) {
    match from.forward_to(to).await {
        ConduitEnd::Source => {
            to.wait_drained().await;
            to.close();
        }
        ConduitEnd::Target => {
            from.close();
        }
    }
}

async fn next(conduit: &Conduit) -> Result<ConduitItem, StatusCode> {
    loop {
        conduit.wait_readable(0).await?;
        if let Some(item) = conduit.drain_batch(0, 1)?.pop() {
            return Ok(item);
        }
    }
}

/// Ends when the caller has closed and its records are sent, or on a failure.
/// A frame has no session, kind or conflation key. The first and last are lost,
/// but the child would misread a record of another kind.
async fn send_frames(caller: &NativeSide, sender: &BusStreamSender) {
    while let Ok(item) = next(&caller.from_bundle).await {
        let header = item.header;
        let sent = if header.kind == CONDUIT_RECORD_DATA {
            let frame = BusStreamFrame {
                seq: header.seq,
                flags: header.flags,
                payload: item.payload.map(Slab::into_bytes).unwrap_or_default(),
            };
            match sender.send(&frame).await {
                // `receive_frames` reports why the child ended the stream.
                Err(PluginError::Closed) => break,
                sent => sent.map_err(|e| e.to_string()),
            }
        } else {
            Err(format!(
                "a process stream cannot carry record kind {}",
                header.kind
            ))
        };
        if let Err(reason) = sent {
            fail(sender, &reason);
            break;
        }
    }
    caller.from_bundle.close();
}

/// Ends when the child closes, on a failure, or when the caller has closed both
/// directions. `sent` tells that it sends no more.
async fn receive_frames(
    stream_id: u64,
    caller: &NativeSide,
    sender: &BusStreamSender,
    receiver: &mut BusStreamReceiver,
    sent: &CancellationToken,
) {
    let mut reading = true;
    loop {
        let event = tokio::select! {
            biased;
            () = caller.to_bundle.wait_closed(), if reading => {
                reading = false;
                continue;
            }
            () = sent.cancelled(), if !reading => break,
            event = receiver.recv() => event,
        };
        match event {
            // Taking the frame grants credit, so the child does not stall on
            // its output while the caller still sends.
            Some(BusStreamEvent::Data(_)) if !reading => {}
            Some(BusStreamEvent::Data(frame)) => {
                match deliver(stream_id, &caller.to_bundle, frame).await {
                    Ok(()) => {}
                    Err(STATUS_CLOSED) => reading = false,
                    Err(_) => {
                        fail(sender, "frame exceeds the stream's record limit");
                        break;
                    }
                }
            }
            Some(BusStreamEvent::Closed(end)) => {
                // Conduits carry no close reason, so the log is its only place.
                if end.code == 0 {
                    tracing::debug!(stream_id, reason = ?end.reason, "process closed bus stream");
                } else {
                    tracing::warn!(
                        stream_id,
                        code = end.code,
                        reason = ?end.reason,
                        "process failed bus stream"
                    );
                }
                break;
            }
            None => break,
        }
    }
    // The child accepts nothing any more, but its last frames may be unread.
    caller.from_bundle.close();
    caller.to_bundle.wait_drained().await;
    caller.to_bundle.close();
}

fn fail(sender: &BusStreamSender, reason: &str) {
    tracing::warn!(stream_id = sender.stream_id(), reason, "bus stream failed");
    let code = crate::plugin::protocol::codes::INTERNAL_ERROR;
    sender.close(code, Some(reason));
}

/// A frame names no session, so it goes to the one the caller reads.
async fn deliver(
    stream_id: u64,
    conduit: &Conduit,
    frame: BusStreamFrame,
) -> Result<(), StatusCode> {
    let payload = (!frame.payload.is_empty())
        .then(|| Slab::new(MEDIA_OPAQUE, frame.payload.into_boxed_slice()));
    let item = ConduitItem {
        header: ConduitRecordHeader {
            header_size: size_of::<ConduitRecordHeader>() as u32,
            kind: CONDUIT_RECORD_DATA,
            flags: frame.flags,
            session_id: conduit.wait_reader().await?.max(1),
            stream_id,
            conflation_key: 0,
            seq: frame.seq,
            slab_id: 0,
            slab_offset: 0,
            payload_len: 0,
        },
        payload,
    };
    conduit.wait_writable(&item).await?;
    match conduit.push_batch(&mut VecDeque::from([item])).0 {
        STATUS_OK => Ok(()),
        code => Err(code),
    }
}
