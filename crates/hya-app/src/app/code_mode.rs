//! Native Code Mode composition and on-demand classifier configuration.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::app::config::{CodeJudgeConfig, EngineSettings, resolve_secret};
use crate::engine::RuntimeRegistry;
use crate::tool::Tool;
use anyhow::Context as _;
use hya_code_mode::code_mode::{CodeModeConfig, CodeModeTool, JudgeConfig, Persistence, register};
use secrecy::SecretString;

/// The directory of saved scripts and traces, with and without the REPL. Results show its path to
/// the model, so it names neither mode. A directory with the former name moves there once.
fn config_dir(config_file: &Path) -> anyhow::Result<PathBuf> {
    let dir = config_file.with_file_name("scripting");
    let former = config_file.with_file_name("code-mode");
    if !dir.exists()
        && former.is_dir()
        && let Err(e) = std::fs::rename(&former, &dir)
        // Another process can have moved it first.
        && !dir.exists()
    {
        return Err(e).with_context(|| format!("move {} to {}", former.display(), dir.display()));
    }
    Ok(dir)
}

#[must_use]
fn build_tool(config_dir: PathBuf, repl: bool, judge: Option<CodeJudgeConfig>) -> Arc<dyn Tool> {
    Arc::new(CodeModeTool::new(CodeModeConfig {
        config_dir,
        persistence: if repl {
            Persistence::Session
        } else {
            Persistence::Stateless
        },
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
    let tool = build_tool(config_dir(&path)?, settings.code_repl(), judge.cloned());
    Ok(registry.with_tool_configuration(move |reg| {
        register(reg, Arc::clone(&tool))?;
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

#[cfg(test)]
mod tests {
    use super::config_dir;

    #[test]
    fn saved_scripts_move_to_the_neutral_directory() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let config = tmp.path().join("config.toml");
        let (dir, former) = (tmp.path().join("scripting"), tmp.path().join("code-mode"));
        assert_eq!(config_dir(&config)?, dir);
        assert!(!dir.exists());

        std::fs::create_dir_all(former.join("scripts"))?;
        std::fs::write(former.join("scripts/a.js"), "return 1")?;
        assert_eq!(config_dir(&config)?, dir);
        assert_eq!(
            std::fs::read_to_string(dir.join("scripts/a.js"))?,
            "return 1"
        );
        assert!(!former.exists());

        // A directory that an older version makes later stays as it is.
        std::fs::create_dir_all(&former)?;
        assert_eq!(config_dir(&config)?, dir);
        assert!(former.exists() && dir.join("scripts/a.js").exists());
        Ok(())
    }
}
