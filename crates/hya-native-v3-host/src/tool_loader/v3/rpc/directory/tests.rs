#![allow(clippy::unwrap_used)]
use super::*;
use crate::tool_loader::v3::scope::monotonic_ns;
use crate::tool_loader::{
    CallOptions,
    v3::{rpc::call_opts, scope::Scope},
};
use futures::future::BoxFuture;
use hya_domain::domain::SessionId;
use hya_native_v3_wire::{rpc::WireMessage, wire::host::CapabilityMatch};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Peer {
    received: AtomicUsize,
    entered: Notify,
    discovery: Option<DiscoverCapabilitiesResponse>,
    invocation: Option<InvokeCapabilityResponse>,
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
            Ok(self
                .discovery
                .clone()
                .unwrap_or(DiscoverCapabilitiesResponse {
                    selected_index: Some(0),
                    ..Default::default()
                }))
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
            Ok(self.invocation.clone().unwrap_or(InvokeCapabilityResponse {
                payload: req.payload,
                ..Default::default()
            }))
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
    let base = HostRpc::new(
        vec![("legacy", 7, 1)],
        Some(Arc::new(|_, _| {
            Box::pin(async { Reply::status(STATUS_ABORTED) })
        })),
    );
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
    assert_eq!(ctx.session, Some(session));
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

fn encoded(enc: u32, message: impl WireMessage) -> Payload {
    Packet::new(message).encode(enc).unwrap()
}

// Adjust only an ASCII string in an otherwise decodable message. In this
// range both protobuf length prefixes and JSON field names have fixed cost.
fn sized<T: WireMessage + Clone>(enc: u32, bytes: usize, build: impl Fn(String) -> T) -> T {
    let trial = encoded(enc, build("x".repeat(bytes)));
    let overhead = trial.message.len() - bytes;
    let message = build("x".repeat(bytes - overhead));
    assert_eq!(encoded(enc, message.clone()).message.len(), bytes);
    message
}

async fn check_limits(
    enc: u32,
    method: u32,
    peer: Peer,
    request: Payload,
    admit: bool,
    expected: Option<Payload>,
) {
    let peer = Arc::new(peer);
    let dispatch = with_bus(HostRpc::default(), peer.clone()).dispatch.unwrap();
    let reply = dispatch(incoming(method, enc), request).await;
    assert_eq!(peer.received.load(Ordering::SeqCst), usize::from(admit));
    assert_eq!(
        reply.payload.attachments.len(),
        expected.as_ref().map_or(0, |p| p.attachments.len())
    );
    assert!(reply.detail.is_empty());
    if let Some(expected) = expected {
        assert_eq!(reply.code, STATUS_OK);
        assert_eq!(reply.payload.message, expected.message);
        for (got, want) in reply.payload.attachments.iter().zip(&expected.attachments) {
            use hya_native_v3_wire::codec::CodecAttachment;
            assert_eq!(got.media(), want.media());
            assert_eq!(got.bytes(), want.bytes());
        }
    } else {
        assert_eq!(reply.code, STATUS_RESOURCE_EXHAUSTED);
        assert!(reply.payload.message.is_empty());
    }
}

#[tokio::test]
async fn decoded_payload_limits_are_independent_in_both_directions() {
    const MAX: usize = 24 * 1024;
    for enc in [ENCODING_PROTOBUF, ENCODING_PROTOJSON] {
        for input in [MAX - 1, MAX, MAX + 1] {
            for output in [MAX - 1, MAX, MAX + 1] {
                let request = InvokeCapabilityRequest {
                    payload: vec![0xff; input],
                    ..Default::default()
                };
                let response = InvokeCapabilityResponse {
                    payload: vec![0xfe; output],
                    ..Default::default()
                };
                let expected = (input <= MAX)
                    .then(|| bus::pack(response.clone()).unwrap().encode(enc).unwrap());
                let peer = Peer {
                    invocation: Some(response),
                    ..Default::default()
                };
                check_limits(
                    enc,
                    directory::INVOKE.id.method,
                    peer,
                    encoded(enc, request),
                    input <= MAX,
                    expected,
                )
                .await;
            }
        }
    }
}

#[tokio::test]
async fn encoded_control_limits_apply_to_discover_and_invoke_in_both_directions() {
    const MAX: usize = 64 * 1024;
    for enc in [ENCODING_PROTOBUF, ENCODING_PROTOJSON] {
        for input in [MAX - 1, MAX, MAX + 1] {
            for output in [MAX - 1, MAX, MAX + 1] {
                let request = sized(enc, input, |id| DiscoverCapabilitiesRequest {
                    preferred_provider: Some(id),
                    ..Default::default()
                });
                let response = sized(enc, output, |provider| DiscoverCapabilitiesResponse {
                    matches: vec![CapabilityMatch {
                        provider,
                        spec: None,
                    }],
                    selected_index: Some(0),
                });
                let expected =
                    (input <= MAX && output <= MAX).then(|| encoded(enc, response.clone()));
                let peer = Peer {
                    discovery: Some(response),
                    ..Default::default()
                };
                check_limits(
                    enc,
                    directory::DISCOVER.id.method,
                    peer,
                    encoded(enc, request),
                    input <= MAX,
                    expected,
                )
                .await;

                let request = sized(enc, input, |id| InvokeCapabilityRequest {
                    preferred_provider: Some(id),
                    payload: vec![1],
                    ..Default::default()
                });
                let response = sized(enc, output, |provider| InvokeCapabilityResponse {
                    served_by: Some(CapabilityMatch {
                        provider,
                        spec: None,
                    }),
                    payload: vec![2],
                    prepared_events: Vec::new(),
                });
                let expected =
                    (input <= MAX && output <= MAX).then(|| encoded(enc, response.clone()));
                let peer = Peer {
                    invocation: Some(response),
                    ..Default::default()
                };
                check_limits(
                    enc,
                    directory::INVOKE.id.method,
                    peer,
                    encoded(enc, request),
                    input <= MAX,
                    expected,
                )
                .await;
            }
        }
    }
}

#[tokio::test]
async fn even_an_empty_attachment_rejects_an_otherwise_valid_frame_before_dispatch() {
    for enc in [ENCODING_PROTOBUF, ENCODING_PROTOJSON] {
        for data in [vec![], vec![1]] {
            for (method, mut request) in [
                (
                    directory::DISCOVER.id.method,
                    encoded(enc, DiscoverCapabilitiesRequest::default()),
                ),
                (
                    directory::INVOKE.id.method,
                    encoded(
                        enc,
                        InvokeCapabilityRequest {
                            payload: vec![1],
                            ..Default::default()
                        },
                    ),
                ),
            ] {
                request
                    .attach(Attachment::Bytes {
                        media: 0,
                        data: data.clone(),
                    })
                    .unwrap();
                check_limits(enc, method, Peer::default(), request, false, None).await;
            }
        }
    }
}

// The two independent limits can interact, especially when protojson
// expands a bytes field into base64. Keep all four dimensions independent.
#[tokio::test]
async fn invoke_payload_and_control_frame_cross_product() {
    const MAX: usize = 24 * 1024;
    let payloads = [MAX - 1, MAX, MAX + 1];
    let frames = [
        HOST_MESSAGE_BYTES - 1,
        HOST_MESSAGE_BYTES,
        HOST_MESSAGE_BYTES + 1,
    ];
    for enc in [ENCODING_PROTOBUF, ENCODING_PROTOJSON] {
        for input in payloads {
            for request_len in frames {
                let request = sized(enc, request_len, |id| InvokeCapabilityRequest {
                    preferred_provider: Some(id),
                    payload: vec![0xff; input],
                    ..Default::default()
                });
                let admit = request_len <= HOST_MESSAGE_BYTES && input <= MAX;
                for output in payloads {
                    for reply_len in frames {
                        let mut response =
                            sized(enc, reply_len, |provider| InvokeCapabilityResponse {
                                served_by: Some(CapabilityMatch {
                                    provider,
                                    spec: None,
                                }),
                                payload: vec![0xfe; if output <= MAX { output } else { 0 }],
                                prepared_events: Vec::new(),
                            });
                        response.payload.resize(output, 0xfe);
                        let expected = (admit && reply_len <= HOST_MESSAGE_BYTES)
                            .then(|| bus::pack(response.clone()).unwrap().encode(enc).unwrap());
                        check_limits(
                            enc,
                            directory::INVOKE.id.method,
                            Peer {
                                invocation: Some(response),
                                ..Default::default()
                            },
                            encoded(enc, request.clone()),
                            admit,
                            expected,
                        )
                        .await;
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn attached_bodies_roundtrip_once_while_routing_stays_small() {
    for enc in [ENCODING_PROTOBUF, ENCODING_PROTOJSON] {
        let peer = Arc::new(Peer::default());
        let dispatch = with_bus(HostRpc::default(), peer.clone()).dispatch.unwrap();
        for (i, size) in [BINARY_MAX_PAYLOAD, BINARY_MAX_PAYLOAD + 1, 256 * 1024]
            .into_iter()
            .enumerate()
        {
            let payload: Vec<_> = (0..size).map(|x| x as u8).collect();
            let request = bus::pack(InvokeCapabilityRequest {
                payload: payload.clone(),
                ..Default::default()
            })
            .unwrap()
            .encode(enc)
            .unwrap();
            let count = usize::from(size > BINARY_MAX_PAYLOAD);
            assert_eq!(request.attachments.len(), count);
            if count > 0 {
                assert!(request.message.len() < 128);
            }
            let reply = dispatch(incoming(directory::INVOKE.id.method, enc), request).await;
            assert_eq!(reply.code, STATUS_OK);
            assert_eq!(reply.payload.attachments.len(), count);
            assert_eq!(peer.received.load(Ordering::SeqCst), i + 1);
            let response = reply
                .payload
                .decode::<InvokeCapabilityResponse>(enc)
                .unwrap();
            assert_eq!(bus::unpack(response).unwrap().payload, payload);
        }
    }
}

#[tokio::test]
async fn malformed_or_unbudgeted_attachments_never_reach_the_provider() {
    let method = directory::INVOKE.id.method;
    let enc = ENCODING_PROTOBUF;
    for (inline, media, size, count) in [
        (1, MEDIA_OPAQUE, BINARY_MAX_PAYLOAD + 1, 1),
        (0, MEDIA_JSON, BINARY_MAX_PAYLOAD + 1, 1),
        (0, MEDIA_OPAQUE, BINARY_MAX_PAYLOAD, 1),
        (0, MEDIA_OPAQUE, BINARY_MAX_PAYLOAD + 1, 2),
        (0, MEDIA_OPAQUE, BUS_MAX_PAYLOAD + 1, 1),
    ] {
        let mut req = encoded(
            enc,
            InvokeCapabilityRequest {
                payload: vec![1; inline],
                ..Default::default()
            },
        );
        for _ in 0..count {
            req.attach(Attachment::Bytes {
                media,
                data: vec![1; size],
            })
            .unwrap();
        }
        check_limits(enc, method, Peer::default(), req, false, None).await;
    }
}

#[tokio::test]
async fn sessionless_mount_point_calls_succeed_while_unknown_tokens_fail() {
    let peer = Arc::new(Peer::default());
    let dispatch = with_bus(HostRpc::default(), peer.clone()).dispatch.unwrap();
    let enc = ENCODING_PROTOBUF;
    let discover_req = || {
        encoded(
            enc,
            DiscoverCapabilitiesRequest {
                mount_point: Some("hya.api/agent-channels".into()),
                ..Default::default()
            },
        )
    };
    // context_token == 0 (Service::start / background worker) succeeds on mount_point.
    let mut call = Incoming::for_test(call_opts(directory::ID, directory::DISCOVER.id.method, enc));
    call.options.context_token = 0;
    assert_eq!(dispatch(call, discover_req()).await.code, STATUS_OK);

    // Live scope with session == None succeeds on mount_point.
    let call = incoming(directory::DISCOVER.id.method, enc);
    call.set_test_scope(Scope::default());
    assert_eq!(dispatch(call, discover_req()).await.code, STATUS_OK);

    // Unknown/forged non-zero token is still rejected even with mount_point.
    let mut call = incoming(directory::DISCOVER.id.method, enc);
    call.options.context_token = 999;
    assert_eq!(
        dispatch(call, discover_req()).await.code,
        STATUS_PERMISSION_DENIED
    );

    // Invoke with mount_point (and exact == None) succeeds sessionless.
    let invoke_req = encoded(
        enc,
        InvokeCapabilityRequest {
            mount_point: Some("hya.api/multi-agent".into()),
            payload: b"{}".to_vec(),
            ..Default::default()
        },
    );
    let mut call = Incoming::for_test(call_opts(directory::ID, directory::INVOKE.id.method, enc));
    call.options.context_token = 0;
    assert_eq!(dispatch(call, invoke_req).await.code, STATUS_OK);
    assert_eq!(peer.received.load(Ordering::SeqCst), 3);
}
