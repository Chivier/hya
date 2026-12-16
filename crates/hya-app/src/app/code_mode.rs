//! Native Code Mode composition and on-demand classifier configuration.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::app::config::{CodeJudgeConfig, CodeMode, resolve_secret};
use crate::code_mode::{CodeModeConfig, CodeModeTool, JudgeConfig};
use crate::tool::Tool;
use anyhow::Context as _;
use secrecy::SecretString;

#[must_use]
pub(crate) fn config_dir(config_file: &Path) -> PathBuf {
    config_file.with_file_name("code-mode")
}

#[must_use]
pub(crate) fn build_tool(
    config_file: &Path,
    judge: Option<CodeJudgeConfig>,
    agent_run: bool,
) -> Arc<CodeModeTool> {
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

#[must_use]
pub(crate) fn tool_for_mode(
    mode: CodeMode,
    config_file: &Path,
    judge: Option<CodeJudgeConfig>,
    agent_run: bool,
) -> Option<Arc<dyn Tool>> {
    (!matches!(mode, CodeMode::Normal))
        .then(|| build_tool(config_file, judge, agent_run) as Arc<dyn Tool>)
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
