//! Server-initiated bundle management and registry queries.
use crate::app::bundle_registry::NamespaceInstallPolicy;
use crate::bundle::BuiltinBundleSelection;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::admin::{
    BUNDLE_NOT_FOUND, BundleControlError, BundleListing, SCOPE_USER, err, failure,
    inspect_installable, install_policy, invalid, listings, open_registry, project_error, remove,
    reserved_agent_ids, run_install_check, set_enabled, store_error, verified_install_candidate,
};
use super::cli::{find_backend, install::install_registry, refresh_other_profiles};
use super::project_install::install_project_bundle;
use crate::bundle_tooling::registry::{
    BundleSpec, RegistryConfig, RegistryEntry, RegistryError, RegistryIndexEntry,
};

fn parse_spec(spec: &str) -> Result<BundleSpec, BundleControlError> {
    let spec = spec.trim();
    spec.parse()
        .map_err(|e| invalid(format!("invalid bundle `{spec}`: {e:#}")))
}
fn unknown_registry(name: &str) -> BundleControlError {
    err(
        BUNDLE_NOT_FOUND,
        format!("unknown bundle registry `{name}`"),
    )
}

#[derive(Clone, Debug)]
pub(crate) struct BundleManager {
    builtin_selection: BuiltinBundleSelection,
    /// The configuration profile whose enable state this server reads and writes.
    profile: String,
    /// This server's database, which tells its own discovery apart from other profiles'.
    db: String,
}

impl BundleManager {
    pub(crate) fn new(
        builtin_selection: BuiltinBundleSelection,
        profile: String,
        db: String,
    ) -> Self {
        Self {
            builtin_selection,
            profile,
            db,
        }
    }
    /// After a user-scope install or uninstall, refresh the other profiles' running servers in
    /// the background, as the CLI does; this server refreshes itself in the request.
    pub(crate) fn refresh_other_profiles(&self) {
        let db = self.db.clone();
        tokio::spawn(async move {
            refresh_other_profiles(&db, &find_backend).await;
        });
    }
    pub(crate) async fn list(
        &self,
        dir: Option<&Path>,
    ) -> Result<Vec<BundleListing>, BundleControlError> {
        listings(&self.profile, dir, Some(&self.builtin_selection)).await
    }
    pub(crate) async fn install(
        &self,
        pkg: &Path,
        dir: Option<&Path>,
        overwrite: bool,
    ) -> Result<String, BundleControlError> {
        let public = inspect_installable(pkg)?;
        run_install_check(&public)
            .await
            .map_err(|e| e.downcast::<BundleControlError>().unwrap_or_else(invalid))?;
        let id = public
            .prepared
            .bundles()
            .first()
            .map(|b| b.identity().id.clone())
            .unwrap_or_default();
        let pol = install_policy(overwrite);
        match dir {
            Some(d) => {
                install_project_bundle(d, public.files, &reserved_agent_ids(), pol)
                    .map_err(project_error)?;
            }
            None => {
                let r = open_registry().await?;
                let candidate = verified_install_candidate(&public)?;
                r.install_batch_verified(&reserved_agent_ids(), pol, vec![(candidate, None)])
                    .await
                    .map_err(store_error)?;
            }
        }
        Ok(id)
    }
    pub(crate) async fn uninstall(
        &self,
        id: &str,
        dir: Option<&Path>,
    ) -> Result<(), BundleControlError> {
        remove(id, dir).await.map(|_| ())
    }
    pub(crate) async fn set_enabled(&self, id: &str, en: bool) -> Result<(), BundleControlError> {
        set_enabled(&self.profile, id, en).await
    }

    /// Installs a bundle from the bundle registries into the user registry.
    ///
    /// * `spec` - `publisher/name`, optionally `@version`.
    /// * `registry` - registry name; `None` tries every registry in order.
    /// * `overwrite` - replace installed bundles that claim its namespace.
    ///
    /// Returns the installed bundle's id.
    pub(crate) async fn install_from_registry(
        &self,
        spec: &str,
        registry: Option<&str>,
        overwrite: bool,
    ) -> Result<String, BundleControlError> {
        let spec = parse_spec(spec)?;
        self.check_registry_known(registry).await?;
        let id = spec.id.clone();
        install_registry(vec![spec], registry, install_policy(overwrite))
            .await
            .map_err(registry_install_error)?;
        Ok(id)
    }

    /// Installs or updates bundles from the registries in one batch.
    /// every release installs, or none does.
    ///
    /// * `specs` - releases as `publisher/name@version` (or `publisher/name`
    ///   for the newest), at most one per bundle.
    /// * `registry` - registry name; `None` tries every registry in order.
    ///
    /// Returns the bundles' ids in `specs` order.
    pub(crate) async fn update_from_registry(
        &self,
        specs: &[String],
        registry: Option<&str>,
    ) -> Result<Vec<String>, BundleControlError> {
        if specs.is_empty() {
            return Err(invalid("an update needs at least one bundle"));
        }
        let mut seen = BTreeSet::new();
        let mut roots = Vec::with_capacity(specs.len());
        for spec in specs {
            let parsed = parse_spec(spec)?;
            if !seen.insert(parsed.id.clone()) {
                return Err(invalid(format!("bundle {} is listed twice", parsed.id)));
            }
            roots.push(parsed);
        }
        self.check_registry_known(registry).await?;
        let ids = roots.iter().map(|spec| spec.id.clone()).collect();
        // Upgrades may change the native ABI at the same version.
        install_registry(roots, registry, NamespaceInstallPolicy::UpgradeNativeAbi)
            .await
            .map_err(registry_install_error)?;
        Ok(ids)
    }

    /// Fails with `BUNDLE_NOT_FOUND` when `registry` names no configured
    /// registry, which the install would otherwise report deep inside as a
    /// bare "unknown registry".
    ///
    /// * `registry` - registry name, or `None` for every registry.
    async fn check_registry_known(&self, registry: Option<&str>) -> Result<(), BundleControlError> {
        if let Some(name) = registry
            && !blocking(RegistryConfig::load)
                .await?
                .entries()
                .iter()
                .any(|r| r.name == name)
        {
            return Err(unknown_registry(name));
        }
        Ok(())
    }

    /// Returns the bundle registries in the order installs try them.
    pub(crate) async fn registries(&self) -> Result<Vec<RegistryView>, BundleControlError> {
        let cfg = blocking(RegistryConfig::load).await?;
        Ok(cfg.entries().into_iter().map(RegistryView::from).collect())
    }

    /// Adds a bundle registry, or points an existing name at a new URL.
    ///
    /// * `name` - registry name.
    /// * `url` - registry root URL.
    ///
    /// Returns the saved entry.
    pub(crate) async fn add_registry(
        &self,
        name: String,
        url: String,
    ) -> Result<RegistryView, BundleControlError> {
        let entry = RegistryEntry {
            name: name.trim().to_owned(),
            url: url.trim().to_owned(),
        };
        // Check before writing so a bad entry is a request error, not a
        // failure of the file write.
        entry
            .validate()
            .map_err(|e| invalid(format!("invalid bundle registry: {e:#}")))?;
        let saved = entry.clone();
        blocking(move || RegistryConfig::upsert(entry)).await?;
        Ok(saved.into())
    }

    /// Removes a bundle registry.
    ///
    /// * `name` - registry name; `official` turns hya's registry off.
    ///
    /// Returns the registries left.
    pub(crate) async fn remove_registry(
        &self,
        name: String,
    ) -> Result<Vec<RegistryView>, BundleControlError> {
        let key = name.clone();
        let entries = blocking(move || RegistryConfig::remove(&key))
            .await?
            .ok_or_else(|| unknown_registry(&name))?;
        Ok(entries.into_iter().map(RegistryView::from).collect())
    }

    /// Lists what the registries offer, matched against `query`.
    ///
    /// * `query` - case-insensitive text matched against id, summary, tags
    ///   and capabilities; empty matches everything.
    /// * `registry` - only this registry; `None` reads every one.
    ///
    /// Returns the offers in registry order, then by id, and the registries
    /// that could not be read with why.
    pub(crate) async fn search_registries(
        &self,
        query: &str,
        registry: Option<&str>,
    ) -> Result<RegistrySearch, BundleControlError> {
        let cfg = blocking(RegistryConfig::load).await?;
        let clients = match registry {
            Some(name) if !cfg.entries().iter().any(|r| r.name == name) => {
                return Err(unknown_registry(name));
            }
            sel => cfg.clients(sel).map_err(failure)?,
        };
        let installed: BTreeMap<String, String> = self
            .list(None)
            .await?
            .into_iter()
            .filter(|l| l.scope == SCOPE_USER)
            .map(|l| (l.id, l.version))
            .collect();
        let needle = query.trim().to_lowercase();
        let indexes =
            futures::future::join_all(clients.iter().map(|c| async move { c.index().await })).await;
        let mut out = RegistrySearch::default();
        for (client, index) in clients.iter().zip(indexes) {
            let mut entries = match index {
                Ok(i) => i.bundles,
                Err(e) => {
                    out.errors
                        .push((client.name().to_owned(), format!("{e:#}")));
                    continue;
                }
            };
            entries.retain(|e| {
                needle.is_empty()
                    || [&e.id, &e.summary]
                        .into_iter()
                        .chain(&e.tags)
                        .chain(&e.capabilities)
                        .any(|v| v.to_lowercase().contains(&needle))
            });
            entries.sort_by(|a, b| a.id.cmp(&b.id));
            out.offers
                .extend(entries.into_iter().map(|entry| RegistryOffer {
                    registry: client.name().to_owned(),
                    installed_version: installed.get(&entry.id).cloned(),
                    entry,
                }));
        }
        Ok(out)
    }
}

/// A bundle registry as installs see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RegistryView {
    pub name: String,
    pub url: String,
    /// hya's own registry, whose artifacts must be signed.
    pub official: bool,
}

impl From<RegistryEntry> for RegistryView {
    fn from(e: RegistryEntry) -> Self {
        Self {
            official: e.name == "official",
            name: e.name,
            url: e.url,
        }
    }
}

/// One bundle a registry's index lists.
#[derive(Clone, Debug)]
pub(crate) struct RegistryOffer {
    /// Name of the registry that lists it.
    pub registry: String,
    pub entry: RegistryIndexEntry,
    /// Version in the user registry, if installed there.
    pub installed_version: Option<String>,
}

/// What [`BundleManager::search_registries`] found.
#[derive(Debug, Default)]
pub(crate) struct RegistrySearch {
    pub offers: Vec<RegistryOffer>,
    /// Registries that could not be read, with why.
    pub errors: Vec<(String, String)>,
}

/// Runs a registry config file operation off the async workers.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, BundleControlError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| failure(format!("bundle registry task failed: {e}")))?
        .map_err(|e| failure(format!("bundle registry list: {e:#}")))
}

/// Maps a failed registry install to the error a client can act on.
fn registry_install_error(e: anyhow::Error) -> BundleControlError {
    let e = match e.downcast::<BundleControlError>() {
        Ok(control) => return control,
        Err(e) => e,
    };
    match e.downcast_ref::<RegistryError>() {
        Some(RegistryError::BundleNotFound(_)) => err(BUNDLE_NOT_FOUND, format!("{e:#}")),
        Some(RegistryError::NoMatchingNativeArtifact { .. }) => invalid(format!("{e:#}")),
        _ => failure(format!("{e:#}")),
    }
}
