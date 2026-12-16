//! Standard `job` tool: list, wait for, and stop background `bash` jobs.

use super::arguments::{args, cap, check_cancel, ensure};
use crate::tool::jobs::{self, JobInfo, fmt_elapsed};
use crate::tool::{ToolCtx, ToolError, deadline, path::display_path};
use hya_domain::domain::JobEndReason;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

pub(super) const DEFAULT_WAIT_SECS: u64 = 300;
pub(super) const MAX_WAIT_SECS: u64 = 3_600;
pub(super) const DEFAULT_INPUT_SECS: u64 = 2;
/// Output that `input` returns at most; the rest stays in the output file.
const MAX_INPUT_OUTPUT: u64 = 16_000;
/// `input` returns once output was quiet this long after it started.
const INPUT_QUIET: Duration = Duration::from_millis(500);

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Op {
    List,
    Wait,
    Stop,
    Input,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    op: Op,
    ids: Option<Vec<String>>,
    timeout: Option<u64>,
    text: Option<String>,
}

fn row(i: &JobInfo) -> String {
    let cmd = i.command.lines().next().unwrap_or_default();
    let cmd: String = cmd.chars().take(120).collect();
    format!(
        "{}{}  {}  {}  `{}`  output: {}",
        i.id,
        if i.service { " [service]" } else { "" },
        i.status(),
        fmt_elapsed(i.elapsed),
        cmd,
        display_path(&i.output_path)
    )
}

fn rows(v: &[JobInfo]) -> Value {
    Value::Array(
        v.iter()
            .map(|i| {
                json!({"id": i.id, "service": i.service, "status": i.status(), "running": i.running(), "exitCode": i.exit_code, "elapsedMs": u64::try_from(i.elapsed.as_millis()).unwrap_or(u64::MAX), "command": i.command, "outputPath": display_path(&i.output_path), "pgid": i.pgid})
            })
            .collect(),
    )
}

pub(super) async fn exec(ctx: &ToolCtx, input: Value) -> Result<Value, ToolError> {
    check_cancel(ctx)?;
    let Args {
        op,
        ids,
        timeout,
        text,
    } = args(input)?;
    ensure!(
        timeout.is_none_or(|s| (1..=MAX_WAIT_SECS).contains(&s)),
        "timeout must be between 1 and {MAX_WAIT_SECS} seconds"
    );
    ensure!(
        matches!(op, Op::Wait | Op::Input) || timeout.is_none(),
        "timeout applies only to ops `wait` and `input`"
    );
    ensure!(
        op == Op::Input || text.is_none(),
        "text applies only to op `input`"
    );
    let Some(session) = ctx.session else {
        return cap(
            json!({"title": "job", "output": "No background jobs: this call has no session.", "metadata": {"jobs": []}}),
        );
    };
    let hub = jobs::hub();
    let ids = ids.filter(|v| !v.is_empty());
    if let Some(ids) = &ids {
        let unknown: Vec<&str> = ids
            .iter()
            .filter(|id| !hub.owns(session, id))
            .map(String::as_str)
            .collect();
        ensure!(
            unknown.is_empty(),
            "unknown job id(s) {}; op `list` shows this session's jobs",
            unknown.join(", ")
        );
    }
    match op {
        Op::List => {
            let all = hub.list(session);
            let text = if all.is_empty() {
                "No background jobs in this session.".to_owned()
            } else {
                all.iter().map(row).collect::<Vec<_>>().join("\n")
            };
            cap(json!({"title": "job list", "output": text, "metadata": {"jobs": rows(&all)}}))
        }
        Op::Stop => {
            let ids = ids.ok_or_else(|| {
                ToolError::Input(
                    "op `stop` needs `ids`; op `list` shows this session's jobs".into(),
                )
            })?;
            let stopped = hub.stop(session, Some(&ids), JobEndReason::Stopped).await;
            let already: Vec<&str> = ids
                .iter()
                .filter(|id| !stopped.iter().any(|s| &s.id == *id))
                .map(String::as_str)
                .collect();
            let mut lines: Vec<String> = stopped
                .iter()
                .map(|i| match i.reason {
                    Some(_) => format!("stopped {}", row(i)),
                    None => format!("stop requested, still exiting: {}", row(i)),
                })
                .collect();
            if !already.is_empty() {
                lines.push(format!("already finished: {}", already.join(", ")));
            }
            cap(
                json!({"title": format!("job stop {}", ids.join(" ")), "output": lines.join("\n"), "metadata": {"jobs": rows(&stopped)}}),
            )
        }
        Op::Wait => {
            let requested = Duration::from_secs(timeout.unwrap_or(DEFAULT_WAIT_SECS));
            let limit = match deadline::current() {
                Some(d) => {
                    let bcap = (d.budget() / 5) * if timeout.is_some() { 2 } else { 1 };
                    let (c, _) = d.cap(Some(requested.min(bcap)));
                    c.min(d.remaining())
                }
                None => requested,
            };
            let (notices, finished, running) =
                hub.wait(session, ids.as_deref(), limit, &ctx.cancel).await;
            check_cancel(ctx)?;
            let mut parts = notices;
            if parts.is_empty() {
                parts.push(if running.is_empty() {
                    "No watched job is running and none has an undelivered notice; op `list` shows every job's status.".to_owned()
                } else {
                    format!(
                        "No watched job finished or printed a matching line within {}.",
                        fmt_elapsed(limit)
                    )
                });
            }
            if !running.is_empty() {
                parts.push(format!(
                    "Still running:\n{}",
                    running.iter().map(row).collect::<Vec<_>>().join("\n")
                ));
            }
            cap(json!({
                "title": "job wait",
                "output": parts.join("\n\n"),
                "metadata": {"jobs": rows(&finished), "running": rows(&running)},
            }))
        }
        Op::Input => {
            let (Some([id]), Some(text)) = (ids.as_deref(), text) else {
                return Err(ToolError::Input(
                    "op `input` needs `ids` with exactly one job id and `text`".into(),
                ));
            };
            tokio::select! {
                biased;
                () = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
                r = ctx.permission.assert_terminal_input(text.clone()) => r?,
            }
            let path = hub.output_path(session, id).unwrap_or_default();
            let start = std::fs::metadata(&path).map_or(0, |m| m.len());
            hub.input(session, id, text)
                .await
                .map_err(ToolError::Input)?;
            let limit = Duration::from_secs(timeout.unwrap_or(DEFAULT_INPUT_SECS));
            let until = tokio::time::Instant::now() + limit;
            let (mut len, mut quiet_since) = (start, None::<tokio::time::Instant>);
            loop {
                tokio::select! {
                    () = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
                    () = tokio::time::sleep(Duration::from_millis(100)) => {}
                }
                let now = tokio::time::Instant::now();
                let n = std::fs::metadata(&path).map_or(len, |m| m.len());
                if n != len {
                    (len, quiet_since) = (n, Some(now));
                }
                let settled = quiet_since.is_some_and(|q| now - q >= INPUT_QUIET);
                if settled || now >= until || !hub.is_running(session, id) {
                    break;
                }
            }
            let p = path.clone();
            let (out, skipped) = tokio::task::spawn_blocking(move || read_new(&p, start))
                .await
                .map_err(std::io::Error::other)??;
            let mut text = String::new();
            if skipped > 0 {
                text.push_str(&format!(
                    "[{skipped} earlier bytes of new output are in the output file]\n"
                ));
            }
            text.push_str(if out.is_empty() {
                "[no new output]"
            } else {
                &out
            });
            let status = hub
                .list(session)
                .into_iter()
                .find(|i| &i.id == id)
                .map(|i| i.status())
                .unwrap_or_default();
            cap(json!({
                "title": format!("job input {id}"),
                "output": format!("{text}\n[job {id}: {status} · output: {}]", display_path(&path)),
                "metadata": {"jobId": id, "status": status, "outputPath": display_path(&path)},
            }))
        }
    }
}

/// New output of a job's file from byte `start`: at most the last
/// [`MAX_INPUT_OUTPUT`] bytes, and how many earlier bytes were skipped.
fn read_new(path: &std::path::Path, start: u64) -> std::io::Result<(String, u64)> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return Ok((String::new(), 0));
    };
    let len = f.metadata()?.len();
    let from = start.max(len.saturating_sub(MAX_INPUT_OUTPUT));
    f.seek(SeekFrom::Start(from))?;
    let mut buf = Vec::new();
    f.take(len - from.min(len)).read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf).replace("\r\n", "\n");
    Ok((text, from.saturating_sub(start)))
}
