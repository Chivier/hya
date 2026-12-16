//! Exercise the SDK through the same C table a host receives.
use std::ffi::c_void;
use std::ptr;
use std::sync::mpsc::{self, Sender};

use hya_bundle_sdk::dispatch::{self, bundle::driver, host::capability_directory};
use hya_bundle_sdk::wire::{
    bundle::{RunRequest, RunResponse},
    handshake::{DescribeResponse, Export, InterfaceGrant, NegotiateRequest},
    host::InvokeCapabilityRequest,
};
use hya_bundle_sdk::{AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router, bus};
use hya_native_v3_wire::ffi::*;

struct Client<const BINARY: bool>;

impl<const BINARY: bool> BundleAuthor for Client<BINARY> {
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

impl<const BINARY: bool> driver::Handler<CallContext<'_>, AttachmentData> for Client<BINARY> {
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

fn open<const BINARY: bool>(size: usize) -> BundleTable {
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
            hya_bundle_sdk::__private::enter::<Client<BINARY>>(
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

fn view(buf: &[u8]) -> Bytes {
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

fn negotiate(t: &BundleTable, granted: bool) {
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

type Output = Vec<(Vec<u8>, Vec<u8>)>;
unsafe extern "C" fn emit(user: *mut c_void, route: Bytes, payload: Bytes) {
    // SAFETY: A step borrows user exclusively. Neither slice outlives emit.
    let copy = |v: Bytes| unsafe { std::slice::from_raw_parts(v.ptr, v.len) }.to_vec();
    unsafe { &mut *user.cast::<Output>() }.push((copy(route), copy(payload)));
}

fn step(
    t: &BundleTable,
    handle: u64,
    phase: u32,
    schema: &[u8],
    id: &[u8],
    input: &[u8],
) -> Result<(Vec<u8>, Vec<u8>), u32> {
    let mut output = Output::new();
    // SAFETY: All calls are synchronous and the generation stays live.
    let status = unsafe {
        t.binary_driver.unwrap()(
            t.ctx,
            handle,
            phase,
            view(schema),
            view(id),
            view(input),
            emit,
            (&raw mut output).cast(),
        )
    };
    if status != STATUS_OK {
        assert!(output.is_empty());
        return Err(status);
    }
    assert_eq!(output.len(), 1);
    Ok(output.pop().unwrap())
}

#[test]
fn optional_slot_respects_both_table_capacity_and_author_opt_in() {
    let offset = std::mem::offset_of!(BundleTable, binary_driver);
    for t in [
        open::<true>(offset),
        open::<true>(offset + 1),
        open::<false>(size_of::<BundleTable>()),
    ] {
        // The table started zeroed. Even a partial function pointer must stay untouched.
        assert!(t.binary_driver.is_none());
        assert_eq!(unsafe { t.finish.unwrap()(t.ctx) }, STATUS_OK);
    }
}

#[test]
fn binary_steps_require_a_grant_and_live_export_and_enforce_schema() {
    for grant in [false, true] {
        let t = open::<true>(size_of::<BundleTable>());
        let begin = |handle| step(&t, handle, BINARY_BEGIN, &[9; 32], b"", b"input");
        assert_eq!(begin(1), Err(STATUS_FAILED_PRECONDITION));
        negotiate(&t, grant);
        if grant {
            assert_eq!(begin(2), Err(STATUS_NOT_FOUND));
            assert_eq!(begin(3), Err(STATUS_UNIMPLEMENTED));
            assert_eq!(
                step(&t, 1, BINARY_BEGIN, &[8; 32], b"", b""),
                Err(STATUS_INVALID_ARGUMENT)
            );
            let (route, payload) = begin(1).unwrap();
            let req = Packet::<_, ()>::new(route)
                .decode::<InvokeCapabilityRequest>(ENCODING_PROTOBUF)
                .unwrap()
                .message;
            assert_eq!(req.exact, Some(super::spec(1)));
            assert_eq!(req.preferred_provider.as_deref(), Some("example/service"));
            assert!(req.payload.is_empty());
            assert_eq!(payload, b"input");
            let finish = |id: &[u8]| step(&t, 1, BINARY_FINISH, &[9; 32], id, b"/reply");
            assert_eq!(finish(b"example/other"), Err(STATUS_INVALID_ARGUMENT));
            assert_eq!(
                finish(b"example/service"),
                Ok((vec![], b"example/service/reply".to_vec()))
            );
            unsafe { t.release_handles.unwrap()(t.ctx, &1, 1) };
            assert_eq!(begin(1), Err(STATUS_NOT_FOUND));
            assert_eq!(finish(b"example/service"), Err(STATUS_NOT_FOUND));
        } else {
            assert_eq!(begin(1), Err(STATUS_PERMISSION_DENIED));
        }
        assert_eq!(unsafe { t.finish.unwrap()(t.ctx) }, STATUS_OK);
    }
}

#[test]
fn binary_transforms_reject_malformed_inputs_and_contain_panics() {
    let t = open::<true>(size_of::<BundleTable>());
    negotiate(&t, true);
    for (phase, id) in [
        (0, &b""[..]),
        (BINARY_BEGIN, b"p"),
        (BINARY_FINISH, b""),
        (BINARY_FINISH, b"\xff"),
    ] {
        assert_eq!(
            step(&t, 1, phase, &[9; 32], id, b""),
            Err(STATUS_INVALID_ARGUMENT)
        );
    }
    assert_eq!(
        step(&t, 1, BINARY_BEGIN, &[9; 31], b"", b""),
        Err(STATUS_INVALID_ARGUMENT)
    );
    let begin = |p: &[u8]| step(&t, 1, BINARY_BEGIN, &[9; 32], b"", p);
    assert_eq!(begin(b"panic"), Err(STATUS_INTERNAL));
    assert_eq!(begin(b"fail"), Err(STATUS_ABORTED));
    assert_eq!(begin(b"big"), Err(STATUS_RESOURCE_EXHAUSTED));
    assert_eq!(
        begin(&vec![0; BINARY_MAX_PAYLOAD + 1]),
        Err(STATUS_RESOURCE_EXHAUSTED)
    );
    assert_eq!(
        begin(&vec![0; BINARY_MAX_PAYLOAD]).unwrap().1.len(),
        BINARY_MAX_PAYLOAD
    );
    assert_eq!(unsafe { t.finish.unwrap()(t.ctx) }, STATUS_OK);
}
