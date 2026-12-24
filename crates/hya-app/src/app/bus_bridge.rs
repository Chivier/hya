//! Join the two sides of an accepted bus stream. Each side is a pair of native
//! conduits or a `ProcessBus` v2 stdio stream.
//!
//! The directions run independently, and every buffer between them is bounded,
//! so a peer that stops reading only stalls its own sender. A bundle closes one
//! direction at a time, and the records it had already sent still arrive while
//! the stream lasts. A child does the same with an `end` frame.
//!
//! The stream ends with the caller's call. If the caller had closed its sending
//! direction by then, the records in it get up to [`DRAIN`] to reach the
//! provider, which may still reply although nobody reads it. That time does not
//! keep the session busy. Everything else is discarded, and so are all records
//! when either generation retires or the session's work is cancelled.
use std::collections::VecDeque;
use std::time::Duration;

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

/// How long records may take to reach the provider after the caller's call has
/// ended.
const DRAIN: Duration = Duration::from_secs(2);

/// Resolves with the reason to tear the stream down: at once when it is
/// `revoked`, or when `call` ends and `drains` finds nothing to wait for.
async fn ended(
    call: CancellationToken,
    revoked: impl Future<Output = &'static str>,
    drains: impl FnOnce() -> bool,
) -> &'static str {
    let grace = async {
        call.cancelled().await;
        if drains() {
            tokio::time::sleep(DRAIN).await;
        }
    };
    tokio::select! {
        biased;
        reason = revoked => reason,
        () = grace => "the caller's call ended",
    }
}

/// Carry records both ways until both directions have closed, the caller's
/// `call` has ended or `revoked` resolves with a reason. Every conduit is
/// closed on return.
pub(crate) async fn run(
    stream_id: u64,
    caller: NativeSide,
    provider: Provider,
    call: CancellationToken,
    revoked: impl Future<Output = &'static str>,
) {
    let ended = ended(call, revoked, || {
        let finished = caller.from_bundle.is_finished();
        if finished {
            // Nobody reads the replies any more.
            caller.to_bundle.close();
        }
        finished
    });
    match provider {
        Provider::Native { side, .. } => {
            tokio::select! {
                biased;
                _ = ended => {}
                _ = async {
                    tokio::join!(
                        forward(&caller.from_bundle, &side.to_bundle),
                        forward_replies(&side, &caller),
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

/// The provider's direction. A caller may stop reading once it has sent its
/// last record. The provider's sending then stays open until it has read them
/// all, because a failed reply could make it stop reading.
async fn forward_replies(provider: &NativeSide, caller: &NativeSide) {
    let replies = &provider.from_bundle;
    let end = replies.forward_to(&caller.to_bundle).await;
    if end == ConduitEnd::Target && caller.from_bundle.is_finished() {
        let discard = async {
            while replies.wait_readable(0).await.is_ok() && replies.drain_batch(0, 64).is_ok() {
                tokio::task::yield_now().await;
            }
        };
        tokio::select! {
            () = provider.to_bundle.wait_closed() => {}
            () = discard => {}
        }
    }
    finish(end, replies, &caller.to_bundle).await;
}

/// One direction between native peers. The reader still gets the records
/// already in its queue after the writer closes.
async fn forward(from: &Conduit, to: &Conduit) {
    finish(from.forward_to(to).await, from, to).await;
}

async fn finish(end: ConduitEnd, from: &Conduit, to: &Conduit) {
    match end {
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
/// The child then hears that its input ends.
/// A frame has no session, kind or conflation key. The first and last are lost,
/// but the child would misread a record of another kind.
async fn send_frames(caller: &NativeSide, sender: &BusStreamSender) {
    let mut last = 0;
    let finished = loop {
        let Ok(item) = next(&caller.from_bundle).await else {
            // Otherwise the host closed it, perhaps before the last record.
            break caller.from_bundle.is_finished();
        };
        let header = item.header;
        // Sessions take turns, so the last record may not have the highest one.
        last = last.max(header.seq);
        let sent = if header.kind == CONDUIT_RECORD_DATA {
            let frame = BusStreamFrame {
                seq: header.seq,
                flags: header.flags,
                payload: item.payload.map(Slab::into_bytes).unwrap_or_default(),
            };
            match sender.send(&frame).await {
                // `receive_frames` reports why the child ended the stream.
                Err(PluginError::Closed) => break false,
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
            break false;
        }
    };
    if finished {
        // Fails only if the stream or its connection has ended.
        let _ = sender.end(last.saturating_add(1)).await;
    }
    caller.from_bundle.close();
}

/// Ends when the child closes, on a failure, or when both directions have
/// ended. `sent` tells that the caller sends no more.
async fn receive_frames(
    stream_id: u64,
    caller: &NativeSide,
    sender: &BusStreamSender,
    receiver: &mut BusStreamReceiver,
    sent: &CancellationToken,
) {
    let mut reading = true;
    let mut ended = false;
    loop {
        let event = tokio::select! {
            biased;
            () = caller.to_bundle.wait_closed(), if reading => {
                reading = false;
                continue;
            }
            // The caller still sends, but it has read the child's last record.
            () = caller.to_bundle.wait_drained(), if reading && ended => {
                caller.to_bundle.close();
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
            Some(BusStreamEvent::End) => ended = true,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::{pending, ready};
    use tokio::time::Instant;

    #[tokio::test(start_paused = true)]
    async fn only_an_ended_call_leaves_time_to_drain() {
        let call = CancellationToken::new();
        call.cancel();
        let start = Instant::now();
        let reason = ended(call.clone(), pending(), || false).await;
        assert_eq!(
            (reason, start.elapsed()),
            ("the caller's call ended", Duration::ZERO)
        );
        // A retired generation is let go at once, before or during the drain.
        let reason = ended(call.clone(), ready("retired"), || true).await;
        assert_eq!((reason, start.elapsed()), ("retired", Duration::ZERO));
        let retired = async {
            tokio::time::sleep(DRAIN / 4).await;
            "retired"
        };
        let reason = ended(call.clone(), retired, || true).await;
        assert_eq!((reason, start.elapsed()), ("retired", DRAIN / 4));

        let start = Instant::now();
        let reason = ended(call, pending(), || true).await;
        assert_eq!(
            (reason, start.elapsed()),
            ("the caller's call ended", DRAIN)
        );
    }
}
