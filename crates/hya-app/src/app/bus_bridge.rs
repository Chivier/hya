//! Bidirectional async bridge between Native ABI v3 Slab Conduits
//! (`conduit_*_batch`) and JS `ProcessBus` v2 64-frame credit-window stdio streams.

#![cfg(all(unix, feature = "native-v3"))]

use std::collections::VecDeque;

use crate::plugin::{BusStreamEvent, BusStreamHandle};
use crate::tool_loader::{Conduit, ConduitItem, Slab};
use hya_native_v3_wire::ffi::{
    CONDUIT_RECORD_DATA, ConduitRecordHeader, MEDIA_OPAQUE, STATUS_OK, STATUS_TRY_AGAIN,
};
use tokio_util::sync::CancellationToken;

/// Pump frames transparently between a Native ABI v3 Slab Conduit pair
/// (`host_to_native` / `native_to_host`) and a JS `ProcessBus` v2
/// 64-frame credit-window [`BusStreamHandle`].
///
/// - Native -> JS frames are drained via `drain_batch` and sent through
///   `js_stream.send` respecting the 64-frame sliding credit window.
/// - JS -> Native frames are received via `js_stream.recv` (replenishing JS
///   credits via `bus/stream_credit`) and pushed into `host_to_native` via
///   `push_batch` / `wait_writable`.
pub async fn bridge_native_conduits_and_js_stream(
    host_to_native: Option<Conduit>,
    native_to_host: Option<Conduit>,
    mut js_stream: BusStreamHandle,
    session_key: u64,
    stream_id: u64,
    cancel: CancellationToken,
) {
    let mut seq: u64 = 0;
    loop {
        let native_readable = async {
            match &native_to_host {
                Some(conduit) => conduit.wait_readable(session_key).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                let _ = js_stream.close(Some("cancelled")).await;
                break;
            }
            js_ev = js_stream.recv() => {
                match js_ev {
                    Some(BusStreamEvent::Data(payload)) => {
                        let Some(conduit) = &host_to_native else {
                            continue;
                        };
                        seq = seq.saturating_add(1);
                        let payload_len = payload.len();
                        let slab = Slab::new(MEDIA_OPAQUE, payload.into_boxed_slice());
                        let header = ConduitRecordHeader {
                            header_size: size_of::<ConduitRecordHeader>() as u32,
                            kind: CONDUIT_RECORD_DATA,
                            flags: 0,
                            session_id: session_key,
                            stream_id,
                            conflation_key: 0,
                            seq,
                            slab_id: 0,
                            slab_offset: 0,
                            payload_len,
                        };
                        let mut queue = VecDeque::from([ConduitItem {
                            header,
                            payload: Some(slab),
                        }]);
                        while !queue.is_empty() {
                            let (status, _) = conduit.push_batch(&mut queue);
                            if status == STATUS_OK {
                                break;
                            }
                            if status == STATUS_TRY_AGAIN {
                                if let Some(front) = queue.front()
                                    && conduit.wait_writable(front).await.is_err()
                                {
                                    let _ = js_stream.close(Some("native conduit closed")).await;
                                    return;
                                }
                                continue;
                            }
                            let _ = js_stream.close(Some("native conduit push failed")).await;
                            return;
                        }
                    }
                    Some(BusStreamEvent::Closed(_)) | None => {
                        break;
                    }
                }
            }
            ready = native_readable => {
                if ready.is_err() {
                    let _ = js_stream.close(None).await;
                    break;
                }
                let Some(conduit) = &native_to_host else {
                    continue;
                };
                match conduit.drain_batch(session_key, 32) {
                    Ok(items) => {
                        for item in items {
                            let bytes = item
                                .payload
                                .as_ref()
                                .map_or(&[][..], Slab::bytes);
                            if js_stream.send(bytes).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(_) => {
                        let _ = js_stream.close(None).await;
                        break;
                    }
                }
            }
        }
    }
}
