//! Process diagnostics shared by source acquisition and Cargo staging.
use anyhow::{Context as _, ensure};
use std::process::{Command, Output};

pub(super) fn checked(cmd: &mut Command, what: &str) -> anyhow::Result<Output> {
    let out = cmd.output().with_context(|| format!("run {what}"))?;
    ensure!(
        out.status.success(),
        "{what} failed ({}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(out)
}
