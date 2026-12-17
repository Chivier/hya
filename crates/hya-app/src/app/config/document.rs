//! Comment-preserving configuration edits and atomic file replacement.
use super::{
    launch::{DEFAULT_CONFIG_TOML, active_config_path},
    layers::parse_config,
    toml_input::read_opt,
};
use crate::app::files::{lock_for, stage_replace};
use anyhow::Context as _;
use std::path::Path;
use toml_edit::{DocumentMut, Item, Table, TableLike, Value, value};

#[derive(Debug, thiserror::Error)]
pub enum ConfigEditError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    NotFound(String),
    #[error(transparent)]
    Io(#[from] anyhow::Error),
}

pub(super) fn save_doc(path: &Path, s: &str) -> Result<(), ConfigEditError> {
    stage_doc(path, s)?
        .persist(path)
        .map_err(|e| anyhow::Error::from(e.error))?;
    Ok(())
}

pub(super) fn stage_doc(path: &Path, s: &str) -> anyhow::Result<tempfile::NamedTempFile> {
    let perms = match std::fs::metadata(path) {
        Ok(m) => Some(m.permissions()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    stage_replace(path, s.as_bytes(), perms)
}

pub fn parse_user_config_document(path: &Path, raw: Option<String>) -> anyhow::Result<DocumentMut> {
    let raw = raw.unwrap_or_else(|| DEFAULT_CONFIG_TOML.to_owned());
    parse_config(&raw)?;
    raw.parse()
        .with_context(|| format!("parse {}", path.display()))
}

pub fn validate_user_config_document(doc: &DocumentMut) -> Result<String, ConfigEditError> {
    let s = doc.to_string();
    parse_config(&s).map_err(|e| ConfigEditError::Invalid(format!("{e:#}")))?;
    Ok(s)
}

pub(crate) fn read_document(path: &Path) -> anyhow::Result<DocumentMut> {
    parse_user_config_document(path, read_opt(path)?)
}

pub(crate) fn write_document(path: &Path, doc: &DocumentMut) -> Result<(), ConfigEditError> {
    let s = validate_user_config_document(doc)?;
    save_doc(path, &s)
}

pub fn table_at<'a>(p: &'a mut dyn TableLike, key: &str) -> anyhow::Result<&'a mut dyn TableLike> {
    if !p.contains_key(key) {
        p.insert(key, Item::Table(Table::new()));
    }
    p.get_mut(key)
        .and_then(Item::as_table_like_mut)
        .with_context(|| format!("{key} must be a table"))
}

pub fn set_value(t: &mut dyn TableLike, key: &str, new: impl Into<Value>) {
    let mut new = new.into();
    if let Some(old) = t.get_mut(key).and_then(Item::as_value_mut) {
        *new.decor_mut() = old.decor().clone();
        *old = new;
    } else {
        t.insert(key, Item::Value(new));
    }
}

pub fn set_default_model(cfg: &Path, model: &str) -> Result<(), ConfigEditError> {
    let model = model.trim();
    if model.is_empty() {
        return Err(ConfigEditError::Invalid(
            "default_model must not be empty".into(),
        ));
    }
    let _l = lock_for(cfg)?;
    let mut doc = read_document(cfg)?;
    doc["default_model"] = value(model);
    write_document(cfg, &doc)
}

pub fn provider_model_references(pid: &str) -> anyhow::Result<Vec<String>> {
    provider_model_references_at(&active_config_path(), pid)
}

pub(crate) fn provider_model_references_at(path: &Path, pid: &str) -> anyhow::Result<Vec<String>> {
    fn walk(item: &Item, path: &str, pre: &str, out: &mut Vec<String>) {
        if item.as_str().is_some_and(|t| t.trim().starts_with(pre)) {
            out.push(path.into());
        } else if let Some(t) = item.as_table_like() {
            t.iter()
                .for_each(|(k, v)| walk(v, &format!("{path}.{k}"), pre, out));
        } else if let Some(a) = item.as_array() {
            a.iter().enumerate().for_each(|(i, v)| {
                walk(&Item::Value(v.clone()), &format!("{path}[{i}]"), pre, out)
            });
        }
    }
    if !path.exists() {
        return Ok(Vec::new());
    }
    let (doc, mut out, pre) = (read_document(path)?, Vec::new(), format!("{pid}/"));
    doc.iter()
        .filter(|(k, _)| *k != "providers")
        .for_each(|(k, v)| walk(v, k, &pre, &mut out));
    Ok(out)
}
