//! Resolve the two companion files relative to the layer that defined each key.
use super::{FileConfig, user_layers};
use crate::app::config::{
    launch::active_config_path,
    profiles::{ConfigSource as CS, LayerProvenance},
};
use crate::app::files::env_path;
use std::path::{Path, PathBuf};

const PERMS_ENV: &str = "HYA_PERMISSIONS_CONFIG";

fn user_file_path(
    cfg: &Path,
    provenance: &LayerProvenance,
    env: &str,
    key: &str,
    configured: Option<&str>,
    default_name: &str,
) -> PathBuf {
    if let Some(p) = env_path(env) {
        return p;
    }
    let Some(c) = configured else {
        return cfg.with_file_name(default_name);
    };
    let anchor = provenance
        .get(&vec![key.into()])
        .and_then(|s| s.last())
        .and_then(|s| match s {
            CS::Profile { path, .. } | CS::BaseConfig(path) => Some(path.as_path()),
            _ => None,
        })
        .unwrap_or(cfg);
    anchor
        .parent()
        .map_or_else(|| PathBuf::from(c), |d| d.join(c))
}

impl FileConfig {
    pub(in crate::app::config) fn models_path(
        &self,
        cfg: &Path,
        provenance: &LayerProvenance,
    ) -> PathBuf {
        user_file_path(
            cfg,
            provenance,
            "HYA_MODELS_CONFIG",
            "models_file",
            self.models_file.as_deref(),
            "models.toml",
        )
    }

    pub(in crate::app::config) fn permissions_path(
        &self,
        cfg: &Path,
        provenance: &LayerProvenance,
    ) -> PathBuf {
        user_file_path(
            cfg,
            provenance,
            PERMS_ENV,
            "permissions_file",
            self.permissions_file.as_deref(),
            "permissions.toml",
        )
    }
}

pub(crate) fn models_path(cfg: &Path) -> anyhow::Result<PathBuf> {
    let r = user_layers(cfg)?;
    Ok(r.file.models_path(cfg, &r.provenance))
}

pub fn active_models_path() -> anyhow::Result<PathBuf> {
    models_path(&active_config_path())
}

pub fn path_for_config(cfg: &Path) -> anyhow::Result<PathBuf> {
    // The explicit permissions override also works when the profile is unreadable.
    if let Some(p) = env_path(PERMS_ENV) {
        return Ok(p);
    }
    let r = user_layers(cfg)?;
    Ok(r.file.permissions_path(cfg, &r.provenance))
}
