//! Shared Git subprocess helpers used by server VCS endpoints and native bundles.

use std::path::Path;
use std::process::Output;
use std::time::Duration;

/// Format a non-zero `git` exit status with trimmed stderr (falling back to stdout).
#[must_use]
fn format_error(args: &[&str], output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim();
    if !detail.is_empty() {
        return format!("git {args:?} failed: {detail}");
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = stdout.trim();
    if !detail.is_empty() {
        return format!("git {args:?} failed: {detail}");
    }
    format!("git {args:?} failed")
}

/// Run `git -C <workdir> <args...>` asynchronously and return lossy UTF-8 stdout.
///
/// # Errors
/// Returns an error string when `git` cannot be spawned or exits non-zero.
pub async fn run_async(workdir: &Path, args: &[&str]) -> Result<String, String> {
    let output = tokio::process::Command::new("git")
        .arg("-C")
        .arg(workdir)
        .args(args)
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| format!("git spawn failed: {error}"))?;
    if !output.status.success() {
        return Err(format_error(args, &output));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Run `git -C <workdir> <args...>` asynchronously with a timeout.
///
/// # Errors
/// Returns an error string on timeout, spawn failure, or non-zero exit status.
pub async fn run_async_timeout(
    workdir: &Path,
    args: &[&str],
    limit: Duration,
) -> Result<String, String> {
    tokio::time::timeout(limit, run_async(workdir, args))
        .await
        .map_err(|_| format!("git {args:?} timed out"))?
}

/// Whether `workdir` is inside a Git working tree (asynchronous check).
pub async fn is_inside_work_tree_async(workdir: &Path) -> bool {
    workdir.exists()
        && run_async(workdir, &["rev-parse", "--is-inside-work-tree"])
            .await
            .is_ok_and(|out| out.trim() == "true")
}
