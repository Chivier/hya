//! Call the optional C slots with Rust arguments, including borrowed binary data.
use std::ffi::{CString, c_void};
use std::mem::{size_of, zeroed};

use hya_native_v3_transport::payload::{EMPTY, bytes, slice};
use hya_native_v3_wire::{ffi::*, wire::host::InvokeCapabilityRequest};
use prost::Message;

#[derive(Default)]
struct Emitted {
    packets: Vec<(Vec<u8>, Vec<u8>)>,
}

unsafe extern "C" fn capture(user: *mut c_void, route: Bytes, data: Bytes) {
    // SAFETY: The probe invokes this inline with the live sink. Its slices
    // reference C stack arrays and must be copied before we return.
    unsafe {
        let sink = &mut *user.cast::<Emitted>();
        if let (Some(r), Some(d)) = (slice(route.ptr, route.len), slice(data.ptr, data.len)) {
            sink.packets.push((r.to_vec(), d.to_vec()));
        }
    }
}

fn with_driver_table(check: fn(&BundleTable)) {
    let path = CString::new(super::c_fixture().as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: Only open the compiled fixture. Its entry uses the ABI v3
    // signature. Both tables outlive finish, and the fixture uses no host RPCs.
    let (lib, mut host, mut table) = unsafe {
        let lib = libc::dlopen(path.as_ptr(), libc::RTLD_LOCAL | libc::RTLD_NOW);
        assert!(!lib.is_null());
        (lib, zeroed::<HostTable>(), zeroed::<BundleTable>())
    };
    host.abi_major = ABI_MAJOR;
    host.struct_size = size_of::<HostTable>() as u32;
    table.struct_size = size_of::<BundleTable>() as u32;
    let status = unsafe {
        let symbol = libc::dlsym(lib, c"hya_v3_entry".as_ptr());
        assert!(!symbol.is_null());
        let entry = std::mem::transmute::<*mut c_void, EntryFn>(symbol);
        entry(&host, &mut table)
    };
    assert_eq!(status, STATUS_OK);
    assert_eq!(table.struct_size as usize, size_of::<BundleTable>());
    check(&table);
    // SAFETY: No callbacks remain. Finish owns the context and must run before unload.
    assert_eq!(unsafe { table.finish.unwrap()(table.ctx) }, STATUS_OK);
    assert_eq!(unsafe { libc::dlclose(lib) }, 0);
}

#[test]
fn c_driver_emits_separate_protobuf_route_and_non_utf8_data() {
    with_driver_table(|table| {
        let step = table.binary_driver.unwrap();
        let digest = [0xa5; 32];
        let mut sink = Emitted::default();
        let mut run = |phase, provider, data: &[u8]| {
            // SAFETY: All arguments stay live for this synchronous call.
            unsafe {
                step(
                    table.ctx,
                    u64::MAX,
                    phase,
                    bytes(&digest),
                    provider,
                    bytes(data),
                    capture,
                    std::ptr::from_mut(&mut sink).cast(),
                )
            }
        };
        assert_eq!(run(BINARY_BEGIN, EMPTY, &[0xff, 0, 1]), STATUS_OK);
        assert_eq!(
            run(BINARY_FINISH, EMPTY, &[1, 0, 0xff]),
            STATUS_INVALID_ARGUMENT
        );
        assert_eq!(
            run(BINARY_FINISH, bytes(b"test/provider"), &[1, 0, 0xff]),
            STATUS_OK
        );
        assert_eq!(sink.packets.len(), 2);
        let (header, payload) = &sink.packets[0];
        let request = InvokeCapabilityRequest::decode(&**header).unwrap();
        let spec = request.exact.unwrap();
        assert_eq!(spec.namespace, "a");
        assert_eq!(spec.operation, "b");
        assert_eq!((spec.major, spec.revision), (1, 2));
        assert_eq!(spec.schema_sha256, digest);
        assert!(request.payload.is_empty());
        assert_eq!(*payload, [1, 0, 0xff]);
        assert_eq!(sink.packets[1], (vec![], vec![0xff, 0, 1]));
    });
}

unsafe extern "C" fn get(_user: *mut c_void, key: Bytes, out: *mut Bytes) -> u32 {
    // SAFETY: The fixture lends a key and writable out pointer. Text is static.
    match unsafe { slice(key.ptr, key.len) } {
        Some(b"text") => {
            unsafe { *out = bytes("雪".as_bytes()) };
            JSON_TEXT
        }
        Some(b"enabled") => JSON_TRUE,
        _ => JSON_MISSING,
    }
}

#[test]
fn c_json_driver_reads_borrowed_members_and_formats_success_or_failure() {
    with_driver_table(|table| {
        let step = table.json_driver.unwrap();
        let mut sink = Emitted::default();
        let mut run = |phase, code, provider, payload, get: Option<JsonGetFn>| {
            // SAFETY: The fixture consumes all input and callbacks before return.
            unsafe {
                step(
                    table.ctx,
                    u64::MAX,
                    phase,
                    code,
                    provider,
                    payload,
                    get,
                    capture,
                    std::ptr::from_mut(&mut sink).cast(),
                )
            }
        };
        assert_eq!(
            run(JSON_BEGIN, STATUS_OK, EMPTY, EMPTY, Some(get)),
            STATUS_OK
        );
        assert_eq!(
            run(
                JSON_FINISH,
                STATUS_OK,
                bytes(b"test/provider"),
                bytes(b"ok"),
                None
            ),
            STATUS_OK
        );
        assert_eq!(
            run(JSON_FINISH, STATUS_PERMISSION_DENIED, EMPTY, EMPTY, None),
            STATUS_OK
        );
        assert_eq!(sink.packets.len(), 3);
        let (header, payload) = &sink.packets[0];
        let request = InvokeCapabilityRequest::decode(&**header).unwrap();
        assert_eq!(request.exact.unwrap().schema_sha256, [0x5a; 32]);
        assert!(request.payload.is_empty());
        assert_eq!(*payload, "雪".as_bytes());
        assert_eq!(sink.packets[1], (vec![], br#""ok""#.to_vec()));
        assert_eq!(sink.packets[2], (vec![], b"false".to_vec()));
    });
}
