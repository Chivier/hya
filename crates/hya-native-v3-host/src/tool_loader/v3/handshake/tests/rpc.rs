use std::sync::atomic::{AtomicBool, AtomicUsize};

use hya_native_v3_wire::wire::bundle::ExportRef;
use prost::Message as _;
use tokio::sync::{Notify, OnceCell, oneshot};

use crate::tool_loader::v3::rpc::HostDispatch;
use crate::tool_loader::v3::{Attachment, CallOptions, Payload, Reply, Slab, V3Client};

use super::*;

fn options(method_id: u32, encoding: u32) -> CallOptions {
    CallOptions {
        interface_id: dispatch::INTERFACE_BUNDLE_API,
        method_id,
        encoding,
        deadline_mono_ns: 13,
        budget_ns: 17,
        context_token: 19,
    }
}

fn encode(encoding: u32, handle: u64) -> Vec<u8> {
    let value = ExportRef { handle };
    if encoding == ffi::ENCODING_PROTOJSON {
        serde_json::to_vec(&value).unwrap()
    } else {
        value.encode_to_vec()
    }
}

fn decode(encoding: u32, bytes: &[u8]) -> u64 {
    if encoding == ffi::ENCODING_PROTOJSON {
        serde_json::from_slice::<ExportRef>(bytes).unwrap().handle
    } else {
        ExportRef::decode(bytes).unwrap().handle
    }
}

fn with_dispatch(dispatch: Arc<HostDispatch>) -> HostRpc {
    HostRpc {
        interfaces: vec![(
            "hya.native.v3.host.SessionStore",
            dispatch::INTERFACE_SESSION_STORE,
            1,
        )],
        dispatch: Some(dispatch),
    }
}

fn load_peer(rpc: HostRpc) -> LoadedV3 {
    load_entry(
        fixture_entry(13),
        "acme/v3-demo",
        "1.0.0",
        false,
        rpc,
        BOOTSTRAP_TIMEOUT,
        Some(&fixture_metadata(13)),
    )
    .unwrap()
}

async fn bounded<F: Future>(work: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(20), work)
        .await
        .unwrap()
}

use std::future::Future;

#[tokio::test]
async fn unary_nested_generated_and_revision_gated_rpc() {
    unary_and_deep_nested_calls_use_the_negotiated_c_tables().await;
    generated_bundle_calls_round_trip_with_plain_c_and_report_unknown_methods().await;
    revision_one_dispatch_rejects_a_revision_two_method_before_decoding().await;
    revision_one_deadline_dispatch_rejects_revision_two_methods().await;
}

#[tokio::test]
async fn streaming_backpressure_errors_legacy_prefix_and_waker_panics() {
    c_stream_backpressure_waits_for_frames_and_preserves_requests_on_cancel().await;
    application_error_follows_the_last_frame_at_zero_credit().await;
    original_v3_prefix_delivers_legacy_frames_and_uses_opaque_cancel_token().await;
    panicking_unary_waker_cannot_unwind_through_host_completion().await;
}

#[tokio::test]
async fn shutdown_drains_reverse_calls_handles_and_declined_finish() {
    shutdown_waits_for_reverse_terminal_and_accounts_for_retained_resources().await;
    declined_finish_keeps_handles_available_to_a_late_native_release().await;
    registered_service_handle_is_released_after_stop().await;
}

#[tokio::test]
async fn shutdown_leaks_a_generation_whose_call_ignores_cancel() {
    let entered = Arc::new(Notify::new());
    let captured = Arc::clone(&entered);
    let loaded = load_peer(with_dispatch(Arc::new(move |call, _| {
        let entered = Arc::clone(&captured);
        Box::pin(async move {
            call.export_handle(Arc::new(42u64)).unwrap();
            entered.notify_one();
            std::future::pending::<Reply>().await
        })
    })));
    let client = loaded.client();
    let _stuck = client
        .invoke(options(1, ffi::ENCODING_PROTOBUF), Payload::default(), None)
        .unwrap();
    bounded(entered.notified()).await;
    loaded.set_teardown_deadline(Duration::from_millis(20));
    let report = bounded(loaded.shutdown()).await;
    assert_eq!(report.finish_status, None);
    assert_eq!(report.leaked_handles, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_cancel_races_unary_and_streaming() {
    c_producer_races_cancel_with_frames_and_terminal().await;
    tokio::task::spawn_blocking(|| {
        stress(false);
        stress(true);
    })
    .await
    .unwrap();
}

async fn unary_and_deep_nested_calls_use_the_negotiated_c_tables() {
    let client = Arc::new(OnceCell::<V3Client>::new());
    let captured = Arc::clone(&client);
    let loaded = load_peer(with_dispatch(Arc::new(move |call, payload| {
        let captured = Arc::clone(&captured);
        Box::pin(async move {
            assert_eq!(call.options.context_token, 19);
            assert_eq!(call.options.deadline_mono_ns, 13);
            assert_eq!(call.options.budget_ns, 17);
            let encoding = call.options.encoding;
            let handle = decode(encoding, &payload.message);
            if handle <= 9_007_199_254_740_993 {
                return Reply {
                    payload,
                    ..Reply::new(ffi::STATUS_OK, vec![])
                };
            }
            let next = Payload {
                message: encode(encoding, handle - 1),
                ..payload
            };
            captured
                .get()
                .unwrap()
                .invoke(options(1, encoding), next, None)
                .unwrap()
                .wait()
                .await
        })
    })));
    client.set(loaded.client()).ok().unwrap();
    let client = client.get().unwrap();
    let mut pending = Vec::new();
    for encoding in [ffi::ENCODING_PROTOBUF, ffi::ENCODING_PROTOJSON] {
        for depth in [0, 256, 512] {
            let handle = 9_007_199_254_740_993 + depth;
            let call = client
                .invoke(
                    options(1, encoding),
                    Payload {
                        message: encode(encoding, handle),
                        attachments: vec![Attachment::Bytes {
                            media: ffi::MEDIA_TEXT,
                            data: b"borrowed".to_vec(),
                        }],
                    },
                    None,
                )
                .unwrap();
            pending.push((encoding, call));
        }
    }
    bounded(async {
        for (encoding, call) in pending {
            let reply = call.wait().await;
            assert_eq!(reply.code, ffi::STATUS_OK);
            assert_eq!(decode(encoding, &reply.payload.message), 9_007_199_254_740_993);
            assert!(matches!(&reply.payload.attachments[..], [Attachment::Bytes { media: ffi::MEDIA_TEXT, data }] if data == b"borrowed"));
        }
    }).await;
    let report = bounded(loaded.shutdown()).await;
    assert!(report.service_errors.is_empty());
    assert_eq!(report.finish_status, Some(ffi::STATUS_OK));
}

async fn c_stream_backpressure_waits_for_frames_and_preserves_requests_on_cancel() {
    let loaded = load_peer(with_dispatch(Arc::new(|_, _| {
        Box::pin(async { Reply::new(ffi::STATUS_UNIMPLEMENTED, vec![]) })
    })));
    let client = loaded.client();
    let (send, mut frames) = tokio::sync::mpsc::unbounded_channel();
    let inside_frame = Arc::new(std::sync::Barrier::new(2));
    let blocked = Arc::clone(&inside_frame);
    let call = client
        .invoke(
            options(2, ffi::ENCODING_PROTOBUF),
            Payload {
                message: vec![0x31; 16],
                ..Payload::default()
            },
            Some(Box::new(move |batch| {
                let item = batch.payload.message[0];
                send.send((item, batch.item_count)).unwrap();
                if item == 2 {
                    blocked.wait();
                }
            })),
        )
        .unwrap();
    let id = call.id();
    assert_eq!(client.grant(id, 1), ffi::STATUS_OK);
    assert!(frames.try_recv().is_err());
    assert_eq!(client.grant(id, 1), ffi::STATUS_OK);
    assert_eq!(bounded(frames.recv()).await, Some((0, 2)));
    assert!(frames.try_recv().is_err());
    assert_eq!(client.grant(id, 4), ffi::STATUS_OK);
    assert_eq!(bounded(frames.recv()).await, Some((1, 2)));
    assert_eq!(bounded(frames.recv()).await, Some((2, 2)));
    let mut terminal = Box::pin(call.wait());
    assert!(futures::poll!(&mut terminal).is_pending());
    inside_frame.wait();
    assert_eq!(bounded(terminal).await.code, ffi::STATUS_OK);

    let (send, mut frames) = tokio::sync::mpsc::unbounded_channel();
    let call = client
        .invoke(
            options(2, ffi::ENCODING_PROTOBUF),
            Payload {
                message: vec![0x31; 16],
                ..Payload::default()
            },
            Some(Box::new(move |batch| {
                send.send(batch.payload.message[0]).unwrap();
            })),
        )
        .unwrap();
    assert_eq!(client.grant(call.id(), 2), ffi::STATUS_OK);
    assert_eq!(bounded(frames.recv()).await, Some(0));
    client.cancel(call.id());
    client.cancel(call.id());
    assert_eq!(bounded(call.wait()).await.code, ffi::STATUS_CANCELLED);
    assert_eq!(frames.recv().await, None);

    // The C producer reads the caller bytes after cancellation even if the
    // Rust waiter has already been discarded.
    let call = client
        .invoke(
            options(2, ffi::ENCODING_PROTOBUF),
            Payload {
                message: vec![0x31; 16],
                ..Payload::default()
            },
            Some(Box::new(|_| unreachable!())),
        )
        .unwrap();
    drop(call);
    let report = bounded(loaded.shutdown()).await;
    assert_eq!(report.finish_status, Some(ffi::STATUS_OK));
    assert_eq!(report.leaked_slabs, 0);
}

async fn shutdown_waits_for_reverse_terminal_and_accounts_for_retained_resources() {
    let entered = Arc::new(Notify::new());
    let captured = Arc::clone(&entered);
    let cancelled = Arc::new(Notify::new());
    let seen_cancel = Arc::clone(&cancelled);
    let allow_exit = Arc::new(Notify::new());
    let gated = Arc::clone(&allow_exit);
    let loaded = load_peer(with_dispatch(Arc::new(move |call, _| {
        let (entered, cancelled, gated) = (
            Arc::clone(&captured),
            Arc::clone(&seen_cancel),
            Arc::clone(&gated),
        );
        Box::pin(async move {
            call.export_handle(Arc::new(42u64)).unwrap();
            entered.notify_one();
            call.cancelled().await;
            cancelled.notify_one();
            gated.notified().await;
            Reply::new(ffi::STATUS_OK, vec![])
        })
    })));
    let client = loaded.client();
    let slab_call = client
        .invoke(options(3, ffi::ENCODING_PROTOBUF), Payload::default(), None)
        .unwrap();
    let mut slab_reply = bounded(slab_call.wait()).await;
    let Attachment::Slab(slab) = slab_reply.payload.attachments.pop().unwrap() else {
        panic!("slab expected")
    };
    let bytes = b"slab round trip".to_vec().into_boxed_slice();
    let original = bytes.as_ptr();
    let transferred = client
        .invoke(
            options(5, ffi::ENCODING_PROTOBUF),
            Payload {
                message: vec![],
                attachments: vec![Attachment::Slab(Slab::new(ffi::MEDIA_OPAQUE, bytes))],
            },
            None,
        )
        .unwrap();
    let transferred = bounded(transferred.wait()).await;
    assert_eq!(transferred.code, ffi::STATUS_OK);
    let [Attachment::Slab(round_trip)] = &transferred.payload.attachments[..] else {
        panic!("slab expected")
    };
    assert_eq!(round_trip.bytes().as_ptr(), original);
    assert_eq!(round_trip.bytes(), b"slab round trip");
    let leak = client
        .invoke(options(4, ffi::ENCODING_PROTOBUF), Payload::default(), None)
        .unwrap();
    assert_eq!(bounded(leak.wait()).await.code, ffi::STATUS_OK);
    let reverse = client
        .invoke(options(1, ffi::ENCODING_PROTOBUF), Payload::default(), None)
        .unwrap();
    bounded(entered.notified()).await;
    let mut stopped = Box::pin(loaded.shutdown());
    assert!(futures::poll!(&mut stopped).is_pending());
    bounded(cancelled.notified()).await;
    assert!(futures::poll!(&mut stopped).is_pending());
    assert!(matches!(
        client.invoke(options(4, ffi::ENCODING_PROTOBUF), Payload::default(), None),
        Err(ffi::STATUS_UNAVAILABLE)
    ));
    allow_exit.notify_one();
    assert_eq!(bounded(reverse.wait()).await.code, ffi::STATUS_CANCELLED);
    let report = bounded(stopped).await;
    assert_eq!(report.finish_status, Some(ffi::STATUS_OK));
    assert_eq!(report.leaked_handles, 0);
    assert_eq!(report.leaked_slabs, 1);
    assert_eq!(slab.bytes(), b"slab");
    assert_eq!(slab.media(), ffi::MEDIA_TEXT);

    let newer = load_peer(with_dispatch(Arc::new(|_, _| {
        Box::pin(async { Reply::new(ffi::STATUS_UNIMPLEMENTED, vec![]) })
    })));
    assert_ne!(client.identity(42), newer.client().identity(42));
    assert_eq!(
        newer.client().release_handles(&[client.identity(42)]),
        ffi::STATUS_INVALID_ARGUMENT
    );
    assert_eq!(
        bounded(newer.shutdown()).await.finish_status,
        Some(ffi::STATUS_OK)
    );
}

async fn c_producer_races_cancel_with_frames_and_terminal() {
    let loaded = load_peer(with_dispatch(Arc::new(|_, _| {
        Box::pin(async { Reply::new(ffi::STATUS_UNIMPLEMENTED, vec![]) })
    })));
    let mut workers = Vec::new();
    for _ in 0..4 {
        let client = loaded.client();
        workers.push(tokio::spawn(async move {
            for iteration in 0..256 {
                let observed = Arc::new(AtomicUsize::new(0));
                let frames = Arc::clone(&observed);
                let call = client
                    .invoke(
                        options(2, ffi::ENCODING_PROTOBUF),
                        Payload {
                            message: vec![0x31; 16],
                            ..Payload::default()
                        },
                        Some(Box::new(move |batch| {
                            assert_eq!(batch.item_count, 2);
                            assert_eq!(
                                batch.payload.message[0] as usize,
                                frames.fetch_add(1, Ordering::AcqRel)
                            );
                            std::thread::yield_now();
                        })),
                    )
                    .unwrap();
                assert_eq!(client.grant(call.id(), 6), ffi::STATUS_OK);
                if iteration % 4 != 0 {
                    if iteration % 2 == 0 {
                        tokio::task::yield_now().await;
                    }
                    client.cancel(call.id());
                }
                match call.wait().await.code {
                    ffi::STATUS_OK => assert_eq!(observed.load(Ordering::Acquire), 3),
                    ffi::STATUS_CANCELLED if iteration % 4 != 0 => {
                        assert!(observed.load(Ordering::Acquire) <= 3)
                    }
                    code => panic!("unexpected terminal {code}"),
                }
            }
        }));
    }
    bounded(async {
        for worker in workers {
            worker.await.unwrap();
        }
    })
    .await;
    assert_eq!(
        bounded(loaded.shutdown()).await.finish_status,
        Some(ffi::STATUS_OK)
    );
}

struct Seen {
    frame_running: AtomicBool,
    frames: AtomicUsize,
    invalid: AtomicBool,
}

struct RawCall {
    id: u64,
    seen: Arc<Seen>,
    done: oneshot::Sender<(u32, usize, bool)>,
    request: Vec<u8>,
}

unsafe extern "C" fn frame(
    user: *mut c_void,
    id: u64,
    frame: ffi::Bytes,
    _: *const ffi::Attachments,
    count: u64,
) {
    let call = unsafe { &*user.cast::<RawCall>() };
    if call.seen.frame_running.swap(true, Ordering::AcqRel)
        || id != call.id
        || frame.len != 1
        || count != 2
    {
        call.seen.invalid.store(true, Ordering::Release);
    }
    std::thread::yield_now();
    call.seen.frames.fetch_add(1, Ordering::Relaxed);
    call.seen.frame_running.store(false, Ordering::Release);
}

unsafe extern "C" fn terminal(
    user: *mut c_void,
    id: u64,
    status: *const ffi::Status,
    _: ffi::Bytes,
    _: *const ffi::Attachments,
) {
    let call = unsafe { Box::from_raw(user.cast::<RawCall>()) };
    let valid = id == call.id
        && !call.seen.frame_running.load(Ordering::Acquire)
        && !call.seen.invalid.load(Ordering::Acquire)
        && call.request[15] == 0x31;
    let code = unsafe { (*status).code };
    let _ = call
        .done
        .send((code, call.seen.frames.load(Ordering::Acquire), valid));
}

fn stress(streaming: bool) {
    let (anchor, inbound, _) = Anchor::open("stress", host_log).unwrap();
    inbound.activate(
        Some(Arc::new(move |call, request| {
            Box::pin(async move {
                if streaming {
                    let other = call.clone();
                    let first = tokio::spawn(async move {
                        call.send_frame(
                            2,
                            Payload {
                                message: vec![1],
                                ..Payload::default()
                            },
                        )
                        .await
                    });
                    let second = other
                        .send_frame(
                            2,
                            Payload {
                                message: vec![2],
                                ..Payload::default()
                            },
                        )
                        .await;
                    let _ = (first.await.unwrap(), second);
                } else {
                    tokio::task::yield_now().await;
                }
                assert_eq!(request.message, [0x31; 16]);
                Reply::new(ffi::STATUS_OK, vec![])
            })
        })),
        [(1, 1)].into_iter().collect(),
        vec![ffi::ENCODING_PROTOBUF as i32],
    );
    let next = std::sync::atomic::AtomicU64::new(1);
    let anchor_ref = anchor.get();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let table = &anchor_ref.table;
                for iteration in 0..250 {
                    let id = next.fetch_add(1, Ordering::Relaxed);
                    let (done, waiter) = oneshot::channel();
                    let call = Box::new(RawCall {
                        id,
                        seen: Arc::new(Seen {
                            frame_running: AtomicBool::new(false),
                            frames: AtomicUsize::new(0),
                            invalid: AtomicBool::new(false),
                        }),
                        done,
                        request: vec![0x31; 16],
                    });
                    let request = bytes(&call.request);
                    let user = Box::into_raw(call).cast();
                    let header = ffi::CallHeader {
                        struct_size: ffi::CALL_HEADER_V3_0_SIZE as u32,
                        call_id: id,
                        interface_id: 1,
                        method_id: 1,
                        encoding: ffi::ENCODING_PROTOBUF,
                        deadline_mono_ns: 0,
                        budget_ns: 0,
                        context_token: 0,
                        request,
                        attachments: ffi::Attachments {
                            ptr: ptr::null(),
                            len: 0,
                        },
                    };
                    unsafe {
                        table.invoke.unwrap()(
                            table.ctx,
                            &header,
                            terminal,
                            user,
                            streaming.then_some(frame),
                        );
                        if streaming {
                            table.grant.unwrap()(table.ctx, id, 1);
                            table.grant.unwrap()(table.ctx, id, 3);
                        }
                        if iteration % 4 != 0 {
                            if iteration % 2 == 0 {
                                std::thread::yield_now();
                            }
                            table.cancel_call.unwrap()(table.ctx, id);
                            table.cancel_call.unwrap()(table.ctx, id);
                        }
                    }
                    let (code, count, valid) = super::super::super::generation::executor()
                        .unwrap()
                        .block_on(bounded(waiter))
                        .unwrap();
                    assert!(valid);
                    match code {
                        ffi::STATUS_OK => assert_eq!(count, if streaming { 2 } else { 0 }),
                        ffi::STATUS_CANCELLED if iteration % 4 != 0 => assert!(count <= 2),
                        _ => panic!("unexpected terminal {code} for {id}"),
                    }
                }
            });
        }
    });
    inbound.close();
    super::super::super::generation::executor()
        .unwrap()
        .block_on(bounded(inbound.drained()));
    anchor.reclaim();
}

async fn original_v3_prefix_delivers_legacy_frames_and_uses_opaque_cancel_token() {
    let frame_returned = Arc::new(Notify::new());
    let dispatched = Arc::clone(&frame_returned);
    let loaded = load_entry(
        fixture_entry(14),
        "acme/v3-demo",
        "1.0.0",
        false,
        with_dispatch(Arc::new(move |call, _| {
            let dispatched = Arc::clone(&dispatched);
            Box::pin(async move {
                call.send_frame(
                    1,
                    Payload {
                        message: vec![23],
                        ..Payload::default()
                    },
                )
                .await
                .unwrap();
                dispatched.notify_one();
                call.cancelled().await;
                Reply::new(ffi::STATUS_OK, vec![])
            })
        })),
        BOOTSTRAP_TIMEOUT,
        Some(&fixture_metadata(14)),
    )
    .unwrap();
    let client = loaded.client();
    let call = client
        .invoke(options(1, ffi::ENCODING_PROTOBUF), Payload::default(), None)
        .unwrap();
    bounded(frame_returned.notified()).await;
    client.cancel(call.id());
    assert_eq!(bounded(call.wait()).await.code, ffi::STATUS_CANCELLED);
    assert_eq!(bounded(loaded.shutdown()).await.finish_status, None);
}

async fn declined_finish_keeps_handles_available_to_a_late_native_release() {
    let value = Arc::new(12u64);
    let probe = Arc::downgrade(&value);
    let library = fixture_library(13);
    let loaded = load_entry(
        entry_from_fixture(library),
        "acme/v3-demo",
        "1.0.0",
        false,
        with_dispatch(Arc::new(move |call, _| {
            let value = Arc::clone(&value);
            Box::pin(async move {
                let handle = call.export_handle(value).unwrap().handle_id;
                Reply::new(ffi::STATUS_OK, handle.to_le_bytes().to_vec())
            })
        })),
        BOOTSTRAP_TIMEOUT,
        Some(&fixture_metadata(13)),
    )
    .unwrap();
    let client = loaded.client();
    let call = client
        .invoke(options(1, ffi::ENCODING_PROTOBUF), Payload::default(), None)
        .unwrap();
    let reply = bounded(call.wait()).await;
    let id = u64::from_le_bytes(reply.payload.message.try_into().unwrap());
    let call = client
        .invoke(options(6, ffi::ENCODING_PROTOBUF), Payload::default(), None)
        .unwrap();
    assert_eq!(bounded(call.wait()).await.code, ffi::STATUS_OK);
    let report = bounded(loaded.shutdown()).await;
    assert_eq!(report.finish_status, Some(ffi::STATUS_ABORTED));
    assert_eq!(report.leaked_handles, 1);
    drop(loaded);
    assert_eq!(probe.strong_count(), 1);
    let late_release: unsafe extern "C" fn(u64) = unsafe {
        std::mem::transmute(
            crate::tool_loader::library::symbol(library, b"late_release\0").unwrap(),
        )
    };
    unsafe { late_release(id) };
    bounded(async {
        while probe.strong_count() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
}

async fn registered_service_handle_is_released_after_stop() {
    let loaded = load_peer(with_dispatch(Arc::new(|_, _| {
        Box::pin(async { Reply::new(ffi::STATUS_UNIMPLEMENTED, vec![]) })
    })));
    let client = loaded.client();
    assert_eq!(
        client.release_handles(&[client.identity(42)]),
        ffi::STATUS_FAILED_PRECONDITION
    );
    let report = bounded(loaded.shutdown()).await;
    assert!(report.service_errors.is_empty());
    assert_eq!(report.finish_status, Some(ffi::STATUS_OK));
}

async fn application_error_follows_the_last_frame_at_zero_credit() {
    let loaded = load_peer(with_dispatch(Arc::new(|_, _| {
        Box::pin(async { Reply::new(ffi::STATUS_UNIMPLEMENTED, vec![]) })
    })));
    let client = loaded.client();
    let (send, received) = oneshot::channel();
    let send = Mutex::new(Some(send));
    let return_frame = Arc::new(std::sync::Barrier::new(2));
    let unblock = Arc::clone(&return_frame);
    let call = client
        .invoke(
            options(7, ffi::ENCODING_PROTOBUF),
            Payload {
                message: vec![0x31; 16],
                ..Payload::default()
            },
            Some(Box::new(move |frame| {
                send.lock().unwrap().take().unwrap().send(frame).unwrap();
                unblock.wait();
            })),
        )
        .unwrap();
    let id = call.id();
    assert_eq!(client.grant(id, 2), ffi::STATUS_OK);
    let frame = bounded(received).await.unwrap();
    assert_eq!(frame.item_count, 2);
    assert_eq!(frame.call_id, id);
    let mut terminal = Box::pin(call.wait());
    assert!(futures::poll!(&mut terminal).is_pending());
    return_frame.wait();
    assert_eq!(bounded(terminal).await.code, ffi::STATUS_ABORTED);
    assert_eq!(
        bounded(loaded.shutdown()).await.finish_status,
        Some(ffi::STATUS_OK)
    );
}

async fn panicking_unary_waker_cannot_unwind_through_host_completion() {
    use std::task::{Context, Poll, Wake, Waker};

    struct PanickingWaker(Arc<AtomicBool>);
    impl Wake for PanickingWaker {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
            panic!("host terminal waker");
        }
    }

    let ready = Arc::new(Notify::new());
    let release = Arc::clone(&ready);
    let loaded = load_peer(with_dispatch(Arc::new(move |_, _| {
        let release = Arc::clone(&release);
        Box::pin(async move {
            release.notified().await;
            Reply::new(ffi::STATUS_OK, vec![])
        })
    })));
    let client = loaded.client();
    let call = client
        .invoke(options(1, ffi::ENCODING_PROTOBUF), Payload::default(), None)
        .unwrap();
    let mut wait = std::pin::pin!(call.wait());
    let woke = Arc::new(AtomicBool::new(false));
    let waker = Waker::from(Arc::new(PanickingWaker(Arc::clone(&woke))));
    assert!(matches!(
        wait.as_mut().poll(&mut Context::from_waker(&waker)),
        Poll::Pending
    ));
    ready.notify_one();
    bounded(async {
        while !woke.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
        assert_eq!(wait.await.code, ffi::STATUS_OK);
        assert_eq!(loaded.shutdown().await.finish_status, Some(ffi::STATUS_OK));
    })
    .await;
}

async fn generated_bundle_calls_round_trip_with_plain_c_and_report_unknown_methods() {
    use hya_native_v3_wire::{dispatch::bundle::tool, rpc::Packet, wire::bundle};
    use wire::tool_result::Outcome;

    let loaded = load_peer(with_dispatch(Arc::new(|_, _| {
        Box::pin(async { panic!("unexpected reverse call") })
    })));
    let client = loaded.client();
    let wide = 9_007_199_254_740_993;
    let raw_json = br#"{ "n": 900719925474099312345 }"#;
    for encoding in [ffi::ENCODING_PROTOBUF, ffi::ENCODING_PROTOJSON] {
        let mut request = Packet::new(bundle::SubmitBatchRequest {
            handle: wide,
            ..Default::default()
        });
        for (operation_id, media, data) in [
            ("a", ffi::MEDIA_JSON, raw_json.as_slice()),
            ("b", ffi::MEDIA_TEXT, b"hello"),
        ] {
            let arguments = request
                .attach(Attachment::Bytes {
                    media,
                    data: data.to_vec(),
                })
                .unwrap();
            request.message.calls.push(bundle::ToolBatchItem {
                operation_id: operation_id.into(),
                call: Some(wire::ToolInvocation {
                    arguments: Some(arguments),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
        let reply = bounded(client.call(tool::SUBMIT_BATCH, options(0, encoding), request))
            .await
            .unwrap();
        for (i, (media, bytes)) in [
            (ffi::MEDIA_TEXT, b"hello".as_slice()),
            (ffi::MEDIA_JSON, raw_json),
        ]
        .into_iter()
        .enumerate()
        {
            let result = reply.message.completions[i].result.as_ref().unwrap();
            assert_eq!(result.time_millis, Some(wide + i as u64));
            let Some(Outcome::Output(reference)) = result.outcome.as_ref() else {
                panic!("missing reply attachment");
            };
            let Attachment::Bytes {
                media: actual,
                data,
            } = reply.attachment(reference).unwrap()
            else {
                panic!("expected borrowed attachment");
            };
            assert_eq!((*actual, data.as_slice()), (media, bytes));
        }
        let error = bounded(client.call(
            tool::CANCEL_OPERATION,
            options(0, encoding),
            Packet::new(bundle::CancelOperationRequest {
                handle: wide,
                operation_id: "a".into(),
            }),
        ))
        .await
        .unwrap_err();
        assert_eq!(error.code, ffi::STATUS_UNIMPLEMENTED);
    }
    assert_eq!(
        bounded(loaded.shutdown()).await.finish_status,
        Some(ffi::STATUS_OK)
    );
}

async fn revision_one_dispatch_rejects_a_revision_two_method_before_decoding() {
    use hya_native_v3_wire::{dispatch::host::background_jobs, rpc::Packet};

    struct RevisionOne;
    impl background_jobs::Handler<(), ()> for RevisionOne {}

    assert_eq!(background_jobs::REGISTER.id.since, 2);
    let encoding = ffi::ENCODING_PROTOJSON;
    let error = background_jobs::REGISTER
        .call(
            encoding,
            Packet::new(wire::host::RegisterJobRequest::default()),
            |address, _| {
                background_jobs::dispatch(
                    &RevisionOne,
                    &(),
                    1,
                    address.method,
                    encoding,
                    Packet::new(b"malformed json".to_vec()),
                )
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, ffi::STATUS_UNIMPLEMENTED);
}

async fn revision_one_deadline_dispatch_rejects_revision_two_methods() {
    use hya_native_v3_wire::{dispatch::host::deadline_service, rpc::Packet};

    struct RevisionOne;
    impl deadline_service::Handler<(), ()> for RevisionOne {}

    for method in [
        deadline_service::TAKE_NOTICE.id,
        deadline_service::MARK_NOTIFIED.id,
    ] {
        assert_eq!(method.since, 2);
        let error = deadline_service::dispatch(
            &RevisionOne,
            &(),
            1,
            method.method,
            ffi::ENCODING_PROTOJSON,
            Packet::new(b"malformed json".to_vec()),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, ffi::STATUS_UNIMPLEMENTED);
    }
}

// A bundle may hold its own lock M across `complete` and take M in
// `cancel_call`. The unary completion takes the outbound state lock, so the
// host must not call `cancel_call` while holding it, and `drained` (which
// gates `finish`) must still wait for that `cancel_call` to return.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_call_runs_outside_the_outbound_state_lock() {
    use crate::tool_loader::v3::rpc::{Inbound, Outbound};
    use hya_native_v3_transport::{conduit::Conduits, payload::Slabs};
    use hya_native_v3_wire::handles::HandleTable;
    use std::sync::mpsc;

    static M: Mutex<()> = Mutex::new(());
    static ENTERED: AtomicBool = AtomicBool::new(false);
    static PENDING: Mutex<Option<(usize, usize, u64)>> = Mutex::new(None);
    unsafe extern "C" fn call(
        _: *mut c_void,
        _: *const ffi::CallHeader,
        _: ffi::CompleteFn,
        _: *mut c_void,
        _: Option<ffi::FrameFn>,
        _: *mut ffi::Cancel,
    ) {
    }
    unsafe extern "C" fn invoke(
        _: *mut c_void,
        header: *const ffi::CallHeader,
        complete: ffi::CompleteFn,
        user: *mut c_void,
        _: Option<ffi::FrameBatchFn>,
    ) {
        let id = unsafe { (*header).call_id };
        *PENDING.lock().unwrap() = Some((complete as usize, user as usize, id));
    }
    unsafe extern "C" fn cancel_call(_: *mut c_void, _: u64) {
        ENTERED.store(true, Ordering::Release);
        let _g = M.lock().unwrap();
    }

    let inbound = Inbound::new(
        Arc::from("third-party/c-bundle"),
        tokio::runtime::Handle::current(),
        Arc::new(Slabs::new(1)),
        Arc::new(HandleTable::new(1)),
        Arc::new(Conduits::default()),
    );
    let table = ffi::BundleTable {
        abi_major: 3,
        struct_size: size_of::<ffi::BundleTable>() as u32,
        ctx: ptr::null_mut(),
        bootstrap_encoding: 0,
        call: Some(call),
        cancel: None,
        conduit_notify: None,
        grant: None,
        release_handles: None,
        finish: None,
        invoke: Some(invoke),
        cancel_call: Some(cancel_call),
        binary_driver: None,
        json_driver: None,
    };
    let out = Arc::new(Outbound::new(table, call, &inbound));
    let pending = out
        .invoke(
            options(1, ffi::ENCODING_PROTOBUF),
            Payload::default(),
            None,
            None,
            false,
        )
        .unwrap();
    let (complete, user, id) = PENDING.lock().unwrap().take().unwrap();

    // Bundle worker: once the host is inside cancel_call, completes the call
    // while holding M, and keeps M until the test releases it.
    let (held_tx, held_rx) = mpsc::channel();
    let (bundle_tx, bundle_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        let _g = M.lock().unwrap();
        held_tx.send(()).unwrap();
        while !ENTERED.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let complete: ffi::CompleteFn = unsafe { std::mem::transmute(complete) };
        let status = ffi::Status {
            code: ffi::STATUS_OK,
            message: ffi::Bytes {
                ptr: ptr::null(),
                len: 0,
            },
            detail: ffi::Bytes {
                ptr: ptr::null(),
                len: 0,
            },
        };
        let empty = ffi::Bytes {
            ptr: ptr::null(),
            len: 0,
        };
        unsafe { complete(user as *mut c_void, id, &status, empty, ptr::null()) };
        bundle_tx.send(()).unwrap();
        let _ = release_rx.recv();
    });
    held_rx.recv().unwrap();
    // Host: the user aborts the same call concurrently.
    let (host_tx, host_rx) = mpsc::channel();
    let host = Arc::clone(&out);
    std::thread::spawn(move || {
        host.cancel(id);
        host_tx.send(()).unwrap();
    });
    let completed = bundle_rx.recv_timeout(Duration::from_secs(3)).is_ok();
    if !completed {
        // Both threads are wedged on each other's lock; keep what they use alive.
        std::mem::forget((pending, out, inbound));
        panic!("cancel_call ran under the outbound state lock");
    }
    let mut drained = Box::pin(out.drained());
    assert!(
        futures::poll!(&mut drained).is_pending(),
        "drained ignored a cancel_call still in flight"
    );
    release_tx.send(()).unwrap();
    assert!(host_rx.recv_timeout(Duration::from_secs(3)).is_ok());
    bounded(drained).await;
}
