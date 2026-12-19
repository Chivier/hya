use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::git::run_async_timeout;
use tokio::process::Command;
use tokio::time::timeout;

use super::repository;

const GIT_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) fn materialize(repo_spec: &str, branch: Option<&str>, path: PathBuf) {
    let Some(reference) = repository::parse(repo_spec) else {
        return;
    };
    let remote = repository::remote(&reference).to_string();
    let branch = branch.map(ToString::to_string);
    let Some(active) = ActivePath::claim(path) else {
        return;
    };
    // The SDK runs intercepts and these Git tasks on its generation executor.
    tokio::spawn(async move {
        let path = &active.0;
        if let Err(error) = ensure(&remote, branch.as_deref(), path).await {
            tracing::warn!(
                %error,
                repository = %remote,
                path = %path.display(),
                "failed to materialize compat reference"
            );
        }
    });
}

fn active_paths() -> &'static Mutex<BTreeSet<PathBuf>> {
    static ACTIVE: OnceLock<Mutex<BTreeSet<PathBuf>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(BTreeSet::new()))
}

struct ActivePath(PathBuf);

impl ActivePath {
    fn claim(path: PathBuf) -> Option<Self> {
        let mut paths = active_paths()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        paths.insert(path.clone()).then(|| Self(path))
    }
}

impl Drop for ActivePath {
    fn drop(&mut self) {
        active_paths()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
}

async fn ensure(remote: &str, branch: Option<&str>, path: &Path) -> Result<(), String> {
    if path.join(".git").is_dir() {
        return refresh(branch, path).await;
    }
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| error.to_string())?;
    }
    if path.exists() {
        remove_existing(path)?;
    }
    clone_repo(remote, branch, path).await
}

async fn clone_repo(remote: &str, branch: Option<&str>, path: &Path) -> Result<(), String> {
    let mut command = Command::new("git");
    command.arg("clone").arg("--depth").arg("1");
    if let Some(branch) = branch {
        command.arg("--branch").arg(branch);
    }
    command.arg("--").arg(remote).arg(path).kill_on_drop(true);
    let output = timeout(GIT_TIMEOUT, command.output())
        .await
        .map_err(|_| "git clone timed out".to_string())?
        .map_err(|error| error.to_string())?;
    output.status.success().then_some(()).ok_or_else(|| {
        let stderr = output_text(&output.stderr);
        if stderr.is_empty() {
            "git clone failed".to_string()
        } else {
            stderr
        }
    })
}

async fn refresh(branch: Option<&str>, path: &Path) -> Result<(), String> {
    run_async_timeout(path, &["fetch", "--prune", "origin"], GIT_TIMEOUT).await?;
    let Some(branch) = branch else {
        return Ok(());
    };
    let remote_ref = format!("refs/remotes/origin/{branch}");
    let fetch_spec = format!("refs/heads/{branch}:{remote_ref}");
    run_async_timeout(path, &["fetch", "origin", &fetch_spec], GIT_TIMEOUT).await?;
    run_async_timeout(path, &["checkout", "-B", branch, &remote_ref], GIT_TIMEOUT).await?;
    run_async_timeout(path, &["reset", "--hard", &remote_ref], GIT_TIMEOUT).await?;
    Ok(())
}

fn remove_existing(path: &Path) -> Result<(), String> {
    let metadata = std::fs::symlink_metadata(path).map_err(|error| error.to_string())?;
    if metadata.is_dir() {
        std::fs::remove_dir_all(path).map_err(|error| error.to_string())
    } else {
        std::fs::remove_file(path).map_err(|error| error.to_string())
    }
}

fn output_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}
