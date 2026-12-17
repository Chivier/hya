//! Spawn and tear down a real `hya server` process in isolated temp XDG roots.

use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, atomic::AtomicU64, atomic::Ordering, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::error::E2eError;

type Spawned = (String, Child, Arc<Mutex<Vec<String>>>, [JoinHandle<()>; 2]);

/// Build a fixture command whose debug hya processes sweep only owners
/// explicitly named by the test.
pub fn test_command(program: impl AsRef<OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.env("HYA_TEST_SWEEP_OWNERS", "");
    cmd
}

/// Process launch configuration for [`BackendProcess`].
#[derive(Clone, Debug)]
pub struct BackendSpec {
    /// Path to `hya` binary.
    pub binary: PathBuf,
    /// OpenAI-compatible base URL including `/v1`.
    pub fake_base_url: String,
    /// Global flags passed before `server run` (default: `["--yolo"]`).
    pub global_args: Vec<String>,
    /// Extra args appended to `hya server run`.
    pub serve_args: Vec<String>,
    /// Extra env vars for `hya server`.
    pub env: Vec<(String, String)>,
}

impl Default for BackendSpec {
    fn default() -> Self {
        Self {
            binary: default_backend_bin(),
            fake_base_url: String::new(),
            global_args: vec!["--yolo".into()],
            serve_args: Vec::new(),
            env: Vec::new(),
        }
    }
}

/// Isolated `hya` workspace with an optional running `hya server` process.
pub struct BackendProcess {
    /// Listening server base URL (empty for headless instances).
    pub url: String,
    /// Isolation root (removed on drop).
    pub root: PathBuf,
    /// Launch spec (binary, flags, env, args).
    pub spec: BackendSpec,
    /// Captured backend stderr lines (reset on [`Self::reopen`]).
    pub stderr: Arc<Mutex<Vec<String>>>,
    child: Option<(Child, [JoinHandle<()>; 2])>,
}

impl BackendProcess {
    /// Materialize isolated XDG roots and default config without spawning `hya server`.
    pub fn headless(spec: &BackendSpec) -> Result<Self, E2eError> {
        if !spec.binary.is_file() {
            return Err(E2eError::Msg(format!(
                "hya missing: {}",
                spec.binary.display()
            )));
        }
        let root = unique_temp_dir("hya-e2e")?;
        for d in "project home config/hya data/hya state cache".split(' ') {
            std::fs::create_dir_all(root.join(d))?;
        }
        let proj = root.join("project");
        let canon = std::fs::canonicalize(&proj).unwrap_or(proj);
        let c = serde_json::to_string(&canon.to_string_lossy())
            .map_err(|e| E2eError::Msg(e.to_string()))?;
        let u =
            serde_json::to_string(&spec.fake_base_url).map_err(|e| E2eError::Msg(e.to_string()))?;
        std::fs::write(root.join("project/README.md"), "hya-e2e project\n")?;
        std::fs::write(
            root.join("config/hya/config.toml"),
            "schema_version = 3\ndefault_model = \"fake/model\"\n\n[mcp]\n\n[plugins]\n",
        )?;
        std::fs::write(
            root.join("config/hya/permissions.toml"),
            format!(
                "schema_version = 1\ndefault_mode = \"bypass\"\n\n[projects.{c}]\ntrust = \"all\"\n"
            ),
        )?;
        std::fs::write(
            root.join("config/hya/models.toml"),
            format!(
                "schema_version = 1\n\n[providers.fake]\nkind = \"openai-compatible\"\nbase_url = {u}\napi_key = \"e2e-test-key\"\n\n[[providers.fake.models]]\nid = \"model\"\n"
            ),
        )?;
        std::fs::write(
            root.join("data/hya/auth.json"),
            "{\"fake\":{\"type\":\"api\",\"token\":\"e2e-test-key\"}}\n",
        )?;
        Ok(Self {
            url: String::new(),
            root,
            spec: spec.clone(),
            stderr: Arc::default(),
            child: None,
        })
    }

    /// Stop (if running) and start `hya server run` on the same store and project.
    pub fn reopen(&mut self) -> Result<(), E2eError> {
        self.shutdown();
        let mut cmd = self.std_command();
        cmd.args(&self.spec.global_args)
            .args(["--model", "fake/model", "--db"])
            .arg(self.root.join("sessions.db"))
            .args(["server", "run", "--bind", "127.0.0.1:0"])
            .args(&self.spec.serve_args)
            .envs(self.spec.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        let (url, proc, stderr, readers) = spawn_child(&mut cmd, Duration::from_secs(30))?;
        self.url = url;
        self.stderr = stderr;
        self.child = Some((proc, readers));
        Ok(())
    }

    /// Stop the backend gracefully and return its exit status.
    pub fn shutdown(&mut self) -> Option<ExitStatus> {
        let (mut proc, readers) = self.child.take()?;
        let status = terminate_group(&mut proc, Duration::from_secs(1));
        for r in readers {
            let _ = r.join();
        }
        status
    }

    /// OS pid of the running backend process group leader.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.child.as_ref().map_or(0, |(p, _)| p.id())
    }

    /// Build an isolated `std::process::Command` for `hya`.
    #[must_use]
    pub fn std_command(&self) -> Command {
        let mut cmd = test_command(&self.spec.binary);
        cmd.current_dir(self.root.join("project"))
            .env_remove("HYA_HOME")
            .env_remove("HYA_MODEL")
            .envs([
                ("HYA_DISABLE_LOCAL_DISCOVERY", "1"),
                ("HYA_DISABLE_MODELS_FETCH", "1"),
            ]);
        for pair in "HOME=home XDG_CONFIG_HOME=config XDG_DATA_HOME=data XDG_STATE_HOME=state XDG_CACHE_HOME=cache".split(' ') {
            if let Some((k, d)) = pair.split_once('=') { cmd.env(k, self.root.join(d)); }
        }
        cmd
    }
}

impl Drop for BackendProcess {
    fn drop(&mut self) {
        self.shutdown();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn redact_stderr(line: &str) -> &str {
    if line.starts_with("hya relay link: ") {
        "hya relay link: <redacted>"
    } else {
        line
    }
}

fn spawn_child(cmd: &mut Command, timeout: Duration) -> Result<Spawned, E2eError> {
    let mut proc = cmd
        .process_group(0)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (Some(stdout), Some(stderr)) = (proc.stdout.take(), proc.stderr.take()) else {
        terminate_group(&mut proc, Duration::ZERO);
        return Err(E2eError::Msg("missing piped output".into()));
    };
    let (ready, readiness) = mpsc::channel();
    let out_t = thread::spawn(move || forward_stdout(BufReader::new(stdout), ready));
    let lines = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&lines);
    let err_t = thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            eprintln!("[backend] {}", redact_stderr(&line));
            if let Ok(mut g) = sink.lock() {
                g.push(line);
            }
        }
    });
    let err = match readiness.recv_timeout(timeout) {
        Ok(Ok(url)) => return Ok((url, proc, lines, [out_t, err_t])),
        Ok(Err(e)) => format!("read stdout: {e}"),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            format!("timeout waiting for listen line after {timeout:?}")
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            "backend stdout closed before readiness".into()
        }
    };
    terminate_group(&mut proc, Duration::ZERO);
    for t in [out_t, err_t] {
        let _ = t.join();
    }
    let log = lines
        .lock()
        .map(|l| {
            l.iter()
                .map(|line| redact_stderr(line))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    Err(E2eError::Msg(format!("{err}; stderr={log}")))
}

fn terminate_group(child: &mut Child, grace: Duration) -> Option<ExitStatus> {
    let pid = child.id() as libc::pid_t;
    unsafe {
        libc::kill(-pid, libc::SIGTERM);
    }
    let deadline = Instant::now() + grace;
    let mut status = None;
    while status.is_none() {
        match child.try_wait() {
            Ok(Some(e)) => status = Some(e),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            _ => break,
        }
    }
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
    status.or_else(|| child.wait().ok())
}

fn forward_stdout(stdout: impl BufRead, ready: mpsc::Sender<io::Result<String>>) {
    let mut ready = Some(ready);
    for res in stdout.lines() {
        let Ok(line) = res else {
            if let (Err(e), Some(tx)) = (res, ready) {
                let _ = tx.send(Err(e));
            }
            break;
        };
        if let Some(url) = parse_listen_url(&line)
            && let Some(tx) = ready.take()
        {
            let _ = tx.send(Ok(url.to_owned()));
        }
        eprintln!("[backend-out] {line}");
    }
}

/// Create a unique temp directory under `std::env::temp_dir()`.
pub fn unique_temp_dir(label: &str) -> Result<PathBuf, E2eError> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let nanos = std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_nanos());
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("{label}-{}-{nanos}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Extract the loopback URL from a `hya server listening on ...` readiness line.
pub fn parse_listen_url(line: &str) -> Option<&str> {
    let url = line.strip_prefix("hya server listening on ")?;
    (url.strip_prefix("http://127.0.0.1:")?.parse::<u16>().ok()? != 0).then_some(url)
}

/// Resolve `hya` binary via `HYA_E2E_BACKEND_BIN`, `HYA_BIN`, `CARGO_TARGET_DIR`, or workspace `target/debug/hya`.
pub fn default_backend_bin() -> PathBuf {
    resolve_bin(
        [
            std::env::var_os("HYA_E2E_BACKEND_BIN"),
            std::env::var_os("HYA_BIN"),
        ],
        std::env::var_os("CARGO_TARGET_DIR"),
    )
}

fn resolve_bin(
    ovs: [Option<std::ffi::OsString>; 2],
    target: Option<std::ffi::OsString>,
) -> PathBuf {
    let canon = |p: PathBuf| p.canonicalize().unwrap_or(p);
    for raw in ovs.into_iter().flatten() {
        if !raw.is_empty() {
            return canon(PathBuf::from(raw));
        }
    }
    if let Some(d) = target.filter(|d| !d.is_empty()) {
        let p = PathBuf::from(d).join("debug/hya");
        if p.is_file() {
            return canon(p);
        }
    }
    canon(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/hya"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    struct FixtureDir(PathBuf);
    impl Drop for FixtureDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn wait_line(
        lines: &Arc<Mutex<Vec<String>>>,
        prefix: &str,
        timeout: Duration,
    ) -> Option<String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(l) = lines.lock().unwrap().iter().find(|l| l.starts_with(prefix)) {
                return Some(l.clone());
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn backend_bin_readiness_timeout_reopen_and_shutdown() {
        assert_eq!(
            resolve_bin([Some("/a/hya".into()), Some("/b/hya".into())], None),
            PathBuf::from("/a/hya")
        );
        assert_eq!(
            resolve_bin([None, Some("/b/hya".into())], None),
            PathBuf::from("/b/hya")
        );
        assert_eq!(
            resolve_bin([Some("".into()), Some("".into())], None),
            resolve_bin([None, None], None)
        );

        let output =
            b"probe at http://127.0.0.1:9\nhya server listening on http://127.0.0.1:12345\n";
        let (ready, readiness) = mpsc::channel();
        forward_stdout(BufReader::with_capacity(3, output.as_slice()), ready);
        assert_eq!(
            readiness.try_recv().unwrap().unwrap(),
            "http://127.0.0.1:12345"
        );
        assert_eq!(
            readiness.try_recv().unwrap_err(),
            mpsc::TryRecvError::Disconnected
        );

        let fixture = FixtureDir(unique_temp_dir("hya-e2e-unit").unwrap());
        let pid_file = fixture.0.join("pid");
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "echo $$ > \"$1\"; exec sleep 10", "fixture"])
            .arg(&pid_file);
        let started = Instant::now();
        let Err(E2eError::Msg(error)) = spawn_child(&mut cmd, Duration::from_millis(500)) else {
            panic!("silent child must fail readiness");
        };
        assert!(
            error.contains("timeout waiting for listen line")
                && started.elapsed() < Duration::from_secs(2)
        );
        let pid: libc::pid_t = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );

        let binary = fixture.0.join("hya-fixture");
        std::fs::write(&binary, "#!/bin/sh\nset -eu\nif [ -f \"$HOME/started\" ]; then p=reopen; port=12346; else : > \"$HOME/started\"; p=start; port=12345; fi\nprintf 'hya server listening on http://127.0.0.1:%s\\n' \"$port\"\nwhile [ ! -f \"$HOME/go-$p\" ]; do sleep 0.01; done\nprintf 'stderr after %s\\n' \"$p\" >&2\nexec sleep 10\n").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut fake_be = BackendProcess::headless(&BackendSpec {
            binary: binary.clone(),
            fake_base_url: "http://127.0.0.1:1".into(),
            ..Default::default()
        })
        .unwrap();
        fake_be.reopen().unwrap();
        assert_eq!(fake_be.url, "http://127.0.0.1:12345");
        let home = fake_be.root.join("home");
        std::fs::write(home.join("go-start"), "").unwrap();
        assert!(
            wait_line(
                &fake_be.stderr,
                "stderr after start",
                Duration::from_secs(5)
            )
            .is_some()
        );
        let old_pid = fake_be.pid();
        fake_be.reopen().unwrap();
        assert_ne!(fake_be.pid(), old_pid);
        assert_eq!(fake_be.url, "http://127.0.0.1:12346");
        std::fs::write(home.join("go-reopen"), "").unwrap();
        assert!(
            wait_line(
                &fake_be.stderr,
                "stderr after reopen",
                Duration::from_secs(5)
            )
            .is_some()
        );
        assert!(wait_line(&fake_be.stderr, "stderr after start", Duration::ZERO).is_none());

        let real = default_backend_bin();
        if real.is_file() {
            let mut be = BackendProcess::headless(&BackendSpec {
                binary: real,
                fake_base_url: "http://127.0.0.1:1/v1".into(),
                ..Default::default()
            })
            .expect("headless hya");
            be.reopen().expect("start hya");
            assert_eq!(be.shutdown().expect("exit status").code(), Some(0));
        }
    }

    #[test]
    fn spawn_child_redacts_relay_link_in_readiness_error() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "printf 'hya relay link: hya://relay.example.invalid/room1#secret-token-xyz\\nother diag\\n' >&2; exit 1",
        ]);
        let err = match spawn_child(&mut cmd, Duration::from_secs(2)) {
            Ok(_) => panic!("expected readiness failure"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("backend stdout closed before readiness"),
            "{err}"
        );
        assert!(!err.contains("timeout"), "{err}");
        assert!(err.contains("hya relay link: <redacted>"), "{err}");
        assert!(err.contains("other diag"), "{err}");
        assert!(!err.contains("secret-token-xyz"), "{err}");
        assert!(!err.contains("hya://relay.example.invalid"), "{err}");
    }
}
