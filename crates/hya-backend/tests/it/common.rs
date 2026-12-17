//! Shared scratch-dir, subprocess, readiness, and daemon helpers for `tests/it/`.
#![allow(dead_code)]

use std::ffi::OsStr;
use std::io::{BufRead as _, BufReader, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Build an integration fixture path. Each expansion owns its counter, so
/// different fixtures keep independent sequences even when run in parallel.
macro_rules! fixture_path {
    ($name:literal) => {{
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};

        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            $name,
            nanos = nanos,
            id = id,
            pid = std::process::id()
        ))
    }};
}
pub(crate) use fixture_path;

pub type TestResult = Result<(), Box<dyn std::error::Error>>;

#[path = "../../../../tests/fixtures/offline_catalogs.rs"]
mod offline_catalogs;

#[tokio::test]
async fn test_process_disables_remote_catalogs_by_default() {
    let _env = crate::environment::env_read_lock().await;
    assert_eq!(
        std::env::var("HYA_DISABLE_MODELS_FETCH").as_deref(),
        Ok("1")
    );
}

// Assert at the call site, including when the tool or context is a temporary.
macro_rules! tool_ok {
    ($tool:expr, $ctx:expr, $input:expr $(,)?) => {
        $tool.execute($ctx, $input).await.unwrap()
    };
}

macro_rules! tool_err {
    ($tool:expr, $ctx:expr, $input:expr $(,)?) => {
        $tool.execute($ctx, $input).await.unwrap_err()
    };
}
pub(crate) use {tool_err, tool_ok};

/// A `default`-mode permission policy with `permissions.toml`-style rules.
pub fn policy(allow: &[&str], deny: &[&str]) -> hya_backend::tool::PermissionPolicy {
    let list = |r: &[&str]| r.iter().map(|s| (*s).to_owned()).collect();
    hya_backend::tool::PermissionPolicy::compile(hya_backend::tool::PermissionRuleSpec {
        allow: list(allow),
        deny: list(deny),
        ..Default::default()
    })
    .unwrap_or_else(|e| panic!("compile test policy: {e}"))
}

/// A `bypass`-mode policy: everything not explicitly denied runs unprompted.
pub fn bypass() -> hya_backend::tool::PermissionPolicy {
    hya_backend::tool::PermissionPolicy::with_mode(hya_backend::tool::PermissionModel::Bypass)
}

/// Resolve the `hya` binary path, preferring nextest's runtime-remapped
/// `NEXTEST_BIN_EXE_hya` so archived test runs work across directories.
pub fn hya_bin() -> String {
    std::env::var("NEXTEST_BIN_EXE_hya")
        .or_else(|_| std::env::var("CARGO_BIN_EXE_hya"))
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_hya").to_owned())
}

pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(prefix: &str) -> Result<Self, Box<dyn std::error::Error>> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("{prefix}-{}-{nanos}-{serial}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir.canonicalize()?))
    }

    pub fn db(&self) -> PathBuf {
        self.0.join("state/sessions.db")
    }

    // Keep CLI clients and daemons on the same runtime root when a long
    // database path relocates the control socket.
    pub fn hya_with_runtime(&self) -> Command {
        let mut cmd = self.hya();
        for key in ["XDG_RUNTIME_DIR", "TMPDIR"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        cmd
    }

    pub fn hya(&self) -> Command {
        let mut command = Command::new(hya_bin());
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.0.join("home"))
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .env("XDG_DATA_HOME", self.0.join("data"))
            .env("XDG_STATE_HOME", self.0.join("state"))
            .env("XDG_CACHE_HOME", self.0.join("cache"))
            .env("HYA_DISABLE_LOCAL_DISCOVERY", "1")
            .env("HYA_DISABLE_MODELS_FETCH", "1")
            .env("NO_COLOR", "1")
            .current_dir(&self.0)
            .stdin(Stdio::null());
        command
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn combined_text(output: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

pub fn assert_success(label: &str, output: &Output) {
    assert!(
        output.status.success(),
        "{label} failed: {}",
        combined_text(output)
    );
}

/// Create the store database at `db` and wait until it is closed, so a `hya`
/// process given it opens an existing file. A fresh file's switch to WAL
/// fsyncs, which can outlast the 5s open bound (ADR-0036) on a busy disk:
/// serve then fails and exec runs in memory, persisting nothing.
pub fn create_db(db: &Path) -> TestResult {
    use sqlx::{ConnectOptions as _, Connection as _};
    let path = db.to_string_lossy().into_owned();
    // On its own thread, so callers inside a tokio runtime can use it too.
    std::thread::spawn(move || -> Result<(), String> {
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| err.to_string())
        };
        let store = runtime()?.block_on(hya_backend::store::SessionStore::connect(&path));
        // Dropping the runtime ends the store's tasks; their connections then
        // close concurrently. The last close checkpoints under a database lock
        // and removes the WAL, and the next open must not wait on it, so close
        // one more connection on its own until one is last.
        drop(store.map_err(|err| format!("create {path}: {err}"))?);
        runtime()?.block_on(async {
            let wal = PathBuf::from(format!("{path}-wal"));
            let deadline = Instant::now() + Duration::from_secs(60);
            while wal.exists() {
                if Instant::now() >= deadline {
                    return Err(format!("timed out waiting for {path} to close"));
                }
                let mut conn = sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(&path)
                    .busy_timeout(Duration::from_secs(60))
                    .connect()
                    .await
                    .map_err(|err| format!("reopen {path}: {err}"))?;
                // Only a connection that has read through the WAL removes it on close.
                sqlx::query("SELECT count(*) FROM sqlite_schema")
                    .fetch_one(&mut conn)
                    .await
                    .map_err(|err| format!("read {path}: {err}"))?;
                conn.close()
                    .await
                    .map_err(|err| format!("close {path}: {err}"))?;
            }
            Ok(())
        })
    })
    .join()
    .map_err(|_| "database creation panicked")??;
    Ok(())
}

/// A database command that falls back to memory (ADR-0036) still exits 0, so
/// fail at the fallback rather than at a later missing read.
pub fn assert_no_memory_fallback(label: &str, output: &Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("running in memory"),
        "{label} fell back to memory:\n{stderr}"
    );
}

pub fn wait_until(what: &str, limit: Duration, mut check: impl FnMut() -> bool) -> TestResult {
    let deadline = Instant::now() + limit;
    while !check() {
        if Instant::now() > deadline {
            return Err(format!("timed out waiting until {what}").into());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

pub fn run_bounded(
    cmd: &mut Command,
    limit: Duration,
) -> Result<Output, Box<dyn std::error::Error>> {
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let stdout = child.stdout.take().ok_or("missing stdout")?;
    let stderr = child.stderr.take().ok_or("missing stderr")?;
    let out_t = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = BufReader::new(stdout).read_to_end(&mut buf);
        buf
    });
    let err_t = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = BufReader::new(stderr).read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let out_s = String::from_utf8_lossy(&out_t.join().unwrap_or_default()).into_owned();
            let err_s = String::from_utf8_lossy(&err_t.join().unwrap_or_default()).into_owned();
            return Err(format!(
                "command did not exit within {limit:?}; stdout={out_s:?} stderr={err_s:?}"
            )
            .into());
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    Ok(Output {
        status,
        stdout: out_t.join().unwrap_or_default(),
        stderr: err_t.join().unwrap_or_default(),
    })
}

pub struct ForegroundServer {
    pub child: Child,
    pub url: String,
}

impl ForegroundServer {
    pub fn start(
        mut command: Command,
        ready_prefix: &'static str,
        discovery: Option<&Path>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(url) = line.strip_prefix(ready_prefix) {
                    let _ = tx.send(url.trim().to_string());
                }
            }
        });
        if let Some(stderr) = child.stderr.take() {
            std::thread::spawn(move || for _ in BufReader::new(stderr).lines() {});
        }
        let Ok(url) = rx.recv_timeout(Duration::from_secs(20)) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("process printed no `{ready_prefix}` line").into());
        };
        let server = Self { child, url };
        if let Some(path) = discovery {
            wait_until("discovery file created", Duration::from_secs(10), || {
                path.is_file()
            })?;
        }
        Ok(server)
    }

    pub fn terminate(&mut self) -> Result<ExitStatus, Box<dyn std::error::Error>> {
        let pid = i32::try_from(self.child.id())?;
        // SAFETY: `pid` is our unreaped child process.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            if Instant::now() > deadline {
                return Err("child did not exit after SIGTERM".into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ForegroundServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct Daemons(pub Vec<i32>);

impl Drop for Daemons {
    fn drop(&mut self) {
        for pid in &self.0 {
            // SAFETY: test cleanup of daemon processes started by this test.
            unsafe { libc::kill(*pid, libc::SIGKILL) };
        }
    }
}

/// Run tests with global side effects in their own process. The module path
/// includes nested modules imported with #[path]. A custom key keeps existing
/// HYA_TEST_SUBPROC selectors working.
macro_rules! isolate {
    ($test:ident) => {
        $crate::common::isolate!($test, None)
    };
    ($test:ident, $key:expr $(,)?) => {{
        let _ = $test;
        let name = concat!(module_path!(), "::", stringify!($test));
        if $crate::common::ran_in_child(name, $key).await {
            return;
        }
    }};
}
pub(crate) use isolate;

#[allow(clippy::expect_used)]
pub(crate) async fn ran_in_child(qualified: &str, key: Option<&str>) -> bool {
    // libtest omits the integration crate name in its --exact filters.
    let (_, exact_test_name) = qualified.split_once("::").expect("qualified test name");
    let key = key.unwrap_or(exact_test_name);
    let in_subproc = std::env::var_os("HYA_TEST_SUBPROC").as_deref() == Some(OsStr::new(key));
    let in_nextest = std::env::var_os("NEXTEST_RUN_ID").is_some();
    if in_subproc || in_nextest {
        return false;
    }
    let exe = std::env::current_exe().expect("current test binary path");
    let output = tokio::process::Command::new(exe)
        .env("HYA_TEST_SUBPROC", key)
        .args([
            "--exact",
            exact_test_name,
            "--include-ignored",
            "--test-threads=1",
            "--nocapture",
        ])
        .output()
        .await
        .expect("spawn isolated test subprocess");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("running 1 test"),
        "isolated test `{exact_test_name}` failed (status={:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status,
    );
    true
}

// Shared by the ACP and hot-reload integration tests.
pub(super) fn serve_mock_llm(
    lis: std::net::TcpListener,
    reply: impl Fn(String) -> &'static str + Clone + Send + 'static,
) {
    use std::io::Write as _;

    std::thread::spawn(move || {
        while let Ok((mut stream, _)) = lis.accept() {
            let reply = reply.clone();
            std::thread::spawn(move || {
                let Ok(cloned) = stream.try_clone() else {
                    return;
                };
                let mut reader = BufReader::new(cloned);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).is_err() {
                    return;
                }
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body_text = String::new();
                if content_len > 0 {
                    let mut body = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut body);
                    body_text = String::from_utf8_lossy(&body).into_owned();
                }

                let sse = reply(body_text);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                let _ = stream.write_all(resp.as_bytes());
            });
        }
    });
}

pub(super) const MOCK_CONFIG: &str = "schema_version = 3\ndefault_model = \"mock/test-model\"\n";

pub(super) fn configure_mock(scratch: &Scratch, mock_url: &str) -> std::io::Result<PathBuf> {
    let cfg_dir = scratch.0.join("config/hya");
    std::fs::create_dir_all(cfg_dir.join("auth"))?;
    std::fs::write(cfg_dir.join("config.toml"), MOCK_CONFIG)?;
    std::fs::write(
        cfg_dir.join("models.toml"),
        format!(
            "schema_version = 1\n\n[providers.mock]\nkind = \"openai\"\nbase_url = \"{mock_url}\"\nmodels = [\"test-model\"]\n"
        ),
    )?;
    std::fs::write(cfg_dir.join("auth/mock.key"), "sk-test\n")?;
    Ok(cfg_dir)
}
