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
#[cfg(all(unix, feature = "native-v3"))]
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::plugin::{BusStreamEvent, BusStreamHandle, BusStreamReceiver, BusStreamSender};
#[cfg(all(unix, feature = "native-v3"))]
use crate::plugin::{BusStreamFrame, PluginError};
#[cfg(all(unix, feature = "native-v3"))]
use crate::tool_loader::{Conduit, ConduitEnd, ConduitItem, Slab};
#[cfg(all(unix, feature = "native-v3"))]
use hya_native_v3_wire::ffi::{
    CONDUIT_RECORD_DATA, ConduitRecordHeader, MEDIA_OPAQUE, STATUS_CLOSED, STATUS_OK, StatusCode,
};
use tokio_util::sync::CancellationToken;

/// Host ends of one bundle's conduits.
#[cfg(all(unix, feature = "native-v3"))]
pub(crate) struct NativeSide {
    /// Records for the bundle.
    pub(crate) to_bundle: Conduit,
    /// Records from the bundle.
    pub(crate) from_bundle: Conduit,
}

/// The side of a provider that accepted the stream.
pub(crate) enum Provider {
    #[cfg(all(unix, feature = "native-v3"))]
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
            #[cfg(all(unix, feature = "native-v3"))]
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

/// Carry records both ways for a native caller until both directions have
/// closed, the caller's `call` has ended or `revoked` resolves with a reason.
/// Every conduit is closed on return.
#[cfg(all(unix, feature = "native-v3"))]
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
                        forward_replies(&side.from_bundle, &caller),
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

/// Carry records both ways for a JS `ProcessBus` v2 caller (`Process <-> Process`
/// and `Process <-> Native`).
pub(crate) async fn run_process_caller(
    stream_id: u64,
    caller: BusStreamHandle,
    provider: Provider,
    call: CancellationToken,
    revoked: impl Future<Output = &'static str>,
) {
    let caller_sent_end = Arc::new(AtomicBool::new(false));
    let ended = ended(call, revoked, || caller_sent_end.load(Ordering::Acquire));
    let (caller_tx, mut caller_rx) = caller.split();
    match provider {
        Provider::Process(prov) => {
            let (prov_tx, mut prov_rx) = prov.split();
            let reason = tokio::select! {
                biased;
                reason = ended => Some(reason),
                _ = async {
                    let (_c_rx, _p_rx) = tokio::join!(
                        forward_process_direction(&mut caller_rx, &prov_tx, Some(&caller_sent_end)),
                        forward_process_direction(&mut prov_rx, &caller_tx, None),
                    );
                } => None,
            };
            if let Some(reason) = reason {
                caller_tx.close(0, Some(reason));
                prov_tx.close(0, Some(reason));
            }
        }
        #[cfg(all(unix, feature = "native-v3"))]
        Provider::Native { side, .. } => {
            let reason = tokio::select! {
                biased;
                reason = ended => Some(reason),
                _ = async {
                    tokio::join!(
                        forward_process_to_native(
                            stream_id,
                            &mut caller_rx,
                            &side,
                            &caller_sent_end,
                        ),
                        forward_native_to_process(&side, &caller_tx, &caller_sent_end),
                    )
                } => None,
            };
            side.to_bundle.close();
            side.from_bundle.close();
            if let Some(reason) = reason {
                caller_tx.close(0, Some(reason));
            }
        }
    }
    let _ = stream_id;
}

async fn forward_process_direction(
    rx: &mut BusStreamReceiver,
    tx: &BusStreamSender,
    mark_end: Option<&AtomicBool>,
) {
    let mut last_seq = 0u64;
    while let Some(ev) = rx.recv().await {
        match ev {
            BusStreamEvent::Data(frame) => {
                last_seq = last_seq.max(frame.seq);
                if tx.send(&frame).await.is_err() {
                    break;
                }
            }
            BusStreamEvent::End => {
                if let Some(flag) = mark_end {
                    flag.store(true, Ordering::Release);
                }
                let _ = tx.end(last_seq.saturating_add(1)).await;
                break;
            }
            BusStreamEvent::Closed(end) => {
                tx.close(end.code, end.reason.as_deref());
                break;
            }
        }
    }
}

#[cfg(all(unix, feature = "native-v3"))]
async fn forward_process_to_native(
    stream_id: u64,
    caller_rx: &mut BusStreamReceiver,
    provider: &NativeSide,
    caller_sent_end: &AtomicBool,
) {
    while let Some(ev) = caller_rx.recv().await {
        match ev {
            BusStreamEvent::Data(frame) => {
                if deliver(stream_id, &provider.to_bundle, frame)
                    .await
                    .is_err()
                {
                    break;
                }
            }
            BusStreamEvent::End => {
                caller_sent_end.store(true, Ordering::Release);
                provider.to_bundle.wait_drained().await;
                provider.to_bundle.close();
                break;
            }
            BusStreamEvent::Closed(_) => {
                provider.to_bundle.close();
                provider.from_bundle.close();
                break;
            }
        }
    }
}

#[cfg(all(unix, feature = "native-v3"))]
async fn forward_native_to_process(
    provider: &NativeSide,
    caller_tx: &BusStreamSender,
    caller_sent_end: &AtomicBool,
) {
    let mut last = 0u64;
    let mut caller_closed = false;
    let finished = loop {
        let Ok(item) = next(&provider.from_bundle).await else {
            break provider.from_bundle.is_finished();
        };
        let header = item.header;
        last = last.max(header.seq);
        if header.kind != CONDUIT_RECORD_DATA {
            fail(
                caller_tx,
                &format!("a process stream cannot carry record kind {}", header.kind),
            );
            break false;
        }
        let frame = BusStreamFrame {
            seq: header.seq,
            flags: header.flags,
            payload: item.payload.map(Slab::into_bytes).unwrap_or_default(),
        };
        match caller_tx.send(&frame).await {
            Ok(()) => {}
            Err(PluginError::Closed) => {
                caller_closed = true;
                break false;
            }
            Err(err) => {
                fail(caller_tx, &err.to_string());
                break false;
            }
        }
    };
    if finished {
        let _ = caller_tx.end(last.saturating_add(1)).await;
    } else if caller_closed && caller_sent_end.load(Ordering::Acquire) {
        let replies = &provider.from_bundle;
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
    provider.from_bundle.close();
}

/// The provider's direction. A caller may stop reading once it has sent its
/// last record (or return from its call, entering the drain window). Replies
/// are then discarded—even after the provider's input conduit closes on
/// EOF—until the provider closes its sending direction or the stream lifetime
/// ends.
#[cfg(all(unix, feature = "native-v3"))]
async fn forward_replies(replies: &Conduit, caller: &NativeSide) {
    let end = replies.forward_to(&caller.to_bundle).await;
    if end == ConduitEnd::Target && caller.from_bundle.is_finished() {
        while replies.wait_readable(0).await.is_ok() && replies.drain_batch(0, 64).is_ok() {
            tokio::task::yield_now().await;
        }
    }
    finish(end, replies, &caller.to_bundle).await;
}

/// One direction between native peers. The reader still gets the records
/// already in its queue after the writer closes.
#[cfg(all(unix, feature = "native-v3"))]
async fn forward(from: &Conduit, to: &Conduit) {
    finish(from.forward_to(to).await, from, to).await;
}

#[cfg(all(unix, feature = "native-v3"))]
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

#[cfg(all(unix, feature = "native-v3"))]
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
#[cfg(all(unix, feature = "native-v3"))]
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
#[cfg(all(unix, feature = "native-v3"))]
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

#[cfg(all(unix, feature = "native-v3"))]
fn fail(sender: &BusStreamSender, reason: &str) {
    tracing::warn!(stream_id = sender.stream_id(), reason, "bus stream failed");
    let code = crate::plugin::protocol::codes::INTERNAL_ERROR;
    sender.close(code, Some(reason));
}

/// A frame names no session, so it goes to the one the caller reads.
#[cfg(all(unix, feature = "native-v3"))]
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

#[cfg(all(test, unix, feature = "native-v3"))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::tool_loader::{Conduits, Slabs, conduit_raw};
    use hya_native_v3_wire::ffi::{
        BUNDLE_TO_HOST, BundleTable, Bytes, ConduitCloseResult, ConduitConfig, ConduitHandle,
        ConduitPushBatchResult, ConduitRead, DELIVERY_LOSSLESS_ORDERED, HOST_TO_BUNDLE,
        STATUS_TRY_AGAIN,
    };
    use std::ffi::c_void;
    use std::future::{pending, ready};
    use std::sync::Arc;
    use tokio::time::Instant;

    unsafe extern "C" fn noop_notify(_ctx: *mut c_void, _id: ConduitHandle, _edge: u32) {}

    fn test_conduit_config(direction: u32, window: usize) -> ConduitConfig {
        let rec_bytes = size_of::<ConduitRecordHeader>() as u64;
        ConduitConfig {
            struct_size: size_of::<ConduitConfig>() as u32,
            direction,
            delivery_class: DELIVERY_LOSSLESS_ORDERED,
            record_kind: CONDUIT_RECORD_DATA,
            session_byte_cap: window as u64 * rec_bytes,
            global_byte_cap: 2 * window as u64 * rec_bytes,
            session_record_cap: window,
            global_record_cap: 2 * window,
        }
    }

    fn make_side(
        conduits: &Arc<Conduits>,
        window: usize,
    ) -> (ConduitHandle, ConduitHandle, NativeSide) {
        let rt = tokio::runtime::Handle::current();
        let (recv_id, to_bundle) = conduits
            .open_host(test_conduit_config(HOST_TO_BUNDLE, window), &rt)
            .unwrap();
        let (send_id, from_bundle) = conduits
            .open_host(test_conduit_config(BUNDLE_TO_HOST, window), &rt)
            .unwrap();
        (
            send_id,
            recv_id,
            NativeSide {
                to_bundle,
                from_bundle,
            },
        )
    }

    fn make_conduits() -> Arc<Conduits> {
        let conduits = Arc::new(Conduits::default());
        let table = BundleTable {
            abi_major: 3,
            struct_size: size_of::<BundleTable>() as u32,
            ctx: std::ptr::null_mut(),
            bootstrap_encoding: 0,
            call: None,
            cancel: None,
            conduit_notify: Some(noop_notify),
            grant: None,
            release_handles: None,
            finish: None,
            invoke: None,
            cancel_call: None,
            binary_driver: None,
            json_driver: None,
        };
        conduits.activate(table, &tokio::runtime::Handle::current());
        conduits
    }

    fn header(seq: u64) -> ConduitRecordHeader {
        ConduitRecordHeader {
            header_size: size_of::<ConduitRecordHeader>() as u32,
            kind: CONDUIT_RECORD_DATA,
            flags: 0,
            session_id: 1,
            stream_id: 1,
            conflation_key: 0,
            seq,
            slab_id: 0,
            slab_offset: 0,
            payload_len: 0,
        }
    }

    fn bundle_push(conduits: &Conduits, slabs: &Slabs, id: ConduitHandle, seq: u64) -> StatusCode {
        let h = header(seq);
        let mut out = ConduitPushBatchResult::default();
        // SAFETY: `h` and `out` are valid stack values matching the single-record stride.
        unsafe {
            conduit_raw::push_batch(
                conduits,
                slabs,
                id,
                std::ptr::from_ref(&h).cast(),
                1,
                size_of::<ConduitRecordHeader>(),
                &mut out,
            )
        }
    }

    async fn bundle_push_eventually(
        conduits: &Conduits,
        slabs: &Slabs,
        id: ConduitHandle,
        seq: u64,
    ) -> StatusCode {
        for _ in 0..64 {
            let status = bundle_push(conduits, slabs, id, seq);
            if status != STATUS_TRY_AGAIN {
                return status;
            }
            tokio::task::yield_now().await;
        }
        STATUS_TRY_AGAIN
    }

    fn bundle_drain(
        conduits: &Conduits,
        slabs: &Slabs,
        id: ConduitHandle,
    ) -> Result<usize, StatusCode> {
        let empty = ConduitRead {
            header: header(0),
            payload: Bytes {
                ptr: std::ptr::null(),
                len: 0,
            },
        };
        let mut reads = [empty; 8];
        let mut len = 0;
        // SAFETY: `reads` and `len` are valid writable buffers of capacity 8.
        let status = unsafe {
            conduit_raw::drain_batch(
                conduits,
                slabs,
                id,
                0,
                reads.as_mut_ptr(),
                reads.len(),
                &mut len,
            )
        };
        if status == STATUS_OK {
            Ok(len)
        } else {
            Err(status)
        }
    }

    fn bundle_close(conduits: &Conduits, id: ConduitHandle) -> StatusCode {
        let mut out = ConduitCloseResult {
            undelivered_lossless: 0,
        };
        // SAFETY: `out` is a valid writable stack value.
        unsafe { conduit_raw::close(conduits, id, &mut out) }
    }

    async fn drain_to_eof(conduits: &Conduits, slabs: &Slabs, id: ConduitHandle) -> usize {
        let mut total = 0;
        for _ in 0..128 {
            match bundle_drain(conduits, slabs, id) {
                Ok(n) => total += n,
                Err(STATUS_CLOSED) => return total,
                Err(other) => panic!("unexpected drain status: {other}"),
            }
            tokio::task::yield_now().await;
        }
        panic!("provider recv conduit never reached EOF (drained {total})");
    }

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

    #[tokio::test(start_paused = true)]
    async fn native_provider_can_reply_after_eof_when_caller_half_closed_both_directions() {
        let conduits = make_conduits();
        let slabs = Slabs::new(1);
        let (caller_send, caller_recv, caller) = make_side(&conduits, 4);
        let (provider_send, provider_recv, provider_side) = make_side(&conduits, 4);
        let call = CancellationToken::new();

        let bridge = tokio::spawn(run(
            1,
            caller,
            Provider::Native {
                side: provider_side,
                retired: CancellationToken::new(),
            },
            call.clone(),
            pending(),
        ));

        // Caller uploads 3 records, closes send, then closes recv while its call stays alive.
        for seq in 1..=3 {
            assert_eq!(bundle_push(&conduits, &slabs, caller_send, seq), STATUS_OK);
        }
        assert_eq!(bundle_close(&conduits, caller_send), STATUS_OK);
        assert_eq!(bundle_close(&conduits, caller_recv), STATUS_OK);

        // Provider drains upload until input EOF (`STATUS_CLOSED`).
        assert_eq!(drain_to_eof(&conduits, &slabs, provider_recv).await, 3);
        tokio::task::yield_now().await;

        // Even after input EOF, provider can push more replies than the window without STATUS_CLOSED.
        for seq in 1..=12 {
            assert_eq!(
                bundle_push_eventually(&conduits, &slabs, provider_send, seq).await,
                STATUS_OK,
                "post-EOF reply {seq} must be discarded, not rejected with STATUS_CLOSED"
            );
        }
        assert!(!bridge.is_finished());

        // Closing the provider's send conduit ends the stream cleanly.
        assert_eq!(bundle_close(&conduits, provider_send), STATUS_OK);
        bridge.await.unwrap();
        conduits.close_all();
        conduits.drained().await;
    }

    #[tokio::test(start_paused = true)]
    async fn native_provider_can_reply_after_eof_during_drain_window() {
        let conduits = make_conduits();
        let slabs = Slabs::new(1);
        let (caller_send, _caller_recv, caller) = make_side(&conduits, 4);
        let (provider_send, provider_recv, provider_side) = make_side(&conduits, 4);
        let call = CancellationToken::new();

        let bridge = tokio::spawn(run(
            1,
            caller,
            Provider::Native {
                side: provider_side,
                retired: CancellationToken::new(),
            },
            call.clone(),
            pending(),
        ));

        // Caller uploads 3 records, closes send, and returns from its call (entering 2s DRAIN).
        for seq in 1..=3 {
            assert_eq!(bundle_push(&conduits, &slabs, caller_send, seq), STATUS_OK);
        }
        assert_eq!(bundle_close(&conduits, caller_send), STATUS_OK);
        call.cancel();

        // Provider drains upload until input EOF (`STATUS_CLOSED`).
        assert_eq!(drain_to_eof(&conduits, &slabs, provider_recv).await, 3);

        // Wait partway into the 2s drain window, then write post-EOF summary replies.
        let start = Instant::now();
        tokio::time::sleep(DRAIN / 2).await;
        for seq in 1..=10 {
            assert_eq!(
                bundle_push_eventually(&conduits, &slabs, provider_send, seq).await,
                STATUS_OK,
                "post-EOF reply {seq} during DRAIN must succeed"
            );
        }
        assert_eq!(bundle_close(&conduits, provider_send), STATUS_OK);
        bridge.await.unwrap();
        assert!(start.elapsed() < DRAIN);
        conduits.close_all();
        conduits.drained().await;
    }

    #[tokio::test(start_paused = true)]
    async fn drain_expiry_and_revocation_close_provider_send_conduit() {
        // 1. If the provider never closes its send conduit, DRAIN expiry closes it.
        let conduits = make_conduits();
        let slabs = Slabs::new(1);
        let (caller_send, _caller_recv, caller) = make_side(&conduits, 4);
        let (provider_send, provider_recv, provider_side) = make_side(&conduits, 4);
        let call = CancellationToken::new();
        let bridge = tokio::spawn(run(
            1,
            caller,
            Provider::Native {
                side: provider_side,
                retired: CancellationToken::new(),
            },
            call.clone(),
            pending(),
        ));

        assert_eq!(bundle_close(&conduits, caller_send), STATUS_OK);
        call.cancel();
        assert_eq!(drain_to_eof(&conduits, &slabs, provider_recv).await, 0);
        tokio::time::sleep(DRAIN / 2).await;
        assert_eq!(
            bundle_push_eventually(&conduits, &slabs, provider_send, 1).await,
            STATUS_OK
        );
        tokio::time::sleep(DRAIN).await;
        bridge.await.unwrap();
        assert_eq!(
            bundle_push(&conduits, &slabs, provider_send, 2),
            STATUS_CLOSED
        );
        conduits.close_all();
        conduits.drained().await;

        // 2. Revocation (e.g. retirement or session cancel) cuts short post-EOF discard at once.
        let conduits = make_conduits();
        let (caller_send, _caller_recv, caller) = make_side(&conduits, 4);
        let (provider_send, provider_recv, provider_side) = make_side(&conduits, 4);
        let call = CancellationToken::new();
        let revoke = CancellationToken::new();
        let revoke_wait = revoke.clone();
        let bridge = tokio::spawn(run(
            2,
            caller,
            Provider::Native {
                side: provider_side,
                retired: CancellationToken::new(),
            },
            call.clone(),
            async move {
                revoke_wait.cancelled().await;
                "retired"
            },
        ));

        assert_eq!(bundle_close(&conduits, caller_send), STATUS_OK);
        call.cancel();
        assert_eq!(drain_to_eof(&conduits, &slabs, provider_recv).await, 0);
        revoke.cancel();
        bridge.await.unwrap();
        assert_eq!(
            bundle_push(&conduits, &slabs, provider_send, 1),
            STATUS_CLOSED
        );
        conduits.close_all();
        conduits.drained().await;
    }

    #[tokio::test(start_paused = true)]
    async fn closing_caller_recv_without_finishing_send_closes_provider_replies() {
        let conduits = make_conduits();
        let slabs = Slabs::new(1);
        let (_caller_send, caller_recv, caller) = make_side(&conduits, 4);
        let (provider_send, _provider_recv, provider_side) = make_side(&conduits, 4);
        let call = CancellationToken::new();

        let bridge = tokio::spawn(run(
            1,
            caller,
            Provider::Native {
                side: provider_side,
                retired: CancellationToken::new(),
            },
            call.clone(),
            pending(),
        ));

        // Caller closes recv while its send conduit is still open.
        assert_eq!(bundle_close(&conduits, caller_recv), STATUS_OK);
        for _ in 0..16 {
            if bundle_push(&conduits, &slabs, provider_send, 1) == STATUS_CLOSED {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            bundle_push(&conduits, &slabs, provider_send, 2),
            STATUS_CLOSED
        );

        call.cancel();
        bridge.await.unwrap();
        conduits.close_all();
        conduits.drained().await;
    }
}
