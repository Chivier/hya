//! Ties `bash` tool processes to the hya process that started them.
//!
//! Every foreground or finite background tool process
//! carries [`OWNER_ENV`] = `<pid namespace>:<pid>:<start time>` of the hya
//! process that started it. Descendants inherit it, including ones that
//! double-forked or called `setsid` to leave the process group.
//!
//! On Linux and macOS two mechanisms use the marker, both only in the `hya` binary
//! (after [`enable`]); a library or test host only sets the marker:
//!
//! - **Watchdog.** Before the first tool process starts, hya starts
//!   `hya __reap-tools <owner>` in its own session. It waits for
//!   the owner to exit, however it exits (including `SIGKILL`, the OOM
//!   killer, or a crash), then kills every process of the same user that
//!   carries that owner's marker.
//! - **Startup sweep.** When hya opens a session store (server, `hya exec`,
//!   ...), it starts `hya __reap-tools orphans` in its own session, which
//!   kills processes of the same user whose marker names an owner that is no
//!   longer running, then exits. It catches what the watchdog could not, for
//!   example when the watchdog was killed too. A separate process outlives a
//!   short `hya exec`, and a blocked process inspection stalls no hya thread.
//!
//! `PR_SET_PDEATHSIG` is not used: it fires when the *thread* that spawned
//! the child exits, not the process, so a retiring Tokio thread would kill
//! a healthy command, and it is cleared on `fork`, so it never reaches
//! grandchildren.
//!
//! A process is signalled only if it carries a marker, belongs to the same
//! user, lives in the same PID namespace, and its owner is not running (PID
//! and start time are compared, so a reused PID does not count as the
//! owner). The kill pins the process with a pidfd (Linux) or an audit
//! token (macOS) and rechecks its start time and marker first.

pub use super::process_identity::{CAPTURE_SCOPE_ENV, ORPHANS_ARG, OWNER_ENV, WATCHDOG_ARG};

/// Let this process start a watchdog and sweep orphaned tool processes.
/// Only the `hya` binary calls this: the watchdog re-executes the current
/// executable, which must be `hya`.
pub fn enable() {
    #[cfg(target_os = "macos")]
    super::darwin::isolate_inherited_markers();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    tracked::ENABLED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Run the watchdog or the startup sweep and exit when the process was
/// started as `hya __reap-tools <owner|orphans>`; return otherwise. Call it
/// first in `main`.
pub fn maybe_run_watchdog() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new(WATCHDOG_ARG)) {
        return;
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let code = match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
        Some(ORPHANS_ARG) => tracked::sweep_orphans(),
        a => a.and_then(tracked::Owner::parse).map_or(2, tracked::watch),
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let code = 2;
    std::process::exit(code);
}

/// Start, once per process, a helper that kills tool processes left by hya
/// processes that are no longer running. Does nothing unless [`enable`] ran.
pub fn sweep_orphans_in_background() {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    tracked::sweep_in_background();
}

/// Mark `cmd` as a tool process of this hya process and make sure the
/// watchdog runs before it starts.
pub(super) fn mark(
    cmd: &mut tokio::process::Command,
    scope: Option<u64>,
) -> Option<std::sync::Arc<std::os::fd::OwnedFd>> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Some(me) = tracked::Identity::current() {
        tracked::ensure_watchdog(me);
        super::process_identity::mark_environment(cmd, me.owner, scope);
        #[cfg(target_os = "macos")]
        match super::darwin::mark(cmd, me.owner, scope) {
            Ok(fd) => return Some(fd),
            Err(error) => {
                tracing::warn!(%error, "failed to mark tool descriptor for protected executables")
            }
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = (cmd, scope);
    None
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) mod tracked {
    #[cfg(target_os = "macos")]
    use super::super::darwin;
    pub(crate) use super::super::process_identity::{Identity, Owner};
    #[cfg(target_os = "linux")]
    use super::super::process_identity::{MAX_PASSES, ProcStat, open_pidfd};
    use super::super::process_identity::{ORPHANS_ARG, OWNER_ENV, WATCHDOG_ARG};
    #[cfg(target_os = "linux")]
    pub(crate) use super::super::process_identity::{Verdict, verdict};
    #[cfg(target_os = "linux")]
    use std::os::fd::AsRawFd as _;
    #[cfg(target_os = "linux")]
    use std::os::unix::fs::MetadataExt as _;
    #[cfg(target_os = "linux")]
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    #[cfg(target_os = "linux")]
    use std::sync::mpsc;
    #[cfg(target_os = "linux")]
    use std::time::Duration;

    pub(super) static ENABLED: AtomicBool = AtomicBool::new(false);
    #[cfg(target_os = "linux")]
    const PROC: &str = "/proc";
    /// Debug builds only: comma-separated markers; the startup sweep then
    /// handles only these owners.
    #[cfg(debug_assertions)]
    const TEST_SWEEP_OWNERS: &str = "HYA_TEST_SWEEP_OWNERS";
    /// How long one `environ` read may block before the sweep skips the process.
    #[cfg(target_os = "linux")]
    const ENV_TIMEOUT: Duration = Duration::from_secs(1);
    /// Stuck `environ` readers after which a sweep stops reading environments.
    #[cfg(target_os = "linux")]
    const MAX_ABANDONED: usize = 8;
    /// `PF_EXITING` in `/proc/<pid>/stat` flags: the process is exiting.
    #[cfg(target_os = "linux")]
    pub(crate) const PF_EXITING: u32 = 0x4;

    /// Kill the processes under `proc` that [`verdict`] selects, repeating
    /// until a pass finds none. Returns how many were signalled.
    #[cfg(target_os = "linux")]
    pub(crate) fn sweep(proc: &Path, me: &Identity, select: impl Fn(&Owner) -> bool) -> usize {
        let (mut total, mut env) = (0, EnvReader::default());
        for _ in 0..MAX_PASSES {
            let killed = sweep_once(proc, me, &select, &mut env);
            if killed == 0 {
                break;
            }
            total += killed;
            std::thread::sleep(Duration::from_millis(10));
        }
        total
    }

    #[cfg(target_os = "linux")]
    fn sweep_once(
        proc: &Path,
        me: &Identity,
        select: &impl Fn(&Owner) -> bool,
        env: &mut EnvReader,
    ) -> usize {
        let Ok(dir) = std::fs::read_dir(proc) else {
            return 0;
        };
        let mut killed = 0;
        for entry in dir.flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
                continue;
            };
            let path = entry.path();
            let Ok(uid) = std::fs::metadata(&path).map(|m| m.uid()) else {
                continue;
            };
            // Skip foreign processes before reading their environment.
            if uid != me.uid || pid == me.owner.pid {
                continue;
            }
            // An exiting process can block reads of its memory (see
            // `EnvReader`), and it is going away anyway.
            let Some(stat) = ProcStat::read(&path).filter(|s| s.live && s.flags & PF_EXITING == 0)
            else {
                continue;
            };
            let Some(vars) = env.read(&path) else {
                continue;
            };
            let Verdict::Kill(owner) =
                verdict(me, pid, uid, Owner::in_environ(&vars), select, |o| {
                    o.alive(proc)
                })
            else {
                continue;
            };
            let still = || {
                ProcStat::read(&path).is_some_and(|now| now.start == stat.start)
                    && env
                        .read(&path)
                        .is_some_and(|e| Owner::in_environ(&e) == Some(owner))
                    && !owner.alive(proc)
            };
            match kill_pinned(pid, still) {
                Ok(true) => killed += 1,
                Ok(false) => {}
                Err(e) => tracing::warn!(pid, error = %e, "failed to stop orphaned tool process"),
            }
        }
        killed
    }

    /// Requests to and replies from an [`EnvReader`] thread.
    #[cfg(target_os = "linux")]
    type EnvHelper = (mpsc::Sender<PathBuf>, mpsc::Receiver<Option<Vec<u8>>>);

    /// Reads `/proc/<pid>/environ` on a helper thread with a time limit.
    ///
    /// Reading another process's environment takes its memory map lock. A
    /// process stuck while holding it (seen with one hung in `acct_collect`
    /// while exiting, or one faulting on a hung network mount) blocks the
    /// read indefinitely; this is also what makes `ps` hang. After
    /// [`ENV_TIMEOUT`] the stuck helper is abandoned (the wait is killable and
    /// ends with this process) and the next read starts a new one. A path that
    /// got stuck is not read again, so a reader kept across scans loses one
    /// helper per stuck process, not one per scan.
    #[cfg(target_os = "linux")]
    #[derive(Default)]
    pub(crate) struct EnvReader {
        helper: Option<EnvHelper>,
        stuck: Vec<PathBuf>,
    }

    #[cfg(target_os = "linux")]
    impl EnvReader {
        pub(crate) fn read(&mut self, proc_pid: &Path) -> Option<Vec<u8>> {
            self.read_file(proc_pid.join("environ"))
        }

        pub(crate) fn read_file(&mut self, path: PathBuf) -> Option<Vec<u8>> {
            if self.stuck.len() >= MAX_ABANDONED || self.stuck.contains(&path) {
                return None;
            }
            if self.helper.is_none() {
                let (req, reqs) = mpsc::channel::<PathBuf>();
                let (reply, replies) = mpsc::channel();
                std::thread::Builder::new()
                    .name("hya-tool-sweep-env".into())
                    .spawn(move || {
                        for path in reqs {
                            if reply.send(std::fs::read(path).ok()).is_err() {
                                break;
                            }
                        }
                    })
                    .ok()?;
                self.helper = Some((req, replies));
            }
            let (req, replies) = self.helper.as_ref()?;
            let got = req
                .send(path.clone())
                .ok()
                .and_then(|()| replies.recv_timeout(ENV_TIMEOUT).ok());
            match got {
                Some(data) => data,
                None => {
                    self.helper = None;
                    self.stuck.push(path);
                    None
                }
            }
        }
    }

    /// `SIGKILL` `pid` if `still` holds once a pidfd pins it, so a reused PID
    /// cannot receive the signal. Returns whether it was signalled.
    #[cfg(target_os = "linux")]
    fn kill_pinned(pid: u32, still: impl FnOnce() -> bool) -> std::io::Result<bool> {
        let fd = match open_pidfd(pid) {
            Ok(fd) => fd,
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => return Ok(false),
            Err(e) => return Err(e),
        };
        if !still() {
            return Ok(false);
        }
        // SAFETY: `fd` is an open pidfd; a null `siginfo` is allowed.
        let r = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        };
        if r < 0 {
            let e = std::io::Error::last_os_error();
            return if e.raw_os_error() == Some(libc::ESRCH) {
                Ok(false)
            } else {
                Err(e)
            };
        }
        Ok(true)
    }

    pub(super) fn sweep_in_background() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        if !ENABLED.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        ONCE.call_once(|| {
            // Keep the marker this process inherited: the helper then spares
            // the processes of this one's own owner, as this process would.
            match spawn_helper(ORPHANS_ARG, false) {
                // Reap it so it leaves no zombie behind in a long-lived server.
                Ok(mut child) => drop(
                    std::thread::Builder::new()
                        .name("hya-tool-sweep".into())
                        .spawn(move || child.wait()),
                ),
                Err(e) => {
                    tracing::warn!(error = %e, "failed to start the orphaned tool process sweep");
                }
            }
        });
    }

    /// Startup sweep body: kill tool processes whose owner is gone.
    pub(crate) fn sweep_orphans() -> i32 {
        let Some(me) = Identity::current() else {
            return 1;
        };
        // Tests on a shared machine limit the sweep to owners they started.
        #[cfg(debug_assertions)]
        let only: Option<Vec<Owner>> = std::env::var(TEST_SWEEP_OWNERS)
            .ok()
            .map(|v| v.split(',').filter_map(Owner::parse).collect());
        #[cfg(not(debug_assertions))]
        let only: Option<Vec<Owner>> = None;
        sweep_selected(&me, |o| only.as_ref().is_none_or(|l| l.contains(o)));
        0
    }

    /// Start `hya __reap-tools <arg>` in its own session, so terminal
    /// signals and a kill of hya's process group do not reach it.
    fn spawn_helper(arg: &str, drop_marker: bool) -> std::io::Result<std::process::Child> {
        #[cfg(target_os = "linux")]
        let exe = "/proc/self/exe";
        #[cfg(target_os = "macos")]
        let exe = std::env::current_exe()?;
        let mut cmd = std::process::Command::new(exe);
        cmd.arg(WATCHDOG_ARG)
            .arg(arg)
            .current_dir("/")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if drop_marker {
            cmd.env_remove(OWNER_ENV);
        }
        // SAFETY: `setsid` is async-signal-safe.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut cmd, || {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        cmd.spawn()
    }

    /// Start the watchdog unless it runs. Failure leaves the startup sweep
    /// of the next hya process as the only cleanup.
    pub(super) fn ensure_watchdog(me: Identity) {
        static WATCHDOG: Mutex<Option<std::process::Child>> = Mutex::new(None);
        if !ENABLED.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let Ok(mut slot) = WATCHDOG.lock() else {
            return;
        };
        if let Some(child) = slot.as_mut()
            && matches!(child.try_wait(), Ok(None))
        {
            return;
        }
        // Without the inherited marker: if this hya runs inside another's
        // tool process, that owner's death must not take the watchdog first.
        match spawn_helper(&me.owner.encode(), true) {
            Ok(child) => *slot = Some(child),
            Err(e) => tracing::warn!(error = %e, "failed to start the tool process watchdog"),
        }
    }

    fn sweep_selected(me: &Identity, select: impl Fn(&Owner) -> bool) {
        #[cfg(target_os = "linux")]
        sweep(Path::new(PROC), me, select);
        #[cfg(target_os = "macos")]
        darwin::sweep(me, select);
    }

    /// Watchdog body: wait until `owner` exits, then kill its tool processes.
    pub(crate) fn watch(owner: Owner) -> i32 {
        let Some(me) = Identity::current() else {
            return 1;
        };
        if me.owner.ns != owner.ns {
            return 2;
        }
        #[cfg(target_os = "linux")]
        wait_for_exit(Path::new(PROC), owner);
        #[cfg(target_os = "macos")]
        darwin::wait_for_exit(owner);
        sweep_selected(&me, |o| *o == owner);
        0
    }

    #[cfg(target_os = "linux")]
    fn wait_for_exit(proc: &Path, owner: Owner) {
        let pidfd = open_pidfd(owner.pid).ok();
        // Pinned (or not pinnable): a start time mismatch means it already exited.
        if !owner.alive(proc) {
            return;
        }
        if let Some(fd) = pidfd {
            let mut p = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            loop {
                // A pidfd turns readable when the process exits.
                let r = unsafe { libc::poll(&raw mut p, 1, -1) };
                if r > 0 {
                    return;
                }
                if r < 0
                    && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
                {
                    break;
                }
            }
        }
        // No pidfd (Linux before 5.3): poll the owner's stat.
        while owner.alive(proc) {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

#[cfg(test)]
#[cfg(target_os = "linux")]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::OWNER_ENV;
    use super::tracked::{EnvReader, Identity, Owner, Verdict, sweep, verdict};
    use std::os::unix::process::ExitStatusExt as _;
    use std::path::Path;

    const ME: Owner = Owner {
        ns: 7,
        pid: 100,
        start: 5000,
    };
    const DEAD: Owner = Owner {
        ns: 7,
        pid: 200,
        start: 6000,
    };

    fn me() -> Identity {
        Identity {
            owner: ME,
            uid: 1000,
            inherited: None,
        }
    }

    fn env(owner: Owner) -> Vec<u8> {
        format!("PATH=/bin\0{OWNER_ENV}={}\0HOME=/h\0", owner.encode()).into_bytes()
    }

    /// A fake `/proc/<pid>/stat` with `state` and start time `start`.
    fn stat(root: &Path, pid: u32, state: char, start: u64) {
        let dir = root.join(pid.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        let filler = "0 ".repeat(16);
        std::fs::write(
            dir.join("stat"),
            format!("{pid} (a b) {state} 1 {pid} {filler}{start} 0 0\n"),
        )
        .unwrap();
    }

    #[test]
    fn marker_round_trips_and_rejects_malformed() {
        assert_eq!(Owner::parse(&ME.encode()), Some(ME));
        for bad in [
            "",
            "7:100",
            "7:100:5000:1",
            "7:0:5000",
            "x:100:5000",
            "7:-1:5",
        ] {
            assert_eq!(Owner::parse(bad), None, "{bad}");
        }
        assert_eq!(Owner::in_environ(&env(DEAD)), Some(DEAD));
        assert_eq!(
            Owner::in_environ(b"PATH=/bin\0HYA_TOOL_OWNERX=7:1:1\0"),
            None
        );
        assert_eq!(Owner::in_environ(b"HYA_CAPTURE_SCOPE=1-2\0"), None);
    }

    #[test]
    fn owner_liveness_compares_start_time() {
        let root = tempfile::tempdir().unwrap();
        let p = root.path();
        assert!(!DEAD.alive(p), "missing pid is dead");
        stat(p, DEAD.pid, 'S', DEAD.start);
        assert!(DEAD.alive(p), "same pid and start time is alive");
        stat(p, DEAD.pid, 'Z', DEAD.start);
        assert!(!DEAD.alive(p), "zombie is dead");
        stat(p, DEAD.pid, 'R', DEAD.start + 1);
        assert!(!DEAD.alive(p), "reused pid is not the owner");
    }

    #[test]
    fn verdict_kills_only_marked_processes_of_dead_owners() {
        let me = me();
        let all = |_: &Owner| true;
        let dead = |_: &Owner| false;
        let live = |_: &Owner| true;
        assert_eq!(
            verdict(&me, 300, 1000, Some(DEAD), all, dead),
            Verdict::Kill(DEAD)
        );
        assert_eq!(
            verdict(&me, 300, 1000, Some(DEAD), all, live),
            Verdict::Skip("owner running")
        );
        assert_eq!(
            verdict(&me, 300, 1000, None, all, dead),
            Verdict::Skip("no marker")
        );
        assert_eq!(
            verdict(&me, 300, 0, Some(DEAD), all, dead),
            Verdict::Skip("other user")
        );
        assert_eq!(
            verdict(&me, ME.pid, 1000, Some(DEAD), all, dead),
            Verdict::Skip("self")
        );
        let other_ns = Owner { ns: 8, ..DEAD };
        assert_eq!(
            verdict(&me, 300, 1000, Some(other_ns), all, dead),
            Verdict::Skip("other PID namespace")
        );
        assert_eq!(
            verdict(&me, 300, 1000, Some(DEAD), |o| *o == ME, dead),
            Verdict::Skip("not selected")
        );
        let nested = Identity {
            inherited: Some(DEAD),
            ..me
        };
        assert_eq!(
            verdict(&nested, 300, 1000, Some(DEAD), all, dead),
            Verdict::Skip("owner of this process")
        );
    }

    #[test]
    fn verdict_uses_proc_liveness_for_pid_reuse() {
        let root = tempfile::tempdir().unwrap();
        let p = root.path();
        let me = me();
        let alive = |o: &Owner| o.alive(p);
        stat(p, DEAD.pid, 'S', DEAD.start);
        assert_eq!(
            verdict(&me, 300, 1000, Some(DEAD), |_| true, alive),
            Verdict::Skip("owner running")
        );
        // The owner's PID now belongs to a younger process.
        stat(p, DEAD.pid, 'S', DEAD.start + 10);
        assert_eq!(
            verdict(&me, 300, 1000, Some(DEAD), |_| true, alive),
            Verdict::Kill(DEAD)
        );
    }

    /// One process whose environment never reads must not blind a reader that
    /// is kept across scans to the other processes.
    #[test]
    fn a_stuck_read_does_not_hide_other_processes() {
        use std::os::unix::ffi::OsStrExt as _;
        let dir = tempfile::tempdir().unwrap();
        let (stuck, fine) = (dir.path().join("1"), dir.path().join("2"));
        for p in [&stuck, &fine] {
            std::fs::create_dir(p).unwrap();
        }
        // Opening a FIFO without a writer blocks, like a stuck `environ`.
        let fifo = std::ffi::CString::new(stuck.join("environ").as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo` is a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        std::fs::write(fine.join("environ"), b"A=1").unwrap();
        let mut reader = EnvReader::default();
        for scan in 0..12 {
            assert_eq!(reader.read(&stuck), None);
            assert_eq!(
                reader.read(&fine).as_deref(),
                Some(&b"A=1"[..]),
                "scan {scan}"
            );
        }
    }

    /// Real processes: only those marked with the selected dead owner are
    /// killed, including one that left the process group with `setsid`.
    #[test]
    fn sweep_kills_marked_orphans_and_spares_others() {
        let me = Identity::current().unwrap();
        // This test's own PID with a wrong start time: an owner whose PID was
        // reused, which no other process on the machine can carry.
        let gone = Owner {
            start: me.owner.start + 1,
            ..me.owner
        };
        let live = me.owner;
        let dir = tempfile::tempdir().unwrap();
        let spawn = |owner: Option<Owner>, script: &str| {
            let mut cmd = std::process::Command::new("sh");
            cmd.current_dir(dir.path()).args(["-c", script]);
            cmd.env_remove(OWNER_ENV);
            if let Some(o) = owner {
                cmd.env(OWNER_ENV, o.encode());
            }
            cmd.spawn().unwrap()
        };
        let mut orphan = spawn(
            Some(gone),
            "setsid sh -c 'echo $$ > escaped; exec sleep 60' & exec sleep 60",
        );
        let mut owned = spawn(Some(live), "exec sleep 60");
        let mut unmarked = spawn(None, "exec sleep 60");
        let escaped = (0..500)
            .find_map(|_| {
                std::thread::sleep(std::time::Duration::from_millis(10));
                std::fs::read_to_string(dir.path().join("escaped"))
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok())
            })
            .unwrap();
        let select = |o: &Owner| *o == gone || *o == live;
        assert_eq!(sweep(Path::new("/proc"), &me, select), 2);
        assert_eq!(orphan.wait().unwrap().signal(), Some(libc::SIGKILL));
        let gone_pid = (0..200).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(10));
            // Gone, or a zombie waiting for its new parent to reap it.
            std::fs::read_to_string(format!("/proc/{escaped}/stat")).map_or(true, |s| {
                s.rsplit_once(") ").is_some_and(|(_, f)| f.starts_with('Z'))
            })
        });
        assert!(gone_pid, "escaped grandchild survived");
        assert!(
            owned.try_wait().unwrap().is_none(),
            "live owner's tool killed"
        );
        assert!(
            unmarked.try_wait().unwrap().is_none(),
            "unmarked process killed"
        );
        owned.kill().unwrap();
        unmarked.kill().unwrap();
        let _ = (owned.wait(), unmarked.wait());
    }
}
