//! Live provider management behind the v2 provider routes.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use arc_swap::ArcSwap;
use hya_api::v2 as pb;

use super::control::ApiError;
use crate::app::auth;
use crate::app::config::{
    ConfigEditError as CE, DiscoverMode as DM, DiscoveryResult, ModelEntryOverride,
    PendingCatalogDiscovery, ProviderRebuild, SavedProviderKey, models_path,
    provider_declarations_at, provider_model_references_at, rebuild_providers_at,
    refresh_pending_catalogs, remove_model_entry, remove_provider_entry, require_endpoint,
    set_model_entry, store_discovery, str_enum, unknown_kind, update_pending,
    upsert_provider_entry, validated_proxy,
};
use crate::app::provider_login::{AfterLogin, LoginError, LoginSnapshot, LoginStart};
use crate::app::provider_registry::ProviderKinds;

type ApiRes<T> = Result<T, ApiError>;

mod engine;
mod publication;
mod state;
use state::{ModelsRev, ProviderState};
pub use state::{ProviderCatalogHost, ProviderManager, PublishedProviders};

impl ModelsRev {
    fn read(config_file: &Path) -> anyhow::Result<Self> {
        let p = models_path(config_file)?;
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
    disc: Option<&DiscoveryResult>,
    kinds: &ProviderKinds,
) -> Result<(), CE> {
    if !crate::provider::valid_provider_id(id) || id == "hya" {
        return Err(CE::Invalid(format!("invalid provider id `{id}`")));
    }
    if kinds.protocol(kind).is_none() {
        return Err(CE::Invalid(unknown_kind(kind, kinds)));
    }
    require_endpoint(kinds, id, kind, url).map_err(CE::Invalid)?;
    // Checked here for a message that names the provider; models.toml
    // validation would reject it too, but only after the entry is built.
    validated_proxy(id, proxy).map_err(|e| CE::Invalid(format!("{e:#}")))?;
    upsert_provider_entry(cfg_path, id, kind, url, proxy, kinds)?;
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
        store_discovery(id, d).await;
    }
    Ok(())
}

impl ProviderManager {
    /// Manage one configuration file using a host's own provider catalog.
    #[must_use]
    pub fn with_host(
        host: Arc<dyn ProviderCatalogHost>,
        kinds: Arc<ProviderKinds>,
        config_file: PathBuf,
    ) -> Self {
        Self {
            state: Arc::new(ProviderState {
                host,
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
    ) -> anyhow::Result<ProviderRebuild> {
        let s = self.state.host.snapshot();
        rebuild_providers_at(
            &self.state.config_file,
            ids,
            mode,
            s.catalog.as_ref(),
            s.router.as_ref(),
            kinds,
        )
        .await
    }

    pub async fn refresh_pending(
        &self,
        mut pending: Vec<PendingCatalogDiscovery>,
    ) -> anyhow::Result<bool> {
        if pending.is_empty() {
            return Ok(false);
        }
        let _g = self.state.lock.lock().await;
        update_pending(&self.state.config_file, &mut pending)?;
        if pending.is_empty() {
            return Ok(false);
        }
        let kinds = self.state.kinds.load_full();
        for e in &mut pending {
            e.kinds = Arc::clone(&kinds);
        }
        let s = self.state.host.snapshot();
        let (router, catalog) =
            refresh_pending_catalogs(pending, s.catalog.as_ref(), s.router.as_ref()).await?;
        self.state.host.publish(PublishedProviders {
            router: Arc::new(router),
            catalog,
        });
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
        self.state.host.publish(PublishedProviders {
            router: Arc::new(r.router),
            catalog: r.catalog,
        });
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
            self.state.host.invalidate_catalog_inputs();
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
        let changed = self.state.host.snapshot().catalog.as_ref() != r.catalog.as_ref();
        self.state.host.publish(PublishedProviders {
            router: Arc::new(r.router),
            catalog: r.catalog,
        });
        *prev = Some(rev);
        Ok(changed)
    }

    pub fn list_saved_keys(&self) -> ApiRes<Vec<String>> {
        auth::list_tokens().map_err(fail)
    }

    pub fn list_settings(&self) -> ApiRes<Vec<ProviderSettings>> {
        provider_declarations_at(&self.state.config_file)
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
        self.state.host.invalidate_catalog_inputs();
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
        let removed = remove_provider_entry(&self.state.config_file, id).map_err(edit_err)?;
        self.state.host.invalidate_catalog_inputs();
        self.rebuild(id, DM::Never).await?;
        let references = provider_model_references_at(&self.state.config_file, id).map_err(fail)?;
        Ok((removed, references))
    }

    pub async fn refresh_provider(&self, id: &str) -> ApiRes<ProviderChange> {
        self.mutate(id, DM::Always, || {
            if provider_declarations_at(&self.state.config_file)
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
        meta: &ModelEntryOverride,
    ) -> ApiRes<ProviderChange> {
        self.mutate(pid, DM::Never, || {
            set_model_entry(&self.state.config_file, pid, mid, meta).map_err(edit_err)?;
            Ok(true)
        })
        .await
    }

    pub async fn remove_model(&self, pid: &str, mid: &str) -> ApiRes<ProviderChange> {
        self.mutate(pid, DM::Never, || {
            if remove_model_entry(&self.state.config_file, pid, mid).map_err(edit_err)? {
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
