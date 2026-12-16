//! Shared TOML diagnostics for configuration, providers and permission snapshots.

use anyhow::Context as _;
use std::path::Path;

pub fn read_opt(path: &Path) -> anyhow::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

pub(super) fn read_table(path: &Path) -> anyhow::Result<Option<toml::Table>> {
    read_opt(path)?
        .map(|raw| parse_toml_err(&raw, &path.display().to_string()))
        .transpose()
}

pub(crate) fn format_toml_error(error: &toml::de::Error, raw: &str) -> String {
    let Some(span) = error.span() else {
        return error.message().to_owned();
    };
    let pre = &raw[..span.start.min(raw.len())];
    let line = pre.bytes().filter(|&b| b == b'\n').count() + 1;
    let col = pre.rfind('\n').map_or(pre.chars().count() + 1, |i| {
        pre[i + 1..].chars().count() + 1
    });
    format!("{} (line {line}, column {col})", error.message())
}

pub(in crate::app) fn parse_toml_err<T: serde::de::DeserializeOwned>(
    raw: &str,
    label: &str,
) -> anyhow::Result<T> {
    toml::from_str(raw)
        .map_err(|e| anyhow::anyhow!("parse {label}: {}", format_toml_error(&e, raw)))
}
