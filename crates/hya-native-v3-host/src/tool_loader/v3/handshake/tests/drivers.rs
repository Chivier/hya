//! A real generation with a deliberately untrusted, synchronous ABI extension.
use std::sync::atomic::AtomicUsize;

#[path = "drivers/binary.rs"]
mod binary;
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
            (*out).binary_driver = Some(binary_step);
            (*out).json_driver = Some(json_step);
            (*out).struct_size = if SHORT {
                std::mem::offset_of!(BundleTable, json_driver) as u32 - 1
            } else {
                size_of::<BundleTable>() as u32
            };
        }
    }
    status
}

unsafe extern "C" fn binary_step(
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
            mount_point: None,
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

unsafe extern "C" fn json_step(
    ctx: *mut c_void,
    handle: u64,
    phase: u32,
    status: StatusCode,
    provider: Bytes,
    mut payload: Bytes,
    get: Option<JsonGetFn>,
    emit: BinaryEmitFn,
    user: *mut c_void,
) -> StatusCode {
    if phase == JSON_BEGIN {
        let Some(get) = get else {
            return STATUS_INTERNAL;
        };
        // SAFETY: lookup and text borrow are confined to BEGIN.
        if unsafe { get(user, bytes(b"text"), &mut payload) } != JSON_TEXT {
            return STATUS_UNIMPLEMENTED;
        }
        // SAFETY: valid until this step returns.
        let text = unsafe { slice(payload.ptr, payload.len) };
        if text == Some(b"decline") {
            return STATUS_UNIMPLEMENTED;
        }
        // A slice or earlier loan must still work without moving the
        // backing field. Returning the exact last loan may transfer it.
        if let Some(suffix) = text.and_then(|text| text.strip_prefix(b"sub:")) {
            payload = bytes(suffix);
        }
        if text.is_some_and(|s| s.starts_with(b"first:")) {
            let mut other = bytes(&[]);
            // SAFETY: the first loan remains valid across every lookup.
            if unsafe { get(user, bytes(b"other"), &mut other) } != JSON_TEXT {
                return STATUS_INTERNAL;
            }
        }
        // SAFETY: reuse only the fixture's static route encoder.
        let result = unsafe {
            binary_step(
                ctx,
                handle,
                BINARY_BEGIN,
                bytes(&SCHEMA),
                provider,
                payload,
                emit,
                user,
            )
        };
        if text == Some(b"emit-and-decline") {
            STATUS_UNIMPLEMENTED
        } else {
            result
        }
    } else if phase == JSON_FINISH && get.is_none() {
        // SAFETY: FINISH lends the descriptors for this call.
        unsafe {
            if status == STATUS_UNIMPLEMENTED && provider.len == 0 && payload.len == 0 {
                emit(user, bytes(&[]), bytes(b"provider error"));
                return STATUS_OK;
            }
            match slice(payload.ptr, payload.len) {
                Some(b"bad-utf8") => emit(user, bytes(&[]), bytes(&[0xff])),
                Some(b"double-result") => {
                    emit(user, bytes(&[]), payload);
                    emit(user, bytes(&[]), payload);
                }
                Some(b"decline-after") => return STATUS_UNIMPLEMENTED,
                Some(reply) if reply.len() >= BUS_MAX_PAYLOAD => {
                    emit(user, bytes(&[]), bytes(b"large"));
                }
                Some(b"oversize") => emit(user, bytes(&[]), bytes(&vec![1; JSON_MAX_STDOUT + 1])),
                _ => emit(user, bytes(&[]), payload),
            }
        }
        STATUS_OK
    } else {
        STATUS_INTERNAL
    }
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
        session: Some(SessionId::new()),
        deadline_mono_ns: 0,
        cancel: CancellationToken::new(),
        layer: None,
        call_chain: Default::default(),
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
                payload: if req.payload == b"oversized-provider" {
                    vec![0; BUS_MAX_PAYLOAD + 1]
                } else {
                    req.payload
                },
                prepared_events: Vec::new(),
            })
        })
    }
}
