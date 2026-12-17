//! Handoff waiters can outlive the engine that supplied their scope pins.
use super::{fixture::engine, locks::lock as mlock};
use crate::engine::catalog_scope::ScopeKey;
use hya_domain::domain::SessionId as Sid;
use std::{path::PathBuf, sync::Arc, time::Duration};

#[tokio::test]
#[allow(clippy::unwrap_used)]
async fn service_scope_waiter_releases_storage_before_service_completion() {
    let engine = engine().await;
    let store = Arc::downgrade(&engine.store);
    let session = Sid::new();
    let lease = engine.service_leases.acquire(engine.bus.clone(), session);
    let cache = engine.runtime.scope_cache();
    let key = ScopeKey::Directory(PathBuf::from("/service-scope"));
    let waiters = engine.scope_invalidations.service_waiters.clone();
    for _ in 0..2 {
        let pin = cache.pin(key.clone(), &cache.admit()).unwrap();
        drop(engine.pinned_service_handoff(session, pin));
    }
    assert_eq!(mlock(&waiters).len(), 1);
    drop(engine);
    assert!(store.upgrade().is_none());
    drop(lease);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !mlock(&waiters).is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}
