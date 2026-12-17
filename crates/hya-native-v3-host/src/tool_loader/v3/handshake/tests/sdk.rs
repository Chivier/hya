use super::*;
use crate::tool_loader::CallOptions;
use hya_native_v3_wire::rpc::Packet;
use std::collections::HashMap;

#[tokio::test]
#[ignore = "supply the independently built Rust SDK example library"]
async fn sdk_example_uses_real_tool_conduit() {
    use dispatch::bundle::tool;
    use wire::bundle as b;
    let path = std::env::var_os("HYA_V3_CONFORMANCE_LIBRARY").unwrap();
    let payload = std::fs::read(path).unwrap();
    let loaded = load(
        &payload,
        &digest(&payload),
        "example/rust-sdk",
        "0.1.0",
        false,
        HostRpc {
            interfaces: vec![("hya.native.v3.host.SessionStore", 1, 1)],
            dispatch: None,
        },
        Some(&crate::bundle::NativeV3Metadata {
            required_interfaces: vec![requirement(dispatch::INTERFACE_SESSION_STORE, 1)],
            ..Default::default()
        }),
    )
    .unwrap();
    let client = loaded.client();
    let options = CallOptions {
        encoding: ffi::ENCODING_PROTOBUF,
        interface_id: 0,
        method_id: 0,
        deadline_mono_ns: 0,
        budget_ns: 0,
        context_token: 0,
    };
    let kind = b::ToolCompletionRecord::Terminal as u32;
    let id = client
        .outbound
        .conduits
        .open(
            ffi::ConduitConfig {
                struct_size: size_of::<ffi::ConduitConfig>() as u32,
                direction: ffi::BUNDLE_TO_HOST,
                delivery_class: ffi::DELIVERY_LOSSLESS_ORDERED,
                record_kind: kind,
                session_byte_cap: 4096,
                global_byte_cap: 8192,
                session_record_cap: 1,
                global_record_cap: 2,
            },
            &client.outbound.runtime,
        )
        .unwrap();
    let conduit = client.take_conduit(id).unwrap();
    let exercise = async {
        let calls = [(11, "echo"), (12, "panic"), (13, "wait"), (14, "oversize")].map(
            |(token, operation)| b::ToolBatchItem {
                context_token: token,
                operation_id: operation.into(),
                call: Some(wire::ToolInvocation {
                    call_id: operation.into(),
                    tool: "managed".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let submit = client
            .call(
                tool::SUBMIT_BATCH,
                options,
                Packet::new(b::SubmitBatchRequest {
                    handle: 4,
                    calls: calls.into(),
                    completion_conduit: id,
                }),
            )
            .await
            .unwrap();
        assert!(submit.message.completions.is_empty());

        client
            .call(
                tool::CANCEL_BATCH,
                options,
                Packet::new(b::CancelBatchRequest {
                    handle: 4,
                    completion_conduit: id,
                    calls: vec![b::CancelledCall {
                        call_id: "wait".into(),
                        context_token: 13,
                    }],
                }),
            )
            .await
            .unwrap();

        let mut records = HashMap::new();
        for _ in 0..4 {
            conduit.wait_readable(0).await.unwrap();
            let batch = conduit.drain_batch(0, 1).unwrap();
            let record = &batch[0];
            assert_eq!(record.header.kind, kind);
            assert!(
                records
                    .insert(record.header.stream_id, record.header.flags)
                    .is_none()
            );
            if record.header.flags == ffi::STATUS_OK {
                assert_eq!(
                    record.payload.as_ref().unwrap().bytes(),
                    br#"{"managed":true}"#
                );
            }
            if record.header.stream_id == 14 {
                assert_eq!(
                    record.payload.as_ref().unwrap().bytes(),
                    b"tool output exceeds completion record cap"
                );
            }
        }
        assert_eq!(
            records,
            HashMap::from([
                (11, ffi::STATUS_OK),
                (12, ffi::STATUS_INTERNAL),
                (13, ffi::STATUS_CANCELLED),
                // Oversized output fails the call without triggering overload recovery.
                (14, ffi::STATUS_FAILED_PRECONDITION),
            ])
        );
        assert!(conduit.drain_batch(0, 1).unwrap().is_empty());
    };
    tokio::time::timeout(Duration::from_secs(5), exercise)
        .await
        .unwrap();
    drop(conduit);
    let report = tokio::time::timeout(Duration::from_secs(5), loaded.shutdown())
        .await
        .unwrap();
    assert_eq!(report.finish_status, Some(ffi::STATUS_OK));
    assert_eq!(report.leaked_slabs, 0);
}
