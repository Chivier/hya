//! Connect the editor to the engine's published generation.
use std::sync::Arc;

use super::{ProviderCatalogHost, ProviderManager, PublishedProviders};
use crate::app::{config::active_config_path, provider_registry::ProviderKinds};
use crate::engine::SessionEngine;

impl ProviderCatalogHost for SessionEngine {
    fn snapshot(&self) -> PublishedProviders {
        let current = self.current_generation();
        PublishedProviders {
            router: Arc::clone(current.provider_router()),
            catalog: Arc::clone(current.provider_catalog()),
        }
    }

    fn publish(&self, providers: PublishedProviders) {
        self.publish_provider_catalog(providers.router, providers.catalog);
    }

    fn invalidate_catalog_inputs(&self) {
        SessionEngine::invalidate_catalog_inputs(self);
    }
}

impl ProviderManager {
    #[must_use]
    pub fn new(engine: Arc<SessionEngine>, kinds: Arc<ProviderKinds>) -> Self {
        Self::with_host(engine, kinds, active_config_path())
    }
}
