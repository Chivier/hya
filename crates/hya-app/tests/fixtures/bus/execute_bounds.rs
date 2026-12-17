//! Exercise both negotiated encodings against the separately built provider.
use super::*;
use crate::app::bundle_runtime::{BundleRuntimeParts, prepare_source};
use crate::app::native_rpc::Peer;
use crate::engine::hya_bus::{CallContext, Error, MAX_PAYLOAD};
use crate::tool_loader::{HOST_MESSAGE_BYTES, Reply};
use hya_native_v3_wire::dispatch::bundle::capability_provider;

#[tokio::test]
async fn hya_bus_execute_rejects_provider_faults_and_releases_every_generation() {
    let f = Fixture::build_with_policy(Vec::new(), false, false, Vec::new(), None, Some(&policy()))
        .await;
    let catalog = prepare("b", "apis, services");
    let bundle = &catalog.bundles()[0];
    let resolver = BundleConfigResolver::new(f._dir.path().join("config.toml"), BTreeMap::new());
    let config =
        BundleRuntimeConfig::capture(bundle, None, resolver.location("test/bus-b").unwrap());
    for encoding in [w::Encoding::Protobuf, w::Encoding::Protojson] {
        let mut preload = Negotiated::load_for_host(catalog.runtime_bundle(), false, true).unwrap();
        // Select one of the two real negotiated encodings before attachment.
        // The client still checks the grant on every invocation.
        let lazy = Arc::get_mut(&mut preload.loaded).unwrap();
        let raw = lazy.loaded_for_test().unwrap();
        assert!(raw.description.encodings.contains(&(encoding as i32)));
        raw.encoding = encoding;
        let source = prepare_source(
            &catalog,
            BundleRuntimeParts {
                reads: None,
                host_runtime: Some(&f.host),
                official: false,
                preload: Some(Arc::new(preload)),
                preload_process: None,
                defer_cached_services: false,
                skip_services: false,
            },
            &config,
        )
        .await
        .unwrap();
        let generation = source.native.as_ref().unwrap();
        generation.start_services().await.unwrap();
        let offers = bus::offers(generation, &f.host).unwrap();
        let offer = &offers[0];
        let invoke = |bytes| {
            offer.endpoint.execute(
                CallContext {
                    session: f.root,
                    caller: "test/bus-client".into(),
                    caller_instance: u64::MAX,
                    deadline_mono_ns: 0,
                    cancel: CancellationToken::new(),
                },
                &offer.spec,
                bytes,
            )
        };

        for input in [MAX_PAYLOAD - 1, MAX_PAYLOAD] {
            for (mode, expected) in [
                ("below", Ok(vec![7; MAX_PAYLOAD - 1])),
                ("at", Ok(vec![7; MAX_PAYLOAD])),
                ("above", Err(Error::Limit)),
                ("empty-attachment", Err(Error::Limit)),
                ("attachment", Err(Error::Limit)),
                ("wrong-contract", Err(Error::BadReply)),
                ("oversize-frame", Err(Error::Limit)),
            ] {
                let mut bytes = json!({"locale":"en","test_reply":mode})
                    .to_string()
                    .into_bytes();
                bytes.resize(input, b' ');
                assert_eq!(invoke(bytes).await, expected, "{mode} {encoding:?} {input}");
            }
        }
        // A rejected reply must not poison the next call.
        assert_eq!(
            invoke(br#"{"locale":"en","text":" ok "}"#.to_vec())
                .await
                .unwrap(),
            br#"{"normalized":"ok"}"#
        );
        let old = Arc::downgrade(generation);
        generation.stop_services().await;
        assert_eq!(invoke(Vec::new()).await, Err(Error::Unavailable));
        assert!(generation.loaded.bus.drained());
        assert!(generation.services.iter().all(|s| s.leases_drained()));
        assert!(f.host.bus.waits.is_empty());
        let report = generation.loaded.get_if_loaded().unwrap().shutdown().await;
        assert_eq!(report.finish_status, Some(STATUS_OK));
        assert!(report.service_errors.is_empty());
        assert_eq!((report.leaked_handles, report.leaked_slabs), (0, 0));
        // An indexed endpoint may stay pinned, but cannot own or revive the old peer.
        drop(source);
        assert!(old.upgrade().is_none());
        assert_eq!(invoke(Vec::new()).await, Err(Error::Unavailable));
        eprintln!(
            "{encoding:?}: zero remaining service leases, executions, activations, wait edges, handles, slabs and retired generations"
        );
    }
}

#[test]
fn hya_bus_execute_envelope_limit_precedes_contract_validation() {
    use w::bundle::ExecuteCapabilityResponse;
    for enc in [ENCODING_PROTOBUF, ENCODING_PROTOJSON] {
        // A valid bounded contract cannot fill a whole 64 KiB control frame.
        // Pad a bad contract to verify the limit on the actual wire bytes.
        let encode = |count: usize| {
            let mut exact = contract::spec(2);
            exact.namespace = "x".repeat(count);
            Packet::<_, Attachment>::new(ExecuteCapabilityResponse {
                exact: Some(exact),
                payload: vec![0xff; MAX_PAYLOAD],
            })
            .encode(enc)
            .unwrap()
            .message
        };
        let overhead = encode(HOST_MESSAGE_BYTES).len() - HOST_MESSAGE_BYTES;
        for len in [
            HOST_MESSAGE_BYTES - 1,
            HOST_MESSAGE_BYTES,
            HOST_MESSAGE_BYTES + 1,
        ] {
            let frame = encode(len - overhead);
            assert_eq!(frame.len(), len);
            let result = Peer::decode_reply_raw(
                enc,
                capability_provider::EXECUTE,
                Reply::new(STATUS_OK, frame),
            );
            if len <= HOST_MESSAGE_BYTES {
                assert_eq!(result.unwrap().message.payload.len(), MAX_PAYLOAD);
            } else {
                assert_eq!(result.unwrap_err().code, STATUS_RESOURCE_EXHAUSTED);
            }
        }
    }
}
