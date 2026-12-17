//! Live provider management behind the v2 provider routes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use arc_swap::ArcSwap;
use hya_api::v2 as pb;

use super::control::ApiError;
use crate::app::auth;
use crate::app::config::{
    self, ConfigEditError as CE, DiscoverMode as DM, PendingCatalogDiscovery, SavedProviderKey,
    str_enum,
};
use crate::app::provider_login::{AfterLogin, LoginError, LoginSnapshot, LoginStart};
use crate::app::provider_registry::ProviderKinds;
use crate::app::provider_sources::BundleKinds;
use crate::core_kernel::CoreError;
use crate::engine::SessionEngine;

type ApiRes<T> = Result<T, ApiError>;

#[derive(Clone, PartialEq, Eq)]
struct ModelsRev(PathBuf, Option<String>);

impl ModelsRev {
    fn read(config_file: &Path) -> anyhow::Result<Self> {
        let p = config::models_path(config_file)?;
        let t = match std::fs::read_to_string(&p) {
            Ok(t) => Some(t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("read {}", p.display())),
        };
        Ok(Self(p, t))
    }
}

str_enum!(pub enum ProviderKeySource {
    Saved => "saved", Oauth => "oauth", Config => "config", None => "none",
});

pub struct ProviderSettings {
    pub id: String,
    pub kind: String,
    pub base_url: String,
    /// Configured proxy with credentials redacted; empty when unset.
    pub proxy: String,
    pub key_source: ProviderKeySource,
}
pub struct ProviderChange {
    pub configured: bool,
    pub discovery: Option<pb::DiscoveryOutcome>,
}
#[derive(Clone)]
pub struct ProviderManager {
    state: Arc<ProviderState>,
}

struct ProviderState {
    engine: Arc<SessionEngine>,
    config_file: PathBuf,
    kinds: Arc<ArcSwap<ProviderKinds>>,
    lock: tokio::sync::Mutex<Option<ModelsRev>>,
    logins: crate::app::provider_login::ProviderLogins,
}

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

fn fail(e: impl std::fmt::Display) -> ApiError {
    ApiError::internal(format!("{e:#}"))
}

fn edit_err(e: CE) -> ApiError {
    match e {
        CE::Invalid(m) => ApiError::invalid_argument(m),
        CE::NotFound(m) => ApiError::not_found(m),
        CE::Io(e) => fail(e),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn persist_provider_upsert(
    cfg_path: &Path,
    id: &str,
    kind: &str,
    url: &str,
    key: SavedProviderKey<'_>,
    proxy: Option<&str>,
    disc: Option<&config::DiscoveryResult>,
    kinds: &ProviderKinds,
) -> Result<(), CE> {
    if !crate::provider::valid_provider_id(id) || id == "hya" {
        return Err(CE::Invalid(format!("invalid provider id `{id}`")));
    }
    if kinds.protocol(kind).is_none() {
        return Err(CE::Invalid(config::unknown_kind(kind, kinds)));
    }
    config::require_endpoint(kinds, id, kind, url).map_err(CE::Invalid)?;
    // Checked here for a message that names the provider; models.toml
    // validation would reject it too, but only after the entry is built.
    config::validated_proxy(id, proxy).map_err(|e| CE::Invalid(format!("{e:#}")))?;
    config::upsert_provider_entry(cfg_path, id, kind, url, proxy, kinds)?;
    match key {
        SavedProviderKey::Keep => {}
        SavedProviderKey::Set(k) => {
            auth::save_token(id, k).with_context(|| format!("save key of `{id}`"))?;
        }
        SavedProviderKey::Remove => {
            auth::remove_token(id).with_context(|| format!("remove key of `{id}`"))?;
        }
    }
    if let Some(d) = disc {
        config::store_discovery(id, d).await;
    }
    Ok(())
}

impl ProviderManager {
    #[must_use]
    pub fn new(engine: Arc<SessionEngine>, kinds: Arc<ProviderKinds>) -> Self {
        Self::for_config(engine, kinds, config::active_config_path())
    }

    pub(super) fn for_config(
        engine: Arc<SessionEngine>,
        kinds: Arc<ProviderKinds>,
        config_file: PathBuf,
    ) -> Self {
        Self {
            state: Arc::new(ProviderState {
                engine,
                kinds: Arc::new(ArcSwap::from(kinds)),
                lock: tokio::sync::Mutex::new(ModelsRev::read(&config_file).ok()),
                config_file,
                logins: Default::default(),
            }),
        }
    }

    /// Starts a sign-in and returns its first state.
    ///
    /// Stop the previous interactive flow before reusing its loopback port.
    /// A sign-in that has already started saving runs to completion.
    ///
    /// * `start` - what to sign in to.
    /// * `on_refresh` - publishes the updated catalog to connected clients.
    pub fn start_login(
        &self,
        start: LoginStart,
        on_refresh: impl FnOnce() + Send + 'static,
    ) -> Result<LoginSnapshot, LoginError> {
        let kinds = self.shared_kinds().load_full();
        // The login table owns the task. Its completion must not own the
        // table or engine while waiting for an interactive reply.
        let owner = Arc::downgrade(&self.state);
        let after: AfterLogin = Box::new(move |provider: String| {
            Box::pin(async move {
                // The account is saved either way; a failed rebuild only
                // delays when its models show up.
                let Some(state) = owner.upgrade() else { return };
                let manager = ProviderManager { state };
                match manager.refresh_provider(&provider).await {
                    Ok(_) => on_refresh(),
                    Err(e) => tracing::warn!(%provider, "rebuild after sign-in failed: {e:?}"),
                }
            })
        });
        self.state
            .logins
            .start(kinds, start, self.state.config_file.clone(), after)
    }

    /// The interactive sign-ins this server runs for its clients.
    pub fn logins(&self) -> &crate::app::provider_login::ProviderLogins {
        &self.state.logins
    }

    pub fn shared_kinds(&self) -> Arc<ArcSwap<ProviderKinds>> {
        Arc::clone(&self.state.kinds)
    }

    async fn build(
        &self,
        ids: Option<&BTreeSet<String>>,
        mode: DM,
        kinds: &ProviderKinds,
    ) -> anyhow::Result<config::ProviderRebuild> {
        let s = self.state.engine.provider_snapshot();
        config::rebuild_providers_at(
            &self.state.config_file,
            ids,
            mode,
            s.catalog(),
            s.router(),
            kinds,
        )
        .await
    }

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
            .build(None, DM::Never, &kinds)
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

    pub async fn refresh_pending(
        &self,
        mut pending: Vec<PendingCatalogDiscovery>,
    ) -> anyhow::Result<bool> {
        if pending.is_empty() {
            return Ok(false);
        }
        let _g = self.state.lock.lock().await;
        config::update_pending(&self.state.config_file, &mut pending)?;
        if pending.is_empty() {
            return Ok(false);
        }
        let kinds = self.state.kinds.load_full();
        for e in &mut pending {
            e.kinds = Arc::clone(&kinds);
        }
        let s = self.state.engine.provider_snapshot();
        let (router, catalog) =
            config::refresh_pending_catalogs(pending, s.catalog(), s.router()).await?;
        self.state
            .engine
            .publish_provider_catalog(Arc::new(router), catalog);
        Ok(true)
    }

    async fn rebuild(&self, id: &str, mode: DM) -> ApiRes<ProviderChange> {
        let r = self
            .build(
                Some(&BTreeSet::from([id.to_owned()])),
                mode,
                &self.state.kinds.load_full(),
            )
            .await
            .map_err(fail)?;
        self.state
            .engine
            .publish_provider_catalog(Arc::new(r.router), r.catalog);
        Ok(ProviderChange {
            configured: r.configured.contains(id),
            discovery: r.discovery.get(id).map(|d| pb::DiscoveryOutcome {
                ok: d.ok(),
                result: d.label().into(),
                error_message: d.error_message().unwrap_or_default().into(),
                model_count: u32::try_from(d.model_count()).unwrap_or(u32::MAX),
            }),
        })
    }

    async fn mutate(
        &self,
        id: &str,
        mode: DM,
        f: impl FnOnce() -> ApiRes<bool>,
    ) -> ApiRes<ProviderChange> {
        let _g = self.state.lock.lock().await;
        if f()? {
            self.state.engine.invalidate_catalog_inputs();
        }
        self.rebuild(id, mode).await
    }

    pub async fn reload_catalog(&self) -> ApiRes<bool> {
        let mut prev = self.state.lock.lock().await;
        let rev = ModelsRev::read(&self.state.config_file).map_err(fail)?;
        if prev.as_ref() == Some(&rev) {
            return Ok(false);
        }
        let r = self
            .build(None, DM::Never, &self.state.kinds.load_full())
            .await
            .map_err(fail)?;
        let changed = self.state.engine.provider_snapshot().catalog() != r.catalog.as_ref();
        self.state
            .engine
            .publish_provider_catalog(Arc::new(r.router), r.catalog);
        *prev = Some(rev);
        Ok(changed)
    }

    pub fn list_saved_keys(&self) -> ApiRes<Vec<String>> {
        auth::list_tokens().map_err(fail)
    }

    pub fn list_settings(&self) -> ApiRes<Vec<ProviderSettings>> {
        config::provider_declarations_at(&self.state.config_file)
            .map_err(fail)?
            .into_iter()
            .map(|p| {
                let key_source = match auth::load_credential(&p.id).map_err(fail)? {
                    Some(c) if !c.signed_in() => ProviderKeySource::None,
                    Some(c) if c.oauth().is_some() => ProviderKeySource::Oauth,
                    Some(_) => ProviderKeySource::Saved,
                    None if p.inline_api_key => ProviderKeySource::Config,
                    None => ProviderKeySource::None,
                };
                Ok(ProviderSettings {
                    id: p.id,
                    kind: p.kind,
                    base_url: p.base_url,
                    proxy: p.proxy,
                    key_source,
                })
            })
            .collect()
    }

    pub fn list_protocols(&self) -> Vec<pb::ProviderProtocol> {
        let k = self.state.kinds.load();
        k.labels()
            .filter_map(|l| {
                let p = k.protocol(l)?;
                (p.kind() == l).then(|| pb::ProviderProtocol {
                    kind: l.into(),
                    description: p.description().into(),
                    supports_oauth: k.supports_oauth(l),
                })
            })
            .collect()
    }

    pub async fn set_key(&self, id: &str, key: &str) -> ApiRes<ProviderChange> {
        self.mutate(id, DM::IfUncached, || {
            auth::save_token(id, key).map_err(fail)?;
            Ok(true)
        })
        .await
    }

    pub async fn remove_key(&self, id: &str) -> ApiRes<ProviderChange> {
        self.mutate(id, DM::Never, || auth::remove_token(id).map_err(fail))
            .await
    }

    pub async fn upsert_provider(
        &self,
        id: &str,
        kind: &str,
        url: &str,
        key: Option<&str>,
        proxy: Option<&str>,
    ) -> ApiRes<ProviderChange> {
        let _g = self.state.lock.lock().await;
        let saved = key.map_or(SavedProviderKey::Keep, SavedProviderKey::Set);
        let res = persist_provider_upsert(
            &self.state.config_file,
            id,
            kind,
            url,
            saved,
            proxy,
            None,
            &self.state.kinds.load_full(),
        )
        .await;
        self.state.engine.invalidate_catalog_inputs();
        res.map_err(edit_err)?;
        self.rebuild(id, DM::ProviderUpsert).await
    }

    /// Removes a provider's `models.toml` entry, saved credentials and
    /// cached models, then rebuilds it live (a preset id may stay served
    /// from its defaults). Returns whether the entry existed and the
    /// `config.toml` keys that still name its models.
    ///
    /// * `id` - provider id.
    pub async fn remove_provider(&self, id: &str) -> ApiRes<(bool, Vec<String>)> {
        let _g = self.state.lock.lock().await;
        let removed =
            config::remove_provider_entry(&self.state.config_file, id).map_err(edit_err)?;
        self.state.engine.invalidate_catalog_inputs();
        self.rebuild(id, DM::Never).await?;
        let references =
            config::provider_model_references_at(&self.state.config_file, id).map_err(fail)?;
        Ok((removed, references))
    }

    pub async fn refresh_provider(&self, id: &str) -> ApiRes<ProviderChange> {
        self.mutate(id, DM::Always, || {
            if config::provider_declarations_at(&self.state.config_file)
                .map_err(fail)?
                .iter()
                .any(|p| p.id == id)
            {
                Ok(false)
            } else {
                Err(ApiError::not_found(format!(
                    "provider not configured: {id}"
                )))
            }
        })
        .await
    }

    pub async fn set_model(
        &self,
        pid: &str,
        mid: &str,
        meta: &config::ModelEntryOverride,
    ) -> ApiRes<ProviderChange> {
        self.mutate(pid, DM::Never, || {
            config::set_model_entry(&self.state.config_file, pid, mid, meta).map_err(edit_err)?;
            Ok(true)
        })
        .await
    }

    pub async fn remove_model(&self, pid: &str, mid: &str) -> ApiRes<ProviderChange> {
        self.mutate(pid, DM::Never, || {
            if config::remove_model_entry(&self.state.config_file, pid, mid).map_err(edit_err)? {
                Ok(true)
            } else {
                Err(ApiError::not_found(format!(
                    "no config entry for model {mid} on provider {pid}"
                )))
            }
        })
        .await
    }
}
