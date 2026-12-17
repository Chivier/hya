//! Check the installed CLI or a local release manifest and forward detached
//! update and rollback progress to the server's event stream.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use hya_api::v2 as pb;
use tokio::process::Command;

use crate::install_layout::{self, ReleaseManifest};
use crate::release::{UpdateProgressLine, previous_release, versions_differ};
use hya_app::app::control::{ApiError, UpdateControl};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::broadcast;

/// The update process may outlive the request and its server.
pub(crate) struct CommandUpdates {
    database: Option<PathBuf>,
    busy: Arc<AtomicBool>,
}
impl CommandUpdates {
    pub(crate) fn new(database: Option<PathBuf>) -> Self {
        Self {
            database,
            busy: Arc::default(),
        }
    }
    fn begin(&self) -> Result<UpdateInProgressGuard, ApiError> {
        if self.busy.swap(true, Ordering::AcqRel) {
            return Err(ApiError::failed_precondition(
                "an update or rollback is already in progress",
            ));
        }
        Ok(UpdateInProgressGuard(self.busy.clone()))
    }
}

struct UpdateInProgressGuard(Arc<AtomicBool>);

impl Drop for UpdateInProgressGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

const VALID_BUNDLES_MODES: &[&str] = &["profile", "compat", "all", "none"];

fn validate_bundles_mode(raw: &str) -> Result<Option<&str>, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if VALID_BUNDLES_MODES.contains(&trimmed) {
        Ok(Some(trimmed))
    } else {
        Err(ApiError::invalid_argument(format!(
            "invalid bundles_mode `{trimmed}` (expected one of: profile, compat, all, none)"
        )))
    }
}

fn previous_version() -> Option<String> {
    let exe = install_layout::active_bin_hya()
        .ok()
        .or_else(|| std::env::current_exe().ok())?;
    let prefix = install_layout::resolve_install_prefix(&exe.canonicalize().unwrap_or(exe)).ok()?;
    let (dir, version) = previous_release(&prefix)?;
    Some(version.unwrap_or_else(|| {
        dir.file_name()
            .and_then(|n| n.to_str())
            .map(|name| name.split('-').next().unwrap_or(name).to_owned())
            .unwrap_or_default()
    }))
}

fn detached_command() -> Result<(PathBuf, Command), ApiError> {
    let exe = install_layout::active_bin_hya()
        .map_err(|e| ApiError::internal(format!("resolve active hya executable: {e}")))?;
    let mut cmd = Command::new(&exe);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove(hya_builtins::tools::tool_owner::OWNER_ENV)
        .env_remove(hya_builtins::tools::tool_owner::CAPTURE_SCOPE_ENV);
    if let Some(dir) = hya_app::app::files::env_path("HOME").filter(|h| h.is_dir()) {
        cmd.current_dir(dir);
    }
    #[cfg(unix)]
    {
        // SAFETY: `setsid()` is async-signal-safe and detaches the updater child into its own
        // session so it runs outside any `HYA_TOOL_OWNER` process group.
        unsafe {
            cmd.pre_exec(|| {
                let _ = libc::setsid();
                Ok(())
            });
        }
    }
    Ok((exe, cmd))
}

fn target_options(cmd: &mut Command, version: &str, mode: Option<&str>) {
    if !version.is_empty() {
        cmd.arg("--version").arg(version);
    }
    if let Some(mode) = mode {
        cmd.arg("--bundles").arg(mode);
    }
}

// The active CLI can be from another release. Preserve its explicit values
// when available and derive the missing fields from local metadata below.
#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct CliCheckUpdateOutput {
    current_version: String,
    target_version: String,
    update_available: bool,
    online_handoff: Option<bool>,
    handoff_note: String,
    bundles_update_needed: Option<bool>,
    bundles_to_update: Vec<String>,
    bundles_summary: String,
    release_url: String,
    summary: String,
    rollback_available: Option<bool>,
    previous_version: Option<String>,
    manifest: Option<ReleaseManifest>,
}

fn check_local_file_releases_url(requested_version: &str) -> Option<ReleaseManifest> {
    let raw = std::env::var("HYA_RELEASES_URL").ok()?;
    let base = raw.strip_prefix("file://")?;
    let base_dir = PathBuf::from(base);
    let mut candidates = Vec::new();
    let trimmed = requested_version.trim().trim_start_matches('v');
    if !trimmed.is_empty() {
        candidates.push(base_dir.join(format!("download/v{trimmed}")));
        candidates.push(base_dir.join(format!("v{trimmed}")));
        candidates.push(base_dir.join(trimmed));
    } else {
        candidates.push(base_dir.join("latest/download"));
    }
    candidates.push(base_dir);
    for dir in candidates {
        if let Ok(Some(m)) = install_layout::read_release_manifest(&dir) {
            return Some(m);
        }
    }
    None
}

fn normalize_cli_check_update_output(
    parsed: CliCheckUpdateOutput,
    current_version: String,
    bundles_mode: Option<&str>,
    local_previous_version: Option<String>,
    in_progress: bool,
) -> pb::CheckUpdateResponse {
    let resolved_current = if parsed.current_version.is_empty() {
        current_version
    } else {
        parsed.current_version
    };
    let target_version = if parsed.target_version.is_empty() {
        resolved_current.clone()
    } else {
        parsed.target_version
    };
    let (manifest_handoff, manifest_note) = parsed.manifest.as_ref().map_or(
        (true, String::new()),
        crate::release::evaluate_manifest_handoff_compat,
    );
    let online_handoff = parsed.online_handoff.unwrap_or(true) && manifest_handoff;
    let handoff_note = if !parsed.handoff_note.is_empty() {
        parsed.handoff_note
    } else {
        manifest_note
    };
    let skip_bundles = bundles_mode == Some("none") || parsed.bundles_summary.trim() == "mode=none";
    let bundles_to_update = if skip_bundles {
        Vec::new()
    } else if !parsed.bundles_to_update.is_empty() {
        parsed.bundles_to_update
    } else {
        parsed
            .manifest
            .as_ref()
            .map(|m| m.bundles.min_official_versions.keys().cloned().collect())
            .unwrap_or_default()
    };
    let bundles_update_needed = if skip_bundles {
        false
    } else {
        parsed
            .bundles_update_needed
            .unwrap_or(!bundles_to_update.is_empty())
    };
    let release_url = if !parsed.release_url.is_empty() {
        parsed.release_url
    } else {
        parsed
            .manifest
            .as_ref()
            .filter(|m| !m.tag.is_empty())
            .map(|m| {
                format!(
                    "https://github.com/chrono-foundry/hya/releases/tag/{}",
                    m.tag
                )
            })
            .unwrap_or_default()
    };
    let summary = if !parsed.summary.is_empty() {
        parsed.summary
    } else if parsed.update_available {
        format!("hya {target_version} available (current {resolved_current})")
    } else {
        format!("hya {resolved_current} is up to date")
    };
    let rollback_available = parsed
        .rollback_available
        .unwrap_or(local_previous_version.is_some());
    let previous_version = parsed
        .previous_version
        .filter(|v| !v.is_empty())
        .or(local_previous_version)
        .unwrap_or_default();
    pb::CheckUpdateResponse {
        current_version: resolved_current,
        target_version,
        update_available: parsed.update_available,
        online_handoff,
        handoff_note,
        bundles_update_needed,
        bundles_to_update,
        release_url,
        summary,
        rollback_available,
        previous_version,
        in_progress,
    }
}

fn canonical_or_abs_path(p: &Path) -> PathBuf {
    p.canonicalize()
        .or_else(|_| std::path::absolute(p))
        .unwrap_or_else(|_| p.to_path_buf())
}

fn is_db_in_profile_list(db_path: &Path, profile_dbs: &[(String, String)]) -> bool {
    let needle = canonical_or_abs_path(db_path);
    profile_dbs
        .iter()
        .any(|(_, pdb)| canonical_or_abs_path(Path::new(pdb)) == needle)
}

/// Return `--db <path>` when the serving daemon runs on a custom database outside
/// `profile_dbs()`, so `hya update` / `hya update --rollback` upgrades this daemon
/// instead of skipping it. When the daemon's DB is a standard profile DB, returns
/// `None` so all active profile daemons upgrade together.
fn custom_db_arg_for_update(database: Option<&Path>) -> Option<String> {
    let db_path = database?;
    let profiles = hya_app::app::config::state::profile_dbs().unwrap_or_default();
    if is_db_in_profile_list(db_path, &profiles) {
        None
    } else {
        Some(db_path.to_string_lossy().into_owned())
    }
}

fn spawn_update_stream_task(
    progress: broadcast::Sender<pb::UpdateProgress>,
    mut child: tokio::process::Child,
    guard: UpdateInProgressGuard,
    initial_phase: &'static str,
    target_version: String,
    initial_detail: String,
) {
    let _ = progress.send(pb::UpdateProgress {
        phase: initial_phase.into(),
        percent: 0,
        version: target_version.clone(),
        detail: initial_detail,
        done: false,
        error: String::new(),
    });

    tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _};
        let _guard = guard;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let stderr_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(err) = stderr {
                let mut limited = err.take(8192);
                let _ = limited.read_to_end(&mut buf).await;
            }
            String::from_utf8_lossy(&buf).trim().to_owned()
        });

        let mut saw_terminal = false;
        let mut last_version = target_version;
        if let Some(out) = stdout {
            let mut lines = tokio::io::BufReader::new(out).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(parsed) = serde_json::from_str::<UpdateProgressLine>(trimmed) {
                    if !parsed.version.is_empty() {
                        last_version.clone_from(&parsed.version);
                    }
                    let err_text = parsed.error.unwrap_or_default();
                    let done = parsed.done || !err_text.is_empty();
                    if done {
                        saw_terminal = true;
                    }
                    let _ = progress.send(pb::UpdateProgress {
                        phase: if parsed.phase.is_empty() {
                            if done {
                                "done".into()
                            } else {
                                "updating".into()
                            }
                        } else {
                            parsed.phase
                        },
                        percent: parsed.percent.min(100),
                        version: last_version.clone(),
                        detail: parsed.detail,
                        done,
                        error: err_text,
                    });
                }
            }
        }

        let status = child.wait().await;
        let stderr_text = stderr_task.await.unwrap_or_default();
        if !saw_terminal {
            let (phase, detail, error) = match status {
                Ok(s) if s.success() => ("done", "completed", String::new()),
                result => {
                    let error = match result {
                        Err(err) => err.to_string(),
                        Ok(s) if stderr_text.is_empty() => {
                            format!("update command exited with status {s}")
                        }
                        Ok(_) => stderr_text,
                    };
                    ("failed", "update failed", error)
                }
            };
            let _ = progress.send(pb::UpdateProgress {
                phase: phase.into(),
                percent: 100,
                version: last_version,
                detail: detail.into(),
                done: true,
                error,
            });
        }
    });
}

enum Operation<'a> {
    Apply {
        version: &'a str,
        bundles: Option<&'a str>,
    },
    Rollback(String),
}

fn launch(
    updater: &CommandUpdates,
    progress: broadcast::Sender<pb::UpdateProgress>,
    op: Operation<'_>,
    force: bool,
) -> Result<String, ApiError> {
    let guard = updater.begin()?;
    let (exe, mut cmd) = detached_command()?;
    if let Some(custom_db) = custom_db_arg_for_update(updater.database.as_deref()) {
        cmd.arg("--db").arg(custom_db);
    }
    let (target, task, phase, detail) = match op {
        Operation::Apply { version, bundles } => {
            cmd.args(["update", "--json-progress"]);
            target_options(&mut cmd, version, bundles);
            let target = if version.is_empty() {
                "latest"
            } else {
                version
            };
            (
                target.to_owned(),
                "updater",
                "checking",
                "starting update to",
            )
        }
        Operation::Rollback(previous) => {
            cmd.args(["update", "--rollback", "--json-progress"]);
            (previous, "rollback", "rolling_back", "rolling back to")
        }
    };
    if force {
        cmd.arg("--force");
    }
    let child = cmd
        .spawn()
        .map_err(|e| ApiError::internal(format!("spawn detached {task} {}: {e}", exe.display())))?;
    spawn_update_stream_task(
        progress,
        child,
        guard,
        phase,
        target.clone(),
        format!("{detail} {target}"),
    );
    Ok(target)
}

#[async_trait::async_trait]
impl UpdateControl for CommandUpdates {
    async fn check(
        &self,
        req: pb::CheckUpdateRequest,
    ) -> Result<pb::CheckUpdateResponse, ApiError> {
        let bundles_mode = validate_bundles_mode(&req.bundles_mode)?;
        let current = crate::version::BACKEND_VERSION;
        let previous = previous_version();
        let in_progress = self.busy.load(Ordering::Acquire);
        let response = |parsed| {
            Ok(normalize_cli_check_update_output(
                parsed,
                current.to_owned(),
                bundles_mode,
                previous,
                in_progress,
            ))
        };

        let (_, mut cmd) = detached_command()?;
        cmd.args(["update", "--check", "--json"]);
        let requested_version = req.version.trim();
        target_options(&mut cmd, requested_version, bundles_mode);

        let output = tokio::time::timeout(Duration::from_secs(30), cmd.output())
            .await
            .map_err(|_| ApiError::unavailable("update check timed out"))?
            .map_err(|e| ApiError::internal(format!("spawn update check: {e}")))?;

        if output.status.success()
            && let Ok(parsed) = serde_json::from_slice::<CliCheckUpdateOutput>(&output.stdout)
        {
            return response(parsed);
        }

        let stderr = String::from_utf8_lossy(&output.stderr);
        let unsupported_cli = stderr.contains("unexpected argument '--check'")
            || stderr.contains("unrecognized")
            || stderr.contains("wasn't expected");
        let missing_file_sums = std::env::var("HYA_RELEASES_URL")
            .is_ok_and(|u| u.starts_with("file://"))
            && stderr.contains("SHA256SUMS")
            && (stderr.contains("No such file")
                || stderr.contains("NotFound")
                || stderr.contains("os error 2"));
        if unsupported_cli || missing_file_sums {
            if let Some(mut manifest) = check_local_file_releases_url(requested_version) {
                let target_version = std::mem::take(&mut manifest.version);
                return response(CliCheckUpdateOutput {
                    update_available: !target_version.is_empty()
                        && versions_differ(current, &target_version),
                    target_version,
                    manifest: Some(manifest),
                    ..Default::default()
                });
            }
            if unsupported_cli {
                return response(CliCheckUpdateOutput {
                    summary: format!("hya {current} (local check)"),
                    ..Default::default()
                });
            }
        }

        Err(ApiError::unavailable(format!(
            "update check failed: {}",
            stderr.trim()
        )))
    }

    fn apply(
        &self,
        req: pb::ApplyUpdateRequest,
        progress: broadcast::Sender<pb::UpdateProgress>,
    ) -> Result<pb::ApplyUpdateResponse, ApiError> {
        let op = Operation::Apply {
            version: req.version.trim(),
            bundles: validate_bundles_mode(&req.bundles_mode)?,
        };
        let target_version = launch(self, progress, op, req.force)?;
        Ok(pb::ApplyUpdateResponse {
            started: true,
            message: format!("started update to {target_version}"),
            target_version,
        })
    }

    fn rollback(
        &self,
        req: pb::RollbackUpdateRequest,
        progress: broadcast::Sender<pb::UpdateProgress>,
    ) -> Result<pb::RollbackUpdateResponse, ApiError> {
        let previous = previous_version().ok_or_else(|| {
            ApiError::failed_precondition(
                "no previous release is available on disk to roll back to",
            )
        })?;
        let target_version = launch(self, progress, Operation::Rollback(previous), req.force)?;
        Ok(pb::RollbackUpdateResponse {
            started: true,
            message: format!("started rollback to {target_version}"),
            target_version,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod update_endpoint_tests {
    use super::*;

    #[test]
    fn pending_updates_are_exclusive_only_for_their_host() {
        let left = CommandUpdates::new(None);
        let right = CommandUpdates::new(None);
        let guard = left.begin().unwrap();
        assert!(left.begin().is_err());
        assert!(right.begin().is_ok());
        drop(guard);
        assert!(left.begin().is_ok());
    }

    #[test]
    fn cli_check_update_bundles_summary_does_not_force_bundles_needed_or_overwrite_summary() {
        let parsed = CliCheckUpdateOutput {
            current_version: "0.63.1".into(),
            target_version: "0.63.1".into(),
            update_available: false,
            online_handoff: Some(true),
            bundles_summary: "mode=none".into(),
            manifest: Some(ReleaseManifest {
                version: "0.63.1".into(),
                tag: "v0.63.1".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let resp =
            normalize_cli_check_update_output(parsed, "0.63.1".into(), Some("none"), None, false);
        assert!(!resp.bundles_update_needed);
        assert!(resp.bundles_to_update.is_empty());
        assert_eq!(resp.summary, "hya 0.63.1 is up to date");
    }

    #[test]
    fn cli_check_update_profile_mode_with_no_min_official_versions_reports_no_bundles_needed() {
        let parsed = CliCheckUpdateOutput {
            current_version: "0.63.1".into(),
            target_version: "0.64.0".into(),
            update_available: true,
            online_handoff: Some(true),
            bundles_summary: "mode=profile".into(),
            manifest: Some(ReleaseManifest {
                version: "0.64.0".into(),
                tag: "v0.64.0".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let resp = normalize_cli_check_update_output(
            parsed,
            "0.63.1".into(),
            Some("profile"),
            None,
            false,
        );
        assert!(!resp.bundles_update_needed);
        assert_eq!(resp.summary, "hya 0.64.0 available (current 0.63.1)");
    }

    #[test]
    fn custom_db_detection_distinguishes_profile_dbs_from_custom_paths() {
        let dir = tempfile::tempdir().unwrap();
        let default_db = dir.path().join("state/hya/sessions.db");
        let work_db = dir.path().join("state/hya/profiles/work/sessions.db");
        let custom_db = dir.path().join("data/hya/sessions.db");
        let profiles = vec![
            ("default".into(), default_db.to_string_lossy().into_owned()),
            ("work".into(), work_db.to_string_lossy().into_owned()),
        ];
        assert!(is_db_in_profile_list(&default_db, &profiles));
        assert!(is_db_in_profile_list(&work_db, &profiles));
        assert!(!is_db_in_profile_list(&custom_db, &profiles));
    }
}
