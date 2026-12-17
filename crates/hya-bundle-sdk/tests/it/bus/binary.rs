use super::drivers::{Output, emit, negotiate, open, view};
use hya_bundle_sdk::{Packet, wire::host::InvokeCapabilityRequest};
use hya_native_v3_wire::ffi::*;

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
        open::<true, false>(offset),
        open::<true, false>(offset + 1),
        open::<false, false>(size_of::<BundleTable>()),
    ] {
        // The table started zeroed. Even a partial function pointer must stay untouched.
        assert!(t.binary_driver.is_none());
        assert_eq!(unsafe { t.finish.unwrap()(t.ctx) }, STATUS_OK);
    }
}

#[test]
fn binary_steps_require_a_grant_and_live_export_and_enforce_schema() {
    for grant in [false, true] {
        let t = open::<true, false>(size_of::<BundleTable>());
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
    let t = open::<true, false>(size_of::<BundleTable>());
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
