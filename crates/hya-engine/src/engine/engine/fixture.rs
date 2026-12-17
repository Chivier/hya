//! Shared engine-and-store fixture for engine tests.
use std::sync::Arc;

use super::handle::SessionEngine;
use crate::engine::{
    bus::EventBus,
    test_support::{runtime, stand_in_registry},
};
use crate::tool::{PermissionPlane, PermissionPolicy};

pub(crate) async fn engine() -> SessionEngine {
    engine_with_store().await.0
}

#[allow(clippy::unwrap_used)]
pub(crate) async fn engine_with_store() -> (SessionEngine, crate::store::SessionStore) {
    let store = crate::store::SessionStore::connect_memory().await.unwrap();
    let engine = SessionEngine::new(
        store.clone(),
        Arc::new(crate::provider::ProviderRouter::new()),
        runtime(stand_in_registry()),
        PermissionPlane::new(PermissionPolicy::default()).0,
        EventBus::default(),
    );
    (engine, store)
}
