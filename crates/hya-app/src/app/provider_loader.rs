//! Resolve selected bundles and load their provider registrations before publishing the catalog.
use crate::app::bundle_config::BundleConfigResolver;
use crate::app::bundle_runtime::{BundleRuntimeConfig, start_process_provider_host};
use crate::app::installed_bundle_refresh::{ActiveBundles, resolve_active_bundles};
#[cfg(all(unix, feature = "native-v3"))]
use crate::app::native_generation::{Negotiated, descriptor_cache};
use crate::app::provider_registry::ProviderKinds;
use crate::app::provider_sources::{BundleKinds, StartupProviders};
use crate::bundle::{PreparedJsRuntimeMode, PreparedNativeCapability, PreparedRuntimeKind};
use std::collections::BTreeMap;
use std::sync::Arc;

pub(crate) async fn load_from_active(active: &ActiveBundles) -> anyhow::Result<Arc<ProviderKinds>> {
    Ok(
        load_from_file(active, &crate::app::config::active_config_path())
            .await?
            .kinds,
    )
}

pub(super) async fn load_from_file(
    active: &ActiveBundles,
    file: &std::path::Path,
) -> anyhow::Result<StartupProviders> {
    load_for_host(active, file, false).await
}

/// The catalog and the runtime must agree on bus intent, including for
/// providers that also export a driver.
pub(super) async fn load_for_host(
    active: &ActiveBundles,
    file: &std::path::Path,
    offer_bus: bool,
) -> anyhow::Result<StartupProviders> {
    #[cfg(not(all(unix, feature = "native-v3")))]
    let _ = offer_bus;
    let mut native_specs = Vec::new();
    let mut process_specs = Vec::new();
    // A bundle that fails to load is skipped and reported as unavailable.
    let mut failed: Vec<(String, anyhow::Error)> = Vec::new();
    let resolver = BundleConfigResolver::new(file.to_owned(), BTreeMap::new());
    for cat in &active.installed {
        let b = cat.bundle();
        let Some(rt) = b.runtime() else {
            continue;
        };
        if !rt
            .capabilities
            .contains(&PreparedNativeCapability::Providers)
        {
            continue;
        }
        let id = b.identity().id.clone();
        match rt.kind {
            PreparedRuntimeKind::Native => {
                let off = crate::bundle::require_native_abi(&id, rt.abi_version)
                    .and_then(|()| crate::bundle::BundleCatalog::from_verified_catalogs(&[cat]))
                    .map(|c| c.is_official(&id));
                match off {
                    Ok(off) => native_specs.push((id, cat.runtime_bundle().clone(), off)),
                    Err(e) => failed.push((id, e.into())),
                }
            }
            PreparedRuntimeKind::Js if rt.mode == Some(PreparedJsRuntimeMode::Process) => {
                let Some(proc) = cat.bundle_process(&id).cloned() else {
                    let e =
                        anyhow::anyhow!("JS process provider bundle is missing process command");
                    failed.push((id, e));
                    continue;
                };
                match resolver.location(&id) {
                    Ok(loc) => {
                        let cfg = BundleRuntimeConfig::capture(b, Some(&proc), loc);
                        let official = cat.trust_tier == crate::bundle::TrustTier::Official;
                        process_specs.push((id, b.clone(), proc, cfg, official));
                    }
                    Err(e) => failed.push((id, e)),
                }
            }
            _ => {}
        }
    }
    let mut bundles = BTreeMap::new();
    #[cfg(all(unix, feature = "native-v3"))]
    {
        let mut misses = Vec::new();
        for (id, b, off) in native_specs {
            match Negotiated::cached_for_host(&b, off, offer_bus) {
                Ok(Some(neg)) => {
                    bundles.insert(
                        id,
                        Arc::new(BundleKinds::negotiated(b.bundle(), off, Arc::new(neg))),
                    );
                }
                Ok(None) => misses.push((id, b, off)),
                Err(e) => failed.push((id, e)),
            }
        }
        if !misses.is_empty() {
            let tasks = misses.into_iter().map(|(id, b, off)| {
                tokio::task::spawn_blocking(move || {
                    let res = Negotiated::load_eager_with_pending(&b, off, offer_bus);
                    (id, b, off, res)
                })
            });
            let mut pending = Vec::new();
            for j in futures::future::join_all(tasks).await {
                let (id, b, off, res) =
                    j.map_err(|e| anyhow::anyhow!("join provider bundle load task: {e}"))?;
                let (neg, ent) = match res {
                    Ok(r) => r,
                    Err(e) => {
                        failed.push((id, e));
                        continue;
                    }
                };
                if let Some(ent) = ent {
                    pending.push(ent);
                }
                bundles.insert(
                    id,
                    Arc::new(BundleKinds::negotiated(b.bundle(), off, Arc::new(neg))),
                );
            }
            descriptor_cache::store_batch(pending);
        }
    }
    #[cfg(not(all(unix, feature = "native-v3")))]
    for (id, _, _) in native_specs {
        let error = anyhow::Error::msg(super::native_v3::unavailable(&id));
        failed.push((id, error));
    }
    if !process_specs.is_empty() {
        let tasks = process_specs
            .into_iter()
            .map(|(id, b, proc, cfg, official)| async move {
                let host = start_process_provider_host(&b, &proc, &cfg, official, None).await;
                (id, b, host)
            });
        for (id, b, host) in futures::future::join_all(tasks).await {
            match host {
                Ok(host) => {
                    bundles.insert(id, Arc::new(BundleKinds::process(&b, host)));
                }
                Err(e) => failed.push((id, anyhow::anyhow!("{e}"))),
            }
        }
    }
    let mut kinds = ProviderKinds::from_bundles(&bundles)?;
    for (id, e) in failed {
        eprintln!("hya: provider bundle {id} not loaded: {e:#}");
        kinds.mark_unavailable(&id, format!("{e:#}"));
    }
    Ok(StartupProviders {
        kinds: Arc::new(kinds),
        bundles,
    })
}

pub async fn configured(source: &super::InstalledSource) -> anyhow::Result<Arc<ProviderKinds>> {
    load_for_selection(false, None, false, source).await
}

pub async fn load_for_selection(
    bare: bool,
    bundles: Option<&str>,
    pure: bool,
    source: &super::InstalledSource,
) -> anyhow::Result<Arc<ProviderKinds>> {
    let selection = crate::app::builtin_selection_for(bare, bundles)?;
    load_from_active(&resolve_active_bundles(&selection, pure, source).await?).await
}
