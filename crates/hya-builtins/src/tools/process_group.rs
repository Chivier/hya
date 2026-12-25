//! Unix process group supervision for Bash calls.

use super::capture::Output;
use super::oom::{OomSnapshot, should_check_oom};
use super::process_identity::capture_marker;
#[cfg(target_os = "linux")]
use super::process_identity::{
    MAX_RESIDUAL_PROCESSES, ProcStat, open_pidfd, sanitize_residual_command,
};
use super::tool_owner;
use crate::tool::ToolError;
use crate::tool::deadline::{self, RunDeadline};
use crate::tool::jobs::JobEnd;
use hya_domain::domain::{JobEndReason, ResidualProcess};
use std::io::Read as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::process::ExitStatusExt as _;
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};
#[cfg(target_os = "macos")]
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fs::File, io};
use tokio::io::{Interest, unix::AsyncFd};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
#[cfg(test)]
use tokio_util::task::TaskTracker;

const POLL: Duration = Duration::from_millis(15);
/// Members can outlive the shell for hours, and each check scans processes.
const MAX_HOLD_POLL: Duration = Duration::from_secs(1);
/// Start of a background job: its process group, its end, and the end of
/// supervision with any processes that survived it.
pub type BackgroundJob = (
    u32,
    oneshot::Receiver<JobEnd>,
    oneshot::Receiver<Vec<ResidualProcess>>,
);
#[cfg(test)]
use crate::tool::execution::with_shell_job_context;
pub enum GroupOutcome {
    Finished(ExitStatus),
    CaptureLimit,
    Stopped,
}
pub struct CaptureSummary {
    pub len: u64,
    pub capped: bool,
    pub leftover: bool,
}

struct Capture {
    pipe: AsyncFd<File>,
    output: Output,
    total: u64,
    limit: u64,
}

impl Capture {
    fn new(output: Output, limit: u64) -> io::Result<(Self, std::io::PipeWriter)> {
        let (read, write) = io::pipe()?;
        // The child needs blocking stdout/stderr. Only change the read end's flags.
        let fd = read.as_raw_fd();
        if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
            return Err(io::Error::last_os_error());
        }
        let pipe = AsyncFd::with_interest(
            File::from(std::os::fd::OwnedFd::from(read)),
            Interest::READABLE,
        )?;
        Ok((
            Self {
                pipe,
                output,
                total: 0,
                limit,
            },
            write,
        ))
    }

    fn summary(&self) -> CaptureSummary {
        CaptureSummary {
            len: self.total.min(self.limit),
            capped: self.total > self.limit,
            leftover: false,
        }
    }

    fn record(&mut self, bytes: &[u8]) -> io::Result<()> {
        let keep = (self.limit - self.total).min(bytes.len() as u64) as usize;
        self.output.record(&bytes[..keep])?;
        self.total += bytes.len() as u64;
        Ok(())
    }

    /// Only cancellation-safe reads yield. Recording a chunk is atomic with respect to select.
    async fn drain(&mut self, buf: &mut [u8]) -> io::Result<()> {
        while self.total <= self.limit {
            let n = self
                .pipe
                .async_io(Interest::READABLE, |mut pipe| pipe.read(buf))
                .await?;
            if n == 0 {
                break;
            }
            self.record(&buf[..n])?;
        }
        Ok(())
    }

    fn finish(&mut self, buf: &mut [u8]) -> io::Result<()> {
        while self.total <= self.limit {
            // Read directly: Tokio may not have observed readiness before the leader exited.
            match self.pipe.get_ref().read(buf) {
                Ok(0) => break,
                Ok(n) => self.record(&buf[..n])?,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

enum Leader {
    Tokio(Child),
    #[cfg(target_os = "macos")]
    Native,
}

pub struct BudgetGroup(Leader, u32, bool);
impl Drop for BudgetGroup {
    fn drop(&mut self) {
        if self.2 {
            let _ = signal_group(self.1, libc::SIGKILL);
        }
        #[cfg(target_os = "macos")]
        if matches!(self.0, Leader::Native) {
            super::darwin::spawn::reap(self.1);
        }
    }
}

fn process_start_failed(error: io::Error) -> ToolError {
    use hya_domain::domain::tool_error::{FailureKind, ToolFailure};
    ToolFailure::new(
        FailureKind::Execution,
        "PROCESS_START_FAILED",
        error.to_string(),
    )
    .into()
}

impl BudgetGroup {
    fn detach(&mut self) {
        self.2 = false;
    }

    pub async fn run(
        cmd: Command,
        dl: Option<&RunDeadline>,
        cancel: &CancellationToken,
        timer: impl Future<Output = ()> + Send + 'static,
        capture: (File, u64),
    ) -> Result<(GroupOutcome, CaptureSummary), ToolError> {
        Self::run_foreground(cmd, dl, cancel, timer, (Output::File(capture.0), capture.1))
            .await
            .map(|(outcome, summary, _)| (outcome, summary))
    }

    pub(super) async fn run_foreground(
        mut cmd: Command,
        dl: Option<&RunDeadline>,
        cancel: &CancellationToken,
        timer: impl Future<Output = ()> + Send + 'static,
        (output, limit): (Output, u64),
    ) -> Result<(GroupOutcome, CaptureSummary, Output), ToolError> {
        let (shutdown, reg) = deadline::register_job(dl)?;
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        #[cfg(target_os = "macos")]
        let builtin_shell = matches!(output, Output::Inline(_));
        let (mut capture, write) = Capture::new(output, limit)?;
        // Descendants can reparent when the shell exits. Keep proof of the invocation.
        let marker = capture_marker();
        #[cfg(target_os = "linux")]
        let pipe_link = std::fs::read_link(format!("/proc/self/fd/{}", capture.pipe.as_raw_fd()))?;
        let _descriptor = tool_owner::mark(&mut cmd, Some(marker));
        #[cfg(target_os = "macos")]
        let scope =
            super::darwin::WriterScope::new(marker, capture.pipe.as_raw_fd(), _descriptor.clone());
        let spawn = |mut cmd: Command, write: io::PipeWriter| -> io::Result<Self> {
            #[cfg(target_os = "macos")]
            if builtin_shell && let Some(fd) = _descriptor {
                let pid =
                    super::darwin::spawn::shell(cmd.as_std(), write.as_raw_fd(), fd.as_raw_fd())?;
                return Ok(Self(Leader::Native, pid, true));
            }
            cmd.stdout(Stdio::from(write.try_clone()?))
                .stderr(Stdio::from(write));
            let child = cmd.process_group(0).spawn()?;
            let pgid = child
                .id()
                .ok_or_else(|| io::Error::other("spawned Bash has no PID"))?;
            Ok(Self(Leader::Tokio(child), pgid, true))
        };
        let g = spawn(cmd, write).map_err(process_start_failed)?;
        let pgid = g.1;
        #[cfg(target_os = "linux")]
        let scope = WriterScope::new(pgid, format!("{}-{marker}", std::process::id()), pipe_link)?;
        #[cfg(target_os = "macos")]
        let scope = scope.with_leader(pgid);
        let gcancel = cancel.child_token();
        let guard = gcancel.clone().drop_guard();
        let (reply, result) = oneshot::channel();
        let host = crate::tool::execution::shell_job_context().map(|t| t.token());
        tokio::spawn(async move {
            let tokens = (reg, host);
            let mut buf = vec![0; 64 * 1024];
            let fg = tokio::select! {
                biased;
                () = gcancel.cancelled() => Err(ToolError::Cancelled),
                () = shutdown.cancelled() => match peek_exit(pgid) {
                    Ok(Some(s)) => Ok(GroupOutcome::Finished(s)),
                    Ok(None) => Err(ToolError::Cancelled),
                    Err(e) => Err(e.into()),
                },
                s = wait_leader(pgid) => s.map(GroupOutcome::Finished).map_err(Into::into),
                () = timer => peek_exit(pgid)
                    .map(|s| s.map_or(GroupOutcome::Stopped, GroupOutcome::Finished))
                    .map_err(Into::into),
                r = async {
                    capture.drain(&mut buf).await?;
                    if capture.total <= capture.limit {
                        std::future::pending::<()>().await;
                    }
                    Ok::<_, io::Error>(())
                } => r.map(|()| GroupOutcome::CaptureLimit).map_err(Into::into),
            };
            if let Ok(GroupOutcome::Finished(status)) = fg
                && !gcancel.is_cancelled()
            {
                let fg = capture
                    .finish(&mut buf)
                    .map(|()| (GroupOutcome::Finished(status), capture.summary()))
                    .map_err(Into::into);
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                let fg = match fg {
                    #[cfg(target_os = "macos")]
                    Ok(result) if scope.finished_alone() => Ok(result),
                    Ok((outcome, mut summary)) => {
                        let scope = scope.clone();
                        tokio::task::spawn_blocking(move || scope.has_live_descendants())
                            .await
                            .map(|leftover| {
                                summary.leftover = leftover;
                                (outcome, summary)
                            })
                            .map_err(|e| io::Error::other(e).into())
                    }
                    Err(e) => Err(e),
                };
                // Keep the exited leader unreaped until the scan finishes so its group ID stays reserved.
                g.reap().await;
                let finished = fg.is_ok();
                // The pipe can stay open after the leader exits. Hand off its
                // captured prefix now and discard any later writes.
                let output = std::mem::take(&mut capture.output);
                let _ = reply.send(fg.map(|(outcome, summary)| (outcome, summary, output)));
                drop(tokens);
                if !finished {
                    return;
                }
                match capture.drain(&mut buf).await {
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    Ok(()) if capture.summary().capped => scope.stop(false).await,
                    Ok(()) => {}
                    Err(e) => {
                        tracing::warn!(pgid, error = %e, "failed to drain detached Bash output")
                    }
                }
            } else {
                let stop = signal_group(pgid, libc::SIGKILL);
                let fg = fg.and_then(|outcome| {
                    if matches!(outcome, GroupOutcome::Stopped) {
                        capture.finish(&mut buf)?;
                    }
                    Ok(outcome)
                });
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                scope.stop(true).await;
                let summary = capture.summary();
                let output = std::mem::take(&mut capture.output);
                drop(capture);
                let stop = match stop {
                    Ok(_) => wait_for_group_stop(pgid).await,
                    Err(e) => Err(e),
                };
                // A killed child may remain stuck in uninterruptible sleep.
                drop(tokens);
                let _ = reply.send(fg.and_then(|outcome| {
                    stop?;
                    Ok((outcome, summary, output))
                }));
                g.reap().await;
            }
        });
        let outcome = result.await.map_err(io::Error::other)?;
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        guard.disarm();
        outcome
    }

    /// Start `cmd` as a supervised background job. `cmd` must lead a new
    /// process group (`process_group(0)` or a new session).
    ///
    /// The job holds no step reservation or capture token: the call returns
    /// at once. The first receiver resolves with a [`JobEnd`] as soon as the
    /// main shell exits, listing processes the job left behind. Supervision
    /// continues until those are gone too; then the second receiver resolves.
    /// At any time before that, `stop`, run shutdown, the end of the run's
    /// time budget, or `lifetime` kills what remains of the group and scope.
    /// Service jobs are exempt from run shutdown, the budget, and ownership
    /// markers, and can outlive the supervisor.
    pub fn spawn_background(
        mut cmd: Command,
        dl: Option<&RunDeadline>,
        stop: CancellationToken,
        lifetime: Option<Duration>,
        service: bool,
    ) -> Result<BackgroundJob, ToolError> {
        let now = tokio::time::Instant::now();
        let (shutdown, reg, end, scope_marker, _descriptor) = if service {
            cmd.env_remove(tool_owner::OWNER_ENV)
                .env_remove(tool_owner::CAPTURE_SCOPE_ENV);
            (CancellationToken::new(), None, None, None, None)
        } else {
            let (shutdown, reg) = deadline::register_job(dl)?;
            let marker = capture_marker();
            let descriptor = tool_owner::mark(&mut cmd, Some(marker));
            (
                shutdown,
                Some(reg),
                dl.map(|d| now + d.remaining()),
                Some(marker),
                descriptor,
            )
        };
        let mut oom = OomSnapshot::capture_before_spawn();
        #[cfg(target_os = "macos")]
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros() as u64;
        let child = cmd.spawn().map_err(process_start_failed)?;
        let pgid = child
            .id()
            .ok_or_else(|| io::Error::other("spawned Bash has no PID"))?;
        oom.merge_child(pgid);
        #[cfg(target_os = "linux")]
        let leader_start = ProcStat::read(&proc_path(pgid)).map_or(0, |s| s.start);
        #[cfg(target_os = "macos")]
        let exit_q = super::darwin::exit_queue(pgid).ok();
        let g = Self(Leader::Tokio(child), pgid, !service);
        let life = lifetime.map(|l| now + l);
        let (tx, rx) = oneshot::channel();
        let (released_tx, released) = oneshot::channel();
        tokio::spawn(async move {
            let _reg = reg;
            let _descriptor = _descriptor;
            #[cfg(target_os = "macos")]
            let exit_q = exit_q.and_then(|q| AsyncFd::with_interest(q, Interest::READABLE).ok());
            let mut kill = std::pin::pin!(async {
                tokio::select! {
                    biased;
                    () = stop.cancelled() => JobEndReason::Stopped,
                    () = shutdown.cancelled() => JobEndReason::Shutdown,
                    () = async { match end { Some(e) => tokio::time::sleep_until(e).await, None => std::future::pending().await } } => JobEndReason::Budget,
                    () = async { match life { Some(e) => tokio::time::sleep_until(e).await, None => std::future::pending().await } } => JobEndReason::TimedOut,
                }
            });
            let out = tokio::select! {
                biased;
                reason = &mut kill => Err(reason),
                s = wait_leader_with_detail(
                    pgid,
                    #[cfg(target_os = "macos")]
                    exit_q.as_ref(),
                ) => Ok(s),
            };
            let (res, held) = finish_background(
                g,
                pgid,
                out,
                oom,
                #[cfg(target_os = "linux")]
                leader_start,
                #[cfg(target_os = "macos")]
                since,
                #[cfg(target_os = "macos")]
                exit_q.as_ref(),
                scope_marker,
            )
            .await;
            let _ = tx.send(res);
            let Some(g) = held else { return };
            // The exited leader stays unreaped while the job is held, so the
            // kernel cannot reuse `pgid` and a late stop hits only this job.
            let survivors = tokio::select! {
                biased;
                _ = &mut kill => {
                    stop_background_group_and_scope(
                        g,
                        pgid,
                        #[cfg(target_os = "linux")]
                        leader_start,
                        #[cfg(target_os = "macos")]
                        since,
                        scope_marker,
                    )
                    .await
                    .1
                }
                () = wait_for_residual_exit(
                    pgid,
                    #[cfg(target_os = "linux")]
                    leader_start,
                    #[cfg(target_os = "macos")]
                    since,
                    scope_marker,
                ) => {
                    g.reap().await;
                    Vec::new()
                }
            };
            let _ = released_tx.send(survivors);
        });
        Ok((pgid, rx, released))
    }

    async fn reap(self) {
        let _ = self.reap_status().await;
    }

    async fn reap_status(mut self) -> Option<ExitStatus> {
        self.detach();
        match &mut self.0 {
            Leader::Tokio(child) => child.wait().await.ok(),
            #[cfg(target_os = "macos")]
            Leader::Native => None, // Reaped in Drop.
        }
    }

    #[cfg(test)]
    async fn stop(self) -> io::Result<()> {
        let pgid = self.1;
        if signal_group(pgid, libc::SIGTERM)? {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        signal_group(pgid, libc::SIGKILL)?;
        let stopped = wait_for_group_stop(pgid).await;
        self.reap().await;
        stopped
    }
}

#[cfg(target_os = "linux")]
use tool_owner::tracked::EnvReader;
/// Only Linux reads another process's environment through a helper.
#[cfg(not(target_os = "linux"))]
#[derive(Default)]
struct EnvReader {}

/// Wait until no process of the job is left besides its exited leader.
async fn wait_for_residual_exit(
    pgid: u32,
    #[cfg(target_os = "linux")] leader_start: u64,
    #[cfg(target_os = "macos")] since: u64,
    scope_marker: Option<u64>,
) {
    let mut poll = POLL;
    // One reader for the whole hold, so its limit on stuck reads covers it.
    let mut reader = EnvReader::default();
    // A process in the middle of `exec` shows an empty environment, so one
    // empty scan is not enough.
    let mut empty_scans = 0;
    while empty_scans < 2 {
        let scan = tokio::task::spawn_blocking(move || {
            let live = group_live(pgid)
                || !collect_residual_processes(
                    pgid,
                    #[cfg(target_os = "linux")]
                    leader_start,
                    &mut reader,
                    #[cfg(target_os = "macos")]
                    since,
                    scope_marker,
                )
                .is_empty();
            (live, reader)
        })
        .await;
        let Ok((live, returned)) = scan else { return };
        reader = returned;
        if live {
            empty_scans = 0;
            tokio::time::sleep(poll).await;
            poll = (poll * 2).min(MAX_HOLD_POLL);
        } else {
            empty_scans += 1;
            tokio::time::sleep(POLL).await;
        }
    }
}

/// The job's end, and its group while the exited, unreaped leader still
/// needs supervision for the processes it left behind.
#[allow(clippy::too_many_arguments)]
async fn finish_background(
    mut g: BudgetGroup,
    pgid: u32,
    out: Result<io::Result<(ExitStatus, bool)>, JobEndReason>,
    oom: OomSnapshot,
    #[cfg(target_os = "linux")] leader_start: u64,
    #[cfg(target_os = "macos")] since: u64,
    #[cfg(target_os = "macos")] exit_q: Option<&AsyncFd<std::os::fd::OwnedFd>>,
    scope_marker: Option<u64>,
) -> (JobEnd, Option<BudgetGroup>) {
    let end = match out {
        Ok(Ok((status, darwin_exit_memory))) => {
            // Keep the exited leader unreaped (`WNOWAIT`) until residual scan
            // finishes so `pgid` stays reserved by the kernel.
            let residual_processes = tokio::task::spawn_blocking(move || {
                collect_residual_processes(
                    pgid,
                    #[cfg(target_os = "linux")]
                    leader_start,
                    &mut EnvReader::default(),
                    #[cfg(target_os = "macos")]
                    since,
                    scope_marker,
                )
            })
            .await
            .unwrap_or_default();
            let signal = status.signal();
            let exit_code = status.code().or_else(|| signal.map(|n| 128 + n));
            let oom_killed = if should_check_oom(exit_code, signal) {
                tokio::task::spawn_blocking(move || {
                    oom.detect_oom(pgid, exit_code, signal, darwin_exit_memory)
                })
                .await
                .unwrap_or(false)
            } else {
                false
            };
            let end = JobEnd {
                exit_code,
                reason: JobEndReason::Exited,
                signal,
                oom_killed,
                residual_processes,
            };
            return (end, Some(g));
        }
        Ok(Err(_)) => {
            g.detach();
            JobEnd::simple(None, JobEndReason::Lost)
        }
        Err(reason) => {
            // Check whether the main shell already exited before sending stop
            // signals so its real exit status is never overwritten by synthetic 137.
            if let Ok(Some(status)) = peek_exit(pgid) {
                #[cfg(target_os = "macos")]
                let darwin_exit_memory =
                    exit_q.is_some_and(|fd| super::darwin::read_exit_memory_detail(fd.get_ref()));
                #[cfg(not(target_os = "macos"))]
                let darwin_exit_memory = false;
                let signal = status.signal();
                let exit_code = status.code().or_else(|| signal.map(|n| 128 + n));
                let oom_killed = if should_check_oom(exit_code, signal) {
                    tokio::task::spawn_blocking(move || {
                        oom.detect_oom(pgid, exit_code, signal, darwin_exit_memory)
                    })
                    .await
                    .unwrap_or(false)
                } else {
                    false
                };
                // Still clean up remaining processes in the group/scope.
                let (_, residual_processes) = stop_background_group_and_scope(
                    g,
                    pgid,
                    #[cfg(target_os = "linux")]
                    leader_start,
                    #[cfg(target_os = "macos")]
                    since,
                    scope_marker,
                )
                .await;
                JobEnd {
                    exit_code,
                    reason: JobEndReason::Exited,
                    signal,
                    oom_killed,
                    residual_processes,
                }
            } else {
                let (reaped, residual_processes) = stop_background_group_and_scope(
                    g,
                    pgid,
                    #[cfg(target_os = "linux")]
                    leader_start,
                    #[cfg(target_os = "macos")]
                    since,
                    scope_marker,
                )
                .await;
                let (exit_code, signal) = match reaped {
                    Some(st) => {
                        let sig = st.signal();
                        (st.code().or_else(|| sig.map(|n| 128 + n)), sig)
                    }
                    None => (Some(128 + libc::SIGKILL), Some(libc::SIGKILL)),
                };
                JobEnd {
                    exit_code,
                    reason,
                    signal,
                    oom_killed: false,
                    residual_processes,
                }
            }
        }
    };
    (end, None)
}

async fn stop_background_group_and_scope(
    g: BudgetGroup,
    pgid: u32,
    #[cfg(target_os = "linux")] leader_start: u64,
    #[cfg(target_os = "macos")] since: u64,
    scope_marker: Option<u64>,
) -> (Option<ExitStatus>, Vec<ResidualProcess>) {
    if signal_group(pgid, libc::SIGTERM).unwrap_or(false)
        && tokio::task::spawn_blocking(move || group_live(pgid))
            .await
            .unwrap_or(false)
    {
        let until = Instant::now() + Duration::from_millis(50);
        while Instant::now() < until {
            if !tokio::task::spawn_blocking(move || group_live(pgid))
                .await
                .unwrap_or(false)
            {
                break;
            }
            tokio::time::sleep(POLL).await;
        }
    }
    let _ = signal_group(pgid, libc::SIGKILL);
    let _ = wait_for_group_stop(pgid).await;
    if let Some(scope) = scope_marker {
        let _ = tokio::task::spawn_blocking(move || {
            #[cfg(target_os = "macos")]
            super::darwin::stop_scope(pgid, since, scope);
            #[cfg(target_os = "linux")]
            stop_scope_linux(pgid, leader_start, scope);
        })
        .await;
    }
    // Check for any unkillable survivors while leader still reserves pgid.
    let residual = tokio::task::spawn_blocking(move || {
        collect_residual_processes(
            pgid,
            #[cfg(target_os = "linux")]
            leader_start,
            &mut EnvReader::default(),
            #[cfg(target_os = "macos")]
            since,
            scope_marker,
        )
    })
    .await
    .unwrap_or_default();
    let status = g.reap_status().await;
    (status, residual)
}

fn collect_residual_processes(
    pgid: u32,
    #[cfg(target_os = "linux")] leader_start: u64,
    reader: &mut EnvReader,
    #[cfg(target_os = "macos")] since: u64,
    scope_marker: Option<u64>,
) -> Vec<ResidualProcess> {
    #[cfg(target_os = "macos")]
    {
        let _ = reader;
        super::darwin::list_residual_processes(pgid, since, scope_marker)
    }
    #[cfg(target_os = "linux")]
    {
        list_residual_processes_in(
            std::path::Path::new("/proc"),
            pgid,
            leader_start,
            scope_marker,
            tool_owner::tracked::Identity::current(),
            Some(reader),
        )
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (pgid, reader, scope_marker);
        Vec::new()
    }
}

#[cfg(target_os = "linux")]
fn list_residual_processes_in(
    proc_root: &std::path::Path,
    pgid: u32,
    leader_start: u64,
    scope_marker: Option<u64>,
    me: Option<tool_owner::tracked::Identity>,
    mut reader: Option<&mut EnvReader>,
) -> Vec<ResidualProcess> {
    use std::collections::BTreeMap;
    use std::os::unix::fs::MetadataExt as _;
    use tool_owner::tracked::{Owner, PF_EXITING};

    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return Vec::new();
    };
    let self_pid = me.map_or_else(std::process::id, |id| id.owner.pid);
    let wanted_scope = scope_marker.and_then(|marker| {
        me.map(|id| {
            (
                id.owner,
                format!(
                    "{}={}-{marker}",
                    tool_owner::CAPTURE_SCOPE_ENV,
                    id.owner.pid
                ),
            )
        })
    });
    let mut found: BTreeMap<u32, String> = BTreeMap::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == pgid || pid == self_pid {
            continue;
        }
        let path = entry.path();
        if let Some(ref id) = me
            && entry.metadata().is_ok_and(|m| m.uid() != id.uid)
        {
            continue;
        }
        let Some(stat) = ProcStat::read(&path) else {
            continue;
        };
        if !stat.live || (stat.flags & PF_EXITING != 0) {
            continue;
        }
        if leader_start > 0 && stat.start < leader_start {
            continue;
        }
        let matched = if stat.group == pgid {
            true
        } else if let Some((owner, ref scope_kv)) = wanted_scope {
            let vars = match reader.as_deref_mut() {
                Some(reader) => reader.read(&path),
                None => std::fs::read(path.join("environ")).ok(),
            };
            vars.is_some_and(|vars| {
                Owner::in_environ(&vars) == Some(owner)
                    && vars.split(|&b| b == 0).any(|v| v == scope_kv.as_bytes())
            })
        } else {
            false
        };
        if !matched {
            continue;
        }
        let cmdline = match reader.as_deref_mut() {
            Some(reader) => reader.read_file(path.join("cmdline")),
            None => std::fs::read(path.join("cmdline")).ok(),
        };
        let cmd = cmdline
            .as_deref()
            .and_then(format_linux_cmdline)
            .or_else(|| std::fs::read_to_string(path.join("comm")).ok())
            .unwrap_or_default();
        found.insert(pid, sanitize_residual_command(&cmd));
    }
    found
        .into_iter()
        .take(MAX_RESIDUAL_PROCESSES)
        .map(|(pid, command)| ResidualProcess { pid, command })
        .collect()
}

#[cfg(target_os = "linux")]
fn format_linux_cmdline(bytes: &[u8]) -> Option<String> {
    let parts: Vec<_> = bytes
        .split(|&b| b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

#[cfg(target_os = "linux")]
fn stop_scope_linux(pgid: u32, leader_start: u64, scope_marker: u64) {
    use std::os::unix::fs::MetadataExt as _;
    use tool_owner::tracked::{Identity, Owner, PF_EXITING};

    let Some(me) = Identity::current() else {
        return;
    };
    let scope_kv = format!(
        "{}={}-{scope_marker}",
        tool_owner::CAPTURE_SCOPE_ENV,
        me.owner.pid
    );
    let mut env = EnvReader::default();
    for _ in 0..super::process_identity::MAX_PASSES {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            break;
        };
        let mut killed = false;
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            if pid == pgid || pid == me.owner.pid {
                continue;
            }
            let path = entry.path();
            if entry.metadata().is_ok_and(|m| m.uid() != me.uid) {
                continue;
            }
            let Some(stat) = ProcStat::read(&path) else {
                continue;
            };
            if !stat.live
                || (stat.flags & PF_EXITING != 0)
                || (leader_start > 0 && stat.start < leader_start)
            {
                continue;
            }
            let Some(vars) = env.read(&path) else {
                continue;
            };
            let matches_scope = |vars: &[u8]| {
                Owner::in_environ(vars) == Some(me.owner)
                    && vars.split(|&b| b == 0).any(|v| v == scope_kv.as_bytes())
            };
            if !matches_scope(&vars) {
                continue;
            }
            let signalled = kill_capture_holder(pid, || {
                ProcStat::read(&path).is_some_and(|now| now.start == stat.start)
                    && env.read(&path).is_some_and(|v| matches_scope(&v))
            });
            if matches!(signalled, Ok(true)) {
                killed = true;
            }
        }
        if !killed {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

async fn wait_for_group_stop(pgid: u32) -> io::Result<()> {
    tokio::task::spawn_blocking(move || {
        let until = Instant::now() + Duration::from_secs(2);
        while group_live(pgid) {
            if Instant::now() >= until {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Bash processes still present after SIGKILL",
                ));
            }
            // Catch children forked concurrently with the first signal.
            signal_group(pgid, libc::SIGKILL)?;
            std::thread::sleep(POLL);
        }
        Ok(())
    })
    .await
    .map_err(io::Error::other)?
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
struct WriterScope {
    leader: u32,
    start: u64,
    marker: String,
    /// The capture pipe's `/proc/<pid>/fd` link target, `pipe:[<inode>]`.
    pipe: std::path::PathBuf,
}

#[cfg(target_os = "linux")]
impl WriterScope {
    fn new(leader: u32, marker: String, pipe: std::path::PathBuf) -> io::Result<Self> {
        let start = ProcStat::read(&proc_path(leader))
            .ok_or_else(|| io::Error::other("cannot read Bash leader's start time"))?
            .start;
        Ok(Self {
            leader,
            start,
            marker: format!("{}={marker}", tool_owner::CAPTURE_SCOPE_ENV),
            pipe,
        })
    }

    fn has_live_descendants(&self) -> bool {
        use std::os::unix::fs::MetadataExt as _;
        use tool_owner::tracked::{Identity, Owner, PF_EXITING};

        let Some(me) = Identity::current() else {
            return false;
        };
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return false;
        };
        let mut env = EnvReader::default();
        entries.flatten().any(|entry| {
            let path = entry.path();
            entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
                .is_some_and(|pid| pid != me.owner.pid)
                && entry.metadata().is_ok_and(|m| m.uid() == me.uid)
                && ProcStat::read(&path).is_some_and(|s| {
                    s.live
                        && s.start >= self.start
                        && s.flags & PF_EXITING == 0
                        // Group membership survives exec even when /proc/<pid>/environ races it.
                        && (s.group == self.leader
                            || env.read(&path).is_some_and(|vars| {
                                Owner::in_environ(&vars) == Some(me.owner)
                                    && vars.split(|&b| b == 0).any(|v| v == self.marker.as_bytes())
                            }))
                })
        })
    }

    async fn stop(self, leader_unreaped: bool) {
        let pgid = self.leader;
        let result = tokio::task::spawn_blocking(move || self.scan(leader_unreaped)).await;
        if let Err(e) = result.map_err(io::Error::other).and_then(|r| r) {
            tracing::warn!(pgid, error = %e, "failed to scan Bash pipe holders");
        }
    }

    fn scan(&self, leader_unreaped: bool) -> io::Result<()> {
        use std::fs;
        for entry in fs::read_dir("/proc")?.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            if pid == std::process::id() {
                continue;
            }
            let path = entry.path();
            let Some(stat) = ProcStat::read(&path) else {
                continue;
            };
            if stat.start < self.start || !stat.live {
                continue;
            }
            // Unreadable or exited writers lose access when the reader closes.
            let Ok(fds) = fs::read_dir(path.join("fd")) else {
                continue;
            };
            let Some(fd) = fds
                .flatten()
                .map(|fd| fd.path())
                .find(|p| self.holds_pipe(p))
            else {
                continue;
            };
            if let Err(e) = kill_capture_holder(pid, || {
                let Some(now) = ProcStat::read(&path) else {
                    return false;
                };
                now.start == stat.start
                    && self.holds_pipe(&fd)
                    && ((leader_unreaped && self.has_ancestry(pid, now.parent))
                        || fs::read(path.join("environ")).is_ok_and(|env| {
                            env.split(|&b| b == 0)
                                .any(|var| var == self.marker.as_bytes())
                        }))
            }) {
                tracing::warn!(pid, error = %e, "failed to signal Bash pipe holder");
            }
        }
        Ok(())
    }

    // Unlike stat(2), readlink(2) on a /proc fd link never enters the file's
    // filesystem, so files on a stalled FUSE or NFS mount cannot block the scan.
    fn holds_pipe(&self, fd: &std::path::Path) -> bool {
        std::fs::read_link(fd).is_ok_and(|target| target == self.pipe)
    }

    // Only walk to the numeric leader PID while its child handle pins that identity.
    fn has_ancestry(&self, pid: u32, mut parent: u32) -> bool {
        if pid == self.leader {
            return true;
        }
        while parent > 1 {
            let Some(stat) = ProcStat::read(&proc_path(parent)) else {
                break;
            };
            if stat.start < self.start {
                break;
            }
            if parent == self.leader {
                return true;
            }
            parent = stat.parent;
        }
        false
    }
}

#[cfg(target_os = "linux")]
fn proc_path(pid: u32) -> std::path::PathBuf {
    format!("/proc/{pid}").into()
}

#[cfg(target_os = "linux")]
fn kill_capture_holder(pid: u32, still_holds_capture: impl FnOnce() -> bool) -> io::Result<bool> {
    let pidfd = match open_pidfd(pid) {
        Ok(fd) => fd,
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => return Ok(false),
        Err(e) => return Err(e),
    };
    // Pin the PID before rechecking the fd so a recycled PID cannot receive the signal.
    if !still_holds_capture() {
        return Ok(false);
    }
    if unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            libc::SIGKILL,
            std::ptr::null::<libc::siginfo_t>(),
            0u32,
        )
    } < 0
    {
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ESRCH) {
            return Ok(false);
        }
        return Err(e);
    }
    Ok(true)
}

async fn wait_leader(pgid: u32) -> io::Result<ExitStatus> {
    #[cfg(target_os = "macos")]
    let exit_q = super::darwin::exit_queue(pgid)
        .ok()
        .and_then(|q| AsyncFd::with_interest(q, Interest::READABLE).ok());
    wait_leader_with_detail(
        pgid,
        #[cfg(target_os = "macos")]
        exit_q.as_ref(),
    )
    .await
    .map(|(status, _)| status)
}

async fn wait_leader_with_detail(
    pgid: u32,
    #[cfg(target_os = "macos")] exit_q: Option<&AsyncFd<std::os::fd::OwnedFd>>,
) -> io::Result<(ExitStatus, bool)> {
    #[cfg(target_os = "macos")]
    let mut darwin_exit_memory = false;
    #[cfg(target_os = "macos")]
    if let Some(fd) = exit_q {
        if peek_exit(pgid)?.is_none() {
            let _ready = fd.readable().await?;
        }
        darwin_exit_memory = super::darwin::read_exit_memory_detail(fd.get_ref());
    }
    #[cfg(not(target_os = "macos"))]
    let darwin_exit_memory = false;
    #[cfg(target_os = "linux")]
    let afd = open_pidfd(pgid).ok().and_then(|fd| {
        tokio::io::unix::AsyncFd::with_interest(fd, tokio::io::Interest::READABLE).ok()
    });
    loop {
        if let Some(s) = peek_exit(pgid)? {
            return Ok((s, darwin_exit_memory));
        }
        #[cfg(target_os = "linux")]
        if let Some(ref fd) = afd {
            let mut g = fd.readable().await?;
            if let Some(s) = peek_exit(pgid)? {
                return Ok((s, darwin_exit_memory));
            }
            g.clear_ready();
            continue;
        }
        tokio::time::sleep(POLL).await;
    }
}

fn signal_group(pgid: u32, sig: libc::c_int) -> io::Result<bool> {
    let pgid = libc::pid_t::try_from(pgid)
        .ok()
        .filter(|&id| id > 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid Bash process group"))?;
    if unsafe { libc::killpg(pgid, sig) } == 0 {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        // Darwin reports EPERM when only an unreaped group leader remains.
        #[cfg(target_os = "macos")]
        Some(libc::EPERM) if !group_live(pgid as u32) => Ok(false),
        Some(libc::EPERM) if sig == 0 => Ok(true),
        Some(libc::ESRCH) => Ok(false),
        _ => Err(e),
    }
}

fn peek_exit(pgid: u32) -> io::Result<Option<ExitStatus>> {
    let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
    let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
    while unsafe { libc::waitid(libc::P_PID, pgid as libc::id_t, &mut info, flags) } < 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    if info.si_signo != libc::SIGCHLD {
        return Ok(None);
    }
    let st = unsafe { info.si_status() };
    Ok(Some(ExitStatus::from_raw(match info.si_code {
        libc::CLD_EXITED => (st & 0xff) << 8,
        libc::CLD_KILLED => st & 0x7f,
        libc::CLD_DUMPED => (st & 0x7f) | 0x80,
        _ => st,
    })))
}

fn group_live(pgid: u32) -> bool {
    #[cfg(target_os = "macos")]
    {
        super::darwin::group_live(pgid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        peek_exit(pgid).ok().flatten().is_none()
    }
    #[cfg(target_os = "linux")]
    std::fs::read_dir("/proc")
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            let p = e.path();
            ProcStat::read(&p).is_some_and(|stat| {
                stat.group == pgid
                    && (stat.live
                        || std::fs::read_dir(p.join("task"))
                            .ok()
                            .into_iter()
                            .flatten()
                            .flatten()
                            .any(|t| ProcStat::read(&t.path()).is_some_and(|stat| stat.live)))
            })
        })
}

#[cfg(test)]
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn writer_scope_matches_only_its_pipe() {
        use std::os::unix::fs::MetadataExt as _;
        let fd_path = |fd: i32| std::path::PathBuf::from(format!("/proc/self/fd/{fd}"));
        let (read, write) = io::pipe().unwrap();
        let (other, _other_write) = io::pipe().unwrap();
        let file = tempfile::tempfile().unwrap();
        let scope = WriterScope {
            leader: 0,
            start: 0,
            marker: String::new(),
            pipe: std::fs::read_link(fd_path(read.as_raw_fd())).unwrap(),
        };
        let ino = std::fs::metadata(fd_path(read.as_raw_fd())).unwrap().ino();
        assert_eq!(
            scope.pipe,
            std::path::PathBuf::from(format!("pipe:[{ino}]"))
        );
        assert!(scope.holds_pipe(&fd_path(write.as_raw_fd())));
        assert!(!scope.holds_pipe(&fd_path(other.as_raw_fd())));
        assert!(!scope.holds_pipe(&fd_path(file.as_raw_fd())));
    }

    #[tokio::test]
    async fn foreground_scan_finds_a_group_member_without_an_environment_marker() {
        let child = Command::new("sh")
            .args(["-c", "sleep 30 &"])
            .env_clear()
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = child.id().unwrap();
        let group = BudgetGroup(Leader::Tokio(child), pgid, true);
        #[cfg(target_os = "linux")]
        let scope = WriterScope::new(pgid, "missing".into(), Default::default()).unwrap();
        #[cfg(target_os = "macos")]
        let scope = super::super::darwin::WriterScope::new(0, -1, None).with_leader(pgid);

        assert!(wait_leader(pgid).await.unwrap().success());
        let found = scope.has_live_descendants();
        group.stop().await.unwrap();
        assert!(found, "the foreground group still has a live child");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn native_shell_preserves_script_stdio_and_environment() {
        let dir = tempfile::tempdir().unwrap();
        for shell in ["/bin/bash", "sh"] {
            let mut cmd = Command::new(shell);
            let script = r#"printf '%s\n' "$0" "$PYTHONUNBUFFERED"
test ! -t 0 && ! read -r unused || exit 1
test -n "$HYA_TOOL_OWNER" && test -n "$HYA_CAPTURE_SCOPE" || exit 2
printf 'stderr\n' >&2
printf '%s' "$BASH_EXECUTION_STRING" >script
exit 17"#;
            cmd.current_dir(dir.path())
                .env("PYTHONUNBUFFERED", "1")
                .args(["-c", script]);
            let (outcome, summary, output) = BudgetGroup::run_foreground(
                cmd,
                None,
                &CancellationToken::new(),
                tokio::time::sleep(Duration::from_secs(5)),
                (Output::Inline(Vec::new()), 1024),
            )
            .await
            .unwrap();
            assert!(matches!(outcome, GroupOutcome::Finished(s) if s.code() == Some(17)));
            assert!(!summary.leftover);
            assert!(
                matches!(output, Output::Inline(bytes) if bytes == format!("{shell}\n1\nstderr\n").as_bytes())
            );
            if shell == "/bin/bash" {
                assert_eq!(
                    std::fs::read_to_string(dir.path().join("script")).unwrap(),
                    script
                );
            }
        }
    }

    #[tokio::test]
    #[ignore = "manual foreground Bash latency measurement"]
    async fn foreground_shell_latency() {
        let mut samples = Vec::new();
        for _ in 0..50 {
            let mut cmd = Command::new("bash");
            cmd.args(["-c", "true"]);
            let now = Instant::now();
            let (outcome, summary, _) = BudgetGroup::run_foreground(
                cmd,
                None,
                &CancellationToken::new(),
                tokio::time::sleep(Duration::from_secs(5)),
                (Output::Inline(Vec::new()), 1024),
            )
            .await
            .unwrap();
            samples.push(now.elapsed());
            assert!(matches!(outcome, GroupOutcome::Finished(s) if s.success()));
            assert!(!summary.leftover);
        }
        samples.sort();
        eprintln!(
            "50 foreground calls: p50 {:?}, p95 {:?}",
            samples[24], samples[47]
        );
    }

    #[tokio::test]
    async fn background_job_ends_immediately_when_main_shell_exits_and_lists_residual_processes() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let mut cmd = Command::new("sh");
        cmd.current_dir(dir.path())
            .args(["-c", "sleep 30 & echo $! > child.pid; exit 7"])
            .process_group(0);
        let started = Instant::now();
        let (pgid, done, _) = BudgetGroup::spawn_background(
            cmd,
            None,
            CancellationToken::new(),
            Some(Duration::from_secs(30)),
            false,
        )
        .unwrap();
        let end = tokio::time::timeout(Duration::from_secs(5), done)
            .await
            .unwrap()
            .unwrap();
        let child_pid: u32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let cleanup = || {
            let _ = signal_group(pgid, libc::SIGKILL);
            unsafe { libc::kill(child_pid as libc::pid_t, libc::SIGKILL) };
        };
        assert_eq!(end.exit_code, Some(7));
        assert_eq!(end.reason, JobEndReason::Exited);
        assert_eq!(end.signal, None);
        assert!(!end.oom_killed);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "background job waited for residual descendant: {:?}",
            started.elapsed()
        );
        // Residual child must still be alive on normal exit and listed separately.
        assert!(
            end.residual_processes
                .iter()
                .any(|p| p.pid == child_pid && p.command.contains("sleep")),
            "expected residual sleep pid {child_pid} in {:?}",
            end.residual_processes
        );
        assert!(group_live(pgid), "normal exit must not kill residual child");
        cleanup();
    }

    #[tokio::test]
    async fn service_job_strips_owner_and_scope_markers_and_lists_pgid_residual() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let mut cmd = Command::new("sh");
        cmd.current_dir(dir.path())
            .env(tool_owner::OWNER_ENV, "1:1:1")
            .env(tool_owner::CAPTURE_SCOPE_ENV, "1-1")
            .args([
                "-c",
                "test -z \"$HYA_TOOL_OWNER\" && test -z \"$HYA_CAPTURE_SCOPE\" || exit 9; sleep 30 & echo $! > child.pid; exit 0",
            ])
            .process_group(0);
        let (pgid, done, _) = BudgetGroup::spawn_background(
            cmd,
            None,
            CancellationToken::new(),
            Some(Duration::from_secs(30)),
            true,
        )
        .unwrap();
        let end = tokio::time::timeout(Duration::from_secs(5), done)
            .await
            .unwrap()
            .unwrap();
        let child_pid: u32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(end.exit_code, Some(0));
        assert_eq!(end.reason, JobEndReason::Exited);
        assert!(
            end.residual_processes
                .iter()
                .any(|p| p.pid == child_pid && p.command.contains("sleep")),
            "expected pgid residual child {child_pid} in {:?}",
            end.residual_processes
        );
        let _ = signal_group(pgid, libc::SIGKILL);
        unsafe { libc::kill(child_pid as libc::pid_t, libc::SIGKILL) };
    }

    #[tokio::test]
    async fn background_job_lists_and_stops_setsid_residual_process() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("escaped.pid");
        let script = r#"python3 -c '
import os, sys, time
pid = os.fork()
if pid == 0:
    os.setsid()
    with open(sys.argv[1], "w") as f:
        f.write(str(os.getpid()))
    time.sleep(30)
' escaped.pid
for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
    test -s escaped.pid && break
    sleep 0.05
done
exit 3"#;
        let mut cmd = Command::new("sh");
        cmd.current_dir(dir.path())
            .args(["-c", script])
            .process_group(0);
        let stop = CancellationToken::new();
        let (pgid, done, released) = BudgetGroup::spawn_background(
            cmd,
            None,
            stop.clone(),
            Some(Duration::from_secs(30)),
            false,
        )
        .unwrap();
        let end = tokio::time::timeout(Duration::from_secs(10), done)
            .await
            .unwrap()
            .unwrap();
        let escaped_pid: u32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_ne!(escaped_pid, pgid);
        assert_eq!(end.exit_code, Some(3));
        assert_eq!(end.reason, JobEndReason::Exited);
        assert!(!end.oom_killed);
        assert!(
            end.residual_processes.iter().any(|p| p.pid == escaped_pid),
            "expected setsid residual pid {escaped_pid} in {:?}",
            end.residual_processes
        );
        // It stays under supervision until a stop kills it.
        stop.cancel();
        let left = tokio::time::timeout(Duration::from_secs(10), released).await;
        assert_eq!(left.unwrap().unwrap(), Vec::new());
    }

    #[tokio::test]
    async fn background_job_stop_kills_group_and_setsid_descendant() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("escaped.pid");
        let script = r#"python3 -c '
import os, sys, time
pid = os.fork()
if pid == 0:
    os.setsid()
    with open(sys.argv[1], "w") as f:
        f.write(str(os.getpid()))
    time.sleep(30)
' escaped.pid
sleep 30"#;
        let mut cmd = Command::new("sh");
        cmd.current_dir(dir.path())
            .args(["-c", script])
            .process_group(0);
        let stop = CancellationToken::new();
        let (pgid, done, _) = BudgetGroup::spawn_background(
            cmd,
            None,
            stop.clone(),
            Some(Duration::from_secs(30)),
            false,
        )
        .unwrap();
        let escaped_pid: u32 = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(s) = std::fs::read_to_string(&pid_file)
                    && let Ok(pid) = s.trim().parse::<u32>()
                {
                    break pid;
                }
                tokio::time::sleep(POLL).await;
            }
        })
        .await
        .unwrap();
        stop.cancel();
        let end = tokio::time::timeout(Duration::from_secs(15), done)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(end.reason, JobEndReason::Stopped);
        assert!(!end.oom_killed);
        assert!(
            end.residual_processes.is_empty(),
            "{:?}",
            end.residual_processes
        );
        assert!(!group_live(pgid));
        // Escaped setsid process must also be gone (or a zombie waiting on PID 1
        // in a container without an init reaper).
        let gone = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                #[cfg(target_os = "linux")]
                let dead = !ProcStat::read(&proc_path(escaped_pid)).is_some_and(|s| s.live);
                #[cfg(not(target_os = "linux"))]
                let dead = unsafe { libc::kill(escaped_pid as libc::pid_t, 0) } != 0;
                if dead {
                    break;
                }
                tokio::time::sleep(POLL).await;
            }
        })
        .await;
        if gone.is_err() {
            unsafe { libc::kill(escaped_pid as libc::pid_t, libc::SIGKILL) };
            panic!("setsid descendant {escaped_pid} survived explicit stop");
        }
    }

    #[tokio::test]
    async fn background_job_preserves_real_exit_status_when_stop_races_exit() {
        let child = Command::new("sh")
            .args(["-c", "sleep 30 & exit 42"])
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = child.id().unwrap();
        #[cfg(target_os = "linux")]
        let leader_start = ProcStat::read(&proc_path(pgid)).map_or(0, |s| s.start);
        #[cfg(target_os = "macos")]
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros() as u64;
        let g = BudgetGroup(Leader::Tokio(child), pgid, true);
        // Wait until the leader has exited and sits unreaped (`WNOWAIT`).
        let status = wait_leader(pgid).await.unwrap();
        assert_eq!(status.code(), Some(42));
        // Simulate stop/timeout winning the select branch after the shell already exited.
        let (end, held) = finish_background(
            g,
            pgid,
            Err(JobEndReason::TimedOut),
            OomSnapshot::default(),
            #[cfg(target_os = "linux")]
            leader_start,
            #[cfg(target_os = "macos")]
            since,
            #[cfg(target_os = "macos")]
            None,
            None,
        )
        .await;
        assert!(held.is_none());
        assert_eq!(end.exit_code, Some(42));
        assert_eq!(end.reason, JobEndReason::Exited);
        assert_eq!(end.signal, None);
        assert!(!end.oom_killed);
        assert!(
            !group_live(pgid),
            "stop/timeout race still cleans up leftover group members"
        );
    }

    #[tokio::test]
    async fn background_job_non_oom_exit_137_and_sigkill_do_not_report_oom() {
        // Explicit `exit 137` without OOM.
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exit 137"]).process_group(0);
        let (_pgid, done, _) = BudgetGroup::spawn_background(
            cmd,
            None,
            CancellationToken::new(),
            Some(Duration::from_secs(10)),
            false,
        )
        .unwrap();
        let end = tokio::time::timeout(Duration::from_secs(5), done)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(end.exit_code, Some(137));
        assert_eq!(end.signal, None);
        assert_eq!(end.reason, JobEndReason::Exited);
        assert!(!end.oom_killed);

        // External manual `kill -9` without OOM.
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exec sleep 30"]).process_group(0);
        let (pgid, done, _) = BudgetGroup::spawn_background(
            cmd,
            None,
            CancellationToken::new(),
            Some(Duration::from_secs(10)),
            false,
        )
        .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        unsafe { libc::kill(pgid as libc::pid_t, libc::SIGKILL) };
        let end = tokio::time::timeout(Duration::from_secs(5), done)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(end.exit_code, Some(137));
        assert_eq!(end.signal, Some(libc::SIGKILL));
        assert_eq!(end.reason, JobEndReason::Exited);
        assert!(!end.oom_killed);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_residual_scan_filters_zombies_and_sorts_by_pid() {
        let root = tempfile::tempdir().unwrap();
        let p = root.path();
        let me = tool_owner::tracked::Identity {
            owner: tool_owner::tracked::Owner {
                ns: 1,
                pid: 9999,
                start: 10,
            },
            uid: unsafe { libc::geteuid() },
            inherited: None,
        };
        let write_proc = |pid: u32,
                          state: char,
                          pgrp: u32,
                          start: u64,
                          cmdline: &[u8],
                          comm: &str,
                          env: &[u8]| {
            let dir = p.join(pid.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            let filler = "0 ".repeat(16);
            std::fs::write(
                dir.join("stat"),
                format!("{pid} ({comm}) {state} 1 {pgrp} {filler}{start} 0 0\n"),
            )
            .unwrap();
            std::fs::write(dir.join("cmdline"), cmdline).unwrap();
            std::fs::write(dir.join("comm"), format!("{comm}\n")).unwrap();
            std::fs::write(dir.join("environ"), env).unwrap();
        };
        // Leader itself (excluded).
        write_proc(100, 'Z', 100, 500, b"sh\0-c\0foo\0", "sh", b"");
        // Live member in same pgid with cmdline.
        write_proc(300, 'S', 100, 510, b"sleep\x0030\0", "sleep", b"");
        // Live member in same pgid with empty cmdline -> falls back to comm.
        write_proc(200, 'R', 100, 505, b"", "worker", b"");
        // Zombie member in same pgid (excluded).
        write_proc(250, 'Z', 100, 506, b"dead\0", "dead", b"");
        // Escaped setsid member with matching owner + capture scope.
        let scope_env = format!(
            "{}={}\0{}=9999-77\0",
            tool_owner::OWNER_ENV,
            me.owner.encode(),
            tool_owner::CAPTURE_SCOPE_ENV
        );
        write_proc(
            150,
            'S',
            150,
            520,
            b"python3\0worker.py\0",
            "python3",
            scope_env.as_bytes(),
        );
        // Unrelated process with different scope (excluded).
        let other_env = format!(
            "{}={}\0{}=9999-88\0",
            tool_owner::OWNER_ENV,
            me.owner.encode(),
            tool_owner::CAPTURE_SCOPE_ENV
        );
        write_proc(
            160,
            'S',
            160,
            520,
            b"sleep\x0099\0",
            "sleep",
            other_env.as_bytes(),
        );

        let found = list_residual_processes_in(p, 100, 500, Some(77), Some(me), None);
        assert_eq!(
            found,
            vec![
                ResidualProcess {
                    pid: 150,
                    command: "python3 worker.py".into(),
                },
                ResidualProcess {
                    pid: 200,
                    command: "worker".into(),
                },
                ResidualProcess {
                    pid: 300,
                    command: "sleep 30".into(),
                },
            ]
        );
    }

    #[tokio::test]
    async fn budget_group_handles_exit_and_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut cmd = Command::new("sh");
        cmd.current_dir(root).args(["-c", "echo hi > out"]);
        let jobs = TaskTracker::new();
        let out = with_shell_job_context(
            jobs.clone(),
            BudgetGroup::run(
                cmd,
                None,
                &CancellationToken::new(),
                tokio::time::sleep(Duration::from_secs(5)),
                (tempfile::tempfile().unwrap(), 1024),
            ),
        )
        .await
        .unwrap();
        assert!(matches!(out.0, GroupOutcome::Finished(s) if s.success()));
        jobs.close();
        jobs.wait().await;

        let mut cmd = Command::new("sh");
        cmd.current_dir(root)
            .args(["-c", "sleep 60 & echo $$ > pgid; wait"]);
        let cancel = CancellationToken::new();
        let timeout = Duration::from_secs(30);
        let group = BudgetGroup::run(
            cmd,
            None,
            &cancel,
            tokio::time::sleep(timeout),
            (tempfile::tempfile().unwrap(), 1024),
        );
        let started = async {
            let pid_file = root.join("pgid");
            let pgid = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(pid) = std::fs::read_to_string(&pid_file)
                        && let Ok(pgid) = pid.trim().parse()
                    {
                        break pgid;
                    }
                    tokio::time::sleep(POLL).await;
                }
            })
            .await
            .unwrap();
            tokio::time::pause();
            tokio::time::advance(timeout).await;
            tokio::time::resume();
            pgid
        };
        let (outcome, pgid) = tokio::join!(group, started);
        assert!(matches!(outcome.unwrap().0, GroupOutcome::Stopped));
        assert!(!group_live(pgid));
        // The stop path replies before awaiting the leader. Give that task a
        // chance to reap it, and require ECHILD rather than any waitid error.
        let err = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Err(err) = peek_exit(pgid) {
                    break err;
                }
                tokio::time::sleep(POLL).await;
            }
        })
        .await
        .expect("leader was not reaped");
        assert_eq!(err.raw_os_error(), Some(libc::ECHILD));
    }
}
