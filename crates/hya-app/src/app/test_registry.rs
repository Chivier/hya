use crate::app::config;
use crate::app::installed_source::{InstalledSource, RegistryRead, VerifiedRegistrySnapshot};
use async_trait::async_trait;
use hya_bundle_registry::BundleRegistry;
use std::{path::PathBuf, sync::Arc};

pub(crate) async fn connect(path: &str) -> anyhow::Result<BundleRegistry> {
    Ok(BundleRegistry::connect(
        path,
        || config::profile_names(&config::active_config_path()),
    )
    .await?)
}

pub(crate) fn source(path: PathBuf) -> InstalledSource {
    InstalledSource::file(path, [], |path| {
        Box::pin(async move {
            let reader = connect(
                path.to_str()
                    .ok_or_else(|| anyhow::anyhow!("invalid registry path"))?,
            )
            .await?;
            Ok(Arc::new(reader) as Arc<dyn RegistryRead>)
        })
    })
}

#[async_trait]
impl RegistryRead for BundleRegistry {
    async fn generation(&self) -> anyhow::Result<u64> {
        Ok(BundleRegistry::generation(self).await?)
    }

    async fn verified_profile(&self, profile: &str) -> anyhow::Result<VerifiedRegistrySnapshot> {
        Ok(BundleRegistry::verified_profile(self, profile).await?)
    }
}
