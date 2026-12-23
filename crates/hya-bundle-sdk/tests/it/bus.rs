mod binary;
mod drivers;
mod json;
use hya_bundle_sdk::bus::{self, Spec};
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
