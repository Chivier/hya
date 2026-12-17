//! Read bundle settings from a fixed runtime snapshot.
use super::BundleConfigResolver;
use crate::app::config::EngineSettings;
use std::collections::BTreeMap;

impl EngineSettings {
    #[must_use]
    pub fn bundle_config_json(&self, id: &str) -> serde_json::Value {
        BundleConfigResolver::new(self.resolved_config_file(), BTreeMap::new())
            .with_inline(&self.file.bundles.inline)
            .read(id)
            .unwrap_or_else(|e| {
                tracing::warn!(
                    target: concat!(env!("CARGO_CRATE_NAME"), "::app::config"),
                    error = %e, bundle_id = id, "read bundle configuration"
                );
                serde_json::Value::Null
            })
    }
}
