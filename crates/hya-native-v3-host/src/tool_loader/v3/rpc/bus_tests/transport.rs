//! A held-open Driver call plus actual reverse ABI invocations. No timings
//! determine whether close lands before admission, dispatch or completion.
use super::*;
use crate::tool_loader::{Attachment, BusContext, BusHost, Slab, with_bus};
use futures::future::BoxFuture;
use hya_native_v3_wire::{dispatch::bundle::driver, wire::host as h};
use tokio::sync::Semaphore;

const CALLS: u32 = 32;

struct Held {
    entered: Semaphore,
    cancelled: Semaphore,
    release: Semaphore,
}

impl BusHost for Held {
    fn discover<'a>(
        &'a self,
        _: BusContext,
        _: h::DiscoverCapabilitiesRequest,
    ) -> BoxFuture<'a, Result<h::DiscoverCapabilitiesResponse, CallError>> {
        unreachable!()
    }

    fn invoke<'a>(
        &'a self,
        ctx: BusContext,
        _: h::InvokeCapabilityRequest,
    ) -> BoxFuture<'a, Result<h::InvokeCapabilityResponse, CallError>> {
        Box::pin(async move {
            self.entered.add_permits(1);
            ctx.cancel.cancelled().await;
            self.cancelled.add_permits(1);
            self.release.acquire().await.unwrap().forget();
            // A late success cannot override cancellation.
            Ok(h::InvokeCapabilityResponse::default())
        })
    }
}

// The envelope owns the borrowed C buffers until the terminal callback.
struct Envelope {
    _payload: EncodedPayload,
    terminal: oneshot::Sender<(u64, ffi::StatusCode)>,
}

unsafe extern "C" fn finished(
    user: *mut c_void,
    id: u64,
    status: *const ffi::Status,
    _: ffi::Bytes,
    _: *const ffi::Attachments,
) {
    // SAFETY: reverse lends exactly one box to this invocation. The status
    // is owned by the loader and remains valid until this callback returns.
    let envelope = unsafe { Box::from_raw(user.cast::<Envelope>()) };
    let _ = envelope.terminal.send((id, unsafe { (*status).code }));
}

fn reverse(
    ep: &Arc<Inbound>,
    parent: u64,
    id: u64,
    encoding: u32,
    slab: Option<usize>,
) -> oneshot::Receiver<(u64, ffi::StatusCode)> {
    let mut packet = Packet::new(h::InvokeCapabilityRequest::default());
    if let Some(len) = slab {
        packet
            .attach(Attachment::Slab(Slab::new(
                0,
                vec![0; len].into_boxed_slice(),
            )))
            .unwrap();
    }
    let payload = EncodedPayload::new(packet.encode(encoding).unwrap(), &ep.slabs).unwrap();
    assert_eq!(ep.slabs.outstanding(), usize::from(slab.is_some()));
    let (terminal, rx) = oneshot::channel();
    let header = ffi::CallHeader {
        struct_size: size_of::<ffi::CallHeader>() as u32,
        call_id: id,
        interface_id: bus::ID,
        method_id: bus::INVOKE.id.method,
        encoding,
        deadline_mono_ns: 0,
        budget_ns: 0,
        context_token: parent,
        request: payload.message(),
        attachments: payload.attachments(),
    };
    let user = Box::into_raw(Box::new(Envelope {
        _payload: payload,
        terminal,
    }))
    .cast();
    // SAFETY: invoke reads the header synchronously. The box owns the buffers
    // through completion, including when admission fails synchronously.
    unsafe { ep.invoke(&header, finished, user, None, ptr::null_mut()) };
    rx
}

#[derive(Default)]
struct Driver(Mutex<Option<(u64, Callback)>>);

unsafe extern "C" fn run(
    ctx: *mut c_void,
    header: *const ffi::CallHeader,
    complete: ffi::CompleteFn,
    user: *mut c_void,
    _: Option<ffi::FrameFn>,
    _: *mut ffi::Cancel,
) {
    // SAFETY: the table borrows Driver for the one synchronous invoke below.
    let slot = unsafe { &*ctx.cast::<Driver>() };
    let token = unsafe { (*header).context_token };
    *lock(&slot.0) = Some((
        token,
        Callback {
            complete,
            user,
            frame: None,
        },
    ));
}

impl Driver {
    fn outbound(&self, ep: &Inbound, encoding: u32) -> Arc<Outbound> {
        let table = ffi::BundleTable {
            abi_major: 3,
            struct_size: size_of::<ffi::BundleTable>() as u32,
            ctx: ptr::from_ref(self).cast_mut().cast(),
            bootstrap_encoding: encoding,
            call: Some(run),
            cancel: None,
            conduit_notify: None,
            grant: None,
            release_handles: None,
            finish: None,
            invoke: None,
            cancel_call: None,
            binary_driver: None,
            json_driver: None,
        };
        Arc::new(Outbound::new(table, run, ep))
    }

    fn start(&self, ep: &Inbound, encoding: u32) -> (Arc<Outbound>, Call) {
        let out = self.outbound(ep, encoding);
        let opts = call_opts(driver::ID, driver::RUN.id.method, encoding);
        let call = out
            .invoke(
                opts,
                Payload::default(),
                None,
                Some(SessionId::new()),
                false,
            )
            .unwrap();
        assert_eq!(lock(&self.0).as_ref().unwrap().0, call.id());
        (out, call)
    }

    fn finish(&self, ep: &Inbound) {
        let (id, callback) = lock(&self.0).take().unwrap();
        callback.complete(id, Reply::status(ffi::STATUS_UNAVAILABLE), &ep.slabs);
    }
}

#[derive(Clone, Copy)]
enum Stop {
    ReverseCancel,
    ReverseClose,
    DriverClose,
    DriverTerminal,
}

fn held_endpoint(encoding: u32) -> (Arc<Inbound>, Arc<Held>) {
    let held = Arc::new(Held {
        entered: Semaphore::new(0),
        cancelled: Semaphore::new(0),
        release: Semaphore::new(0),
    });
    let dispatch = with_bus(HostRpc::default(), held.clone()).dispatch.unwrap();
    let ep = Incoming::for_test(CallOptions::default()).endpoint;
    ep.activate(
        Some(Arc::new(move |call, packet| {
            // Deliberately stage a provisional handle on each admitted request.
            // Every error path must revoke it before delivering the callback.
            call.export_handle(Arc::new(())).unwrap();
            dispatch(call, packet)
        })),
        [(bus::ID, 1)].into_iter().collect(),
        vec![encoding as i32],
    );
    (ep, held)
}

async fn interrupt(encoding: u32, stop: Stop) {
    let (ep, held) = held_endpoint(encoding);
    let driver = Driver::default();
    let (out, parent) = driver.start(&ep, encoding);
    let token = parent.id();
    let mut callbacks: Vec<_> = (1..=u64::from(CALLS))
        .map(|id| reverse(&ep, token, id, encoding, None))
        .collect();
    held.entered.acquire_many(CALLS).await.unwrap().forget();
    assert_eq!(lock(&ep.scopes).len(), 1);
    assert_eq!(lock(&out.state).active.len(), 1);
    match stop {
        Stop::ReverseCancel => {
            for id in 1..=u64::from(CALLS) {
                ep.cancel(id);
                ep.cancel(id);
            }
        }
        Stop::ReverseClose => ep.close(),
        Stop::DriverClose => out.close(),
        Stop::DriverTerminal => driver.finish(&ep),
    }
    held.cancelled.acquire_many(CALLS).await.unwrap().forget();
    assert_eq!(lock(&ep.state).active.len(), CALLS as usize);
    assert_eq!(ep.handles.outstanding(), CALLS as usize);
    assert!(futures::poll!(Box::pin(ep.drained())).is_pending());
    for rx in &mut callbacks {
        assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));
    }
    if !matches!(stop, Stop::DriverTerminal) {
        assert!(futures::poll!(Box::pin(out.drained())).is_pending());
        driver.finish(&ep);
    }
    assert_eq!(parent.wait().await.code, ffi::STATUS_UNAVAILABLE);
    out.drained().await;
    assert!(lock(&ep.scopes).is_empty());
    assert!(lock(&out.state).active.is_empty());
    assert!(futures::poll!(Box::pin(ep.drained())).is_pending());
    held.release.add_permits(CALLS as usize);
    for (index, rx) in callbacks.into_iter().enumerate() {
        assert_eq!(rx.await.unwrap(), (index as u64 + 1, ffi::STATUS_CANCELLED));
    }
    ep.drained().await;
    assert!(lock(&ep.state).active.is_empty());
    assert_eq!(ep.handles.outstanding(), 0);
    assert_eq!(ep.slabs.outstanding(), 0);
    let expected = if matches!(stop, Stop::ReverseClose) {
        ffi::STATUS_UNAVAILABLE
    } else {
        ffi::STATUS_PERMISSION_DENIED
    };
    assert_eq!(
        reverse(&ep, token, 1, encoding, None).await.unwrap(),
        (1, expected)
    );
    ep.drained().await;
    assert_eq!(ep.handles.outstanding(), 0);
    assert_eq!(held.entered.available_permits(), 0);
}

/// Bundle APIs and hooks may serve a bus request without a session. Their own
/// bus calls stay on its chain. Any other call keeps the global context.
#[tokio::test]
async fn sessionless_calls_that_serve_a_bus_request_keep_its_chain() {
    use crate::tool::call_chain::CallChain;
    use crate::tool_loader::BusFrame;
    use hya_native_v3_wire::dispatch::bundle::{bundle_api, hook, service};

    let encoding = ffi::ENCODING_PROTOBUF;
    let chain = CallChain::new().enter_hop(4, "hya.api/files").unwrap();
    let frame = BusFrame {
        call_chain: chain.clone(),
        api_layer: None,
        session: None,
        deadline_mono_ns: 0,
    };
    for (interface, framed, kept) in [
        (bundle_api::ID, true, true),
        (hook::ID, true, true),
        // A service outlives its Start call, so its context must not expire.
        (service::ID, true, false),
        (bundle_api::ID, false, false),
    ] {
        let mut incoming = Incoming::for_test(call_opts(bus::ID, bus::INVOKE.id.method, encoding));
        let ep = incoming.endpoint.clone();
        let driver = Driver::default();
        let out = driver.outbound(&ep, encoding);
        let start = || {
            let opts = call_opts(interface, 1, encoding);
            out.invoke(opts, Payload::default(), None, None, false)
                .unwrap()
        };
        let call = if framed {
            frame.clone().scope(async { start() }).await
        } else {
            start()
        };
        let token = lock(&driver.0).as_ref().unwrap().0;
        assert_eq!(token != 0, kept);
        incoming.options.context_token = token;
        let ctx = incoming.bus_context_opt().unwrap();
        assert_eq!(ctx.session, None);
        assert_eq!(ctx.call_chain == chain, kept);
        // The context ends with the call.
        let (_, callback) = lock(&driver.0).take().unwrap();
        callback.complete(call.id(), Reply::status(ffi::STATUS_UNAVAILABLE), &ep.slabs);
        call.wait().await;
        assert_eq!(incoming.bus_context_opt().is_err(), kept);
        assert!(lock(&ep.scopes).is_empty());
    }
}

#[tokio::test]
async fn reverse_disconnect_keeps_pending_calls_until_terminal_and_reclaims_scopes() {
    for encoding in [ffi::ENCODING_PROTOBUF, ffi::ENCODING_PROTOJSON] {
        for stop in [
            Stop::ReverseCancel,
            Stop::ReverseClose,
            Stop::DriverClose,
            Stop::DriverTerminal,
        ] {
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                interrupt(encoding, stop),
            )
            .await
            .unwrap();
        }
    }
}

#[tokio::test]
async fn reverse_deadline_returns_before_provider_terminal_and_tracks_late_work() {
    for encoding in [ffi::ENCODING_PROTOBUF, ffi::ENCODING_PROTOJSON] {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let (ep, held) = held_endpoint(encoding);
            let driver = Driver::default();
            let (out, parent) = driver.start(&ep, encoding);
            lock(&ep.scopes)
                .get_mut(&parent.id())
                .unwrap()
                .deadline_mono_ns = scope::monotonic_ns() + 100_000_000;
            let rx = reverse(&ep, parent.id(), 5, encoding, None);
            held.entered.acquire().await.unwrap().forget();
            assert_eq!(rx.await.unwrap(), (5, ffi::STATUS_DEADLINE_EXCEEDED));
            held.cancelled.acquire().await.unwrap().forget();
            assert_eq!(ep.handles.outstanding(), 0);
            assert_eq!(ep.slabs.outstanding(), 0);
            driver.finish(&ep);
            assert_eq!(parent.wait().await.code, ffi::STATUS_UNAVAILABLE);
            ep.close();
            out.drained().await;
            ep.drained().await;
            assert!(lock(&ep.scopes).is_empty());
            assert_eq!(out.bus_drains.len(), 1);
            ep.bus_drains.close();
            assert!(futures::poll!(Box::pin(ep.bus_drains.wait())).is_pending());
            held.release.add_permits(1);
            ep.bus_drains.wait().await;
            assert!(out.bus_drains.is_empty());
            assert_eq!(held.entered.available_permits(), 0);
        })
        .await
        .unwrap();
    }
}

// A current-thread runtime cannot poll the admission task until we yield.
// This covers cancellation after the ABI has borrowed the payload, before
// dispatch can construct a BusContext, and rejection at the closed endpoint.
#[tokio::test]
async fn close_before_dispatch_and_rejection_reclaim_borrowed_slabs() {
    for enc in [ffi::ENCODING_PROTOBUF, ffi::ENCODING_PROTOJSON] {
        for len in [0, 1, 24 * 1024] {
            let ep = Incoming::for_test(CallOptions::default()).endpoint;
            let held = Arc::new(Held {
                entered: Semaphore::new(0),
                cancelled: Semaphore::new(0),
                release: Semaphore::new(0),
            });
            let dispatch = with_bus(HostRpc::default(), held.clone()).dispatch;
            ep.activate(
                dispatch,
                [(bus::ID, 1)].into_iter().collect(),
                vec![enc as i32],
            );
            let driver = Driver::default();
            let (out, parent) = driver.start(&ep, enc);
            let id = parent.id();
            let rejected = reverse(&ep, id, 1, enc, Some(len));
            assert_eq!(rejected.await.unwrap(), (1, ffi::STATUS_RESOURCE_EXHAUSTED));
            ep.drained().await;
            assert_eq!(ep.slabs.outstanding(), 0);
            let pending = reverse(&ep, id, 2, enc, Some(len));
            assert_eq!(lock(&ep.state).active.len(), 1);
            assert_eq!(ep.slabs.outstanding(), 1);
            ep.close();
            assert_eq!(pending.await.unwrap(), (2, ffi::STATUS_CANCELLED));
            ep.drained().await;
            assert_eq!(ep.slabs.outstanding(), 0);
            let closed = reverse(&ep, id, 3, enc, Some(len));
            assert_eq!(closed.await.unwrap(), (3, ffi::STATUS_UNAVAILABLE));
            assert_eq!(ep.slabs.outstanding(), 0);
            assert_eq!(held.entered.available_permits(), 0);
            driver.finish(&ep);
            assert_eq!(parent.wait().await.code, ffi::STATUS_UNAVAILABLE);
            out.drained().await;
            assert!(lock(&ep.scopes).is_empty());
        }
    }
}

#[tokio::test]
async fn driver_wait_hands_off_queued_and_running_calls_even_on_early_terminal() {
    for enc in [ffi::ENCODING_PROTOBUF, ffi::ENCODING_PROTOJSON] {
        for poll_first in [false, true] {
            for terminal_first in [false, true] {
                let held = Arc::new(Held {
                    entered: Semaphore::new(0),
                    cancelled: Semaphore::new(0),
                    release: Semaphore::new(0),
                });
                let ep = Incoming::for_test(CallOptions::default()).endpoint;
                ep.activate(
                    with_bus(HostRpc::default(), held.clone()).dispatch,
                    [(bus::ID, 1)].into_iter().collect(),
                    vec![enc as i32],
                );
                let driver = Driver::default();
                let (out, parent) = driver.start(&ep, enc);
                let token = parent.id();
                let cancel = CancellationToken::new();
                let mut wait = Box::pin(parent.wait_cancellable(&cancel));
                assert!(futures::poll!(&mut wait).is_pending());
                // A cancelled child must release the slot for the next
                // request without terminating its live driver.
                for id in [3, 4] {
                    let mut child = reverse(&ep, token, id, enc, None);
                    assert!(futures::poll!(&mut wait).is_pending());
                    held.entered.try_acquire().unwrap().forget();
                    ep.cancel(id);
                    held.release.add_permits(1);
                    assert!(futures::poll!(&mut wait).is_pending());
                    held.cancelled.try_acquire().unwrap().forget();
                    assert_eq!(child.try_recv().unwrap(), (id, ffi::STATUS_CANCELLED));
                }
                let first = reverse(&ep, token, 1, enc, None);
                assert_eq!(held.entered.available_permits(), 0);
                if poll_first {
                    assert!(futures::poll!(&mut wait).is_pending());
                    assert_eq!(held.entered.available_permits(), 1);
                    held.entered.acquire().await.unwrap().forget();
                }
                // The second request must make independent progress even
                // though the first is queued or holding the driver's slot.
                let sibling = reverse(&ep, token, 2, enc, None);
                held.entered.acquire().await.unwrap().forget();
                assert_eq!(held.entered.available_permits(), 0);
                if terminal_first {
                    driver.finish(&ep);
                    assert_eq!(wait.await.code, ffi::STATUS_UNAVAILABLE);
                } else {
                    drop(wait);
                    if !poll_first {
                        held.entered.acquire().await.unwrap().forget();
                    }
                    driver.finish(&ep);
                }
                // Work whose parent expired before dispatch is denied;
                // the already running sibling still needs to drain.
                let count = if !poll_first && terminal_first { 1 } else { 2 };
                held.cancelled.acquire_many(count).await.unwrap().forget();
                held.release.add_permits(count as usize);
                assert_eq!(
                    first.await.unwrap(),
                    (
                        1,
                        if count == 1 {
                            ffi::STATUS_PERMISSION_DENIED
                        } else {
                            ffi::STATUS_CANCELLED
                        }
                    )
                );
                assert_eq!(sibling.await.unwrap(), (2, ffi::STATUS_CANCELLED));
                ep.drained().await;
                out.drained().await;
                assert!(lock(&ep.scopes).is_empty());
                assert!(lock(&ep.state).active.is_empty());
            }
        }
    }
}

// Advisory cancellation signals the bundle and reverse-bus borrowers without
// expiring the non-conduit tool scope before its terminal callback.
#[tokio::test]
async fn advisory_cancel_keeps_non_conduit_tool_scope_until_terminal() {
    use crate::tool::{PermissionPlane, PermissionPolicy, ToolCtx};

    let ep = Incoming::for_test(CallOptions::default()).endpoint;
    let driver = Driver::default();
    let table = ffi::BundleTable {
        abi_major: 3,
        struct_size: size_of::<ffi::BundleTable>() as u32,
        ctx: ptr::from_ref(&driver).cast_mut().cast(),
        bootstrap_encoding: ffi::ENCODING_PROTOBUF,
        call: Some(run),
        cancel: None,
        conduit_notify: None,
        grant: None,
        release_handles: None,
        finish: None,
        invoke: None,
        cancel_call: None,
        binary_driver: None,
        json_driver: None,
    };
    let out = Arc::new(Outbound::new(table, run, &ep));
    let expired = CancellationToken::new();
    let tool = Arc::new(ToolScope {
        ctx: ToolCtx::new(
            std::env::temp_dir(),
            PermissionPlane::new(PermissionPolicy::default()).0,
            CancellationToken::new(),
        ),
        name: "test".into(),
        metadata: Default::default(),
        expired: expired.clone(),
        reserve: None,
        extend: None,
        effects: Default::default(),
        reverse_calls: Default::default(),
        permit: Default::default(),
    });
    let scope = Scope {
        session: Some(SessionId::new()),
        ..Scope::for_tool(tool.clone())
    };
    let opts = call_opts(driver::ID, driver::RUN.id.method, ffi::ENCODING_PROTOBUF);
    let call = out
        .invoke_scoped(
            next_call_id().unwrap(),
            opts,
            Payload::default(),
            None,
            Some(scope),
            false,
        )
        .unwrap();
    out.cancel(call.id());
    assert!(!expired.is_cancelled());
    assert!(tool.check_active().is_ok());
    assert!(
        lock(&ep.scopes)[&call.id()]
            .bus_lifetime
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    );
    driver.finish(&ep);
    assert!(expired.is_cancelled());
    assert_eq!(call.wait().await.code, ffi::STATUS_UNAVAILABLE);
}
