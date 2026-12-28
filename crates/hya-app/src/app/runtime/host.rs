//! Process options and the directories advertised to host extensions.
use crate::app::config;
use crate::tool::host_runtime::{HostProcessKind, HostRuntimeContext};
use anyhow::Context as _;
use std::path::Path;

#[derive(Clone, Copy, Debug)]
pub struct EngineBuild {
    pub process_kind: HostProcessKind,
    pub pure: bool,
    pub project_plugins: bool,
    pub defer_mcp: bool,
    pub defer_cached_services: bool,
}

pub(super) fn defer_sideplanes() -> bool {
    std::env::var("HYA_DEFER_SIDEPLANES").map_or(true, |v| {
        !["0", "false", "off", "no"].contains(&v.trim().to_ascii_lowercase().as_str())
    })
}

impl Default for EngineBuild {
    fn default() -> Self {
        Self {
            process_kind: HostProcessKind::Cli,
            pure: false,
            project_plugins: true,
            defer_mcp: defer_sideplanes(),
            defer_cached_services: false,
        }
    }
}

pub(in crate::app) fn resolve_host_runtime_context(
    config_file: &Path,
    profile: String,
    process_kind: HostProcessKind,
) -> anyhow::Result<HostRuntimeContext> {
    let config_file = std::path::absolute(config_file).context("resolve the hya config file")?;
    let config_dir = config_file
        .parent()
        .context("the hya config file must have a parent directory")?
        .to_path_buf();
    // Resolve both companions together using the same user layers as provider
    // startup. Relative settings belong to the layer that declared them.
    let report = config::load_existing_layers(&config_file, &[])?;
    let permissions_file =
        std::path::absolute(config::permissions_path_from_report(&config_file, &report))?;
    let models_file = std::path::absolute(config::models_path_from_report(&config_file, &report))?;
    let state_dir = std::path::absolute(config::state::state_dir_path())
        .context("resolve the hya state directory")?;
    let profile_state_dir = config::state::profile_state_dir(&state_dir, &profile);
    Ok(HostRuntimeContext {
        profile,
        config_file,
        permissions_file,
        models_file,
        config_dir,
        state_dir,
        profile_state_dir,
        process_kind,
    })
}
