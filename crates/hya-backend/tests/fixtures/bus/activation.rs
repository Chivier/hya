//! Force every caller to reach a real deferred service before releasing it.
//! The barrier is driven by polling. No wall-clock sleeps decide the ordering.
use super::*;
use crate::engine::hya_bus::{CallContext, Error};

enum Outcome {
    PartialCancel,
    AllCancel,
    SenderLost,
    StartFailure,
    Revoke,
    Retire,
    Expired,
}

async fn deferred(catalog: &PreparedCatalog, outcome: Outcome) {
    let f = Fixture::build_with_policy(Vec::new(), false, false, Vec::new(), None, Some(&policy()))
        .await;
    let db = f._dir.path().join("registry.sqlite3");
    let registry = BundleRegistry::connect(db.to_str().unwrap()).await.unwrap();
    let refresh = InstalledBundleRefresh::new(db)
        .with_config_file(f._dir.path().join("config.toml"))
        .with_host_runtime(f.host.clone())
        .with_defer_cached_services(true);
    let runtime = f.engine.runtime_registry();
    install_host_peer(&registry, catalog, 1).await;
    assert!(refresh.refresh_if_changed(&runtime).await.unwrap());
    let mut pending = refresh.take_deferred_services();
    assert_eq!(pending.len(), 1);
    let (generation, ready) = pending.pop().unwrap();
    let offers = bus::offers(&generation, &f.host).unwrap();
    let offer = &offers[0];
    let mut calls = Vec::new();
    let mut cancels = Vec::new();
    for i in 0..32 {
        let cancel = CancellationToken::new();
        let ctx = CallContext {
            session: f.root,
            caller: "test/bus-client".into(),
            caller_instance: u64::MAX - i,
            deadline_mono_ns: if matches!(outcome, Outcome::Expired) {
                1
            } else {
                0
            },
            cancel: cancel.clone(),
        };
        let bytes = br#"{"text":"  ready ","locale":"en"}"#.to_vec();
        let mut call = offer.endpoint.execute(ctx, &offer.spec, bytes);
        assert!(futures::poll!(&mut call).is_pending());
        calls.push(call);
        cancels.push(cancel);
    }
    assert!(generation.loaded.get_if_loaded().is_none());
    let count = match outcome {
        Outcome::PartialCancel => 16,
        Outcome::AllCancel => 32,
        _ => 0,
    };
    for (cancel, mut call) in cancels.iter().zip(calls.drain(..count)) {
        cancel.cancel();
        assert_eq!(
            futures::poll!(&mut call),
            std::task::Poll::Ready(Err(Error::Cancelled))
        );
    }
    assert!(generation.loaded.get_if_loaded().is_none());
    let expected = match outcome {
        Outcome::SenderLost | Outcome::AllCancel => {
            drop(ready);
            Err(Error::Unavailable)
        }
        Outcome::StartFailure => {
            // Put the real fixture into its duplicate-start error state. Even
            // a positive readiness notification cannot turn this into a grant.
            let loaded = generation.loaded.get_or_load_async().await.unwrap();
            let start = hya_native_v3_wire::dispatch::bundle::service::START.id;
            let _: Packet<w::Empty, _> = relay(
                &loaded.client(),
                start.interface,
                start.method,
                Packet::new(b::ExportRef { handle: 1 }),
            )
            .await
            .unwrap();
            generation.start_services().await.unwrap_err();
            ready.send(true).unwrap();
            Err(Error::Unavailable)
        }
        Outcome::Retire => {
            generation.retire();
            generation.start_services().await.unwrap();
            drop(ready);
            Err(Error::Unavailable)
        }
        Outcome::PartialCancel | Outcome::Revoke | Outcome::Expired => {
            generation.start_services().await.unwrap();
            assert!(generation.loaded.get_if_loaded().is_some());
            if matches!(outcome, Outcome::Revoke) {
                std::fs::write(f._dir.path().join("bus-policy.json"), r#"{"rules":[]}"#).unwrap();
                f.host.bus_policy.reload();
            }
            ready.send(true).unwrap();
            match outcome {
                Outcome::Revoke => Err(Error::Denied),
                Outcome::Expired => Err(Error::Deadline),
                _ => Ok(br#"{"normalized":"ready"}"#.to_vec()),
            }
        }
    };
    let results = tokio::time::timeout(Duration::from_secs(15), futures::future::join_all(calls))
        .await
        .unwrap();
    assert_eq!(results, vec![expected; 32 - count]);
    if matches!(
        outcome,
        Outcome::SenderLost | Outcome::AllCancel | Outcome::Retire
    ) {
        assert!(generation.loaded.get_if_loaded().is_none());
    }
    runtime.shutdown_sources().await;
}

#[tokio::test]
async fn hya_bus_deferred_service_rechecks_every_waiter() {
    let _env = crate::app::test_env::StableEnvGuard::new();
    let catalog = prepare("b", "apis, services");
    cache_host_peer_descriptor(&catalog).await;
    for outcome in [
        Outcome::PartialCancel,
        Outcome::AllCancel,
        Outcome::SenderLost,
        Outcome::StartFailure,
        Outcome::Revoke,
        Outcome::Retire,
        Outcome::Expired,
    ] {
        deferred(&catalog, outcome).await;
    }
}

#[tokio::test]
async fn hya_bus_activation_rejects_stale_cached_contract_and_permissions() {
    let _env = crate::app::test_env::StableEnvGuard::new();
    let catalog = prepare("a", "apis, hooks");
    cache_host_peer_descriptor(&catalog).await;
    let bundle = &catalog.bundles()[0];
    for drift in 0..3 {
        let mut generation = Negotiated::try_load_cached(bundle, false).unwrap().unwrap();
        let lazy = Arc::get_mut(&mut generation.loaded).unwrap();
        let desc = Arc::make_mut(&mut lazy.description);
        match drift {
            0 => {
                desc.capability_offers[0]
                    .spec
                    .as_mut()
                    .unwrap()
                    .schema_sha256[0] ^= 1
            }
            1 => desc.optional.push(Default::default()),
            _ => desc.exports[0].handle += 1,
        }
        let results = futures::future::join_all(
            (0..32).map(|_| generation.loaded.bus.load(&generation.loaded)),
        )
        .await;
        assert!(results.iter().all(|r| matches!(r, Err(Error::Unavailable))));
        assert!(generation.loaded.bus.stale());
        assert!(generation.loaded.get_if_loaded().is_none());
    }
    let repaired = Negotiated::try_load_cached(bundle, false).unwrap().unwrap();
    repaired
        .loaded
        .get_or_load_async()
        .await
        .unwrap()
        .shutdown()
        .await;
}
