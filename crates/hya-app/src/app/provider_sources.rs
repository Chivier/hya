//! Mount negotiated providers and reuse a verified, preloaded host during startup.
//! Ordinary lookups retain the serving generations without getting access to the hosts.
use super::provider_registry::ProviderKinds;
use crate::app::files::DirGuard;
#[cfg(all(unix, feature = "native-v3"))]
use crate::app::native_generation::Negotiated;
use crate::bundle::Bundle;
use crate::plugin::PluginHost;
use crate::provider::{KindConflict, process::ProcessProviderKind};
use std::{collections::BTreeMap, sync::Arc};

pub(crate) struct ProcessProviderHost {
    pub(crate) host: Arc<PluginHost>,
    pub(crate) official: bool,
    pub(crate) config_digest: Option<[u8; 32]>,
    pub(super) _root: DirGuard,
}

impl ProcessProviderHost {
    fn kinds(self: &Arc<Self>) -> Vec<Arc<ProcessProviderKind>> {
        let owner: Arc<dyn std::any::Any + Send + Sync> = Arc::clone(self) as _;
        self.host
            .providers()
            .into_iter()
            .map(|(conn, info)| {
                Arc::new(ProcessProviderKind::new(conn, info).with_owner(Arc::clone(&owner)))
            })
            .collect()
    }
}

pub(crate) enum BundleKinds {
    #[cfg(all(unix, feature = "native-v3"))]
    Native {
        digest: String,
        generation: Arc<Negotiated>,
        official: bool,
    },
    Process {
        digest: String,
        host: Arc<ProcessProviderHost>,
        kinds: Vec<Arc<ProcessProviderKind>>,
    },
}

/// A startup snapshot pairs the published kinds and their source handles.
/// After the first refresh, only the registry's generation leases are needed.
pub(crate) struct StartupProviders {
    pub(super) kinds: Arc<ProviderKinds>,
    pub(super) bundles: BTreeMap<String, Arc<BundleKinds>>,
}

impl std::fmt::Debug for StartupProviders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.kinds.fmt(f)
    }
}

impl StartupProviders {
    #[cfg(all(unix, feature = "native-v3"))]
    pub(crate) fn preloaded(&self, b: &Bundle, official: bool) -> Option<Arc<Negotiated>> {
        let l = self.bundles.get(&b.identity().id)?;
        match l.as_ref() {
            BundleKinds::Native {
                digest,
                generation,
                official: off,
            } if *digest == b.digest() && *off == official => Some(Arc::clone(generation)),
            _ => None,
        }
    }

    pub(crate) fn preloaded_process(
        &self,
        b: &Bundle,
        config_digest: Option<[u8; 32]>,
        official: bool,
    ) -> Option<Arc<ProcessProviderHost>> {
        let l = self.bundles.get(&b.identity().id)?;
        match l.as_ref() {
            BundleKinds::Process { digest, host, .. }
                if *digest == b.digest()
                    && host.config_digest == config_digest
                    && host.official == official =>
            {
                Some(Arc::clone(host))
            }
            _ => None,
        }
    }
}

impl ProviderKinds {
    pub(crate) fn replacement(
        &self,
        bundles: &BTreeMap<String, Arc<BundleKinds>>,
    ) -> Result<Option<Self>, KindConflict> {
        if bundles.len() == self.leases.len()
            && bundles.iter().all(|(id, source)| {
                self.leases
                    .get(id)
                    .is_some_and(|old| Arc::ptr_eq(old, &source.lease()))
            })
        {
            return Ok(None);
        }
        Self::from_bundles(bundles).map(Some)
    }

    pub(crate) fn from_bundles(
        bundles: &BTreeMap<String, Arc<BundleKinds>>,
    ) -> Result<Self, KindConflict> {
        let mut kinds = Self::core();
        for (id, source) in bundles {
            source.mount(&mut kinds, id)?;
            kinds.leases.insert(id.clone(), source.lease());
        }
        Ok(kinds)
    }
}

impl BundleKinds {
    /// Rebuilding a bundle wrapper around the same live host is a no-op.
    /// Even identical bundle bytes can start a different process or native peer.
    fn lease(&self) -> Arc<dyn Send + Sync> {
        match self {
            #[cfg(all(unix, feature = "native-v3"))]
            Self::Native { generation, .. } => generation.clone(),
            Self::Process { host, .. } => host.clone(),
        }
    }

    #[cfg(all(test, unix, feature = "native-v3"))]
    pub(crate) fn load(b: &Bundle, official: bool) -> anyhow::Result<Self> {
        Ok(Self::negotiated(
            b,
            official,
            Arc::new(Negotiated::load(&b.clone().into(), official)?),
        ))
    }

    #[cfg(all(unix, feature = "native-v3"))]
    pub(crate) fn negotiated(b: &Bundle, official: bool, generation: Arc<Negotiated>) -> Self {
        Self::Native {
            digest: b.digest().to_owned(),
            generation,
            official,
        }
    }

    pub(crate) fn process(b: &Bundle, host: Arc<ProcessProviderHost>) -> Self {
        let kinds = host.kinds();
        Self::Process {
            digest: b.digest().to_owned(),
            host,
            kinds,
        }
    }

    fn mount(&self, kinds: &mut ProviderKinds, id: &str) -> Result<(), KindConflict> {
        match self {
            #[cfg(all(unix, feature = "native-v3"))]
            BundleKinds::Native { generation, .. } => {
                for k in &generation.kinds {
                    kinds.register_host(id, k.entry.clone(), &k.aliases, Arc::clone(&k.codec))?;
                }
            }
            BundleKinds::Process { kinds: pk, .. } => {
                for k in pk {
                    kinds.register_process(id, k)?;
                }
            }
        }
        Ok(())
    }
}
