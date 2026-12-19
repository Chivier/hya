//! Exercise the public managed generation through the C slots.
#![allow(clippy::unwrap_used)]

use std::ffi::c_void;
use std::mem::{offset_of, size_of, zeroed};
use std::sync::Arc;

use hya_native_v3_wire::{
    bundle_runtime::{self as rt, BinaryStep, JsonArgs, JsonDriver},
    ffi::*,
    rpc::CallError,
    wire::handshake::Concurrency,
};

struct Driver;

impl JsonDriver for Driver {
    fn begin<'a>(
        &'a self,
        handle: Handle,
        args: JsonArgs<'a>,
    ) -> Result<Option<BinaryStep<'a>>, CallError> {
        assert!(args.contains_key("other"));
        assert!(!args.contains_key("absent"));
        assert_eq!(args.text("other"), None);
        assert_eq!(args.boolean("disabled"), Some(false));
        assert_eq!(args.boolean("text"), None);
        let text = args.text("text").unwrap();
        assert_eq!(text, "雪");
        match handle {
            1 => Ok(Some((b"route", text.as_bytes().into()))),
            2 => Ok(None),
            3 => Err(STATUS_UNIMPLEMENTED.into()),
            4 => Ok(Some((b"route", vec![0; BUS_MAX_PAYLOAD + 1].into()))),
            5 => Ok(Some((&[0; BINARY_MAX_ROUTE + 1], b"".as_slice().into()))),
            6 => Ok(Some((b"route", vec![0; BUS_MAX_PAYLOAD].into()))),
            _ => unreachable!(),
        }
    }

    fn finish(
        &self,
        handle: Handle,
        reply: Result<(&str, &[u8]), StatusCode>,
    ) -> Result<String, CallError> {
        match reply {
            Ok(("p", b"x")) => Ok("x".repeat(JSON_MAX_STDOUT + usize::from(handle == 2))),
            Ok(("p", bytes)) if bytes.len() == BUS_MAX_PAYLOAD => Ok("large".into()),
            Err(STATUS_PERMISSION_DENIED) => Ok("denied".into()),
            _ => Err(STATUS_UNIMPLEMENTED.into()),
        }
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

fn open(cap: usize, json: bool) -> BundleTable {
    // SAFETY: Both C tables admit all-zero initialization. This generation
    // uses no host state and makes no reverse calls.
    unsafe {
        let mut host: HostTable = zeroed();
        host.abi_major = ABI_MAJOR;
        host.struct_size = size_of::<HostTable>() as u32;
        host.call = Some(unused);
        let mut out: BundleTable = zeroed();
        out.struct_size = cap as u32;
        let cfg = rt::Config {
            bootstrap_encoding: ENCODING_PROTOBUF,
            concurrency: Concurrency::Concurrent,
            dispatch: Box::new(|_| Box::pin(async { rt::Response::status(STATUS_UNIMPLEMENTED) })),
        };
        let code = if json {
            rt::enter_managed_with_drivers("test/json", &host, &mut out, || {
                (cfg, None, None, Some(Arc::new(Driver)))
            })
        } else {
            rt::enter_managed_with_binary("test/json", &host, &mut out, || (cfg, None, None))
        };
        assert_eq!(code, STATUS_OK);
        out
    }
}

fn bytes(value: &[u8]) -> Bytes {
    Bytes {
        ptr: value.as_ptr(),
        len: value.len(),
    }
}

unsafe extern "C" fn get(_: *mut c_void, key: Bytes, text: *mut Bytes) -> u32 {
    // SAFETY: The managed runtime lends a valid key and writable text slot.
    match unsafe { std::slice::from_raw_parts(key.ptr, key.len) } {
        b"text" => {
            unsafe { *text = bytes("雪".as_bytes()) };
            JSON_TEXT
        }
        b"disabled" => JSON_FALSE,
        b"other" => JSON_OTHER,
        _ => JSON_MISSING,
    }
}

unsafe extern "C" fn emit(user: *mut c_void, route: Bytes, data: Bytes) {
    // SAFETY: The test supplies a unique sink until step returns.
    let sink = unsafe { &mut *user.cast::<Vec<(usize, usize)>>() };
    sink.push((route.len, data.len));
}

#[test]
fn managed_entry_writes_json_slot_only_when_configured_and_fully_covered() {
    let full = size_of::<BundleTable>();
    let before = offset_of!(BundleTable, json_driver);
    for (cap, enabled) in [
        (before, true),
        (before + 1, true),
        (full - 1, true),
        (full, false),
        (full, true),
    ] {
        let table = open(cap, enabled);
        assert_eq!(table.struct_size as usize, cap);
        assert_eq!(table.json_driver.is_some(), enabled && cap == full);
        assert!(table.binary_driver.is_none());
        // SAFETY: This generation has no pending calls.
        assert_eq!(unsafe { table.finish.unwrap()(table.ctx) }, STATUS_OK);
    }
}

#[test]
fn only_unmatched_begin_declines_and_failures_never_emit() {
    let table = open(size_of::<BundleTable>(), true);
    let step = table.json_driver.unwrap();
    let mut sink = Vec::<(usize, usize)>::new();
    let mut run = |handle, phase, status, provider: &[u8], data: &[u8], get: Option<JsonGetFn>| {
        // SAFETY: Each callback is synchronous. All inputs outlive the step.
        unsafe {
            step(
                table.ctx,
                handle,
                phase,
                status,
                bytes(provider),
                bytes(data),
                get,
                emit,
                std::ptr::from_mut(&mut sink).cast(),
            )
        }
    };
    for (handle, code) in [
        (1, STATUS_OK),
        (2, STATUS_UNIMPLEMENTED),
        (3, STATUS_INTERNAL),
        (4, STATUS_RESOURCE_EXHAUSTED),
        (5, STATUS_RESOURCE_EXHAUSTED),
        (6, STATUS_OK),
    ] {
        assert_eq!(
            run(handle, JSON_BEGIN, STATUS_OK, b"", b"", Some(get)),
            code
        );
    }
    assert_eq!(
        run(1, JSON_BEGIN, STATUS_OK, b"", b"", None),
        STATUS_INVALID_ARGUMENT
    );
    assert_eq!(
        run(1, JSON_BEGIN, STATUS_NOT_FOUND, b"", b"", Some(get)),
        STATUS_INVALID_ARGUMENT
    );
    assert_eq!(
        run(1, JSON_FINISH, STATUS_OK, b"p", b"x", Some(get)),
        STATUS_INVALID_ARGUMENT
    );
    let mut finish = |handle, status, name: &[u8], output: &[u8]| {
        run(handle, JSON_FINISH, status, name, output, None)
    };
    assert_eq!(finish(1, STATUS_OK, b"p", b"x"), STATUS_OK);
    assert_eq!(finish(2, STATUS_OK, b"p", b"x"), STATUS_RESOURCE_EXHAUSTED);
    assert_eq!(finish(1, STATUS_OK, b"", b"x"), STATUS_INVALID_ARGUMENT);
    assert_eq!(finish(1, STATUS_OK, b"\xff", b"x"), STATUS_INVALID_ARGUMENT);
    assert_eq!(
        finish(1, STATUS_PERMISSION_DENIED, b"p", b""),
        STATUS_INVALID_ARGUMENT
    );
    assert_eq!(finish(1, STATUS_PERMISSION_DENIED, b"", b""), STATUS_OK);
    assert_eq!(finish(1, STATUS_UNIMPLEMENTED, b"", b""), STATUS_INTERNAL);
    let large = vec![0; BUS_MAX_PAYLOAD + 1];
    assert_eq!(
        finish(1, STATUS_OK, b"p", &large[..BUS_MAX_PAYLOAD]),
        STATUS_OK
    );
    assert_eq!(
        finish(1, STATUS_OK, b"p", &large),
        STATUS_RESOURCE_EXHAUSTED
    );
    assert_eq!(
        sink,
        [
            (5, 3),
            (5, BUS_MAX_PAYLOAD),
            (0, JSON_MAX_STDOUT),
            (0, 6),
            (0, 5)
        ]
    );
    // SAFETY: All calls have completed.
    assert_eq!(unsafe { table.finish.unwrap()(table.ctx) }, STATUS_OK);
}
