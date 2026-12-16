//! Provider declarations and comment-preserving edits to models.toml.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, TableLike, Value, value};

use super::{
    ConfigEditError, ModelEntryOverride, ProviderDeclaration, active_models_path, provider,
    read_opt, save_doc, set_value, stage_doc, table_at, validated_proxy,
};
use crate::app::{auth, files::lock_for, model_cache, provider_registry::ProviderKinds};
use crate::provider::OAuthError;

pub fn parse_models_document(
    path: &Path,
    raw: Option<String>,
) -> Result<DocumentMut, ConfigEditError> {
    let raw = raw.unwrap_or_else(|| provider::DEFAULT_MODELS_TOML.to_owned());
    provider::parse_models(&raw).with_context(|| format!("load {}", path.display()))?;
    raw.parse()
        .map_err(|e| ConfigEditError::Io(anyhow::Error::from(e)))
}

pub fn validate_models_document(doc: &DocumentMut) -> Result<String, ConfigEditError> {
    validate_document(doc, None)
}
fn validate_document(
    doc: &DocumentMut,
    kinds: Option<&ProviderKinds>,
) -> Result<String, ConfigEditError> {
    let s = doc.to_string();
    let file = provider::parse_models(&s).map_err(invalid)?;
    validate_entries(&file, None, kinds)?;
    Ok(s)
}

fn invalid(e: anyhow::Error) -> ConfigEditError {
    ConfigEditError::Invalid(format!("{e:#}"))
}

fn validate_entries(
    file: &provider::ModelsFile,
    only: Option<&BTreeSet<String>>,
    kinds: Option<&ProviderKinds>,
) -> Result<(), ConfigEditError> {
    let entries = provider::resolve_providers_filtered(file, None, only, false).map_err(invalid)?;
    if let Some(kinds) = kinds {
        for p in entries {
            p.validate_endpoints(kinds)
                .map_err(ConfigEditError::Invalid)?;
        }
    }
    Ok(())
}

/// Keep the models lock through any corresponding credential or cache change.
struct LockedModels {
    path: PathBuf,
    _lock: std::fs::File,
}

impl LockedModels {
    fn open(cfg: &Path) -> anyhow::Result<Self> {
        let path = provider::models_path(cfg)?;
        Ok(Self {
            _lock: lock_for(&path)?,
            path,
        })
    }

    fn read(&self) -> Result<DocumentMut, ConfigEditError> {
        parse_models_document(&self.path, read_opt(&self.path)?)
    }

    fn edit<R>(
        &self,
        kinds: Option<&ProviderKinds>,
        f: impl FnOnce(&mut DocumentMut) -> Result<(bool, R), ConfigEditError>,
    ) -> Result<R, ConfigEditError> {
        let mut doc = self.read()?;
        let (dirty, out) = f(&mut doc)?;
        if dirty {
            save_doc(&self.path, &validate_document(&doc, kinds)?)?;
        }
        Ok(out)
    }

    /// Publishing changes requires whole-file validation. Sign-in without
    /// edits only needs to validate the selected entry.
    fn oauth_entry(
        &self,
        id: &str,
        kind: &str,
        url: &str,
        proxy: Option<&str>,
        kinds: Option<&ProviderKinds>,
    ) -> Result<(Option<String>, provider::ProviderConfig), ConfigEditError> {
        let mut doc = self.read()?;
        let providers = table_at(doc.as_table_mut(), "providers")?;
        let mut changed = !providers.contains_key(id);
        let entry = table_at(providers, id)?;
        if changed {
            set_value(entry, "kind", kind);
            set_value(entry, "base_url", url);
            entry.insert("models", value(Array::new()));
        }
        if let Some(px) = proxy
            && entry.get("proxy").and_then(Item::as_str) != Some(px)
        {
            set_value(entry, "proxy", px);
            changed = true;
        }
        let body = doc.to_string();
        let mut file = provider::parse_models(&body)?;
        if changed || kinds.is_some() {
            let only = (!changed).then(|| BTreeSet::from([id.to_owned()]));
            validate_entries(&file, only.as_ref(), kinds)?;
        }
        let provider = file
            .providers
            .remove(id)
            .with_context(|| format!("read provider {id}"))?;
        Ok((changed.then_some(body), provider))
    }
}

/// Creates `[providers.<id>]` for an OAuth login when it is missing and leaves an
/// existing entry untouched. Returns the entry's `kind` and `base_url`.
pub fn ensure_oauth_provider(
    cfg: &Path,
    id: &str,
    kind: &str,
    url: &str,
) -> anyhow::Result<(Option<String>, Option<String>)> {
    let models = LockedModels::open(cfg).map_err(ConfigEditError::from)?;
    let (body, provider) = models.oauth_entry(id, kind, url, None, None)?;
    if let Some(body) = body {
        save_doc(&models.path, &body)?;
    }
    Ok((provider.kind, provider.base_url))
}

pub(in crate::app) struct OAuthProviderConfig {
    pub path: PathBuf,
    pub kind: Option<String>,
    pub base_url: Option<String>,
    pub headers: BTreeMap<String, String>,
    /// The entry's `proxy`, after this sign-in's change.
    pub proxy: Option<String>,
}

/// The `proxy` configured for provider `id`, validated.
///
/// * `cfg` - the active `config.toml`, which locates `models.toml`.
/// * `id` - provider id.
pub fn configured_proxy(cfg: &Path, id: &str) -> anyhow::Result<Option<String>> {
    let path = provider::models_path(cfg)?;
    let file = provider::load_models_at(&path)?;
    validated_proxy(id, file.providers.get(id).and_then(|p| p.proxy.as_deref()))
}

pub(in crate::app) fn with_oauth_provider<R>(
    cfg: &Path,
    kinds: &ProviderKinds,
    id: &str,
    kind: &str,
    url: &str,
    proxy: Option<&str>,
    save_credential: impl FnOnce(
        &OAuthProviderConfig,
        Option<tempfile::NamedTempFile>,
    ) -> Result<R, OAuthError>,
) -> Result<(OAuthProviderConfig, R), OAuthError> {
    let config_error = |e: anyhow::Error| OAuthError::Config(e.to_string());
    let models = LockedModels::open(cfg).map_err(config_error)?;
    let (body, provider) = models
        .oauth_entry(id, kind, url, proxy, Some(kinds))
        .map_err(|e| config_error(e.into()))?;
    let pending = body
        .map(|raw| stage_doc(&models.path, &raw))
        .transpose()
        .map_err(config_error)?;
    let provider_config = OAuthProviderConfig {
        path: models.path,
        kind: provider.effective_kind(id).map(str::to_owned),
        base_url: provider.effective_base_url(id).map(str::to_owned),
        headers: provider::expand_hdrs(&provider.headers, true).map_err(config_error)?,
        proxy: validated_proxy(id, provider.proxy.as_deref()).map_err(config_error)?,
    };
    // Keep the models lock through credential save and publication or rollback.
    let saved = save_credential(&provider_config, pending)?;
    Ok((provider_config, saved))
}

/// Creates or updates `[providers.<id>]` with its kind and base URL.
///
/// * `url` - the base URL; empty removes `base_url`, for a kind that needs
///   none.
/// * `proxy` - `Some(url)` writes `proxy`, `Some("")` removes it, `None`
///   leaves it as it is.
/// * `kinds` - active protocols for checking the provider and its model overrides.
pub fn upsert_provider_entry(
    cfg: &Path,
    id: &str,
    kind: &str,
    url: &str,
    proxy: Option<&str>,
    kinds: &ProviderKinds,
) -> Result<bool, ConfigEditError> {
    LockedModels::open(cfg)?.edit(Some(kinds), |doc| {
        let ps = table_at(doc.as_table_mut(), "providers")?;
        let created = !ps.contains_key(id);
        let p = table_at(ps, id)?;
        set_value(p, "kind", kind);
        set_text(p, "base_url", Some(url));
        set_text(p, "proxy", proxy.map(str::trim));
        if !p.contains_key("models") {
            p.insert("models", value(Array::new()));
        }
        Ok((true, created))
    })
}

fn table_id(t: &Table) -> Option<&str> {
    t.get("id").and_then(Item::as_str).map(str::trim)
}
fn model_id_of(v: &Value) -> Option<&str> {
    v.as_str()
        .or_else(|| v.as_inline_table()?.get("id")?.as_str())
        .map(str::trim)
}

fn provider_at<'a>(
    doc: &'a mut DocumentMut,
    id: &str,
) -> Result<&'a mut dyn TableLike, ConfigEditError> {
    doc.get_mut("providers")
        .and_then(Item::as_table_like_mut)
        .and_then(|p| p.get_mut(id))
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| ConfigEditError::NotFound(format!("provider not configured: {id}")))
}

fn set_text(table: &mut dyn TableLike, key: &str, text: Option<&str>) {
    match text {
        Some("") => {
            table.remove(key);
        }
        Some(s) => set_value(table, key, s),
        None => {}
    }
}

fn patch_model(e: &mut dyn TableLike, m: &ModelEntryOverride) -> anyhow::Result<()> {
    set_text(e, "name", m.display_name.as_deref().map(str::trim));
    if m.context_limit.is_some() || m.output_limit.is_some() {
        let lim = table_at(e, "limit")?;
        for (k, v) in [("context", m.context_limit), ("output", m.output_limit)] {
            match v {
                Some(0) => {
                    lim.remove(k);
                }
                Some(t) => set_value(lim, k, i64::from(t)),
                None => {}
            }
        }
        if lim.is_empty() {
            e.remove("limit");
        }
    }
    if let Some(r) = m.reasoning
        && !(r && e.get("reasoning").and_then(Item::as_table_like).is_some())
    {
        set_value(e, "reasoning", r);
    }
    Ok(())
}

pub fn set_model_entry(
    cfg: &Path,
    pid: &str,
    mid: &str,
    meta: &ModelEntryOverride,
) -> Result<(), ConfigEditError> {
    LockedModels::open(cfg)?.edit(None, |doc| {
        let p = provider_at(doc, pid)?;
        if !p.contains_key("models") {
            p.insert("models", value(Array::new()));
        }
        let ms = p.get_mut("models").context("missing models")?;
        if let Some(t) = ms.as_table_like_mut() {
            patch_model(table_at(t, mid)?, meta)?;
        } else if let Some(ts) = ms.as_array_of_tables_mut() {
            if let Some(e) = ts.iter_mut().find(|e| table_id(e) == Some(mid)) {
                patch_model(e, meta)?;
            } else {
                let mut e = Table::new();
                e.insert("id", value(mid));
                patch_model(&mut e, meta)?;
                ts.push(e);
            }
        } else {
            let arr = ms.as_array_mut().context("models must be an array")?;
            let pos = arr.iter().position(|e| model_id_of(e) == Some(mid));
            let mut e = pos
                .and_then(|i| arr.get(i)?.as_inline_table().cloned())
                .unwrap_or_else(|| {
                    let mut t = InlineTable::new();
                    t.insert("id", Value::from(mid));
                    t
                });
            patch_model(&mut e, meta)?;
            let val = if e.len() == 1 {
                Value::from(mid)
            } else {
                Value::InlineTable(e)
            };
            match pos {
                Some(i) => {
                    arr.replace(i, val);
                }
                None => arr.push(val),
            }
        }
        Ok((true, ()))
    })
}

pub fn remove_model_entry(cfg: &Path, pid: &str, mid: &str) -> Result<bool, ConfigEditError> {
    LockedModels::open(cfg)?.edit(None, |doc| {
        let Some(ms) = provider_at(doc, pid)?.get_mut("models") else {
            return Ok((false, false));
        };
        let r = if let Some(t) = ms.as_table_like_mut() {
            t.remove(mid).is_some()
        } else if let Some(ts) = ms.as_array_of_tables_mut() {
            let n = ts.len();
            ts.retain(|t| table_id(t) != Some(mid));
            ts.len() != n
        } else {
            let arr = ms.as_array_mut().context("models must be an array")?;
            let n = arr.len();
            arr.retain(|e| model_id_of(e) != Some(mid));
            arr.len() != n
        };
        Ok((r, r))
    })
}

pub fn remove_provider_entry(cfg: &Path, id: &str) -> Result<bool, ConfigEditError> {
    // Match the models-then-auth lock order of with_oauth_provider.
    let models = LockedModels::open(cfg)?;
    let removed = models.edit(None, |doc| {
        let r = doc
            .get_mut("providers")
            .and_then(Item::as_table_like_mut)
            .and_then(|p| p.remove(id))
            .is_some();
        Ok((r, r))
    })?;
    auth::remove_token(id).map_err(anyhow::Error::from)?;
    model_cache::remove_provider(id).map_err(anyhow::Error::from)?;
    Ok(removed)
}

/// Keep disabled providers and orphaned credentials reserved. OAuth can
/// reuse a name only if the enabled entry uses the flow's own protocol.
pub fn available_provider_id(
    kinds: &ProviderKinds,
    base: String,
    reuse_kind: Option<&str>,
) -> anyhow::Result<String> {
    let models = provider::load_models_at(&active_models_path()?)?;
    let saved: BTreeSet<_> = auth::list_tokens()?.into_iter().collect();
    let available = |id: &str| match models.providers.get(id) {
        None => !saved.contains(id),
        Some(p) => {
            p.enabled
                && reuse_kind.is_some_and(|kind| {
                    p.effective_kind(id)
                        .and_then(|label| kinds.protocol(label))
                        .is_some_and(|protocol| protocol.kind() == kind)
                })
        }
    };
    let mut id = base.clone();
    let mut n = 2;
    while !available(&id) {
        let suffix = format!("-{n}");
        // Provider ids are ASCII and at most 64 bytes.
        id = format!("{}{suffix}", &base[..base.len().min(64 - suffix.len())]);
        n += 1;
    }
    Ok(id)
}

pub fn provider_declarations() -> anyhow::Result<Vec<ProviderDeclaration>> {
    provider_declarations_at(&super::active_config_path())
}

pub(crate) fn provider_declarations_at(cfg: &Path) -> anyhow::Result<Vec<ProviderDeclaration>> {
    provider::load_models_at(&provider::models_path(cfg)?)?
        .providers
        .into_iter()
        .filter(|(_, p)| p.enabled)
        .map(|(id, p)| {
            let (kind, url) = p.endpoint(&id)?;
            let pk = provider::preset(&id).is_some_and(|(_, _, ks)| {
                ks.iter()
                    .any(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()))
            });
            Ok(ProviderDeclaration {
                kind: kind.into(),
                base_url: url.into(),
                proxy: p
                    .proxy
                    .as_deref()
                    .map(str::trim)
                    .filter(|u| !u.is_empty())
                    .map(crate::provider::redact_proxy_url)
                    .unwrap_or_default(),
                inline_api_key: p.api_key.as_deref().map_or(pk, |k| !k.trim().is_empty()),
                id,
            })
        })
        .collect()
}
