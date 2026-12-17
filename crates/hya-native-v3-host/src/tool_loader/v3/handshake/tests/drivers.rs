//! A real generation with a deliberately untrusted, synchronous ABI extension.
use std::sync::atomic::AtomicUsize;

#[path = "drivers/json.rs"]
mod json;

use super::*;
use crate::tool_loader::{BUS_INTERFACE, BusContext, BusHost, with_bus};
use ffi::*;
use futures::future::BoxFuture;
use hya_native_v3_wire::{
    bundle_runtime::{self, Config, Response},
    domain::SessionId,
    rpc::CallError,
    wire::host::{
        CapabilityMatch, DiscoverCapabilitiesRequest, DiscoverCapabilitiesResponse,
        InvokeCapabilityRequest, InvokeCapabilityResponse,
    },
};
use prost::Message;
use tokio_util::sync::CancellationToken;

const SCHEMA: [u8; 32] = [5; 32];
const ID: &str = "test/binary";

unsafe extern "C" fn entry<const SHORT: bool>(
    host: *const HostTable,
    out: *mut BundleTable,
) -> StatusCode {
    // SAFETY: enter supplies an initialized output allocation for this host.
    let status = unsafe {
        bundle_runtime::enter(ID, host, out, || Config {
            concurrency: Concurrency::Concurrent,
            bootstrap_encoding: ENCODING_PROTOBUF,
            dispatch: Box::new(|req| {
                Box::pin(async move {
                    match req.method {
                        dispatch::HANDSHAKE_DESCRIBE => Response::ok(
                            DescribeResponse {
                                bundle_id: ID.into(),
                                bundle_version: "1.0.0".into(),
                                encodings: vec![ENCODING_PROTOBUF as i32],
                                concurrency: Concurrency::Concurrent as i32,
                                optional: vec![InterfaceRequirement {
                                    interface: BUS_INTERFACE.0.into(),
                                    min_revision: 1,
                                    ..Default::default()
                                }],
                                exports: vec![Export {
                                    interface: "hya.native.v3.bundle.Driver".into(),
                                    interface_id: dispatch::INTERFACE_DRIVER,
                                    revision: 1,
                                    handle: 42,
                                    name: "typed".into(),
                                    ..Default::default()
                                }],
                                ..Default::default()
                            }
                            .encode_to_vec(),
                        ),
                        dispatch::HANDSHAKE_NEGOTIATE => Response::ok(vec![]),
                        _ => Response::status(STATUS_UNIMPLEMENTED),
                    }
                })
            }),
        })
    };
    if status == STATUS_OK {
        // Leave a non-null sentinel past an advertised short table to test the loader's gate.
        unsafe {
            (*out).binary_driver = Some(step);
            (*out).json_driver = Some(json::step);
            (*out).struct_size = if SHORT {
                std::mem::offset_of!(BundleTable, json_driver) as u32 - 1
            } else {
                size_of::<BundleTable>() as u32
            };
        }
    }
    status
}

unsafe extern "C" fn step(
    _: *mut c_void,
    handle: u64,
    phase: u32,
    schema: Bytes,
    provider: Bytes,
    payload: Bytes,
    emit: BinaryEmitFn,
    user: *mut c_void,
) -> StatusCode {
    // SAFETY: the host lends all descriptors until this step returns.
    let Some(data) = (unsafe { slice(payload.ptr, payload.len) }) else {
        return STATUS_INVALID_ARGUMENT;
    };
    if handle != 42 || schema.len != 32 {
        return STATUS_INTERNAL;
    }
    let mut output = payload;
    let mut route = Vec::new();
    if phase == BINARY_BEGIN && provider.len == 0 {
        route = InvokeCapabilityRequest {
            exact: Some(wire::CapabilitySpec {
                namespace: "test".into(),
                operation: "op".into(),
                major: 1,
                revision: 1,
                schema_sha256: SCHEMA.to_vec(),
            }),
            preferred_provider: Some("test/service".into()),
            payload: if data == b"embedded" {
                vec![1]
            } else {
                Vec::new()
            },
        }
        .encode_to_vec();
        match data {
            b"none" => return STATUS_OK,
            b"malformed" => route = vec![0xff],
            b"null" => output.ptr = ptr::null(),
            b"limit" => route.resize(BINARY_MAX_ROUTE + 1, 0),
            b"twice" => unsafe { emit(user, bytes(&route), output) },
            _ => {}
        }
    } else if phase == BINARY_FINISH
        && unsafe { slice(provider.ptr, provider.len) } == Some(b"test/service")
    {
        match data {
            b"invalid-finish" => route.push(1),
            b"transform" => output = bytes(b"transformed"),
            _ => {}
        }
    } else {
        return STATUS_INTERNAL;
    }
    unsafe { emit(user, bytes(&route), output) };
    STATUS_OK
}

fn load<const SHORT: bool>(grant: bool) -> LoadedV3 {
    let rpc = if grant {
        with_bus(HostRpc::default(), Arc::new(Directory::default()))
    } else {
        HostRpc::default()
    };
    load_entry(
        entry::<SHORT>,
        ID,
        "1.0.0",
        false,
        rpc,
        BOOTSTRAP_TIMEOUT,
        Some(&crate::bundle::NativeV3Metadata {
            optional_interfaces: vec![requirement(BUS_INTERFACE.1, 1)],
            ..Default::default()
        }),
    )
    .unwrap()
}

fn context() -> BusContext {
    BusContext {
        session: SessionId::new(),
        deadline_mono_ns: 0,
        cancel: CancellationToken::new(),
    }
}

#[derive(Default)]
struct Directory {
    calls: AtomicUsize,
    child: Mutex<Option<CancellationToken>>,
    resumed_on: Mutex<Option<tokio::runtime::Id>>,
    resumed: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
impl BusHost for Directory {
    fn discover<'a>(
        &'a self,
        _: BusContext,
        _: DiscoverCapabilitiesRequest,
    ) -> BoxFuture<'a, Result<DiscoverCapabilitiesResponse, CallError>> {
        unreachable!()
    }
    fn invoke<'a>(
        &'a self,
        ctx: BusContext,
        req: InvokeCapabilityRequest,
    ) -> BoxFuture<'a, Result<InvokeCapabilityResponse, CallError>> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move {
            if req.payload == b"refuse" {
                return Err(STATUS_UNIMPLEMENTED.into());
            }
            if req.payload == b"hold" {
                *lock(&self.child) = Some(ctx.cancel.clone());
                let before = crate::tool::deadline::current();
                ctx.cancel.cancelled().await;
                assert_eq!(
                    before.as_ref().map(Arc::as_ptr),
                    crate::tool::deadline::current().as_ref().map(Arc::as_ptr)
                );
                *lock(&self.resumed_on) = Some(tokio::runtime::Handle::current().id());
                self.resumed.notify_one();
                self.release.notified().await;
            }
            Ok(InvokeCapabilityResponse {
                served_by: Some(CapabilityMatch {
                    provider: if req.payload == b"wrong" {
                        "other/provider"
                    } else {
                        "test/service"
                    }
                    .into(),
                    spec: req.exact,
                }),
                payload: req.payload,
            })
        })
    }
}

#[tokio::test]
async fn binary_requires_full_slot_directory_grant_and_declared_handle() {
    let peer = Arc::new(Directory::default());
    for (loaded, handle, code) in [
        (load::<true>(true), 42, STATUS_UNIMPLEMENTED),
        (load::<false>(false), 42, STATUS_PERMISSION_DENIED),
        (load::<false>(true), 43, STATUS_NOT_FOUND),
    ] {
        let err = loaded
            .client()
            .run_binary_driver(handle, context(), SCHEMA, vec![], peer.clone())
            .await
            .unwrap_err();
        assert_eq!(err.code, code);
        assert_eq!(loaded.shutdown().await.finish_status, Some(STATUS_OK));
    }
    assert_eq!(peer.calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn binary_checks_both_steps_and_reuses_unchanged_input() {
    let loaded = load::<false>(true);
    let client = loaded.client();
    let peer = Arc::new(Directory::default());
    let run =
        |schema, payload| client.run_binary_driver(42, context(), schema, payload, peer.clone());
    for (p, code) in [
        ("none", STATUS_DATA_LOSS),
        ("twice", STATUS_DATA_LOSS),
        ("null", STATUS_DATA_LOSS),
        ("embedded", STATUS_DATA_LOSS),
        ("malformed", STATUS_DATA_LOSS),
        ("limit", STATUS_RESOURCE_EXHAUSTED),
    ] {
        assert_eq!(
            run(SCHEMA, p.as_bytes().to_vec()).await.unwrap_err().code,
            code
        );
    }
    assert_eq!(
        run([7; 32], vec![]).await.unwrap_err().code,
        STATUS_INVALID_ARGUMENT
    );
    assert_eq!(
        run(SCHEMA, vec![0; BINARY_MAX_PAYLOAD + 1])
            .await
            .unwrap_err()
            .code,
        STATUS_RESOURCE_EXHAUSTED
    );
    assert_eq!(peer.calls.load(Ordering::Relaxed), 0);
    for p in ["wrong", "invalid-finish"] {
        assert_eq!(
            run(SCHEMA, p.as_bytes().to_vec()).await.unwrap_err().code,
            STATUS_DATA_LOSS
        );
    }
    let data = vec![0xff; BINARY_MAX_PAYLOAD];
    let addr = data.as_ptr();
    let response = run(SCHEMA, data).await.unwrap();
    assert_eq!(response.payload.as_ptr(), addr);
    assert_eq!(response.payload, vec![0xff; BINARY_MAX_PAYLOAD]);
    assert_eq!(
        run(SCHEMA, b"transform".to_vec()).await.unwrap().payload,
        b"transformed"
    );
    assert_eq!(peer.calls.load(Ordering::Relaxed), 4);
    assert_eq!(loaded.shutdown().await.finish_status, Some(STATUS_OK));
    assert_eq!(
        run(SCHEMA, Vec::new()).await.unwrap_err().code,
        STATUS_UNAVAILABLE
    );
}

#[tokio::test]
async fn binary_drop_and_shutdown_cancel_only_child_and_drain_before_finish() {
    let loaded = load::<false>(true);
    let client = loaded.client();
    let peer = Arc::new(Directory::default());
    let parent = context();
    let run = || {
        Box::pin(client.run_binary_driver(
            42,
            parent.clone(),
            SCHEMA,
            b"hold".to_vec(),
            peer.clone(),
        ))
    };
    {
        let _ambient = crate::tool::deadline::install_scoped(Duration::from_secs(30));
        let mut dropped = run();
        assert!(futures::poll!(&mut dropped).is_pending());
        std::thread::scope(|scope| {
            scope.spawn(move || {
                assert!(tokio::runtime::Handle::try_current().is_err());
                drop(dropped);
            });
        });
    }
    assert!(lock(&peer.child).take().unwrap().is_cancelled());
    assert_eq!(client.pending_bus_drains(), 1);
    tokio::time::timeout(Duration::from_secs(3), peer.resumed.notified())
        .await
        .unwrap();
    let resumed = lock(&peer.resumed_on).take().unwrap();
    assert_eq!(resumed, client.outbound.runtime.id());
    assert_ne!(resumed, tokio::runtime::Handle::current().id());
    assert!(futures::poll!(Box::pin(client.outbound.drained())).is_pending());
    peer.release.notify_one();
    tokio::time::timeout(Duration::from_secs(3), client.outbound.drained())
        .await
        .unwrap();
    assert!(!parent.cancel.is_cancelled());
    let mut running = run();
    assert!(futures::poll!(&mut running).is_pending());
    let mut shutdown = Box::pin(loaded.shutdown());
    assert!(futures::poll!(&mut shutdown).is_pending());
    assert!(lock(&peer.child).take().unwrap().is_cancelled());
    assert!(futures::poll!(&mut running).is_pending());
    assert!(futures::poll!(Box::pin(client.outbound.drained())).is_pending());
    peer.release.notify_one();
    assert_eq!(running.await.unwrap_err().code, STATUS_CANCELLED);
    assert_eq!(shutdown.await.finish_status, Some(STATUS_OK));
    assert_eq!(client.pending_bus_drains(), 0);
    assert!(!parent.cancel.is_cancelled());
}

#[tokio::test]
async fn binary_deadline_returns_early_but_retains_lease_until_provider_terminal() {
    let loaded = load::<false>(true);
    let client = loaded.client();
    let peer = Arc::new(Directory::default());
    let mut parent = context();
    parent.deadline_mono_ns = 1;
    assert_eq!(
        client
            .run_binary_driver(42, parent.clone(), SCHEMA, vec![], peer.clone())
            .await
            .unwrap_err()
            .code,
        STATUS_DEADLINE_EXCEEDED
    );
    assert_eq!(peer.calls.load(Ordering::Relaxed), 0);
    parent.deadline_mono_ns = crate::tool_loader::v3::scope::monotonic_ns() + 100_000_000;
    let mut run = Box::pin(client.run_binary_driver(
        42,
        parent.clone(),
        SCHEMA,
        b"hold".to_vec(),
        peer.clone(),
    ));
    assert!(futures::poll!(&mut run).is_pending());
    let child = lock(&peer.child).take().unwrap();
    let error = tokio::time::timeout(Duration::from_secs(3), run)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code, STATUS_DEADLINE_EXCEEDED);
    assert!(child.is_cancelled());
    assert!(!parent.cancel.is_cancelled());
    assert_eq!(client.pending_bus_drains(), 1);
    assert!(futures::poll!(Box::pin(client.outbound.drained())).is_pending());
    let mut shutdown = Box::pin(loaded.shutdown());
    assert!(futures::poll!(&mut shutdown).is_pending());
    peer.release.notify_one();
    assert_eq!(shutdown.await.finish_status, Some(STATUS_OK));
    assert_eq!(client.pending_bus_drains(), 0);
    assert_eq!(peer.calls.load(Ordering::Relaxed), 1);
}

#[test]
fn binary_context_uses_the_earlier_budget_and_keeps_expired_deadlines() {
    let mut ctx = context();
    assert!(ctx.remaining().is_none());
    let _clock = crate::tool::deadline::install_scoped(Duration::from_secs(30));
    ctx.deadline_mono_ns = u64::MAX;
    ctx.inherit_deadline();
    assert!(ctx.remaining().unwrap() <= Duration::from_secs(30));
    ctx.deadline_mono_ns = 1;
    ctx.inherit_deadline();
    assert_eq!(ctx.deadline_mono_ns, 1);
    assert_eq!(ctx.remaining(), Some(Duration::ZERO));
}
