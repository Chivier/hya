//! Stage provider routes while installing bundles. Hold the same write lock as
//! ordinary edits until the caller can publish all parts of the new generation.
use std::collections::BTreeMap;
use std::sync::Arc;

use super::{ModelsRev, ProviderManager};
use crate::app::{
    config::DiscoverMode, provider_registry::ProviderKinds, provider_sources::BundleKinds,
};
use crate::core_kernel::CoreError;

pub(crate) struct PreparedProviderPublication<'a> {
    manager: &'a ProviderManager,
    _guard: tokio::sync::MutexGuard<'a, Option<ModelsRev>>,
    kinds: Arc<ProviderKinds>,
    router: Arc<dyn crate::provider::ModelRouting>,
    catalog: Arc<crate::provider::ProviderCatalogSnapshot>,
}

impl PreparedProviderPublication<'_> {
    pub(crate) fn publish(&self) {
        self.manager
            .state
            .engine
            .publish_provider_catalog(Arc::clone(&self.router), Arc::clone(&self.catalog));
        self.manager.state.kinds.store(Arc::clone(&self.kinds));
    }
}

impl ProviderManager {
    pub(crate) async fn prepare_bundle_publication(
        &self,
        bundles: BTreeMap<String, Arc<BundleKinds>>,
    ) -> Result<Option<PreparedProviderPublication<'_>>, CoreError> {
        let guard = self.state.lock.lock().await;
        let Some(kinds) = self
            .state
            .kinds
            .load()
            .replacement(&bundles)
            .map_err(|e| CoreError::Invalid(e.to_string()))?
        else {
            return Ok(None);
        };
        let r = self
            .build(None, DiscoverMode::Never, &kinds)
            .await
            .map_err(|e| CoreError::Invalid(format!("rebuild provider routes: {e:#}")))?;
        Ok(Some(PreparedProviderPublication {
            manager: self,
            _guard: guard,
            kinds: Arc::new(kinds),
            router: Arc::new(r.router),
            catalog: r.catalog,
        }))
    }
}
