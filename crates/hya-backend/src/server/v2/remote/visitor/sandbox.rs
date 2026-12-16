//! Commands never inherit the workstation environment or a writable host
//! directory. The same launcher is used for PTYs, direct turns and model tools.
use crate::tool::{ResolvedTool, Tool, ToolCtx, ToolError, ToolPermission};
use anyhow::{Context, Result, ensure};
use futures::future::BoxFuture;
use hya_native_v3_wire::domain::{ToolName, ToolSchema};
use rustix::fs::{Dir, Mode, OFlags, openat};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};
use tokio_util::sync::CancellationToken;

const MAX_OUTPUT: u64 = 64 * 1024;
const SNAPSHOT_BYTES: u64 = 128 * 1024 * 1024;
const SNAPSHOT_FILES: usize = 16_384;

fn allow_entry(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains('/')
        && !matches!(
            name,
            "target"
                | "node_modules"
                | "config.toml"
                | "credentials"
                | "auth.json"
                | "secrets.json"
        )
        && ![
            ".db", ".db-shm", ".db-wal", ".key", ".pem", ".sqlite", ".sqlite3", ".p12", ".remote",
        ]
        .iter()
        .any(|s| name.ends_with(s))
}
fn root_dir(root: &Path) -> Result<File> {
    ensure!(
        root.is_absolute() && root.canonicalize()? == root,
        "workspace changed"
    );
    ensure!(
        root.components().count() > 2,
        "choose a dedicated workspace"
    );
    for blocked in [
        std::env::var_os("HOME").map(PathBuf::from),
        Some(crate::app::config::state::state_dir_path()),
        Some(crate::app::config::active_config_path()),
    ]
    .into_iter()
    .flatten()
    {
        let path = blocked.canonicalize().unwrap_or(blocked);
        ensure!(!path.starts_with(root), "choose a dedicated workspace");
    }
    let mut dir = File::open("/")?;
    for component in root.components().skip(1) {
        dir = File::from(openat(
            &dir,
            component.as_os_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )?);
    }
    Ok(dir)
}
fn entry(dir: &File, name: &str) -> Result<File> {
    ensure!(allow_entry(name), "unsupported file");
    let child = File::from(openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NOCTTY,
        Mode::empty(),
    )?);
    let meta = child.metadata()?;
    ensure!(
        meta.dev() == dir.metadata()?.dev()
            && (meta.is_dir() || (meta.is_file() && meta.nlink() == 1)),
        "unsupported file"
    );
    Ok(child)
}
struct Budget {
    remaining: u64,
    items: usize,
}
fn snapshot(dir: &File, target: &Path, budget: &mut Budget, depth: usize) -> Result<()> {
    ensure!(depth < 48, "workspace too deep");
    for row in Dir::read_from(dir)? {
        let row = row?;
        let Ok(name) = row.file_name().to_str() else {
            continue;
        };
        if !allow_entry(name) {
            continue;
        }
        budget.items += 1;
        ensure!(
            budget.items <= SNAPSHOT_FILES,
            "workspace exceeds isolated copy limit"
        );
        let Ok(input) = entry(dir, name) else {
            continue;
        };
        let path = target.join(name);
        if input.metadata()?.is_dir() {
            std::fs::create_dir(&path)?;
            snapshot(&input, &path, budget, depth + 1)?;
        } else {
            let mut file = File::create_new(path)?;
            let n = io::copy(&mut input.take(budget.remaining + 1), &mut file)?;
            budget.remaining = budget
                .remaining
                .checked_sub(n)
                .context("workspace exceeds isolated copy limit")?;
        }
    }
    Ok(())
}

pub(in crate::server::v2) struct Sandbox {
    _workspace: tempfile::TempDir,
    pub(in crate::server::v2) command: Command,
}
impl Sandbox {
    pub(in crate::server::v2) async fn prepare(root: PathBuf) -> Result<Self> {
        tokio::task::spawn_blocking(move || {
            let source = root_dir(&root)?;
            let workspace = tempfile::Builder::new().prefix(".hya-visitor-").tempdir()?;
            let work = workspace.path().canonicalize()?;
            snapshot(
                &source,
                &work,
                &mut Budget {
                    remaining: SNAPSHOT_BYTES,
                    items: 0,
                },
                0,
            )?;
            let mut command = launcher(&work)?;
            command
                .env_clear()
                .env("PATH", "/bin:/usr/bin")
                .env("LANG", "C")
                .env("TERM", "xterm-256color")
                .env("HYA_TERMINAL", "1")
                .current_dir(&work)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0)
                .kill_on_drop(true);
            #[cfg(target_os = "macos")]
            command.env("HOME", &work).env("TMPDIR", &work);
            Ok(Self {
                _workspace: workspace,
                command,
            })
        })
        .await?
    }
}

#[cfg(target_os = "macos")]
fn launcher(work: &Path) -> Result<Command> {
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.arg("-D")
        .arg(format!(
            "WORK={}",
            work.to_str().context("invalid scratch path")?
        ))
        .arg("-p")
        .arg(include_str!("visitor.sb"))
        .args(["/bin/bash", "--norc", "--noprofile"]);
    Ok(cmd)
}
#[cfg(target_os = "linux")]
fn launcher(work: &Path) -> Result<Command> {
    ensure!(
        Path::new("/usr/bin/bwrap").is_file(),
        "visitor commands require bubblewrap"
    );
    let mut cmd = Command::new("/usr/bin/bwrap");
    cmd.args([
        "--die-with-parent",
        "--new-session",
        "--unshare-user",
        "--unshare-pid",
        "--unshare-net",
        "--unshare-ipc",
        "--unshare-uts",
        "--disable-userns",
        "--cap-drop",
        "ALL",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
    ]);
    for dir in [
        "/bin",
        "/usr/bin",
        "/lib",
        "/lib64",
        "/usr/lib",
        "/usr/lib64",
    ] {
        if Path::new(dir).exists() {
            cmd.args(["--ro-bind", dir, dir]);
        }
    }
    cmd.arg("--bind").arg(work).args([
        "/work",
        "--chdir",
        "/work",
        "--setenv",
        "HOME",
        "/work",
        "--",
        "/bin/bash",
        "--norc",
        "--noprofile",
    ]);
    Ok(cmd)
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn launcher(_: &Path) -> Result<Command> {
    anyhow::bail!("no supported visitor sandbox")
}

struct IsolatedTool {
    root: PathBuf,
    revoked: CancellationToken,
    shell: bool,
}
pub(super) fn tools(
    root: PathBuf,
    revoked: CancellationToken,
    allow_bash: bool,
    read: bool,
) -> Vec<ResolvedTool> {
    [
        (false, read, ToolPermission::ReadOnly),
        (true, allow_bash, ToolPermission::Command),
    ]
    .into_iter()
    .filter(|(_, enabled, _)| *enabled)
    .map(|(shell, _, permission)| {
        ResolvedTool::new(
            Arc::new(IsolatedTool {
                root: root.clone(),
                revoked: revoked.clone(),
                shell,
            }),
            permission,
        )
    })
    .collect()
}

impl Tool for IsolatedTool {
    fn name(&self) -> &str {
        if self.shell { "bash" } else { "read" }
    }
    fn schema(&self) -> ToolSchema {
        let (field, description) = if self.shell {
            (
                "command",
                "Run a Bash command in an isolated disposable copy of the workspace. Changes are not persisted.",
            )
        } else {
            ("path", "Read a text file relative to the shared workspace.")
        };
        ToolSchema {
            name: ToolName::new(self.name()),
            description: description.into(),
            output_schema: None,
            input_schema: json!({"type":"object","required":[field],"properties":{(field):{"type":"string"}},"additionalProperties":false}),
        }
    }
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            tokio::select! {
                biased;
                ()=self.revoked.cancelled()=>Err(ToolError::Other("grant revoked".into())),
                ()=ctx.cancel.cancelled()=>Err(ToolError::Other("cancelled".into())),
                result=tokio::time::timeout(Duration::from_secs(45),self.run(input))=>result.map_err(|_|ToolError::Other("visitor command timed out".into()))?
                    .map_err(|_|ToolError::Other("isolated workspace operation unavailable".into()))
            }
        })
    }
}

struct Child(tokio::process::Child);
impl Drop for Child {
    fn drop(&mut self) {
        if let Some(pid) = self.0.id().and_then(|id| libc::pid_t::try_from(id).ok()) {
            // SAFETY: The child owns a dedicated process group until it is reaped.
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
        }
    }
}
impl IsolatedTool {
    async fn run(&self, input: Value) -> Result<Value> {
        if !self.shell {
            let path = input["path"].as_str().context("path required")?.to_owned();
            let root = self.root.clone();
            return tokio::task::spawn_blocking(move || {
                let mut file = root_dir(&root)?;
                for name in path.split('/') {
                    file = entry(&file, name)?;
                }
                let mut text = String::new();
                file.take(MAX_OUTPUT).read_to_string(&mut text)?;
                Ok(json!({"text":text}))
            })
            .await?;
        }
        let script = input["command"].as_str().context("command required")?;
        ensure!(script.len() <= 65536, "command too long");
        let mut sb = Sandbox::prepare(self.root.clone()).await?;
        ensure!(!self.revoked.is_cancelled(), "revoked");
        let mut child = Child(sb.command.spawn()?);
        let mut stdin = child.0.stdin.take().context("stdin")?;
        let mut stdout = child.0.stdout.take().context("stdout")?.take(MAX_OUTPUT);
        let mut stderr = child.0.stderr.take().context("stderr")?.take(MAX_OUTPUT);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        tokio::try_join!(
            async move {
                stdin.write_all(script.as_bytes()).await?;
                stdin.shutdown().await
            },
            stdout.read_to_end(&mut out),
            stderr.read_to_end(&mut err)
        )?;
        ensure!(
            out.len() < MAX_OUTPUT as usize && err.len() < MAX_OUTPUT as usize,
            "output too large"
        );
        let code = child.0.wait().await?.code();
        Ok(
            json!({"stdout":String::from_utf8_lossy(&out),"stderr":String::from_utf8_lossy(&err),"exitCode":code}),
        )
    }
}
