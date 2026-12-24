mod binary;
mod drivers;
mod json;
use hya_bundle_sdk::bus::{self, Spec};
use hya_bundle_sdk::conduit::{
    BUNDLE_TO_HOST, CONDUIT_RECORD_DATA, Conduit, ConduitConfig, DELIVERY_LOSSLESS_ORDERED,
    HOST_TO_BUNDLE,
};
use hya_bundle_sdk::dispatch::host::capability_directory as dir;
use hya_bundle_sdk::status::*;
use hya_bundle_sdk::test_host::TestHost;
use hya_bundle_sdk::wire::{handshake::DescribeResponse, host::*};
use hya_bundle_sdk::{AttachmentData, Packet};

fn spec(revision: u32) -> Spec {
    Spec {
        namespace: "example/text".into(),
        operation: "normalize".into(),
        major: 1,
        revision,
        schema_sha256: vec![9; 32],
    }
}

fn matched(provider: &str, revision: u32) -> CapabilityMatch {
    CapabilityMatch {
        provider: provider.into(),
        spec: Some(spec(revision)),
    }
}

#[test]
fn declarations_are_explicit_and_do_not_grant_directory_access() {
    let mut desc = DescribeResponse::default();
    bus::offer(&mut desc, 42, "normalize", false, [spec(1), spec(3)]);
    assert_eq!(desc.exports.len(), 1);
    assert_eq!(desc.exports[0].interface_id, 112);
    assert_eq!(desc.exports[0].name, "normalize");
    assert!(desc.optional.is_empty() && desc.requires.is_empty());
    let offers: Vec<_> = desc
        .capability_offers
        .iter()
        .map(|o| (o.handle, o.spec.clone()))
        .collect();
    assert_eq!(offers, [(42, Some(spec(1))), (42, Some(spec(3)))]);
    assert_eq!(
        bus::requirement().interface,
        "hya.native.v3.host.CapabilityDirectory"
    );
    assert_eq!(bus::requirement().min_revision, 1);
}

#[tokio::test]
async fn optional_directory_not_granted_sends_no_calls() {
    let host = TestHost::new("example/client");
    let mut legacy = host.clone();
    legacy.remove_interface(dir::ID);
    let ctx = legacy.context();
    assert!(!bus::available(&ctx));
    host.script(dir::DISCOVER, Err(STATUS_NOT_FOUND.into()))
        .unwrap();
    host.script(dir::INVOKE, Err(STATUS_FAILED_PRECONDITION.into()))
        .unwrap();
    assert_eq!(
        bus::discover(&ctx, &[spec(1)], None)
            .await
            .unwrap_err()
            .code,
        STATUS_UNIMPLEMENTED
    );
    assert_eq!(
        bus::invoke(&ctx, &spec(1), None, vec![])
            .await
            .unwrap_err()
            .code,
        STATUS_UNIMPLEMENTED
    );
    let ctx = host.context();
    assert!(bus::available(&ctx));
    assert_eq!(
        bus::discover(&ctx, &[spec(1)], None)
            .await
            .unwrap_err()
            .code,
        STATUS_NOT_FOUND
    );
    assert_eq!(
        bus::invoke(&ctx, &spec(1), None, vec![])
            .await
            .unwrap_err()
            .code,
        STATUS_FAILED_PRECONDITION
    );
}

#[tokio::test]
async fn discovery_requires_a_unique_highest_revision_or_an_explicit_tie() {
    let host = TestHost::new("example/client");
    let ctx = host.context();
    let accepted = [spec(1), spec(2)];
    let rows = vec![matched("test/b", 2), matched("test/a", 1)];
    let tie = vec![matched("test/c", 2), matched("test/b", 2)];
    for (matches, selected_index) in [
        (rows.clone(), Some(0)),
        (tie.clone(), None),
        (rows.clone(), Some(1)),
        (rows.clone(), None),
        (tie, Some(0)),
        (vec![matched("test/unexpected", 3)], Some(0)),
        (rows, Some(4)),
    ] {
        host.script(
            dir::DISCOVER,
            Ok(Packet::new(DiscoverCapabilitiesResponse {
                matches,
                selected_index,
            })),
        )
        .unwrap();
    }
    let d = bus::discover(&ctx, &accepted, None).await.unwrap();
    assert_eq!(d.selected().unwrap().provider, "test/b");
    let d = bus::discover(&ctx, &accepted, None).await.unwrap();
    assert!(d.selected().is_none());
    assert_eq!(d.matches().len(), 2);
    for _ in 0..5 {
        assert_eq!(
            bus::discover(&ctx, &accepted, None).await.unwrap_err().code,
            STATUS_DATA_LOSS
        );
    }
}

#[tokio::test]
async fn exact_invoke_checks_identity_digest_and_payload() {
    let host = TestHost::new("example/client");
    let ctx = host.context();
    let response = |provider: &str, revision: u32| {
        Packet::new(InvokeCapabilityResponse {
            served_by: Some(matched(provider, revision)),
            payload: b"done".to_vec(),
            prepared_events: Vec::new(),
        })
    };
    let mut digest = response("test/a", 1);
    digest
        .message
        .served_by
        .as_mut()
        .unwrap()
        .spec
        .as_mut()
        .unwrap()
        .schema_sha256[0] = 0;
    let mut attachment = response("test/a", 1);
    attachment
        .attach(AttachmentData {
            media: 0,
            bytes: vec![1],
        })
        .unwrap();
    for reply in [
        response("test/a", 1),
        response("test/b", 1),
        response("test/a", 2),
        digest,
        attachment,
    ] {
        host.script(dir::INVOKE, Ok(reply)).unwrap();
    }
    let exact = spec(1);
    let invoke = |len| bus::invoke(&ctx, &exact, Some("test/a"), vec![1; len]);
    assert_eq!(
        invoke(bus::MAX_PAYLOAD + 1).await.unwrap_err().code,
        STATUS_RESOURCE_EXHAUSTED
    );
    assert_eq!(invoke(bus::MAX_PAYLOAD).await.unwrap().payload, b"done");
    for _ in 0..4 {
        assert_eq!(invoke(1).await.unwrap_err().code, STATUS_DATA_LOSS);
    }
}

#[tokio::test(start_paused = true)]
async fn watch_rechecks_only_while_waiting_and_coalesces_unchanged_results() {
    use bus::Availability;
    use std::time::Duration;
    let host = TestHost::new("example/client");
    let ctx = host.context();
    host.script(dir::DISCOVER, Err(STATUS_NOT_FOUND.into()))
        .unwrap();
    let mut watch = bus::watch(&ctx, &[spec(1)], None, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(watch.current(), &Availability::Missing);
    for _ in 0..1000 {
        host.script(dir::DISCOVER, Err(STATUS_NOT_FOUND.into()))
            .unwrap();
    }
    host.script(
        dir::DISCOVER,
        Ok(Packet::new(DiscoverCapabilitiesResponse {
            matches: vec![matched("test/a", 1)],
            selected_index: Some(0),
        })),
    )
    .unwrap();
    host.script(dir::DISCOVER, Err(STATUS_FAILED_PRECONDITION.into()))
        .unwrap();
    host.script(dir::DISCOVER, Err(STATUS_NOT_FOUND.into()))
        .unwrap();
    host.script(dir::DISCOVER, Err(STATUS_PERMISSION_DENIED.into()))
        .unwrap();
    let start = tokio::time::Instant::now();
    let Availability::Available(found) = watch.next_change().await.unwrap() else {
        panic!()
    };
    assert_eq!(found.selected().unwrap().provider, "test/a");
    assert!(start.elapsed() >= Duration::from_millis(100_100));
    assert_eq!(
        watch.next_change().await.unwrap(),
        &Availability::Incompatible
    );
    assert_eq!(watch.next_change().await.unwrap(), &Availability::Missing);
    assert_eq!(
        watch.next_change().await.unwrap_err().code,
        STATUS_PERMISSION_DENIED
    );
    assert_eq!(watch.next_change().await.unwrap_err().code, STATUS_CLOSED);
}

#[tokio::test(start_paused = true)]
async fn watch_cancellation_preempts_the_next_recheck() {
    use std::time::Duration;
    let host = TestHost::new("example/client");
    let ctx = host.context();
    host.script(dir::DISCOVER, Err(STATUS_NOT_FOUND.into()))
        .unwrap();
    let mut watch = bus::watch(&ctx, &[spec(1)], None, Duration::from_secs(60))
        .await
        .unwrap();
    let (result, ()) = tokio::join!(watch.next_change(), async {
        tokio::task::yield_now().await;
        ctx.cancellation().cancel();
    });
    assert_eq!(result.unwrap_err().code, STATUS_CANCELLED);
    assert_eq!(watch.next_change().await.unwrap_err().code, STATUS_CLOSED);
}

#[test]
fn mount_builder_declares_unified_mounts_and_deduplicates_provider_export() {
    let mut desc = DescribeResponse::default();
    bus::mount(
        &mut desc,
        bus::MountBuilder::exclusive("hya.api/demo", 7)
            .scoped_mode()
            .replaces(["other/demo"])
            .with_streams(),
    );
    bus::mount(
        &mut desc,
        bus::MountBuilder::exclusive("demo.eval/verify", 7)
            .pure_mode()
            .contract(spec(2)),
    );
    assert_eq!(desc.exports.len(), 1);
    assert_eq!(desc.exports[0].interface_id, 112);
    assert_eq!(desc.exports[0].revision, 2);
    assert_eq!(desc.mount_offers.len(), 2);
    assert_eq!(desc.mount_offers[0].point, "hya.api/demo");
    assert!(desc.mount_offers[0].supports_stream);
    assert_eq!(desc.mount_offers[0].replaces, vec!["other/demo"]);
    assert_eq!(desc.mount_offers[1].point, "demo.eval/verify");
    assert_eq!(desc.capability_offers.len(), 1);
    assert_eq!(bus::requirement_v2().min_revision, 2);
}

fn stream_config(direction: u32) -> ConduitConfig {
    ConduitConfig {
        direction,
        delivery_class: DELIVERY_LOSSLESS_ORDERED,
        record_kind: CONDUIT_RECORD_DATA,
        session_byte_cap: 1024,
        global_byte_cap: 4096,
        session_record_cap: 8,
        global_record_cap: 32,
    }
}

/// Script one `OpenStream` reply and return the caller's send and receive conduits.
fn script_stream(host: &TestHost) -> (Conduit<'_>, Conduit<'_>) {
    let send = host.open_conduit(stream_config(BUNDLE_TO_HOST)).unwrap();
    let recv = host.open_conduit(stream_config(HOST_TO_BUNDLE)).unwrap();
    let reference = |conduit: &Conduit<'_>| {
        Some(hya_bundle_sdk::wire::ConduitRef {
            id: conduit.id(),
            conduit_cap: 1024,
            max_record_bytes: 512,
        })
    };
    host.script(
        dir::OPEN_STREAM,
        Ok(Packet::new(OpenBusStreamResponse {
            served_by: Some(CapabilityMatch {
                provider: "acme/stream".into(),
                spec: None,
            }),
            send_conduit: reference(&send),
            recv_conduit: reference(&recv),
            stream_id: 42,
        })),
    )
    .unwrap();
    (send, recv)
}

#[tokio::test]
async fn mount_point_invoke_next_and_open_stream_round_trip() {
    use hya_bundle_sdk::wire::PreparedEventCapability;
    use hya_bundle_sdk::{Event, SessionId, conversion::encode_event};

    let host = TestHost::new("example/client");
    let ctx = host.context();
    assert!(bus::available_v2(&ctx));

    let session = SessionId::new();
    let mut pkt = Packet::new(InvokeCapabilityResponse {
        served_by: Some(CapabilityMatch {
            provider: "acme/service".into(),
            spec: None,
        }),
        payload: b"ok".to_vec(),
        prepared_events: Vec::new(),
    });
    let ev = Event::Extension {
        session,
        bundle: "acme/service".into(),
        kind: "note".into(),
        payload: serde_json::json!({"k": 1}),
    };
    let wire_ev = encode_event(&mut pkt, &ev).unwrap();
    pkt.message.prepared_events.push(PreparedEvent {
        event: Some(wire_ev),
        capability: Some(PreparedEventCapability { token: 99 }),
        session: session.to_string(),
    });
    host.script(dir::INVOKE, Ok(pkt)).unwrap();
    let reply = bus::invoke_point(&ctx, "hya.api/service", b"req".to_vec())
        .await
        .unwrap();
    assert_eq!(reply.served_by.provider, "acme/service");
    assert_eq!(reply.payload, b"ok");
    assert_eq!(reply.prepared_events.len(), 1);
    assert_eq!(reply.prepared_events[0].capability.token, 99);
    assert_eq!(reply.prepared_events[0].event, ev);

    host.script(
        dir::INVOKE_NEXT,
        Ok(Packet::new(InvokeCapabilityResponse {
            served_by: Some(CapabilityMatch {
                provider: "builtin".into(),
                spec: None,
            }),
            payload: b"fallback".to_vec(),
            prepared_events: Vec::new(),
        })),
    )
    .unwrap();
    let next = bus::invoke_next(&ctx, b"req".to_vec()).await.unwrap();
    assert_eq!(next.served_by.provider, "builtin");
    assert_eq!(next.payload, b"fallback");

    script_stream(&host);
    let stream = bus::open_stream(
        &ctx,
        bus::StreamTarget::Point("hya.api/stream"),
        stream_config(BUNDLE_TO_HOST),
    )
    .await
    .unwrap();
    assert_eq!(stream.stream_id(), 42);
    assert_eq!(stream.served_by().provider, "acme/stream");
}

#[tokio::test]
async fn closing_a_stream_closes_both_sides_when_the_host_closed_one() {
    // The host closes a conduit when the peer stops, so either may be gone.
    for (send_closed, recv_closed, undelivered) in [
        (false, false, (1, 0)),
        (true, false, (0, 0)),
        (false, true, (1, 0)),
        (true, true, (0, 0)),
    ] {
        let host = TestHost::new("example/client");
        let ctx = host.context();
        let (send, recv) = script_stream(&host);
        let stream = bus::open_stream(
            &ctx,
            bus::StreamTarget::Point("hya.api/stream"),
            stream_config(BUNDLE_TO_HOST),
        )
        .await
        .unwrap();
        stream.send_frame(1, 1, b"late".to_vec()).await.unwrap();
        if send_closed {
            send.close().unwrap();
        }
        if recv_closed {
            recv.close().unwrap();
        }
        assert_eq!(stream.close().unwrap(), undelivered);
        assert_eq!(send.close().unwrap_err().code, STATUS_CLOSED);
        assert_eq!(recv.close().unwrap_err().code, STATUS_CLOSED);
        assert_eq!(stream.close().unwrap(), (0, 0));
    }
}
