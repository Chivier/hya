//! Shared TOML diagnostics for configuration, providers and permission snapshots.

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
