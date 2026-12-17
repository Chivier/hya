use super::drivers::{Output, emit, negotiate, open, view};
use hya_bundle_sdk::{Packet, bus, wire::host::InvokeCapabilityRequest};
use hya_native_v3_wire::ffi::*;
use std::ffi::c_void;

unsafe extern "C" fn get(_: *mut c_void, key: Bytes, out: *mut Bytes) -> u32 {
    // SAFETY: the SDK lends the key and an exclusive output cell for this call.
    match unsafe { std::slice::from_raw_parts(key.ptr, key.len) } {
        b"exact" => JSON_TRUE,
        b"text" => {
            unsafe { *out = view(b"input") };
            JSON_TEXT
        }
        _ => JSON_MISSING,
    }
}

unsafe extern "C" fn explicit_null(user: *mut c_void, key: Bytes, out: *mut Bytes) -> u32 {
    // SAFETY: same argument lifetimes as get.
    if unsafe { std::slice::from_raw_parts(key.ptr, key.len) } == b"provider" {
        JSON_OTHER
    } else {
        unsafe { get(user, key, out) }
    }
}

fn step(
    t: &BundleTable,
    handle: u64,
    lookup: Option<JsonGetFn>,
    code: u32,
    provider: &[u8],
    payload: &[u8],
) -> Result<(Vec<u8>, Vec<u8>), u32> {
    let mut output = Output::new();
    // SAFETY: the argument strings are static and all callbacks synchronous.
    let status = unsafe {
        t.json_driver.unwrap()(
            t.ctx,
            handle,
            if lookup.is_some() {
                JSON_BEGIN
            } else {
                JSON_FINISH
            },
            code,
            view(provider),
            view(payload),
            lookup,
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
fn json_and_binary_opt_in_independently() {
    let size = size_of::<BundleTable>();
    for (t, binary, json) in [
        (open::<false, false>(size), false, false),
        (open::<true, false>(size), true, false),
        (open::<false, true>(size), false, true),
        (open::<true, true>(size), true, true),
    ] {
        assert_eq!(t.binary_driver.is_some(), binary);
        assert_eq!(t.json_driver.is_some(), json);
        assert_eq!(unsafe { t.finish.unwrap()(t.ctx) }, STATUS_OK);
    }
}

#[test]
fn ungranted_generations_decline_before_dispatch_only() {
    let t = open::<false, true>(size_of::<BundleTable>());
    let begin = || step(&t, 1, Some(get), STATUS_OK, b"", b"");
    assert_eq!(begin(), Err(STATUS_FAILED_PRECONDITION));
    negotiate(&t, false);
    assert_eq!(begin(), Err(STATUS_UNIMPLEMENTED));
    assert_eq!(
        step(&t, 1, None, STATUS_ABORTED, b"", b""),
        Err(STATUS_PERMISSION_DENIED)
    );
    assert_eq!(unsafe { t.finish.unwrap()(t.ctx) }, STATUS_OK);
}

#[test]
fn exact_json_routes_require_a_live_export_and_validate_the_reply() {
    let t = open::<true, true>(size_of::<BundleTable>());
    negotiate(&t, true);
    let begin = |h| step(&t, h, Some(get), STATUS_OK, b"", b"");
    assert_eq!(begin(2), Err(STATUS_NOT_FOUND));
    assert_eq!(begin(3), Err(STATUS_UNIMPLEMENTED));
    assert_eq!(
        step(&t, 1, Some(explicit_null), STATUS_OK, b"", b""),
        Err(STATUS_UNIMPLEMENTED)
    );
    let (route, payload) = begin(1).unwrap();
    let request = Packet::<_, ()>::new(route)
        .decode::<InvokeCapabilityRequest>(ENCODING_PROTOBUF)
        .unwrap()
        .message;
    assert_eq!(request.exact, Some(super::spec(1)));
    assert_eq!(
        request.preferred_provider.as_deref(),
        Some("example/service")
    );
    assert!(request.payload.is_empty());
    assert_eq!(payload, b"input");

    let finish = |id: &[u8]| step(&t, 1, None, STATUS_OK, id, b"reply");
    assert_eq!(finish(b"other/provider"), Err(STATUS_INVALID_ARGUMENT));
    assert_eq!(
        finish(b"example/service"),
        Ok((vec![], b"example/service/reply".to_vec()))
    );
    assert_eq!(
        step(&t, 1, None, STATUS_ABORTED, b"", b""),
        Ok((vec![], format!("error {STATUS_ABORTED}").into_bytes()))
    );
    unsafe { t.release_handles.unwrap()(t.ctx, &1, 1) };
    assert_eq!(begin(1), Err(STATUS_NOT_FOUND));
    assert_eq!(finish(b"example/service"), Err(STATUS_NOT_FOUND));
    assert_eq!(unsafe { t.finish.unwrap()(t.ctx) }, STATUS_OK);
}

#[test]
fn appended_strings_match_json_including_escapes_and_long_utf8() {
    let check = |s: &str| {
        let mut out = String::from("prefix:");
        bus::push_json_string(&mut out, s).unwrap();
        assert_eq!(out, format!("prefix:{}", serde_json::to_string(s).unwrap()));
    };
    check("");
    check(&"😺".repeat(bus::MAX_PAYLOAD / 4));
    for byte in 0..=127u8 {
        for offset in [0, 15, 16, 31, 32, 255, 256] {
            let mut input = "x".repeat(256);
            input.insert(offset, char::from(byte));
            check(&input);
        }
    }
}
