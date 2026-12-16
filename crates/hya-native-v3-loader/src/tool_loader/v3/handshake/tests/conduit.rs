use hya_native_v3_wire::domain::SessionId;

use super::*;
use crate::tool_loader::v3::{CallOptions, ConduitItem, Payload, Reply, Slab, V3Client};

async fn call(client: &V3Client, method_id: u32, expected: u32) -> Reply {
    let call = client
        .invoke_for_session(
            SessionId::new(),
            CallOptions {
                interface_id: dispatch::INTERFACE_BUNDLE_API,
                method_id,
                encoding: ffi::ENCODING_PROTOBUF,
                deadline_mono_ns: 0,
                budget_ns: 0,
                context_token: 0,
            },
            Payload::default(),
            None,
        )
        .unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(6), call.wait())
        .await
        .unwrap();
    assert_eq!(reply.code, expected, "C fixture method {method_id}");
    reply
}

fn handle(reply: Reply) -> u64 {
    u64::from_ne_bytes(reply.payload.message.try_into().unwrap())
}

#[tokio::test]
async fn plain_c_batch_conduits_transfer_and_reclaim_host_slabs() {
    let loaded = load_fixture(16).unwrap();
    let client = loaded.client();
    let id = handle(call(&client, 1, ffi::STATUS_OK).await);
    let lossless = client.take_conduit(id).unwrap();
    assert!(matches!(
        client.take_conduit(id),
        Err(ffi::STATUS_ALREADY_EXISTS)
    ));
    let batch = lossless.drain_batch(1, 2).unwrap();
    assert_eq!(
        batch.iter().map(|item| item.header.seq).collect::<Vec<_>>(),
        [1, 2]
    );
    assert_eq!(batch[0].header.flags, 16);
    assert_eq!(batch[0].header.stream_id, 20);
    assert_eq!(
        batch[0].header.header_size as usize,
        size_of::<ffi::ConduitRecordHeader>()
    );
    assert_eq!(batch[0].header.slab_offset, 2);
    assert_eq!(batch[0].payload.as_ref().unwrap().bytes(), b"sla1");
    assert_eq!(batch[1].header.kind, 99);
    drop(batch);
    call(&client, 2, ffi::STATUS_OK).await;
    call(&client, 3, ffi::STATUS_OK).await;
    assert!(matches!(
        lossless.drain_batch(0, 1),
        Err(ffi::STATUS_CLOSED)
    ));

    let id = handle(call(&client, 4, ffi::STATUS_OK).await);
    let conflatable = client.take_conduit(id).unwrap();
    let batch = conflatable.drain_batch(1, 4).unwrap();
    assert_eq!(
        batch.iter().map(|item| item.header.seq).collect::<Vec<_>>(),
        [2, 3]
    );
    assert_eq!(batch[1].payload.as_ref().unwrap().bytes(), b"sla3");
    let batch = conflatable.drain_batch(2, 4).unwrap();
    assert_eq!(batch[0].header.seq, 4);
    assert_eq!(batch[0].payload.as_ref().unwrap().bytes(), b"sla4");
    drop(conflatable);

    let id = handle(call(&client, 5, ffi::STATUS_OK).await);
    let droppable = client.take_conduit(id).unwrap();
    let batch = droppable.drain_batch(0, 4).unwrap();
    assert_eq!(
        batch.iter().map(|item| item.header.seq).collect::<Vec<_>>(),
        [1, 2]
    );
    drop(droppable);

    let id = handle(call(&client, 6, ffi::STATUS_OK).await);
    let receiving = client.take_conduit(id).unwrap();
    let mut items = [(1, 99, b"slab"), (2, 1, b"data")]
        .into_iter()
        .map(|(seq, kind, bytes)| ConduitItem {
            header: ffi::ConduitRecordHeader {
                header_size: 0,
                kind,
                flags: 0,
                session_id: 1,
                stream_id: 2,
                conflation_key: 0,
                seq,
                slab_id: 0,
                slab_offset: 0,
                payload_len: 0,
            },
            payload: Some(Slab::new(ffi::MEDIA_OPAQUE, Box::new(*bytes))),
        })
        .collect();
    let (status, result) = receiving.push_batch(&mut items);
    assert_eq!((status, result.consumed), (ffi::STATUS_OK, 2));
    assert!(items.is_empty());
    call(&client, 7, ffi::STATUS_OK).await;

    let id = handle(call(&client, 5, ffi::STATUS_OK).await);
    let reader = client.take_conduit(id).unwrap();
    assert!(
        std::panic::catch_unwind(move || {
            let _owner = reader;
            std::panic::resume_unwind(Box::new("host consumer panic"));
        })
        .is_err()
    );
    call(&client, 9, ffi::STATUS_OK).await;
    let report = tokio::time::timeout(Duration::from_secs(6), loaded.shutdown())
        .await
        .unwrap();
    assert_eq!(report.finish_status, Some(ffi::STATUS_OK));
    assert_eq!(report.leaked_slabs, 0);

    // Ordinary INTERNAL reply preserves live conduits and new opens.
    let loaded = load_fixture(16).unwrap();
    let client = loaded.client();
    let id = handle(call(&client, 5, ffi::STATUS_OK).await);
    let reader = client.take_conduit(id).unwrap();
    let reply = call(&client, 8, ffi::STATUS_INTERNAL).await;
    assert_eq!(reply.message, "storage error");
    let later = handle(call(&client, 5, ffi::STATUS_OK).await);
    assert_ne!(later, id);
    let later_reader = client.take_conduit(later).unwrap();
    for conduit in [reader, later_reader] {
        let items = conduit.drain_batch(1, 2).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].payload.as_ref().unwrap().bytes(), b"sla1");
    }
    let report = tokio::time::timeout(Duration::from_secs(6), loaded.shutdown())
        .await
        .unwrap();
    assert_eq!(report.finish_status, Some(ffi::STATUS_OK));
    assert_eq!(report.leaked_slabs, 0);
}
