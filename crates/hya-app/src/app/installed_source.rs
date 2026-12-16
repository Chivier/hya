//! Read verified catalog snapshots without depending on an installer or its database.
use super::file_changes::FileIdentity;
pub use crate::bundle::installed::{
    BundleProfileOverrides, UnreadableBundleRegistryRecord, VerifiedRegistrySnapshot,
};
use async_trait::async_trait;
use futures::future::BoxFuture;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

/// An authenticated catalog view. A profile's overrides, unreadable entries
/// and bundles must all belong to the generation returned in the snapshot.
#[async_trait]
pub trait RegistryRead: Send + Sync {
    async fn generation(&self) -> anyhow::Result<u64>;
    async fn verified_profile(&self, profile: &str) -> anyhow::Result<VerifiedRegistrySnapshot>;
}

type Reader = Arc<dyn RegistryRead>;
type Open = fn(&Path) -> BoxFuture<'_, anyhow::Result<Reader>>;

/// Default to no installed bundles. A host can supply a reader directly or
/// a file opener so a replacement on disk releases the old reader.
#[derive(Clone, Default)]
pub struct InstalledSource(Option<Source>);

#[derive(Clone)]
enum Source {
    Reader(Reader),
    File { paths: Vec<PathBuf>, open: Open },
}

impl std::fmt::Debug for InstalledSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0.as_ref() {
            None => f.write_str("Disabled"),
            Some(Source::Reader(_)) => f.write_str("Reader"),
            Some(Source::File { paths, .. }) => f.debug_tuple("File").field(paths).finish(),
        }
    }
}

pub(super) enum Target {
    Reader(Reader),
    File {
        path: PathBuf,
        identity: FileIdentity,
        open: Open,
    },
}

impl InstalledSource {
    pub fn reader(reader: Reader) -> Self {
        Self(Some(Source::Reader(reader)))
    }

    /// The first file determines identity. Side files only trigger refreshes.
    pub fn file(path: PathBuf, side_files: impl IntoIterator<Item = PathBuf>, open: Open) -> Self {
        let paths = std::iter::once(path).chain(side_files).collect();
        Self(Some(Source::File { paths, open }))
    }

    pub(super) fn watch_files(&self) -> &[PathBuf] {
        match &self.0 {
            Some(Source::File { paths, .. }) => paths,
            _ => &[],
        }
    }

    pub(super) fn target(&self) -> std::io::Result<Option<Target>> {
        Ok(match &self.0 {
            None => None,
            Some(Source::Reader(r)) => Some(Target::Reader(r.clone())),
            Some(Source::File { paths, open }) => {
                let path = &paths[0];
                FileIdentity::read(path)?.map(|identity| Target::File {
                    path: path.clone(),
                    identity,
                    open: *open,
                })
            }
        })
    }
}

impl Target {
    pub(super) fn same_source(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Reader(a), Self::Reader(b)) => Arc::ptr_eq(a, b),
            (
                Self::File {
                    path: a,
                    identity: x,
                    ..
                },
                Self::File {
                    path: b,
                    identity: y,
                    ..
                },
            ) => a == b && x == y,
            _ => false,
        }
    }

    pub(super) async fn open(&self) -> anyhow::Result<Reader> {
        match self {
            Self::Reader(r) => Ok(r.clone()),
            Self::File { path, open, .. } => open(path).await,
        }
    }
}

#[cfg(test)]
pub(crate) mod test_registry {
    use super::*;
    use crate::app::config;
    use hya_bundle_registry::BundleRegistry;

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
                Ok(Arc::new(reader) as Reader)
            })
        })
    }

    #[async_trait]
    impl RegistryRead for BundleRegistry {
        async fn generation(&self) -> anyhow::Result<u64> {
            Ok(BundleRegistry::generation(self).await?)
        }

        async fn verified_profile(
            &self,
            profile: &str,
        ) -> anyhow::Result<VerifiedRegistrySnapshot> {
            Ok(BundleRegistry::verified_profile(self, profile).await?)
        }
    }
}
