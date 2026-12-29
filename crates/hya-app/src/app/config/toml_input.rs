//! Shared TOML diagnostics for configuration, providers and permission snapshots.

use anyhow::{Context as _, ensure};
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

const MAX_SECRET_BYTES: u64 = 64 * 1024;

/// Resolve one literal, environment reference or bounded file reference for any config consumer.
pub(crate) fn resolve_secret(raw: &str) -> anyhow::Result<String> {
    if let Some(v) = raw.strip_prefix("{env:").and_then(|s| s.strip_suffix('}')) {
        std::env::var(v).with_context(|| format!("config env var {v} is not set"))
    } else if let Some(path) = raw.strip_prefix("{file:").and_then(|s| s.strip_suffix('}')) {
        use std::io::Read as _;
        let f =
            std::fs::File::open(path).with_context(|| format!("read config value from {path}"))?;
        let meta = f
            .metadata()
            .with_context(|| format!("stat config value file {path}"))?;
        ensure!(
            meta.is_file(),
            "config value file {path} must be a regular file"
        );
        ensure!(
            meta.len() <= MAX_SECRET_BYTES,
            "config value file {path} exceeds {MAX_SECRET_BYTES} bytes"
        );
        let mut buf = Vec::new();
        f.take(MAX_SECRET_BYTES + 1)
            .read_to_end(&mut buf)
            .with_context(|| format!("read config value from {path}"))?;
        ensure!(
            buf.len() as u64 <= MAX_SECRET_BYTES,
            "config value file {path} exceeds {MAX_SECRET_BYTES} bytes"
        );
        Ok(String::from_utf8(buf)
            .with_context(|| format!("config value file {path} is not valid UTF-8"))?
            .trim()
            .into())
    } else {
        Ok(raw.into())
    }
}

/// Like [`resolve_secret`], but references may also stand inside the value, as
/// in `Bearer {env:TOKEN}`. Replaced text is not scanned again.
pub(crate) fn resolve_embedded_secrets(raw: &str) -> anyhow::Result<String> {
    let (mut out, mut rest) = (String::new(), raw);
    while let Some(start) = ["{env:", "{file:"]
        .iter()
        .filter_map(|p| rest.find(p))
        .min()
    {
        let (before, tail) = rest.split_at(start);
        // The value can hold a literal secret, so the error does not show it.
        let end = tail
            .find('}')
            .context("config value has an unterminated `{env:` or `{file:` reference")?;
        out.push_str(before);
        out.push_str(&resolve_secret(&tail[..=end])?);
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_references_resolve_once_and_must_be_closed() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("value");
        let expr = format!("{{file:{}}}", file.display());
        std::fs::write(&file, b"{env:NOT_SCANNED_AGAIN}\n")?;
        for (raw, resolved) in [
            ("plain {value}".to_owned(), "plain {value}"),
            (expr.clone(), "{env:NOT_SCANNED_AGAIN}"),
            (
                format!("Bearer {expr}, {expr}!"),
                "Bearer {env:NOT_SCANNED_AGAIN}, {env:NOT_SCANNED_AGAIN}!",
            ),
        ] {
            assert_eq!(resolve_embedded_secrets(&raw)?, resolved, "{raw}");
        }
        assert!(resolve_embedded_secrets("Bearer {env:HYA_TEST_UNSET_REFERENCE}").is_err());
        let open = resolve_embedded_secrets("hunter2 {env:TOKEN").map_err(|e| e.to_string());
        assert!(
            matches!(&open, Err(e) if e.contains("unterminated") && !e.contains("hunter2")),
            "{open:?}"
        );
        Ok(())
    }

    #[test]
    fn literals_and_bounded_files_do_not_depend_on_a_provider() -> anyhow::Result<()> {
        assert_eq!(
            resolve_secret("a{env:NOT_AN_EXPANSION}")?,
            "a{env:NOT_AN_EXPANSION}"
        );
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("value");
        let expr = format!("{{file:{}}}", file.display());
        std::fs::write(&file, b"value\n")?;
        assert_eq!(resolve_secret(&expr)?, "value");
        std::fs::write(&file, vec![b'x'; MAX_SECRET_BYTES as usize])?;
        assert_eq!(resolve_secret(&expr)?.len() as u64, MAX_SECRET_BYTES);
        std::fs::write(&file, vec![b'x'; MAX_SECRET_BYTES as usize + 1])?;
        assert!(resolve_secret(&expr).is_err());
        assert!(resolve_secret(&format!("{{file:{}}}", dir.path().display())).is_err());
        Ok(())
    }
}
