//! Exercise the separately built consumer and provider with each negotiated encoding.
use super::*;
use crate::app::bundle_runtime::{BundleRuntimeParts, CachedBundleSource, prepare_source};
use crate::app::native_rpc::Peer;
use crate::engine::hya_bus::{CallContext, Error, MAX_PAYLOAD};
use crate::tool_loader::{HOST_MESSAGE_BYTES, Reply};
use hya_native_v3_wire::dispatch::bundle::capability_provider;

async fn load_encoded(
    f: &Fixture,
    catalog: &PreparedCatalog,
    encoding: w::Encoding,
) -> CachedBundleSource {
    let mut preload = Negotiated::load_for_host(catalog.runtime_bundle(), false, true).unwrap();
    // Select one of the two real negotiated encodings before attachment.
    // The client still checks the grant on every invocation.
    let lazy = Arc::get_mut(&mut preload.loaded).unwrap();
    let raw = lazy.loaded_for_test().unwrap();
    assert!(raw.description.encodings.contains(&(encoding as i32)));
    raw.encoding = encoding;
    start_peer(f, catalog, preload).await
}

async fn start_peer(
    f: &Fixture,
    catalog: &PreparedCatalog,
    preload: Negotiated,
) -> CachedBundleSource {
    let bundle = &catalog.bundles()[0];
    let resolver = BundleConfigResolver::new(f._dir.path().join("config.toml"), BTreeMap::new());
    let config = BundleRuntimeConfig::capture(
        bundle,
        None,
        resolver.location(&bundle.identity().id).unwrap(),
    );
    let source = prepare_source(
        catalog,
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
    source
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hya_bus_large_invoke_roundtrips_through_both_ordinary_rpc_encodings() {
    let consumer = prepare("client", "drivers");
    let provider = prepare("b", "apis, services");
    let text = format!(
        "  start-{}\0{}-end  ",
        "雪".repeat(32 * 1024),
        "🚀".repeat(40 * 1024)
    );
    for encoding in [w::Encoding::Protobuf, w::Encoding::Protojson] {
        let f =
            Fixture::build_with_policy(Vec::new(), false, false, Vec::new(), None, Some(&policy()))
                .await;
        let client = load_encoded(&f, &consumer, encoding).await;
        let service = load_encoded(&f, &provider, encoding).await;
        let bundles =
            BundleCatalog::from_verified_catalogs(&[host_catalog(), &consumer, &provider]).unwrap();
        let agents = Arc::new(AgentCatalog::new(Arc::new(bundles)).unwrap());
        let runtime = f.engine.runtime_registry();
        runtime
            .refresh(|candidate| {
                candidate.replace_catalog(agents);
                candidate.upsert_sources(vec![client.source, service.source])
            })
            .unwrap();
        f.engine.refresh_session_bundles(f.root).await.unwrap();
        let driver = runtime.native_driver("test/bus-client:normalize").unwrap();

        // The explicit provider forces ordinary Run. The consumer discovers
        // revision 2, invokes it using the SDK, and compares the full response.
        let run = async || {
            let request = DriverRequest {
                session: f.root,
                agent: None,
                model: None,
                workdir: f._dir.path().into(),
                args: json!({"provider":"test/bus-b","text":text,"verify_large":true}),
            };
            let reply = tokio::time::timeout(
                Duration::from_secs(30),
                driver.run(request, CancellationToken::new()),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(reply.exit_code, 0);
            serde_json::from_str::<Value>(&reply.stdout).unwrap()
        };
        let expected = json!({
            "provider": "test/bus-b",
            "revision": 2,
            "encoding": encoding as i32,
            "bytes": text.trim().len(),
        });
        assert_eq!(run().await, expected);
        // A live admission change must still apply to a payload in an attachment.
        let path = f._dir.path().join("bus-policy.json");
        let mut restricted: Value = serde_json::from_str(&policy()).unwrap();
        restricted["discover_only"] = json!(true);
        std::fs::write(&path, restricted.to_string()).unwrap();
        f.host.bus.policy.reload();
        assert_eq!(run().await, json!({"error":STATUS_PERMISSION_DENIED}));
        std::fs::write(path, policy()).unwrap();
        f.host.bus.policy.reload();
        assert_eq!(run().await, expected);
        drop(driver);
        runtime.shutdown_sources().await;
    }
}

fn context(f: &Fixture) -> CallContext {
    CallContext::new(
        f.root,
        "test/bus-client",
        u64::MAX,
        0,
        CancellationToken::new(),
    )
}

#[tokio::test]
async fn hya_bus_legacy_provider_receives_only_inline_requests() {
    let f = Fixture::build_with_policy(Vec::new(), false, false, Vec::new(), None, Some(&policy()))
        .await;
    let catalog = prepare("b", "apis, services");
    let mut preload = Negotiated::load_for_host(catalog.runtime_bundle(), false, true).unwrap();
    // Simulate an old peer. A stale cached descriptor must not grant support
    // for attached requests when the live peer never advertised it.
    let lazy = Arc::get_mut(&mut preload.loaded).unwrap();
    assert!(lazy.description.bus_attachments);
    lazy.loaded_for_test().unwrap().description.bus_attachments = false;
    let source = start_peer(&f, &catalog, preload).await;
    let generation = source.native.as_ref().unwrap();
    let offers = bus::offers(generation, &f.host).unwrap().contracts;
    let offer = &offers[0];
    let invoke = async |bytes| {
        let reply = offer
            .endpoint
            .execute(context(&f), Some(&offer.spec), bytes);
        reply.await.map(|reply| reply.payload)
    };
    let mut bytes = br#"{"locale":"en","text":" ok "}"#.to_vec();
    bytes.resize(BINARY_MAX_PAYLOAD + 1, b' ');
    assert_eq!(invoke(bytes.clone()).await, Err(Error::Incompatible));
    bytes.pop();
    assert_eq!(invoke(bytes).await.unwrap(), br#"{"normalized":"ok"}"#);
    generation.stop_services().await;
    assert!(generation.loaded.bus.drained());
    let report = generation.loaded.get_if_loaded().unwrap().shutdown().await;
    assert_eq!(report.finish_status, Some(STATUS_OK));
    assert_eq!((report.leaked_handles, report.leaked_slabs), (0, 0));
}

#[tokio::test]
async fn hya_bus_execute_rejects_provider_faults_and_releases_every_generation() {
    let f = Fixture::build_with_policy(Vec::new(), false, false, Vec::new(), None, Some(&policy()))
        .await;
    let catalog = prepare("b", "apis, services");
    for encoding in [w::Encoding::Protobuf, w::Encoding::Protojson] {
        let source = load_encoded(&f, &catalog, encoding).await;
        let generation = source.native.as_ref().unwrap();
        let offers = bus::offers(generation, &f.host).unwrap().contracts;
        let offer = &offers[0];
        let invoke = async |bytes| {
            let reply = offer
                .endpoint
                .execute(context(&f), Some(&offer.spec), bytes);
            reply.await.map(|reply| reply.payload)
        };

        for input in [BINARY_MAX_PAYLOAD, BINARY_MAX_PAYLOAD + 1, 256 * 1024] {
            for (mode, expected) in [
                ("inline", Ok(vec![7; BINARY_MAX_PAYLOAD])),
                ("attached", Ok(vec![7; BINARY_MAX_PAYLOAD + 1])),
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
        // Probe the resource ceiling separately from the inline/attachment matrix.
        let max = invoke(br#"{"locale":"en","test_reply":"at"}"#.to_vec())
            .await
            .unwrap();
        assert_eq!(max.len(), MAX_PAYLOAD);
        assert!(max.iter().all(|&byte| byte == 7));
        drop(max);
        assert_eq!(
            invoke(br#"{"locale":"en","test_reply":"above"}"#.to_vec()).await,
            Err(Error::Limit)
        );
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
                payload: vec![0xff; BINARY_MAX_PAYLOAD],
                prepared_event_offers: Vec::new(),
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
                assert_eq!(result.unwrap().message.payload.len(), BINARY_MAX_PAYLOAD);
            } else {
                assert_eq!(result.unwrap_err().code, STATUS_RESOURCE_EXHAUSTED);
            }
        }
    }
}
