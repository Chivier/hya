//! Tests needing a private HYA_HOME run in an exact child test. A lock around
//! environment writers cannot protect unrelated readers in a concurrent loader.

use anyhow::Context as _;
use std::path::PathBuf;
use std::process::Command;

pub(crate) fn run<F>(
    _test: F,
    configure: impl FnOnce(&mut Command, &std::path::Path) -> anyhow::Result<()>,
) -> anyhow::Result<Option<PathBuf>> {
    const CASE: &str = "HYA_TEST_PRIVATE_HOME_CASE";
    let (_, name) = std::any::type_name::<F>()
        .split_once("::")
        .context("missing test function path")?;
    if std::env::var(CASE).as_deref() == Ok(name) {
        return Ok(Some(
            std::env::var_os("HYA_HOME")
                .context("missing child home")?
                .into(),
        ));
    }
    let dir = tempfile::tempdir()?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(["--exact", name])
        .env(CASE, name)
        .env("HYA_HOME", dir.path())
        .env_remove("HYA_CONFIG")
        .env_remove("HYA_PROFILE")
        .env_remove("HYA_MODELS_CONFIG")
        .env_remove("HYA_PERMISSIONS_CONFIG");
    configure(&mut cmd, dir.path())?;
    let out = cmd.output().context("run isolated home test")?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    anyhow::ensure!(
        out.status.success() && stdout.contains("test result: ok. 1 passed;"),
        "expected exactly one passing child test {name} ({})\n{stdout}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(None)
}
