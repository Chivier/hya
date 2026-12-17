//! Exercise the SDK through the same C table a host receives.
use std::ffi::c_void;
use std::ptr;
use std::sync::mpsc::{self, Sender};

use hya_bundle_sdk::dispatch::{self, bundle::driver, host::capability_directory};
use hya_bundle_sdk::wire::{
    bundle::{RunRequest, RunResponse},
    handshake::{DescribeResponse, Export, InterfaceGrant, NegotiateRequest},
};
use hya_bundle_sdk::{AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router, bus};
use hya_native_v3_wire::ffi::*;

struct Client<const BINARY: bool, const JSON: bool>;

impl<const BINARY: bool, const JSON: bool> BundleAuthor for Client<BINARY, JSON> {
    fn new() -> Self {
        Self
    }

    fn describe(&self) -> DescribeResponse {
        DescribeResponse {
            optional: vec![bus::requirement()],
            exports: vec![Export {
                interface: "hya.native.v3.bundle.Driver".into(),
                interface_id: driver::ID,
                revision: driver::REVISION,
                name: "binary".into(),
                handle: 1,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn route(router: &mut Router<Self>) {
        hya_bundle_sdk::register_interface!(router, driver);
        if JSON {
            for handle in [1, 2] {
                router.json_driver(
                    handle,
                    super::spec(1),
                    Some("example/service".into()),
                    |args| {
                        if args.boolean("exact") != Some(true) || args.contains_key("provider") {
                            return None;
                        }
                        Some(args.text("text")?.as_bytes().into())
                    },
                    |reply| match reply {
                        Ok((provider, bytes)) => {
                            let text = std::str::from_utf8(bytes).map_err(|_| STATUS_DATA_LOSS)?;
                            Ok(format!("{provider}/{text}"))
                        }
                        Err(code) => Ok(format!("error {code}")),
                    },
                );
            }
        }
        if BINARY {
            router.binary_driver(
                1,
                super::spec(1),
                Some("example/service".into()),
                |input| match input {
                    b"panic" => panic!("contained"),
                    b"fail" => Err(STATUS_ABORTED.into()),
                    b"big" => Ok(vec![0; BINARY_MAX_PAYLOAD + 1].into()),
                    other => Ok(other.into()),
                },
                |id, reply| {
                    let mut result = id.as_bytes().to_vec();
                    result.extend_from_slice(reply);
                    Ok(result.into())
                },
            );
            // An internal registration cannot mint an exported handle.
            router.binary_driver(
                2,
                super::spec(1),
                None,
                |p| Ok(p.into()),
                |_, p| Ok(p.into()),
            );
        }
    }
}

impl<const BINARY: bool, const JSON: bool> driver::Handler<CallContext<'_>, AttachmentData>
    for Client<BINARY, JSON>
{
    async fn run(
        &self,
        _: &CallContext<'_>,
        _: Packet<RunRequest, AttachmentData>,
    ) -> Result<Packet<RunResponse, AttachmentData>, CallError> {
        Ok(Packet::new(RunResponse::default()))
    }
}

unsafe extern "C" fn unused(
    _: *mut c_void,
    _: *const CallHeader,
    _: CompleteFn,
    _: *mut c_void,
    _: Option<FrameFn>,
    _: *mut Cancel,
) {
}

pub(super) fn open<const BINARY: bool, const JSON: bool>(size: usize) -> BundleTable {
    // SAFETY: All fields of both tables are scalars, pointers or nullable
    // functions. The host has no ctx and serves no reverse requests.
    unsafe {
        let mut host: HostTable = std::mem::zeroed();
        host.struct_size = size_of::<HostTable>() as u32;
        host.abi_major = ABI_MAJOR;
        host.call = Some(unused);
        let mut table: BundleTable = std::mem::zeroed();
        table.struct_size = size as u32;
        assert_eq!(
            hya_bundle_sdk::__private::enter::<Client<BINARY, JSON>>(
                "example/client",
                "1.0",
                &host,
                &mut table
            ),
            STATUS_OK
        );
        table
    }
}

pub(super) fn view(buf: &[u8]) -> Bytes {
    Bytes {
        ptr: buf.as_ptr(),
        len: buf.len(),
    }
}

unsafe extern "C" fn done(
    user: *mut c_void,
    _: u64,
    status: *const Status,
    _: Bytes,
    _: *const Attachments,
) {
    // SAFETY: negotiate transfers this sender to its unique terminal callback.
    let tx = unsafe { Box::from_raw(user.cast::<Sender<u32>>()) };
    let _ = tx.send(unsafe { (*status).code });
}

pub(super) fn negotiate(t: &BundleTable, granted: bool) {
    let enc = ENCODING_PROTOBUF;
    let mut req = NegotiateRequest {
        encoding: enc as i32,
        encodings: vec![enc as i32],
        ..Default::default()
    };
    if granted {
        req.granted.push(InterfaceGrant {
            interface: bus::requirement().interface,
            interface_id: capability_directory::ID,
            revision: capability_directory::REVISION,
        });
    }
    let msg = Packet::<_, ()>::new(req).encode(enc).unwrap().message;
    let header = CallHeader {
        struct_size: size_of::<CallHeader>() as u32,
        call_id: 1,
        interface_id: dispatch::INTERFACE_HANDSHAKE,
        method_id: dispatch::HANDSHAKE_NEGOTIATE,
        encoding: enc,
        deadline_mono_ns: 0,
        budget_ns: 0,
        context_token: 0,
        request: view(&msg),
        attachments: Attachments {
            ptr: ptr::null(),
            len: 0,
        },
    };
    let (tx, rx) = mpsc::channel::<u32>();
    // SAFETY: The generation and request outlive the terminal callback.
    unsafe {
        t.call.unwrap()(
            t.ctx,
            &header,
            done,
            Box::into_raw(Box::new(tx)).cast(),
            None,
            ptr::null_mut(),
        )
    };
    assert_eq!(
        rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap(),
        STATUS_OK
    );
}

pub(super) type Output = Vec<(Vec<u8>, Vec<u8>)>;
pub(super) unsafe extern "C" fn emit(user: *mut c_void, route: Bytes, payload: Bytes) {
    // SAFETY: A step borrows user exclusively. Neither slice outlives emit.
    let copy = |v: Bytes| {
        if v.len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(v.ptr, v.len) }.to_vec()
        }
    };
    unsafe { &mut *user.cast::<Output>() }.push((copy(route), copy(payload)));
}
