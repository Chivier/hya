//! Starting a detached server and reading its readiness notification.
use std::fs::OpenOptions;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail, ensure};
use hya_daemon::discovery::Discovery;

use crate::cli_args::RelayFlags;
use crate::discovery::{holder, running};
use crate::relay;
use crate::store::DatabasePaths;

/// The launching process retries discovery if the child found an existing writer.
pub(super) const EXIT_DB_IN_USE: i32 = 75;
pub(super) const POLL: Duration = Duration::from_millis(100);
const READY_FD_ENV: &str = "HYA_READY_FD";
/// The readiness pipe a spawning `hya server start` passed in
/// [`READY_FD_ENV`], taken by [`take_ready_fd`] at process start.
static READY_FD: std::sync::Mutex<Option<OwnedFd>> = std::sync::Mutex::new(None);

pub(super) fn ready_pipe() -> Option<OwnedFd> {
    crate::app::lock_unpoison(&READY_FD).take()
}

pub(crate) fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub(super) fn pid_text(pid: Option<u32>) -> String {
    pid.map_or_else(|| "unknown".into(), |p| p.to_string())
}

#[derive(Clone, Debug)]
pub(crate) struct DaemonSpec {
    pub(crate) db: String,
    pub(crate) flags: crate::app::RunFlags,
    pub(crate) allow_hosts: Vec<String>,
    pub(crate) exe: PathBuf,
}

impl DaemonSpec {
    fn paths(&self) -> Result<DatabasePaths> {
        crate::store::database_paths(&self.db)?.with_context(|| {
            format!(
                "the backend daemon needs a database file; {:?} is in memory (pass --db <path>)",
                self.db
            )
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Ready {
    pub(crate) discovery: Discovery,
    pub(crate) started: bool,
}

pub(crate) async fn start(spec: &DaemonSpec, wait: Duration) -> Result<Ready> {
    start_with_relay(spec, &RelayFlags::default(), wait).await
}

pub(crate) async fn start_with_relay(
    spec: &DaemonSpec,
    rf: &RelayFlags,
    wait: Duration,
) -> Result<Ready> {
    let paths = spec.paths()?;
    if let Some(d) = paths.lock.parent() {
        std::fs::create_dir_all(d)?;
    }
    let (dl, launch) = (
        tokio::time::Instant::now() + wait,
        tokio::time::Instant::now(),
    );
    let (mut child, mut poll) = (None::<Child>, Duration::from_millis(1));
    loop {
        if let Some(discovery) = running(&spec.db).await {
            let started = child.as_ref().is_some_and(|c| c.id() == discovery.pid);
            if let Some(c) = child.take() {
                reap(c);
            }
            return Ok(Ready { discovery, started });
        }
        if let Some(mut ours) = child.take() {
            match ours.try_wait()? {
                None => child = Some(ours),
                Some(st) if st.code() == Some(EXIT_DB_IN_USE) => {}
                Some(st) => bail!(
                    "hya server (daemon) exited with {st} before it was ready; see {}{}",
                    paths.log.display(),
                    log_tail(&paths.log)
                ),
            }
        }
        if child.is_none() && holder(&spec.db)?.is_none() {
            let (ours, read) = spawn(spec, rf, &paths.log, None)?;
            if let Ok(Ok(Some(discovery))) = tokio::time::timeout_at(dl, read).await {
                return Ok(started(ours, discovery));
            }
            child = Some(ours);
            continue;
        }
        if tokio::time::Instant::now() >= dl {
            let h = holder(&spec.db).ok().flatten();
            if let Some(ours) = child {
                terminate(ours);
            }
            let s = wait.as_secs();
            match h {
                Some(b) => bail!(
                    "database {} is held by pid {}, which serves no reachable server (waited {s} s); stop it (`hya server stop --force --db {}`) or pass another --db",
                    spec.db,
                    pid_text(b.holder_pid),
                    spec.db
                ),
                None => bail!(
                    "the hya server daemon did not answer within {s} s; see {}{}",
                    paths.log.display(),
                    log_tail(&paths.log)
                ),
            }
        }
        tokio::time::sleep(poll.min(dl.saturating_duration_since(tokio::time::Instant::now())))
            .await;
        let cap = if launch.elapsed() < Duration::from_secs(1) {
            Duration::from_millis(5)
        } else {
            POLL
        };
        poll = (poll * 2).min(cap);
    }
}

fn log_mode_needs_restricting(metadata: &std::fs::Metadata) -> bool {
    // SAFETY: geteuid only reads process attributes.
    metadata.is_file()
        && metadata.uid() == unsafe { libc::geteuid() }
        && metadata.mode() & 0o077 != 0
}

fn restrict_log_mode(file: &std::fs::File, metadata: &std::fs::Metadata) -> std::io::Result<()> {
    if log_mode_needs_restricting(metadata) {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

pub(crate) fn open_log(log: &Path) -> std::io::Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true).mode(0o600);
    let file = options.open(log)?;
    let metadata = file.metadata()?;
    restrict_log_mode(&file, &metadata)?;
    let mut rotated = log.as_os_str().to_owned();
    rotated.push(".1");
    if metadata.len() > 4 * 1024 * 1024 && std::fs::rename(log, &rotated).is_ok() {
        return options.open(log);
    }
    match std::fs::metadata(&rotated) {
        Ok(metadata) if log_mode_needs_restricting(&metadata) => {}
        Ok(_) => return Ok(file),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(file),
        Err(e) => return Err(e),
    }
    match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(rotated)
    {
        Ok(old) => restrict_log_mode(&old, &old.metadata()?)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(file)
}

fn started(child: Child, discovery: Discovery) -> Ready {
    reap(child);
    Ready {
        discovery,
        started: true,
    }
}

fn terminate(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn reap(mut child: Child) {
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

fn spawn(
    spec: &DaemonSpec,
    r: &RelayFlags,
    log: &Path,
    upgrade_from: Option<&Path>,
) -> Result<(Child, tokio::task::JoinHandle<Option<Discovery>>)> {
    let mut file = open_log(log)?;
    let _ = writeln!(
        file,
        "--- hya {} daemon start by pid {} at {} ms (db {})",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        unix_ms(),
        spec.db
    );
    let mut fds: [RawFd; 2] = [-1, -1];
    ensure!(
        unsafe { libc::pipe(fds.as_mut_ptr()) } == 0,
        "create the daemon readiness pipe"
    );
    let (rd, wr) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [rd.as_raw_fd(), wr.as_raw_fd()] {
        ensure!(
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != -1,
            "cloexec"
        );
    }
    let dir = crate::app::files::env_path("HOME")
        .filter(|h| h.is_dir())
        .unwrap_or_else(|| PathBuf::from("/"));
    let mut cmd = Command::new(&spec.exe);
    cmd.args(["server", "run", "--bind", "127.0.0.1:0", "--db", &spec.db])
        .current_dir(dir)
        .env_remove(relay::LINK_ENV)
        .env_remove(relay::TOKEN_ENV)
        // A server started from a tool command detaches: it must not die
        // with the hya process that ran that command.
        .env_remove(hya_builtins::tools::tool_owner::OWNER_ENV)
        .env_remove(hya_builtins::tools::tool_owner::CAPTURE_SCOPE_ENV);
    if let Some(p) = crate::app::config::selected_config_path() {
        cmd.arg("--config")
            .arg(std::path::absolute(&p).unwrap_or(p));
    }
    let profile = crate::app::config::cli_profile();
    let heartbeat = r.relay_heartbeat.map(|s| s.to_string());
    for (k, v) in [
        ("--profile", profile.as_deref()),
        ("--model", spec.flags.model.as_deref()),
        ("--bundles", spec.flags.runtime.bundles.as_deref()),
        ("--relay", r.relay.as_deref()),
        (
            "--relay-transport",
            r.relay.as_ref().and(r.relay_transport.as_deref()),
        ),
        ("--relay-heartbeat", heartbeat.as_deref()),
    ] {
        if let Some(v) = v {
            cmd.args([k, v]);
        }
    }
    for (on, f) in [
        (spec.flags.yolo, "--yolo"),
        (spec.flags.runtime.bare, "--bare"),
        (spec.flags.runtime.pure, "--pure"),
        (r.relay.is_some() && r.relay_ephemeral, "--relay-ephemeral"),
        (r.relay.is_some(), "--relay-quiet-link"),
    ] {
        if on {
            cmd.arg(f);
        }
    }
    if r.relay.is_some()
        && let Some(ca) = &r.relay_ca
    {
        cmd.arg("--relay-ca").arg(ca);
    }
    for h in &spec.allow_hosts {
        cmd.args(["--allow-host", h]);
    }
    if let Some(ctl) = upgrade_from {
        cmd.arg("--upgrade-from").arg(ctl);
    }
    let wraw = wr.as_raw_fd();
    cmd.env(READY_FD_ENV, wraw.to_string())
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(file);
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 || libc::fcntl(wraw, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let ch = cmd
        .spawn()
        .with_context(|| format!("start {} serve", spec.exe.display()))?;
    drop(wr);
    let read = tokio::task::spawn_blocking(move || {
        let mut line = String::new();
        let _ = BufReader::new(std::fs::File::from(rd).take(65536)).read_line(&mut line);
        serde_json::from_slice::<Discovery>(line.as_bytes()).ok()
    });
    Ok((ch, read))
}

/// Take the readiness pipe named by [`READY_FD_ENV`] and remove the
/// variable, so the processes this one starts inherit neither. The pipe is
/// marked close-on-exec and kept for the server's readiness write.
///
/// The variable is honored only when it names the write end of a pipe: a
/// copy inherited by an unrelated process names a descriptor that is not
/// this process's readiness pipe, and taking it would close a file the
/// process opens later (such as its database WAL).
///
/// Call it before the process starts any thread.
pub(crate) fn take_ready_fd() {
    let Some(v) = std::env::var_os(READY_FD_ENV) else {
        return;
    };
    // SAFETY: `cli_main` calls this first, while the process has one thread.
    unsafe { std::env::remove_var(READY_FD_ENV) };
    let Some(fd) = v
        .to_str()
        .and_then(|s| s.trim().parse::<RawFd>().ok())
        .filter(|&fd| fd > libc::STDERR_FILENO)
    else {
        return;
    };
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fstat` only writes the buffer; an invalid `fd` fails with EBADF.
    if unsafe { libc::fstat(fd, st.as_mut_ptr()) } != 0 {
        return;
    }
    // SAFETY: `fstat` succeeded, so it initialized `st`.
    let mode = unsafe { st.assume_init() }.st_mode;
    // SAFETY: `fd` is open (`fstat` succeeded); F_GETFL only reads its flags.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if mode & libc::S_IFMT != libc::S_IFIFO
        || flags == -1
        || flags & libc::O_ACCMODE != libc::O_WRONLY
    {
        return;
    }
    // SAFETY: `fd` is the open write end of the pipe the spawning daemon
    // handed over; nothing else in this process owns it.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: `fd` is open; F_SETFD only changes its descriptor flags.
    unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    *crate::app::lock_unpoison(&READY_FD) = Some(fd);
}

fn log_tail(log: &Path) -> String {
    let Ok(t) = std::fs::read_to_string(log) else {
        return String::new();
    };
    let mut ls: Vec<&str> = t.lines().rev().take(12).collect();
    if ls.is_empty() {
        return String::new();
    }
    ls.reverse();
    format!(
        "\n--- {} (last lines) ---\n{}",
        log.display(),
        ls.join("\n")
    )
}

/// Spawn a successor server process using Tier 2 online FD & SQLite writer handoff.
///
/// Falls back to a normal start if no server is currently running, or returns `Ok(None)`
/// if the running server is a legacy daemon without `<db>.server.ctl.sock`.
pub(crate) async fn upgrade_with_relay(
    spec: &DaemonSpec,
    rf: &RelayFlags,
    wait: Duration,
) -> Result<Option<Ready>> {
    let paths = spec.paths()?;
    if !paths.control_socket.exists() {
        return Ok(None);
    }
    if let Some(d) = paths.lock.parent() {
        std::fs::create_dir_all(d)?;
    }
    let dl = tokio::time::Instant::now() + wait;
    let (mut child, read) = spawn(spec, rf, &paths.log, Some(&paths.control_socket))?;
    match tokio::time::timeout_at(dl, read).await {
        Ok(Ok(Some(discovery))) => Ok(Some(started(child, discovery))),
        Ok(Ok(None)) => {
            let status = child.wait().ok();
            bail!(
                "upgraded hya server exited before completing handoff ({status:?}); see {}{}",
                paths.log.display(),
                log_tail(&paths.log)
            );
        }
        Ok(Err(err)) => {
            terminate(child);
            bail!("read upgraded server readiness pipe: {err}");
        }
        Err(_) => {
            terminate(child);
            bail!(
                "upgraded hya server did not complete handoff within {} s; see {}{}",
                wait.as_secs(),
                paths.log.display(),
                log_tail(&paths.log)
            );
        }
    }
}
