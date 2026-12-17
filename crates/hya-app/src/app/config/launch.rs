//! Process launch defaults and first-run bootstrap.
use anyhow::{Context as _, ensure};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::app::files::{atomic_replace, env_path, lock_for};
use crate::bundle::BUILTIN_BUNDLES_ENV;

pub(super) const DEFAULT_CONFIG_TOML: &str = "\
#:schema https://hya.ed-aisys.com/schema/v3/config.json
schema_version = 3
default_model = \"hya/offline\"

[bundles.builtin]
profile = \"full\"
";

#[derive(Debug, PartialEq, Eq)]
struct CliSelection {
    config: Option<PathBuf>,
    profile: Option<String>,
}

static CLI_SELECTION: OnceLock<CliSelection> = OnceLock::new();

impl CliSelection {
    fn install(self, slot: &OnceLock<Self>) -> anyhow::Result<()> {
        if let Err(other) = slot.set(self) {
            ensure!(
                slot.get() == Some(&other),
                "the CLI config and profile have already been selected"
            );
        }
        Ok(())
    }
}

/// Freeze the executable's launch defaults together, before resolving any
/// bundles. A later command cannot retarget a running server's file or profile.
pub fn select_cli_config(config: Option<&Path>, profile: Option<String>) -> anyhow::Result<()> {
    CliSelection {
        config: config.map(std::path::absolute).transpose()?,
        profile,
    }
    .install(&CLI_SELECTION)
}

#[must_use]
pub fn cli_profile() -> Option<String> {
    CLI_SELECTION.get().and_then(|s| s.profile.clone())
}

#[must_use]
pub fn selected_config_path() -> Option<PathBuf> {
    CLI_SELECTION
        .get()
        .and_then(|s| s.config.clone())
        .or_else(|| env_path("HYA_CONFIG"))
}

#[must_use]
pub fn active_config_path() -> PathBuf {
    selected_config_path().unwrap_or_else(|| {
        crate::version::paths::config_dir()
            .unwrap_or_else(|| PathBuf::from("~/.config/hya"))
            .join("config.toml")
    })
}

pub(super) fn builtin_bundle_spec() -> Option<String> {
    std::env::var(BUILTIN_BUNDLES_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty())
}

pub fn first_run_config_bootstrap() -> anyhow::Result<Option<PathBuf>> {
    let path = active_config_path();
    if path.exists() {
        return Ok(None);
    }
    let created = (|| -> anyhow::Result<bool> {
        let _l = lock_for(&path)?;
        if path.try_exists()? {
            return Ok(false);
        }
        atomic_replace(&path, DEFAULT_CONFIG_TOML)?;
        Ok(true)
    })()
    .context("create default hya config")?;
    Ok(created.then_some(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn launch_selection_is_atomic_and_cannot_be_retargeted() -> anyhow::Result<()> {
        let slot = OnceLock::new();
        let select = |path: &str, profile: &str| CliSelection {
            config: Some(path.into()),
            profile: Some(profile.to_owned()),
        };
        std::thread::scope(|scope| {
            let a = scope.spawn(|| select("a", "red").install(&slot));
            let b = scope.spawn(|| select("b", "blue").install(&slot));
            let a = a.join().ok().context("first selector panicked")?.is_ok();
            let b = b.join().ok().context("second selector panicked")?.is_ok();
            assert_ne!(a, b);
            let (path, profile) = if a { ("a", "red") } else { ("b", "blue") };
            assert!(select(path, profile).install(&slot).is_ok());
            assert!(select(path, "other").install(&slot).is_err());
            assert!(select("other", profile).install(&slot).is_err());
            assert_eq!(slot.get(), Some(&select(path, profile)));
            Ok(())
        })
    }
}
