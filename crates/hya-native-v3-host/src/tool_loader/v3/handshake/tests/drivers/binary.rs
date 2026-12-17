//! Binary driver contract, cancellation and generation lifetime.
use super::*;

#[tokio::test]
async fn binary_requires_full_slot_directory_grant_and_declared_handle() {
    let peer = Arc::new(Directory::default());
    for (loaded, handle, code) in [
        (load::<true>(true), 42, STATUS_UNIMPLEMENTED),
        (load::<false>(false), 42, STATUS_PERMISSION_DENIED),
        (load::<false>(true), 43, STATUS_NOT_FOUND),
    ] {
        let err = loaded
            .client()
            .run_binary_driver(handle, context(), SCHEMA, vec![], peer.clone())
            .await
            .unwrap_err();
        assert_eq!(err.code, code);
        assert_eq!(loaded.shutdown().await.finish_status, Some(STATUS_OK));
    }
    assert_eq!(peer.calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn binary_checks_both_steps_and_reuses_unchanged_input() {
    let loaded = load::<false>(true);
    let client = loaded.client();
    let peer = Arc::new(Directory::default());
    let run =
        |schema, payload| client.run_binary_driver(42, context(), schema, payload, peer.clone());
    for (p, code) in [
        ("none", STATUS_DATA_LOSS),
        ("twice", STATUS_DATA_LOSS),
        ("null", STATUS_DATA_LOSS),
        ("embedded", STATUS_DATA_LOSS),
        ("malformed", STATUS_DATA_LOSS),
        ("limit", STATUS_RESOURCE_EXHAUSTED),
    ] {
        assert_eq!(
            run(SCHEMA, p.as_bytes().to_vec()).await.unwrap_err().code,
            code
        );
    }
    assert_eq!(
        run([7; 32], vec![]).await.unwrap_err().code,
        STATUS_INVALID_ARGUMENT
    );
    assert_eq!(
        run(SCHEMA, vec![0; BINARY_MAX_PAYLOAD + 1])
            .await
            .unwrap_err()
            .code,
        STATUS_RESOURCE_EXHAUSTED
    );
    assert_eq!(peer.calls.load(Ordering::Relaxed), 0);
    for p in ["wrong", "invalid-finish"] {
        assert_eq!(
            run(SCHEMA, p.as_bytes().to_vec()).await.unwrap_err().code,
            STATUS_DATA_LOSS
        );
    }
    let data = vec![0xff; BINARY_MAX_PAYLOAD];
    let addr = data.as_ptr();
    let response = run(SCHEMA, data).await.unwrap();
    assert_eq!(response.payload.as_ptr(), addr);
    assert_eq!(response.payload, vec![0xff; BINARY_MAX_PAYLOAD]);
    assert_eq!(
        run(SCHEMA, b"transform".to_vec()).await.unwrap().payload,
        b"transformed"
    );
    assert_eq!(peer.calls.load(Ordering::Relaxed), 4);
    assert_eq!(loaded.shutdown().await.finish_status, Some(STATUS_OK));
    assert_eq!(
        run(SCHEMA, Vec::new()).await.unwrap_err().code,
        STATUS_UNAVAILABLE
    );
}

#[tokio::test]
async fn binary_drop_and_shutdown_cancel_only_child_and_drain_before_finish() {
    let loaded = load::<false>(true);
    let client = loaded.client();
    let peer = Arc::new(Directory::default());
    let parent = context();
    let run = || {
        Box::pin(client.run_binary_driver(
            42,
            parent.clone(),
            SCHEMA,
            b"hold".to_vec(),
            peer.clone(),
        ))
    };
    {
        let _ambient = crate::tool::deadline::install_scoped(Duration::from_secs(30));
        let mut dropped = run();
        assert!(futures::poll!(&mut dropped).is_pending());
        std::thread::scope(|scope| {
            scope.spawn(move || {
                assert!(tokio::runtime::Handle::try_current().is_err());
                drop(dropped);
            });
        });
    }
    assert!(lock(&peer.child).take().unwrap().is_cancelled());
    assert_eq!(client.pending_bus_drains(), 1);
    tokio::time::timeout(Duration::from_secs(3), peer.resumed.notified())
        .await
        .unwrap();
    let resumed = lock(&peer.resumed_on).take().unwrap();
    assert_eq!(resumed, client.outbound.runtime.id());
    assert_ne!(resumed, tokio::runtime::Handle::current().id());
    assert!(futures::poll!(Box::pin(client.outbound.drained())).is_pending());
    peer.release.notify_one();
    tokio::time::timeout(Duration::from_secs(3), client.outbound.drained())
        .await
        .unwrap();
    assert!(!parent.cancel.is_cancelled());
    let mut running = run();
    assert!(futures::poll!(&mut running).is_pending());
    let mut shutdown = Box::pin(loaded.shutdown());
    assert!(futures::poll!(&mut shutdown).is_pending());
    assert!(lock(&peer.child).take().unwrap().is_cancelled());
    assert!(futures::poll!(&mut running).is_pending());
    assert!(futures::poll!(Box::pin(client.outbound.drained())).is_pending());
    peer.release.notify_one();
    assert_eq!(running.await.unwrap_err().code, STATUS_CANCELLED);
    assert_eq!(shutdown.await.finish_status, Some(STATUS_OK));
    assert_eq!(client.pending_bus_drains(), 0);
    assert!(!parent.cancel.is_cancelled());
}

#[tokio::test]
async fn binary_deadline_returns_early_but_retains_lease_until_provider_terminal() {
    let loaded = load::<false>(true);
    let client = loaded.client();
    let peer = Arc::new(Directory::default());
    let mut parent = context();
    parent.deadline_mono_ns = 1;
    assert_eq!(
        client
            .run_binary_driver(42, parent.clone(), SCHEMA, vec![], peer.clone())
            .await
            .unwrap_err()
            .code,
        STATUS_DEADLINE_EXCEEDED
    );
    assert_eq!(peer.calls.load(Ordering::Relaxed), 0);
    parent.deadline_mono_ns = crate::tool_loader::v3::scope::monotonic_ns() + 100_000_000;
    let mut run = Box::pin(client.run_binary_driver(
        42,
        parent.clone(),
        SCHEMA,
        b"hold".to_vec(),
        peer.clone(),
    ));
    assert!(futures::poll!(&mut run).is_pending());
    let child = lock(&peer.child).take().unwrap();
    let error = tokio::time::timeout(Duration::from_secs(3), run)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code, STATUS_DEADLINE_EXCEEDED);
    assert!(child.is_cancelled());
    assert!(!parent.cancel.is_cancelled());
    assert_eq!(client.pending_bus_drains(), 1);
    assert!(futures::poll!(Box::pin(client.outbound.drained())).is_pending());
    let mut shutdown = Box::pin(loaded.shutdown());
    assert!(futures::poll!(&mut shutdown).is_pending());
    peer.release.notify_one();
    assert_eq!(shutdown.await.finish_status, Some(STATUS_OK));
    assert_eq!(client.pending_bus_drains(), 0);
    assert_eq!(peer.calls.load(Ordering::Relaxed), 1);
}

#[test]
fn binary_context_uses_the_earlier_budget_and_keeps_expired_deadlines() {
    let mut ctx = context();
    assert!(ctx.remaining().is_none());
    let _clock = crate::tool::deadline::install_scoped(Duration::from_secs(30));
    ctx.deadline_mono_ns = u64::MAX;
    ctx.inherit_deadline();
    assert!(ctx.remaining().unwrap() <= Duration::from_secs(30));
    ctx.deadline_mono_ns = 1;
    ctx.inherit_deadline();
    assert_eq!(ctx.deadline_mono_ns, 1);
    assert_eq!(ctx.remaining(), Some(Duration::ZERO));
}
