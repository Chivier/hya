//! Native Code Mode composition and on-demand classifier configuration.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::app::config::{CodeJudgeConfig, EngineSettings, resolve_secret};
use crate::engine::RuntimeRegistry;
use crate::tool::{Tool, ToolPermission};
use anyhow::Context as _;
use hya_code_mode::code_mode::{CodeModeConfig, CodeModeTool, JudgeConfig, register};
use secrecy::SecretString;

#[must_use]
fn config_dir(config_file: &Path) -> PathBuf {
    config_file.with_file_name("code-mode")
}

#[must_use]
fn build_tool(
    config_file: &Path,
    judge: Option<CodeJudgeConfig>,
    agent_run: bool,
) -> Arc<dyn Tool> {
    Arc::new(CodeModeTool::new(CodeModeConfig {
        config_dir: config_dir(config_file),
        agent_run,
        judge: judge.map(|j| {
            Arc::new(move || resolve_judge(&j).map(Some).map_err(|e| format!("{e:#}")))
                as Arc<dyn Fn() -> Result<Option<JudgeConfig>, String> + Send + Sync>
        }),
        ..CodeModeConfig::default()
    }))
}

pub(super) fn configure(
    registry: RuntimeRegistry,
    settings: &EngineSettings,
) -> anyhow::Result<RuntimeRegistry> {
    let path = settings.resolved_config_file();
    let judge = settings.code_judge();
    let tool = build_tool(&path, judge.cloned(), false);
    let agent_tool = build_tool(&path, judge.cloned(), true);
    Ok(registry.with_tool_configuration(move |reg| {
        let chosen = if reg.has_permission(ToolPermission::Task) {
            &agent_tool
        } else {
            &tool
        };
        register(reg, Arc::clone(chosen))?;
        Ok(())
    })?)
}

fn resolve_judge(j: &CodeJudgeConfig) -> anyhow::Result<JudgeConfig> {
    let key = match &j.api_key_file {
        Some(p) => resolve_secret(&format!("{{file:{p}}}"))
            .context("resolve tools.code.judge.api_key_file")?,
        None => resolve_secret(
            j.api_key
                .as_deref()
                .context("missing tools.code.judge.api_key")?,
        )
        .context("resolve tools.code.judge.api_key")?,
    };
    let key = key.trim();
    anyhow::ensure!(
        !key.is_empty(),
        "tools.code.judge resolved to a blank API key"
    );
    Ok(JudgeConfig {
        endpoint: j
            .endpoint
            .as_deref()
            .unwrap_or(JudgeConfig::DEFAULT_ENDPOINT)
            .into(),
        model: j
            .model
            .as_deref()
            .unwrap_or(JudgeConfig::DEFAULT_MODEL)
            .into(),
        api_key: SecretString::new(key.into()),
        timeout_ms: j.timeout_ms.unwrap_or(JudgeConfig::DEFAULT_TIMEOUT_MS),
    })
}
