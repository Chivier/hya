//! Process options and the directories advertised to host extensions.
use crate::app::config;
use crate::tool::host_runtime::{HostError, HostProcessKind, HostRuntimeContext};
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
    let (permissions_file, models_file, mut additional_config_files) =
        config::runtime_config_files(&config_file, Some(&profile))?;
    additional_config_files.push(crate::app::tool_priority::tool_priority_path(&config_file));
    let state_dir = std::path::absolute(config::state::state_dir_path())
        .context("resolve the hya state directory")?;
    let profile_state_dir = config::state::profile_state_dir(&state_dir, &profile);
    Ok(HostRuntimeContext {
        profile,
        config_file,
        permissions_file,
        models_file,
        additional_config_files,
        config_dir,
        state_dir,
        profile_state_dir,
        process_kind,
    })
}

/// Keep the engine's startup inputs and include the files a fresh bundle
/// settings read would use. FileConfig::load_at reselects the profile, so a
/// long-lived host cannot limit this lookup to its original state profile.
pub(in crate::app) fn current_host_runtime_context(
    startup: Option<&HostRuntimeContext>,
) -> Result<Option<HostRuntimeContext>, HostError> {
    let Some(mut context) = startup.cloned() else {
        return Ok(None);
    };
    let (permissions, models, profiles) = config::runtime_config_files(&context.config_file, None)
        .map_err(|_| {
            HostError::Unavailable("cannot resolve current configuration inputs".into())
        })?;
    for path in profiles.into_iter().chain([permissions, models]) {
        if path != context.permissions_file
            && path != context.models_file
            && !context.additional_config_files.contains(&path)
        {
            context.additional_config_files.push(path);
        }
    }
    Ok(Some(context))
}
