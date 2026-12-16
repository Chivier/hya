#![allow(clippy::unwrap_used)]
use super::*;
use crate::tool_loader::{
    CallOptions,
    v3::{control::Scope, rpc::call_opts},
};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

#[derive(Default)]
struct Peer {
    received: AtomicUsize,
    entered: Notify,
}

impl BusHost for Peer {
    fn discover<'a>(
        &'a self,
        ctx: BusContext,
        _: DiscoverCapabilitiesRequest,
    ) -> BoxFuture<'a, Result<DiscoverCapabilitiesResponse, CallError>> {
        self.received.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            ctx.check()?;
            Ok(DiscoverCapabilitiesResponse {
                selected_index: Some(0),
                ..Default::default()
            })
        })
    }

    fn invoke<'a>(
        &'a self,
        ctx: BusContext,
        req: InvokeCapabilityRequest,
    ) -> BoxFuture<'a, Result<InvokeCapabilityResponse, CallError>> {
        self.received.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if req.payload.is_empty() {
                self.entered.notify_one();
                ctx.cancel.cancelled().await;
                ctx.check()?;
            }
            Ok(InvokeCapabilityResponse {
                payload: req.payload,
                ..Default::default()
            })
        })
    }
}

fn incoming(method: u32, enc: u32) -> Incoming {
    let call = Incoming::for_test(CallOptions {
        context_token: 27,
        ..call_opts(directory::ID, method, enc)
    });
    call.set_test_scope(Scope {
        session: Some(SessionId::new()),
        ..Default::default()
    });
    call
}

#[tokio::test]
async fn opt_in_preserves_legacy_dispatch_and_both_codecs() {
    let peer = Arc::new(Peer::default());
    let base = HostRpc {
        interfaces: vec![("legacy", 7, 1)],
        dispatch: Some(Arc::new(|_, _| {
            Box::pin(async { Reply::status(STATUS_ABORTED) })
        })),
    };
    let bus = with_bus(base, peer.clone());
    assert_eq!(bus.interfaces, [("legacy", 7, 1), BUS_INTERFACE]);
    let dispatch = bus.dispatch.unwrap();
    let legacy = Incoming::for_test(call_opts(7, 1, ENCODING_PROTOBUF));
    assert_eq!(
        dispatch(legacy, Payload::default()).await.code,
        STATUS_ABORTED
    );
    for enc in [ENCODING_PROTOBUF, ENCODING_PROTOJSON] {
        let call = incoming(directory::DISCOVER.id.method, enc);
        let req = Packet::new(DiscoverCapabilitiesRequest::default())
            .encode(enc)
            .unwrap();
        let res = dispatch(call, req).await;
        assert_eq!(res.code, STATUS_OK);
        assert_eq!(
            res.payload
                .decode::<DiscoverCapabilitiesResponse>(enc)
                .unwrap()
                .message
                .selected_index,
            Some(0)
        );
        let call = incoming(directory::INVOKE.id.method, enc);
        let msg = vec![0xff; 24 * 1024];
        let req = Packet::new(InvokeCapabilityRequest {
            payload: msg.clone(),
            ..Default::default()
        })
        .encode(enc)
        .unwrap();
        let res = dispatch(call, req).await;
        assert_eq!(res.code, STATUS_OK);
        assert_eq!(
            res.payload
                .decode::<InvokeCapabilityResponse>(enc)
                .unwrap()
                .message
                .payload,
            msg
        );
    }
    assert_eq!(peer.received.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn denies_invalid_callers_and_oversize_before_backend_dispatch() {
    let peer = Arc::new(Peer::default());
    let dispatch = with_bus(HostRpc::default(), peer.clone()).dispatch.unwrap();
    let method = directory::DISCOVER.id.method;
    let mut call = incoming(method, ENCODING_PROTOBUF);
    call.grant_revision = 0;
    assert_eq!(
        dispatch(call, Payload::default()).await.code,
        STATUS_UNIMPLEMENTED
    );
    let mut call = incoming(method, ENCODING_PROTOBUF);
    call.options.deadline_mono_ns = 1;
    assert_eq!(
        dispatch(call, Payload::default()).await.code,
        STATUS_DEADLINE_EXCEEDED
    );
    for token in [0, 27, 99] {
        let mut call = incoming(method, ENCODING_PROTOBUF);
        call.set_test_scope(Scope::default());
        call.options.context_token = token;
        assert_eq!(
            dispatch(call, Payload::default()).await.code,
            STATUS_PERMISSION_DENIED
        );
    }
    let mut invalid = Payload::default();
    invalid
        .attach(Attachment::Bytes {
            media: 0,
            data: vec![],
        })
        .unwrap();
    let large = Packet::new(InvokeCapabilityRequest {
        payload: vec![1; 24 * 1024 + 1],
        ..Default::default()
    })
    .encode(ENCODING_PROTOBUF)
    .unwrap();
    for req in [
        invalid,
        large,
        Payload::new(vec![0; HOST_MESSAGE_BYTES + 1]),
    ] {
        let call = incoming(directory::INVOKE.id.method, ENCODING_PROTOBUF);
        assert_eq!(dispatch(call, req).await.code, STATUS_RESOURCE_EXHAUSTED);
    }
    assert_eq!(peer.received.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn parent_expiry_interrupts_a_running_child_without_extending_deadline() {
    let peer = Arc::new(Peer::default());
    let dispatch = with_bus(HostRpc::default(), peer.clone()).dispatch.unwrap();
    let lifetime = CancellationToken::new();
    let session = SessionId::new();
    let mut call = incoming(directory::INVOKE.id.method, ENCODING_PROTOBUF);
    call.options.deadline_mono_ns = u64::MAX;
    let deadline = monotonic_ns() + 10_000_000_000;
    call.set_test_scope(Scope {
        session: Some(session),
        deadline_mono_ns: deadline,
        bus_lifetime: Some(lifetime.clone()),
        ..Default::default()
    });
    let ctx = call.bus_context().unwrap();
    assert_eq!(ctx.session, session);
    assert_eq!(ctx.deadline_mono_ns, deadline);
    let task = tokio::spawn(dispatch(call, Payload::default()));
    tokio::time::timeout(Duration::from_secs(3), peer.entered.notified())
        .await
        .unwrap();
    lifetime.cancel();
    assert!(ctx.cancel.is_cancelled());
    let res = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(res.code, STATUS_CANCELLED);
    assert_eq!(peer.received.load(Ordering::SeqCst), 1);
}
