//! Assemble and validate the layered configuration before applying CLI overrides.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use toml::Value as TV;

use super::{
    ConfigSource as CS, EffectiveConfigReport, PermissionsFile, PermissionsStore,
    add_external_bundles, builtin_bundle_spec, load_existing_layers, parse_config,
    permissions_file, permissions_path_from_report, resolve_mcp, set_builtin, set_path,
};
use crate::app::files::env_path;
use crate::bundle::{BUILTIN_BUNDLES_ENV, BuiltinBundleSelection};
use crate::engine::TokenAccountingMode;

pub fn load_effective_config(
    cfg: &Path,
    roots: &[PathBuf],
) -> anyhow::Result<EffectiveConfigReport> {
    let r = load_existing_layers(cfg, roots)?;
    if r.project_selected_preset().is_some() {
        let path = permissions_path_from_report(cfg, &load_existing_layers(cfg, &[])?);
        r.validate_project_permission_preset(&PermissionsStore::open(path)?.snapshot())?;
    }
    apply_overrides(cfg, r)
}

pub(super) fn apply_overrides(
    cfg: &Path,
    mut r: EffectiveConfigReport,
) -> anyhow::Result<EffectiveConfigReport> {
    add_external_bundles(cfg, &mut r)?;
    let mut set = |path: &[&str], val: TV, env: &str| {
        set_path(
            &mut r.table,
            &mut r.provenance,
            path,
            val,
            CS::Env(env.into()),
        );
    };
    for (key, env) in [
        ("permissions_file", "HYA_PERMISSIONS_CONFIG"),
        ("models_file", "HYA_MODELS_CONFIG"),
    ] {
        if let Some(path) = env_path(env) {
            set(&[key], path.to_string_lossy().into_owned().into(), env);
        }
    }
    if let Ok(m) = std::env::var("HYA_MODEL") {
        set(&["default_model"], m.into(), "HYA_MODEL");
    }
    if let Ok(v) = std::env::var("HYA_TOKEN_ACCOUNTING")
        && TokenAccountingMode::parse(&v).is_some()
    {
        set(
            &["context", "token_accounting"],
            v.into(),
            "HYA_TOKEN_ACCOUNTING",
        );
    }
    let mut number = |env: &str, path: &[&str], min: i64, max: i64| {
        if let Ok(v) = std::env::var(env)
            && let Ok(n) = v.trim().parse::<i64>()
            && (min..=max).contains(&n)
        {
            set(path, n.into(), env);
        }
    };
    number(
        "HYA_COMPACT_MAX_CONTEXT",
        &["context", "compact_max_context"],
        0,
        i64::from(u32::MAX),
    );
    for (env, key, min) in [
        ("HYA_PROVIDER_RETRY_MAX_ATTEMPTS", "max_attempts", 0),
        ("HYA_PROVIDER_RETRY_BACKOFF_BASE_MS", "backoff_base_ms", 1),
        ("HYA_PROVIDER_RETRY_BACKOFF_MAX_MS", "backoff_max_ms", 1),
    ] {
        number(env, &["provider_retry", key], min, i64::MAX);
    }
    if let Some(spec) = builtin_bundle_spec() {
        set_builtin(
            &mut r,
            BuiltinBundleSelection::parse_spec(&spec)?,
            CS::Env(BUILTIN_BUNDLES_ENV.into()),
        )?;
    }
    r.settings.file = parse_config(&toml::to_string(&r.table)?)
        .with_context(|| format!("load effective config for {}", cfg.display()))?;
    Ok(r)
}

impl EffectiveConfigReport {
    pub fn validate(&self, cfg: &Path) -> anyhow::Result<()> {
        self.validate_with_permissions(cfg, permissions_file::path_for_config(cfg)?)
            .map(drop)
    }
    pub(super) fn validate_with_permissions(
        &self,
        cfg: &Path,
        path: PathBuf,
    ) -> anyhow::Result<Arc<PermissionsFile>> {
        (|| -> anyhow::Result<_> {
            let s =
                PermissionsStore::with_preset(path, self.settings.file.permission_preset.clone())?;
            let permissions = s.snapshot();
            self.validate_project_permission_preset(&permissions)?;
            resolve_mcp(&self.settings.file)?;
            Ok(permissions)
        })()
        .with_context(|| format!("validate effective config for {}", cfg.display()))
    }
}
