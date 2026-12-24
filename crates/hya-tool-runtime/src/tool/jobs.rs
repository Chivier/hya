//! Session-scoped registry of background `bash` jobs.
//!
//! The registry owns the live process handles; the durable view is the
//! `JobStarted` / `JobFinished` / `JobNotified` events folded into
//! `SessionProjection::jobs`. The [`JobSink`] the engine attaches (passed on
//! `ToolCtx::jobs`) records those events and wakes an idle root session when
//! a job finishes or prints a line matching its `notify` pattern.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use hya_domain::domain::{Event, JobEndReason, ResidualProcess, SessionId, ToolCallId, now_millis};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

/// Running jobs one session may hold at once.
pub const MAX_RUNNING_PER_SESSION: usize = 16;
const NOTICE_TAIL_LINES: usize = 20;
const NOTICE_TAIL_BYTES: u64 = 2_000;
const WAKE_RETRY: Duration = Duration::from_secs(1);
/// Matching lines one job holds until they are delivered; later ones are counted.
const MAX_PENDING_MATCHES: usize = 50;
const MAX_MATCH_LINE_CHARS: usize = 500;
/// A partial line longer than this is matched as a line of its own.
const MAX_LINE_BYTES: usize = 8_192;
const WATCH_POLL: Duration = Duration::from_millis(250);
const WATCH_CHUNK: u64 = 1 << 20;
const STOP_WAIT: Duration = Duration::from_secs(5);

/// Outcome of [`JobSink::wake`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WakeOutcome {
    /// A turn ran with the notice as its prompt.
    Ran,
    /// The session had an active turn; try again later.
    Busy,
    /// The turn could not start for another reason.
    Failed,
}

/// Host side of the job registry: durable events and idle wakes.
pub trait JobSink: Send + Sync {
    /// Append `event` to `session` and publish it.
    fn record(&self, session: SessionId, event: Event) -> BoxFuture<'static, ()>;
    /// Whether `session` has an active turn.
    fn busy(&self, session: SessionId) -> BoxFuture<'static, bool>;
    /// Run a turn on idle `session` with `prompt` as its user message.
    fn wake(&self, session: SessionId, prompt: String) -> BoxFuture<'static, WakeOutcome>;
    /// Whether finished jobs wake idle root sessions. Headless runs deliver
    /// notices themselves and turn this off.
    fn auto_wake(&self) -> bool {
        true
    }
    /// Turn idle wakes on or off where the sink supports it.
    fn set_auto_wake(&self, _on: bool) {}
}

/// Session-local controls for detached calls. Waiting does not consume notices.
pub trait ExecutionControl: Send + Sync {
    fn list_detached(&self, session: SessionId) -> Vec<ExecutionView>;
    fn request_stop(&self, session: SessionId, id: &str) -> bool;
    fn wait_detached<'a>(&'a self, session: SessionId, id: &'a str) -> BoxFuture<'a, ()>;
}

pub struct ExecutionView {
    pub id: String,
    pub tool: String,
    pub status: String,
}

/// A point-in-time view of one job.
#[derive(Clone, Debug)]
pub struct JobInfo {
    pub id: String,
    pub command: String,
    pub cwd: String,
    pub pgid: u32,
    pub output_path: PathBuf,
    pub elapsed: Duration,
    pub exit_code: Option<i32>,
    pub reason: Option<JobEndReason>,
    pub signal: Option<i32>,
    pub oom_killed: bool,
    pub residual_processes: Vec<ResidualProcess>,
    pub tty: bool,
    pub service: bool,
    pub notify: Option<String>,
}

impl JobInfo {
    #[must_use]
    pub fn running(&self) -> bool {
        self.reason.is_none()
    }
    #[must_use]
    pub fn status(&self) -> String {
        match (self.reason, self.exit_code, self.oom_killed) {
            (None, _, _) => "running".into(),
            (Some(JobEndReason::Exited), Some(c), true) => {
                format!("exited {c} (likely out of memory)")
            }
            (Some(JobEndReason::Exited), None, true) => "killed: likely out of memory".into(),
            (Some(JobEndReason::Exited), Some(c), false) => format!("exited {c}"),
            (Some(r), _, true) => format!("{} (likely out of memory)", r.as_str()),
            (Some(r), _, false) => r.as_str().into(),
        }
    }
}

struct Job {
    command: String,
    cwd: String,
    pgid: u32,
    output_path: PathBuf,
    started: Instant,
    ended: Option<Instant>,
    stop: CancellationToken,
    stop_reason: Option<JobEndReason>,
    end: Option<JobEnd>,
    /// Supervision is over: no process of the job is left to stop or watch.
    /// The shell's end sets only `end`; processes it left behind stay held.
    released: bool,
    /// Output bytes that the completion notice showed.
    noticed: std::ops::Range<u64>,
    // The process can exit before the sink finishes appending JobFinished.
    finish_recorded: bool,
    notified: bool,
    input: Option<Arc<std::fs::File>>,
    tty: bool,
    service: bool,
    notify: Option<String>,
    matches: Vec<String>,
    dropped_matches: usize,
}

impl Job {
    fn info(&self, id: &str) -> JobInfo {
        JobInfo {
            id: id.to_owned(),
            command: self.command.clone(),
            cwd: self.cwd.clone(),
            pgid: self.pgid,
            output_path: self.output_path.clone(),
            elapsed: self.ended.unwrap_or_else(Instant::now) - self.started,
            exit_code: self.end.as_ref().and_then(|e| e.exit_code),
            reason: self.end.as_ref().map(|e| e.reason),
            signal: self.end.as_ref().and_then(|e| e.signal),
            oom_killed: self.end.as_ref().is_some_and(|e| e.oom_killed),
            residual_processes: self
                .end
                .as_ref()
                .map(|e| e.residual_processes.clone())
                .unwrap_or_default(),
            tty: self.tty,
            service: self.service,
            notify: self.notify.clone(),
        }
    }
    fn pending(&self) -> bool {
        (self.end.is_some() && !self.notified) || !self.matches.is_empty()
    }
    /// Whether waiting can still bring news: the shell's end or, for a
    /// job held after it, a line matching `notify`.
    fn awaited(&self) -> bool {
        self.end.is_none() || (!self.released && self.notify.is_some())
    }
    /// Drop undelivered notices: a job stopped on request (by the model, an
    /// archive, a subagent's turn end, or shutdown) needs none.
    fn silence(&mut self) {
        self.notified = true;
        self.matches.clear();
        self.dropped_matches = 0;
    }
}

/// Notices taken from the registry for delivery.
struct Delivery {
    info: JobInfo,
    finished: bool,
    /// The output that a completion notice shows. The watcher skips matches in
    /// it, so a process that keeps writing must not change it before delivery.
    tail: Option<String>,
    lines: Vec<String>,
    dropped: usize,
}

impl Delivery {
    fn text(&self) -> String {
        let mut out = if self.finished {
            finished_notice(&self.info, self.tail.as_deref())
        } else {
            format!(
                "[BACKGROUND JOB {} OUTPUT MATCHED · {} · after {} · `{}`]\nFull output: {}",
                self.info.id,
                self.info.status(),
                fmt_elapsed(self.info.elapsed),
                one_line(&self.info.command),
                self.info.output_path.display()
            )
        };
        if !self.lines.is_empty() {
            let _ = write!(
                out,
                "\nLines matching `{}`:\n{}",
                self.info.notify.as_deref().unwrap_or_default(),
                self.lines.join("\n")
            );
            if self.dropped > 0 {
                let _ = write!(out, "\n({} more matching lines not shown)", self.dropped);
            }
        }
        out
    }
}

#[derive(Default)]
struct SessionJobs {
    root: bool,
    waking: bool,
    sink: Option<Arc<dyn JobSink>>,
    jobs: BTreeMap<String, Job>,
}

/// One registry per engine, shared with its tool contexts and turn guards.
/// Only the process supervisor and output watcher retain it after a turn.
pub struct JobHub {
    executions: std::sync::OnceLock<Arc<dyn ExecutionControl>>,
    sessions: Mutex<HashMap<SessionId, SessionJobs>>,
    changed: watch::Sender<u64>,
}

/// How a job ended: the shell's exit code (`128 + signal` for a signal), if
/// known, the end reason, raw signal if terminated by signal, whether the OS
/// likely killed it for memory exhaustion (OOM), and any live residual
/// processes still running after the main shell exited.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobEnd {
    pub exit_code: Option<i32>,
    pub reason: JobEndReason,
    pub signal: Option<i32>,
    pub oom_killed: bool,
    pub residual_processes: Vec<ResidualProcess>,
}

impl JobEnd {
    /// Construct a `JobEnd` with default metadata (no signal, no OOM, no residual processes).
    #[must_use]
    pub fn simple(exit_code: Option<i32>, reason: JobEndReason) -> Self {
        Self {
            exit_code,
            reason,
            signal: None,
            oom_killed: false,
            residual_processes: Vec::new(),
        }
    }
}

/// Parameters of a newly spawned job.
pub struct NewJob {
    pub session: SessionId,
    pub root: bool,
    pub service: bool,
    pub id: String,
    pub call: Option<ToolCallId>,
    pub command: String,
    pub cwd: String,
    pub pgid: u32,
    pub output_path: PathBuf,
    pub stop: CancellationToken,
    /// Resolves when the shell exits or the job is killed.
    pub done: oneshot::Receiver<JobEnd>,
    /// Resolves (or closes) once supervision ends, with any processes that
    /// survived it. Until then `stop` still kills what the shell left behind.
    pub released: oneshot::Receiver<Vec<ResidualProcess>>,
    /// Host sink for this session's events and wakes, if any.
    pub sink: Option<Arc<dyn JobSink>>,
    /// Writer to the job's terminal, for a job started with `tty: true`.
    pub input: Option<std::fs::File>,
    /// Pattern whose matching output lines are delivered as notices.
    pub notify: Option<regex::Regex>,
}

impl Default for JobHub {
    fn default() -> Self {
        Self {
            executions: Default::default(),
            sessions: Mutex::default(),
            changed: watch::channel(0).0,
        }
    }
}

impl JobHub {
    pub fn bind_executions(&self, controls: Arc<dyn ExecutionControl>) {
        let _ = self.executions.set(controls);
    }

    pub fn executions(&self) -> Option<&dyn ExecutionControl> {
        self.executions.get().map(AsRef::as_ref)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, SessionJobs>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn sink(&self, session: SessionId) -> Option<Arc<dyn JobSink>> {
        self.lock().get(&session).and_then(|s| s.sink.clone())
    }

    /// Running finite (non-service) job IDs of `session`, sorted by ID.
    #[must_use]
    pub fn running_finite_ids(&self, session: SessionId) -> Vec<String> {
        self.lock()
            .get(&session)
            .map(|s| {
                s.jobs
                    .iter()
                    .filter(|(_, j)| j.end.is_none() && !j.service)
                    .map(|(id, _)| id.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Reserve a fresh job id for `session`, or explain why no job may start.
    pub fn reserve_id(&self, session: SessionId) -> Result<String, String> {
        let map = self.lock();
        let running = map
            .get(&session)
            .map_or(0, |s| s.jobs.values().filter(|j| !j.released).count());
        if running >= MAX_RUNNING_PER_SESSION {
            return Err(format!(
                "this session already has {running} running background jobs (the limit is {MAX_RUNNING_PER_SESSION}); stop one with `job` before starting another"
            ));
        }
        // Different engines can share an output directory. Allocate file names
        // from one process sequence, without sharing handles or session state.
        static NEXT: std::sync::LazyLock<AtomicU64> = std::sync::LazyLock::new(|| {
            AtomicU64::new(now_millis() as u64 ^ (u64::from(std::process::id()) << 7))
        });
        loop {
            let mix = NEXT.fetch_add(0x9E37_79B9, Ordering::Relaxed) & 0xff_ffff;
            let id = format!("j{mix:06x}");
            if !map.values().any(|s| s.jobs.contains_key(&id)) {
                return Ok(id);
            }
        }
    }

    /// Register a spawned job, record `JobStarted`, and supervise its end.
    pub async fn register(self: &Arc<Self>, job: NewJob) -> JobInfo {
        let NewJob {
            session,
            root,
            service,
            id,
            call,
            command,
            cwd,
            pgid,
            output_path,
            stop,
            done,
            released,
            sink,
            input,
            notify,
        } = job;
        let (tty, pattern) = (
            input.is_some(),
            notify.as_ref().map(|r| r.as_str().to_owned()),
        );
        let info = {
            let mut map = self.lock();
            let s = map.entry(session).or_default();
            s.root |= root;
            if sink.is_some() {
                s.sink = sink;
            }
            let j = Job {
                command: command.clone(),
                cwd: cwd.clone(),
                pgid,
                output_path: output_path.clone(),
                started: Instant::now(),
                ended: None,
                stop,
                stop_reason: None,
                end: None,
                released: false,
                noticed: 0..0,
                finish_recorded: false,
                notified: false,
                input: input.map(Arc::new),
                tty,
                service,
                notify: pattern.clone(),
                matches: Vec::new(),
                dropped_matches: 0,
            };
            let info = j.info(&id);
            s.jobs.insert(id.clone(), j);
            info
        };
        if let Some(sink) = self.sink(session) {
            sink.record(
                session,
                Event::JobStarted {
                    session,
                    id: id.clone(),
                    command,
                    cwd,
                    pgid,
                    output_path: output_path.display().to_string(),
                    call,
                    tty,
                    service,
                    notify: pattern,
                },
            )
            .await;
        }
        if let Some(re) = notify {
            tokio::spawn(
                self.clone()
                    .watch_output(session, id.clone(), output_path, re),
            );
        }
        let hub = self.clone();
        tokio::spawn(async move {
            let end = done
                .await
                .unwrap_or_else(|_| JobEnd::simple(None, JobEndReason::Lost));
            // `finish` sets the end before it first yields. A release must not
            // wait for its event writes.
            tokio::join!(hub.clone().finish(session, &id, end), async {
                hub.release(session, &id, released.await.ok());
            });
        });
        self.changed.send_modify(|g| *g += 1);
        info
    }

    async fn finish(self: Arc<Self>, session: SessionId, id: &str, mut end: JobEnd) {
        end.residual_processes.sort_by_key(|p| p.pid);
        let (end, wake) = {
            let mut map = self.lock();
            let Some(s) = map.get_mut(&session) else {
                return;
            };
            let Some(j) = s.jobs.get_mut(id) else { return };
            end.reason = match (end.reason, j.stop_reason) {
                (JobEndReason::Stopped, Some(r)) => r,
                (r, _) => r,
            };
            j.end = Some(end.clone());
            j.ended = Some(Instant::now());
            j.input = None;
            if j.stop_reason.is_some() {
                j.silence();
            }
            (end, Self::claim_wake(s))
        };
        if let Some(sink) = self.sink(session) {
            sink.record(
                session,
                Event::JobFinished {
                    session,
                    id: id.to_owned(),
                    exit_code: end.exit_code,
                    reason: end.reason,
                    signal: end.signal,
                    oom_killed: end.oom_killed,
                    residual_processes: end.residual_processes,
                },
            )
            .await;
        }
        if let Some(j) = self
            .lock()
            .get_mut(&session)
            .and_then(|s| s.jobs.get_mut(id))
        {
            j.finish_recorded = true;
        }
        self.changed.send_modify(|g| *g += 1);
        if wake {
            tokio::spawn(self.clone().wake_loop(session));
        }
    }

    /// Supervision of job `id` ended. Its completion was announced when the
    /// shell exited, so this records and announces nothing.
    fn release(&self, session: SessionId, id: &str, survivors: Option<Vec<ResidualProcess>>) {
        if let Some(j) = self
            .lock()
            .get_mut(&session)
            .and_then(|s| s.jobs.get_mut(id))
        {
            j.released = true;
            if let (Some(end), Some(left)) = (&mut j.end, survivors) {
                end.residual_processes = left;
            }
        }
        self.changed.send_modify(|g| *g += 1);
    }

    /// Whether a wake loop should start for `s`; marks it started.
    fn claim_wake(s: &mut SessionJobs) -> bool {
        let wake = s.root
            && !s.waking
            && s.jobs.values().any(Job::pending)
            && s.sink.as_ref().is_some_and(|k| k.auto_wake());
        s.waking |= wake;
        wake
    }

    /// Scan the output of job `id` for lines matching `re` until no
    /// process of the job is left to write it.
    async fn watch_output(
        self: Arc<Self>,
        session: SessionId,
        id: String,
        path: PathBuf,
        re: regex::Regex,
    ) {
        let (mut off, mut partial) = (0u64, Vec::<u8>::new());
        loop {
            let ended = {
                let map = self.lock();
                match map.get(&session).and_then(|s| s.jobs.get(&id)) {
                    Some(j) => j.released,
                    None => return,
                }
            };
            let p = path.clone();
            let chunk = tokio::task::spawn_blocking(move || read_from(&p, off, WATCH_CHUNK))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
            off += chunk.len() as u64;
            let full = chunk.len() as u64 == WATCH_CHUNK;
            partial.extend_from_slice(&chunk);
            let mut at = off - partial.len() as u64;
            let cut = partial
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(0, |i| i + 1);
            let mut rest = partial.split_off(cut);
            if rest.len() > MAX_LINE_BYTES || (ended && !full && !rest.is_empty()) {
                partial.append(&mut rest);
            }
            // Each hit with the offset where its line ends.
            let hits: Vec<(u64, String)> = partial
                .split_inclusive(|&b| b == b'\n')
                .map(|l| {
                    at += l.len() as u64;
                    let l = String::from_utf8_lossy(l);
                    (at, l.trim_end_matches(['\n', '\r']).replace('\r', ""))
                })
                .filter(|(_, l)| re.is_match(l))
                .map(|(at, l)| (at, l.chars().take(MAX_MATCH_LINE_CHARS).collect()))
                .collect();
            partial = rest;
            if !hits.is_empty() {
                let wake = {
                    let mut map = self.lock();
                    let Some(s) = map.get_mut(&session) else {
                        return;
                    };
                    let Some(j) = s.jobs.get_mut(&id) else { return };
                    if j.stop_reason.is_none() {
                        // The completion notice already showed the lines of its tail.
                        let shown = |at: u64| at > j.noticed.start && at <= j.noticed.end;
                        for (_, h) in hits.into_iter().filter(|(at, _)| !shown(*at)) {
                            if j.matches.len() < MAX_PENDING_MATCHES {
                                j.matches.push(h);
                            } else {
                                j.dropped_matches += 1;
                            }
                        }
                    }
                    Self::claim_wake(s)
                };
                self.changed.send_modify(|g| *g += 1);
                if wake {
                    tokio::spawn(self.clone().wake_loop(session));
                }
            }
            if ended && !full {
                return;
            }
            if !full {
                tokio::time::sleep(WATCH_POLL).await;
            }
        }
    }

    async fn wake_loop(self: Arc<Self>, session: SessionId) {
        let Some(sink) = self.sink(session) else {
            self.end_wake(session);
            return;
        };
        loop {
            if !self.has_pending(session) || !sink.auto_wake() {
                break;
            }
            if sink.busy(session).await {
                tokio::time::sleep(WAKE_RETRY).await;
                continue;
            }
            let taken = self.take(session, None);
            if taken.is_empty() {
                break;
            }
            match sink.wake(session, join(&taken)).await {
                WakeOutcome::Ran => self.record_notified(session, &taken).await,
                WakeOutcome::Busy => {
                    self.restore(session, taken);
                    tokio::time::sleep(WAKE_RETRY).await;
                }
                WakeOutcome::Failed => {
                    self.restore(session, taken);
                    break;
                }
            }
        }
        self.end_wake(session);
    }

    fn end_wake(&self, session: SessionId) {
        if let Some(s) = self.lock().get_mut(&session) {
            s.waking = false;
        }
        self.changed.send_modify(|g| *g += 1);
    }

    fn has_pending(&self, session: SessionId) -> bool {
        self.lock()
            .get(&session)
            .is_some_and(|s| s.jobs.values().any(Job::pending))
    }

    /// Take the undelivered notices of `session` (of `only` when given).
    fn take(&self, session: SessionId, only: Option<&[String]>) -> Vec<Delivery> {
        let mut map = self.lock();
        let Some(s) = map.get_mut(&session) else {
            return Vec::new();
        };
        s.jobs
            .iter_mut()
            .filter(|(id, j)| j.pending() && only.is_none_or(|w| w.contains(id)))
            .map(|(id, j)| {
                let finished = j.end.is_some() && !j.notified;
                let mut shown = None;
                if finished {
                    j.notified = true;
                    j.noticed = 0..0;
                    if let Some((at, tail)) = tail_bytes(&j.output_path) {
                        j.noticed = at..at + tail.len() as u64;
                        shown = Some(String::from_utf8_lossy(&tail).into_owned());
                    }
                }
                Delivery {
                    info: j.info(id),
                    finished,
                    tail: shown,
                    lines: std::mem::take(&mut j.matches),
                    dropped: std::mem::take(&mut j.dropped_matches),
                }
            })
            .collect()
    }

    fn restore(&self, session: SessionId, taken: Vec<Delivery>) {
        if let Some(s) = self.lock().get_mut(&session) {
            for d in taken {
                if let Some(j) = s.jobs.get_mut(&d.info.id) {
                    if d.finished {
                        j.notified = false;
                        j.noticed = 0..0;
                    }
                    let later = std::mem::replace(&mut j.matches, d.lines);
                    j.matches.extend(later);
                    j.dropped_matches += d.dropped;
                }
            }
        }
    }

    async fn record_notified(&self, session: SessionId, taken: &[Delivery]) {
        if let Some(sink) = self.sink(session) {
            for d in taken.iter().filter(|d| d.finished) {
                sink.record(
                    session,
                    Event::JobNotified {
                        session,
                        id: d.info.id.clone(),
                    },
                )
                .await;
            }
        }
    }

    /// Take the notices (finished jobs and matching output lines) not yet
    /// delivered for `session` and record them as delivered. Used to steer
    /// them into a tool result.
    pub async fn take_notices(&self, session: SessionId) -> Option<String> {
        let taken = self.take(session, None);
        if taken.is_empty() {
            return None;
        }
        self.record_notified(session, &taken).await;
        Some(join(&taken))
    }

    /// Write `text` to the terminal of running job `id` of `session`.
    pub async fn input(&self, session: SessionId, id: &str, text: String) -> Result<(), String> {
        let w = {
            let map = self.lock();
            let j = map
                .get(&session)
                .and_then(|s| s.jobs.get(id))
                .ok_or_else(|| format!("unknown job id {id}"))?;
            if j.end.is_some() {
                return Err(format!(
                    "job {id} is no longer running ({})",
                    j.info(id).status()
                ));
            }
            j.input.clone().ok_or_else(|| {
                format!("job {id} has no terminal; only jobs started with `tty: true` take input")
            })?
        };
        tokio::task::spawn_blocking(move || {
            use std::io::Write as _;
            (&*w).write_all(text.as_bytes())
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("writing to job {id} failed: {e}"))
    }

    /// The output file of job `id` of `session`.
    #[must_use]
    pub fn output_path(&self, session: SessionId, id: &str) -> Option<PathBuf> {
        self.lock()
            .get(&session)
            .and_then(|s| s.jobs.get(id))
            .map(|j| j.output_path.clone())
    }

    /// Whether job `id` of `session` is running.
    #[must_use]
    pub fn is_running(&self, session: SessionId, id: &str) -> bool {
        self.lock()
            .get(&session)
            .and_then(|s| s.jobs.get(id))
            .is_some_and(|j| j.end.is_none())
    }

    /// Jobs of `session`, oldest first.
    #[must_use]
    pub fn list(&self, session: SessionId) -> Vec<JobInfo> {
        let map = self.lock();
        let mut v: Vec<(Instant, JobInfo)> = map
            .get(&session)
            .map(|s| {
                s.jobs
                    .iter()
                    .map(|(id, j)| (j.started, j.info(id)))
                    .collect()
            })
            .unwrap_or_default();
        v.sort_by_key(|(t, _)| *t);
        v.into_iter().map(|(_, i)| i).collect()
    }

    /// Number of running jobs of `session`.
    #[must_use]
    pub fn running(&self, session: SessionId) -> usize {
        self.lock()
            .get(&session)
            .map_or(0, |s| s.jobs.values().filter(|j| j.end.is_none()).count())
    }

    /// Whether a process of any job of `session` may still write files. This
    /// includes processes that a finished job's shell left behind.
    #[must_use]
    pub fn has_live_processes(&self, session: SessionId) -> bool {
        self.lock()
            .get(&session)
            .is_some_and(|s| s.jobs.values().any(|j| !j.released))
    }

    /// Whether any finite job of `session` is still running.
    #[must_use]
    pub fn has_running_finite(&self, session: SessionId) -> bool {
        self.lock()
            .get(&session)
            .is_some_and(|s| s.jobs.values().any(|j| !j.service && j.end.is_none()))
    }

    /// Whether a finite job of `session` still runs or a wake-up turn is
    /// delivering its notices: work whose result has yet to reach the model.
    #[must_use]
    pub fn awaits_delivery(&self, session: SessionId) -> bool {
        self.lock()
            .get(&session)
            .is_some_and(|s| s.waking || s.jobs.values().any(|j| !j.service && j.end.is_none()))
    }

    /// Stop the finite jobs of `session`, with any processes their shells
    /// left behind, without a completion notice, and wait briefly for their
    /// process groups to end.
    pub async fn stop_finite(&self, session: SessionId) -> Vec<JobInfo> {
        self.stop_matching(session, JobEndReason::Stopped, |_, j| !j.service)
            .await
    }

    /// Whether `session` has running jobs or undelivered completion notices.
    #[must_use]
    pub fn outstanding(&self, session: SessionId) -> bool {
        self.running(session) > 0 || self.has_pending(session)
    }

    /// Whether `id` names a job of `session`.
    #[must_use]
    pub fn owns(&self, session: SessionId, id: &str) -> bool {
        self.lock()
            .get(&session)
            .is_some_and(|s| s.jobs.contains_key(id))
    }

    /// Stop the named jobs of `session` (all jobs for `None`) that still
    /// have processes, and wait briefly for their process groups to end.
    pub async fn stop(
        &self,
        session: SessionId,
        ids: Option<&[String]>,
        reason: JobEndReason,
    ) -> Vec<JobInfo> {
        self.stop_matching(session, reason, |id, _| ids.is_none_or(|w| w.contains(id)))
            .await
    }

    async fn stop_matching(
        &self,
        session: SessionId,
        reason: JobEndReason,
        matches: impl Fn(&String, &Job) -> bool,
    ) -> Vec<JobInfo> {
        let targets: Vec<String> = {
            let mut map = self.lock();
            let Some(s) = map.get_mut(&session) else {
                return Vec::new();
            };
            s.jobs
                .iter_mut()
                .filter(|(id, j)| !j.released && matches(id, j))
                .map(|(id, j)| {
                    j.stop_reason = Some(reason);
                    j.stop.cancel();
                    if j.end.is_some() {
                        j.silence();
                    }
                    id.clone()
                })
                .collect()
        };
        if targets.is_empty() {
            return Vec::new();
        }
        let _ = self
            .wait_until(STOP_WAIT, &CancellationToken::new(), || {
                let map = self.lock();
                map.get(&session).is_none_or(|s| {
                    targets
                        .iter()
                        .all(|id| s.jobs.get(id).is_none_or(|j| j.released))
                })
            })
            .await;
        let map = self.lock();
        let Some(s) = map.get(&session) else {
            return Vec::new();
        };
        targets
            .iter()
            .filter_map(|id| s.jobs.get(id).map(|j| j.info(id)))
            .collect()
    }

    /// Once turns are idle, stop jobs and drain both JobFinished and
    /// JobNotified writes before deleting the session's event log.
    pub async fn drain_for_delete(&self, session: SessionId) {
        self.stop(session, None, JobEndReason::Shutdown).await;
        let _ = self
            .changed
            .subscribe()
            .wait_for(|_| {
                let mut map = self.lock();
                let Some(s) = map.get_mut(&session) else {
                    return true;
                };
                if s.jobs.values().any(|j| !j.finish_recorded) {
                    return false;
                }
                if s.waking {
                    // Discard pending notices so a busy wake cannot retry
                    // forever. An in-flight JobNotified must still return.
                    s.jobs.clear();
                    return false;
                }
                map.remove(&session);
                true
            })
            .await;
    }

    /// A non-root session's turn ended: stop the finite jobs it started.
    pub async fn turn_ended(&self, session: SessionId) {
        let child = self.lock().get(&session).is_some_and(|s| !s.root);
        if child {
            self.stop_matching(session, JobEndReason::Stopped, |_, j| !j.service)
                .await;
        }
    }

    /// Stop this engine's jobs, including sessions without a notification sink.
    pub async fn shutdown(&self) {
        let sessions: Vec<_> = self.lock().keys().copied().collect();
        futures::future::join_all(
            sessions
                .into_iter()
                .map(|s| self.stop(s, None, JobEndReason::Shutdown)),
        )
        .await;
    }

    /// Wait for the named jobs of `session` (by default, finite jobs, services
    /// with a notify pattern, and jobs with pending notices) until one
    /// finishes or prints a line matching its `notify` pattern, `timeout`
    /// passes, or `cancel` fires. Returns the notices among them not yet
    /// delivered, with the finished and still-running watched jobs, and marks
    /// those notices delivered.
    pub async fn wait(
        &self,
        session: SessionId,
        ids: Option<&[String]>,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> (Vec<String>, Vec<JobInfo>, Vec<JobInfo>) {
        let watched: Vec<String> = {
            let map = self.lock();
            map.get(&session)
                .map(|s| {
                    s.jobs
                        .iter()
                        .filter(|(id, j)| match ids {
                            Some(w) => w.contains(id),
                            None => {
                                j.pending() || (j.awaited() && (!j.service || j.notify.is_some()))
                            }
                        })
                        .map(|(id, _)| id.clone())
                        .collect()
                })
                .unwrap_or_default()
        };
        let ready = || {
            let map = self.lock();
            map.get(&session).is_none_or(|s| {
                watched
                    .iter()
                    .any(|id| s.jobs.get(id).is_some_and(Job::pending))
                    || watched
                        .iter()
                        .all(|id| s.jobs.get(id).is_none_or(|j| !j.awaited()))
            })
        };
        if !watched.is_empty() {
            let _ = self.wait_until(timeout, cancel, ready).await;
        }
        let taken = self.take(session, Some(&watched));
        self.record_notified(session, &taken).await;
        let running = self.lock().get(&session).map_or_else(Vec::new, |s| {
            watched
                .iter()
                .filter_map(|id| s.jobs.get(id).filter(|j| j.awaited()).map(|j| j.info(id)))
                .collect()
        });
        (
            taken.iter().map(Delivery::text).collect(),
            taken
                .into_iter()
                .filter(|d| d.finished)
                .map(|d| d.info)
                .collect(),
            running,
        )
    }

    /// Wait for any change to the registry, up to `timeout`.
    pub async fn changed(&self, timeout: Duration) {
        let mut rx = self.changed.subscribe();
        let _ = tokio::time::timeout(timeout, rx.changed()).await;
    }

    async fn wait_until(
        &self,
        timeout: Duration,
        cancel: &CancellationToken,
        mut done: impl FnMut() -> bool,
    ) -> bool {
        let mut rx = self.changed.subscribe();
        let until = tokio::time::Instant::now() + timeout;
        loop {
            if done() {
                return true;
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => return false,
                () = tokio::time::sleep_until(until) => return done(),
                r = rx.changed() => if r.is_err() { return done() },
            }
        }
    }

    /// A turn of `session` ended. A subagent's finite jobs end with its turn.
    pub fn turn_released(self: &Arc<Self>, session: SessionId) {
        let child = self
            .lock()
            .get(&session)
            .is_some_and(|s| !s.root && s.jobs.values().any(|j| !j.released));
        if child && let Ok(rt) = tokio::runtime::Handle::try_current() {
            let hub = self.clone();
            rt.spawn(async move { hub.turn_ended(session).await });
        }
    }

    /// Stop the jobs of an archived session in the background.
    pub fn stop_archived(self: &Arc<Self>, session: SessionId) {
        let held = self
            .lock()
            .get(&session)
            .is_some_and(|s| s.jobs.values().any(|j| !j.released));
        if held && let Ok(rt) = tokio::runtime::Handle::try_current() {
            let hub = self.clone();
            rt.spawn(async move { hub.stop(session, None, JobEndReason::Shutdown).await });
        }
    }
}

/// Human-readable elapsed time such as `4s`, `2m05s`, or `1h03m`.
#[must_use]
pub fn fmt_elapsed(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
    }
}

fn one_line(cmd: &str) -> String {
    let first = cmd.lines().next().unwrap_or_default();
    let mut s: String = first.chars().take(200).collect();
    if s.len() < first.len() || cmd.lines().nth(1).is_some() {
        s.push_str(" …");
    }
    s
}

fn join(taken: &[Delivery]) -> String {
    taken
        .iter()
        .map(Delivery::text)
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Up to `max` bytes of `path` from byte `off`.
fn read_from(path: &Path, off: u64, max: u64) -> std::io::Result<Vec<u8>> {
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(off))?;
    let mut buf = Vec::new();
    f.take(max).read_to_end(&mut buf)?;
    Ok(buf)
}

/// The completion notice for a finished job, with the end of its output.
#[must_use]
fn finished_notice(i: &JobInfo, tail: Option<&str>) -> String {
    let mut out = format!(
        "[BACKGROUND JOB {} FINISHED · {} · after {} · `{}`]\nFull output: {}",
        i.id,
        i.status(),
        fmt_elapsed(i.elapsed),
        one_line(&i.command),
        i.output_path.display()
    );
    let tail = tail.map(|t| t.lines().collect::<Vec<_>>().join("\n"));
    if let Some(ref t) = tail
        && t.trim().is_empty()
    {
        out.push_str(" (no output)");
    }
    if i.oom_killed {
        out.push_str("\nCause: likely the OS out-of-memory (OOM) killer");
    }
    if let Some(t) = tail
        && !t.trim().is_empty()
    {
        let _ = write!(out, "\nLast lines:\n{}", t.trim_end());
    }
    if !i.residual_processes.is_empty() {
        out.push_str("\nResidual processes still running:");
        for p in &i.residual_processes {
            let _ = write!(out, "\n  - pid {}: {}", p.pid, one_line(&p.command));
        }
        out.push_str("\n`job` op `stop` ends them.");
        if !i.service {
            out.push_str(
                " They also end when Hya exits, and without `notify` op `wait` does not cover them: \
                 check their output, and leave out `&` when you need a command's result.",
            );
        }
    }
    out
}

/// The last lines of a job's output, bounded for notices, and their offset.
fn tail_bytes(path: &Path) -> Option<(u64, Vec<u8>)> {
    let len = std::fs::metadata(path).ok()?.len();
    let start = len.saturating_sub(NOTICE_TAIL_BYTES);
    let mut buf = read_from(path, start, NOTICE_TAIL_BYTES).ok()?;
    let lines: Vec<usize> = buf
        .split_inclusive(|&b| b == b'\n')
        .map(<[u8]>::len)
        .collect();
    let skip = lines.len().saturating_sub(NOTICE_TAIL_LINES)
        + usize::from(start > 0 && lines.len() <= NOTICE_TAIL_LINES);
    let cut: usize = lines.iter().take(skip).sum();
    buf.drain(..cut);
    Some((start + cut as u64, buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct GatedSink {
        finishing: tokio::sync::Notify,
        notifying: tokio::sync::Notify,
        finish: CancellationToken,
        notify: CancellationToken,
    }

    impl JobSink for GatedSink {
        fn record(&self, _: SessionId, event: Event) -> BoxFuture<'static, ()> {
            let gate = match event {
                Event::JobFinished { .. } => {
                    self.finishing.notify_one();
                    self.finish.clone()
                }
                Event::JobNotified { .. } => {
                    self.notifying.notify_one();
                    self.notify.clone()
                }
                _ => return Box::pin(async {}),
            };
            Box::pin(gate.cancelled_owned())
        }

        fn busy(&self, _: SessionId) -> BoxFuture<'static, bool> {
            Box::pin(async { false })
        }

        fn wake(&self, _: SessionId, _: String) -> BoxFuture<'static, WakeOutcome> {
            Box::pin(async { WakeOutcome::Ran })
        }
    }

    #[tokio::test]
    async fn independent_hubs_do_not_share_cancellation_notices_or_waiters() {
        let left = Arc::new(JobHub::default());
        let right = Arc::new(JobHub::default());
        let session = SessionId::new();
        assert_ne!(left.reserve_id(session), right.reserve_id(session));
        let register = |stop, done| NewJob {
            session,
            root: true,
            service: false,
            id: "same-id".into(),
            call: None,
            command: "test".into(),
            cwd: String::new(),
            pgid: 0,
            output_path: PathBuf::new(),
            stop,
            done,
            released: oneshot::channel().1,
            sink: None,
            input: None,
            notify: None,
        };
        let (left_done, a) = oneshot::channel();
        let (right_done, b) = oneshot::channel();
        let first = CancellationToken::new();
        let second = CancellationToken::new();
        left.register(register(first.clone(), a)).await;
        right.register(register(second.clone(), b)).await;
        let mut changed = std::pin::pin!(right.changed(Duration::from_secs(60)));
        assert!(futures::poll!(&mut changed).is_pending());
        let stop_left = async {
            first.cancelled().await;
            assert!(
                left_done
                    .send(JobEnd::simple(None, JobEndReason::Stopped))
                    .is_ok()
            );
        };
        tokio::join!(left.shutdown(), stop_left);
        assert!(futures::poll!(&mut changed).is_pending());
        assert!(!second.is_cancelled());
        assert_eq!(left.running(session), 0);
        assert_eq!(right.running(session), 1);
        assert!(
            right_done
                .send(JobEnd::simple(Some(0), JobEndReason::Exited))
                .is_ok()
        );
        changed.await;
        assert!(left.take_notices(session).await.is_none());
        assert!(right.take_notices(session).await.is_some());
        assert!(right.take_notices(session).await.is_none());
    }

    #[allow(clippy::unwrap_used)]
    #[tokio::test]
    async fn notify_matches_complete_lines_and_the_final_partial_one() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("out.log");
        std::fs::write(&log, "a\nREADY 1\r\nb\nREADY 2\npart").unwrap();
        let hub = Arc::new(JobHub::default());
        let session = SessionId::new();
        let (finish, done) = oneshot::channel();
        hub.register(NewJob {
            session,
            root: true,
            service: false,
            id: "job".into(),
            call: None,
            command: "test".into(),
            cwd: String::new(),
            pgid: 0,
            output_path: log.clone(),
            stop: CancellationToken::new(),
            done,
            released: oneshot::channel().1,
            sink: None,
            input: None,
            notify: Some(regex::Regex::new("READY").unwrap()),
        })
        .await;
        let matches = || hub.lock()[&session].jobs["job"].matches.clone();
        let wait_for = |n: usize| async move {
            tokio::time::timeout(Duration::from_secs(10), async {
                while matches().len() < n {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        };
        wait_for(2).await;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(b"ial READY 3")
            .unwrap();
        assert!(
            finish
                .send(JobEnd::simple(Some(0), JobEndReason::Exited))
                .is_ok()
        );
        wait_for(3).await;
        assert_eq!(matches(), ["READY 1", "READY 2", "partial READY 3"]);
    }

    /// A leftover process that writes while the notice is being recorded.
    struct NoisySink(PathBuf);

    impl JobSink for NoisySink {
        #[allow(clippy::unwrap_used)]
        fn record(&self, _: SessionId, event: Event) -> BoxFuture<'static, ()> {
            use std::io::Write as _;
            if matches!(event, Event::JobNotified { .. }) {
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&self.0)
                    .unwrap()
                    .write_all("noise\n".repeat(NOTICE_TAIL_LINES + 5).as_bytes())
                    .unwrap();
            }
            Box::pin(async {})
        }
        fn busy(&self, _: SessionId) -> BoxFuture<'static, bool> {
            Box::pin(async { true })
        }
        fn wake(&self, _: SessionId, _: String) -> BoxFuture<'static, WakeOutcome> {
            Box::pin(async { WakeOutcome::Busy })
        }
    }

    #[allow(clippy::unwrap_used)]
    #[tokio::test]
    async fn output_written_during_delivery_does_not_push_a_match_out_of_the_notice() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("out.log");
        std::fs::write(&log, "READY\n").unwrap();
        let hub = Arc::new(JobHub::default());
        let session = SessionId::new();
        let (finish, done) = oneshot::channel();
        let (release, released) = oneshot::channel();
        finish
            .send(JobEnd::simple(Some(0), JobEndReason::Exited))
            .unwrap();
        hub.register(NewJob {
            session,
            root: true,
            service: false,
            id: "job".into(),
            call: None,
            command: "test".into(),
            cwd: String::new(),
            pgid: 0,
            output_path: log.clone(),
            stop: CancellationToken::new(),
            done,
            released,
            sink: Some(Arc::new(NoisySink(log))),
            input: None,
            notify: Some(regex::Regex::new("READY").unwrap()),
        })
        .await;
        while hub.running(session) > 0 {
            tokio::task::yield_now().await;
        }
        assert!(hub.has_live_processes(session), "the shell left a process");
        let notice = hub.take_notices(session).await.unwrap();
        assert!(notice.contains("FINISHED"), "{notice}");
        assert!(
            notice.contains("READY\n") || notice.ends_with("READY"),
            "{notice}"
        );
        release.send(Vec::new()).unwrap();
        while hub.has_live_processes(session) {
            tokio::task::yield_now().await;
        }
    }

    #[allow(clippy::unwrap_used)]
    #[tokio::test]
    async fn held_job_keeps_matching_without_repeating_its_notice() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("out.log");
        // The notice's 20-line tail shows `READY 1` but not `READY 0`.
        let noise = "noise\n".repeat(NOTICE_TAIL_LINES);
        std::fs::write(&log, format!("READY 0\n{noise}READY 1\n")).unwrap();
        let hub = Arc::new(JobHub::default());
        let session = SessionId::new();
        let (finish, done) = oneshot::channel();
        let (release, released) = oneshot::channel();
        let left = ResidualProcess {
            pid: 7,
            command: "server".into(),
        };
        let end = JobEnd {
            residual_processes: vec![left],
            ..JobEnd::simple(Some(0), JobEndReason::Exited)
        };
        finish.send(end).unwrap();
        hub.register(NewJob {
            session,
            root: true,
            service: false,
            id: "job".into(),
            call: None,
            command: "test".into(),
            cwd: String::new(),
            pgid: 0,
            output_path: log.clone(),
            stop: CancellationToken::new(),
            done,
            released,
            sink: None,
            input: None,
            notify: Some(regex::Regex::new("READY").unwrap()),
        })
        .await;
        let ids = ["job".to_owned()];
        let cancel = CancellationToken::new();
        let wait = || hub.wait(session, Some(&ids), Duration::from_secs(10), &cancel);
        while hub.running(session) > 0 {
            tokio::task::yield_now().await;
        }
        let first = wait().await.0.join("");
        assert!(first.contains("FINISHED") && first.contains("pid 7: server"));
        assert!(first.contains("They also end when Hya exits"), "{first}");
        let early = if first.contains("READY 0") {
            first
        } else {
            wait().await.0.join("")
        };
        assert!(early.contains("`READY`:\nREADY 0"), "{early}");
        tokio::time::sleep(WATCH_POLL * 2).await;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(b"READY 2\n")
            .unwrap();
        let second = wait().await.0.join("");
        assert!(second.contains("OUTPUT MATCHED"), "{second}");
        assert!(second.ends_with("`READY`:\nREADY 2"), "{second}");

        release.send(Vec::new()).unwrap();
        assert!(wait().await.0.is_empty(), "a release announces nothing");
        assert!(hub.list(session)[0].residual_processes.is_empty());
    }

    #[tokio::test]
    async fn deletion_waits_for_both_job_writes() {
        let hub = Arc::new(JobHub::default());
        let session = SessionId::new();
        let sink = Arc::new(GatedSink::default());
        let (finish, done) = oneshot::channel();
        hub.register(NewJob {
            session,
            root: true,
            service: false,
            id: "job".into(),
            call: None,
            command: "test".into(),
            cwd: String::new(),
            pgid: 0,
            output_path: PathBuf::new(),
            stop: CancellationToken::new(),
            done,
            released: oneshot::channel().1,
            sink: Some(sink.clone()),
            input: None,
            notify: None,
        })
        .await;
        assert!(
            finish
                .send(JobEnd::simple(Some(0), JobEndReason::Exited))
                .is_ok()
        );
        sink.finishing.notified().await;
        assert_eq!(hub.running(session), 0);
        let mut drain = std::pin::pin!(hub.drain_for_delete(session));
        assert!(futures::poll!(&mut drain).is_pending());
        sink.finish.cancel();
        sink.notifying.notified().await;
        assert!(futures::poll!(&mut drain).is_pending());
        sink.notify.cancel();
        drain.await;
        assert!(!hub.lock().contains_key(&session));
    }

    #[allow(clippy::unwrap_used, clippy::expect_used)]
    #[test]
    fn finished_notice_renders_oom_and_residual_processes_separately() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("out.log");
        std::fs::write(&log, "step 1\nstep 2\n").unwrap();
        let info = JobInfo {
            id: "j000001".into(),
            command: "python heavy.py".into(),
            cwd: dir.path().display().to_string(),
            pgid: 100,
            output_path: log.clone(),
            elapsed: Duration::from_secs(12),
            exit_code: Some(137),
            reason: Some(JobEndReason::Exited),
            signal: Some(9),
            oom_killed: true,
            residual_processes: vec![
                ResidualProcess {
                    pid: 101,
                    command: "sleep 30".into(),
                },
                ResidualProcess {
                    pid: 202,
                    command: "worker --daemon\nsecond-line".into(),
                },
            ],
            tty: false,
            service: false,
            notify: None,
        };
        assert_eq!(info.status(), "exited 137 (likely out of memory)");
        let notice = finished_notice(&info, Some("step 1\nstep 2\n"));
        assert!(
            notice.contains("[BACKGROUND JOB j000001 FINISHED · exited 137 (likely out of memory) · after 12s · `python heavy.py`]"),
            "{notice}"
        );
        assert!(
            notice.contains("Cause: likely the OS out-of-memory (OOM) killer"),
            "{notice}"
        );
        let last_idx = notice
            .find("Last lines:\nstep 1\nstep 2")
            .expect("Last lines");
        let res_idx = notice
            .find("Residual processes still running:\n  - pid 101: sleep 30\n  - pid 202: worker --daemon …")
            .expect("Residual processes section");
        assert!(res_idx > last_idx, "{notice}");

        // Empty output + OOM still attaches "(no output)" to the Full output line.
        let empty = dir.path().join("empty.log");
        std::fs::write(&empty, "").unwrap();
        let mut empty_info = info;
        empty_info.output_path = empty.clone();
        empty_info.residual_processes.clear();
        let empty_notice = finished_notice(&empty_info, Some(""));
        assert!(
            empty_notice.contains(&format!(
                "Full output: {} (no output)\nCause: likely the OS out-of-memory (OOM) killer",
                empty.display()
            )),
            "{empty_notice}"
        );
        assert!(!empty_notice.contains("Last lines:"), "{empty_notice}");
        assert!(
            !empty_notice.contains("Residual processes still running:"),
            "{empty_notice}"
        );
    }

    #[derive(Default)]
    struct RecordingSink {
        events: Mutex<Vec<Event>>,
    }

    impl JobSink for RecordingSink {
        #[allow(clippy::unwrap_used)]
        fn record(&self, _: SessionId, event: Event) -> BoxFuture<'static, ()> {
            self.events.lock().unwrap().push(event);
            Box::pin(async {})
        }
        fn busy(&self, _: SessionId) -> BoxFuture<'static, bool> {
            Box::pin(async { true })
        }
        fn wake(&self, _: SessionId, _: String) -> BoxFuture<'static, WakeOutcome> {
            Box::pin(async { WakeOutcome::Ran })
        }
    }

    #[allow(clippy::unwrap_used)]
    #[tokio::test]
    async fn stop_race_preserves_real_exit_and_sorts_residual_processes() {
        let hub = Arc::new(JobHub::default());
        let session = SessionId::new();
        let sink = Arc::new(RecordingSink::default());
        let (finish, done) = oneshot::channel();
        let stop = CancellationToken::new();
        hub.register(NewJob {
            session,
            root: true,
            service: false,
            id: "jrace".into(),
            call: None,
            command: "exit 7".into(),
            cwd: String::new(),
            pgid: 42,
            output_path: PathBuf::new(),
            stop: stop.clone(),
            done,
            released: oneshot::channel().1,
            sink: Some(sink.clone()),
            input: None,
            notify: None,
        })
        .await;

        let responder = async {
            stop.cancelled().await;
            // Simulate main shell having already exited with code 7 right as stop arrived.
            finish
                .send(JobEnd {
                    exit_code: Some(7),
                    reason: JobEndReason::Exited,
                    signal: None,
                    oom_killed: false,
                    residual_processes: vec![
                        ResidualProcess {
                            pid: 300,
                            command: "late".into(),
                        },
                        ResidualProcess {
                            pid: 100,
                            command: "early".into(),
                        },
                    ],
                })
                .unwrap();
        };
        let ids = ["jrace".to_owned()];
        let (stopped, ()) = tokio::join!(
            hub.stop(session, Some(&ids), JobEndReason::Stopped),
            responder
        );
        assert_eq!(stopped.len(), 1);
        assert_eq!(stopped[0].reason, Some(JobEndReason::Exited));
        assert_eq!(stopped[0].exit_code, Some(7));
        assert_eq!(stopped[0].status(), "exited 7");
        assert_eq!(
            stopped[0].residual_processes,
            vec![
                ResidualProcess {
                    pid: 100,
                    command: "early".into(),
                },
                ResidualProcess {
                    pid: 300,
                    command: "late".into(),
                },
            ]
        );
        // Wait briefly for sink.record to finish after finish_recorded.
        hub.changed(Duration::from_millis(50)).await;
        let events = sink.events.lock().unwrap().clone();
        assert!(events.iter().any(|e| matches!(
            e,
            Event::JobFinished {
                id,
                exit_code: Some(7),
                reason: JobEndReason::Exited,
                signal: None,
                oom_killed: false,
                residual_processes,
                ..
            } if id == "jrace" && residual_processes.len() == 2 && residual_processes[0].pid == 100
        )));
    }
}
