//! Bare `hya` & `hya attach`: Bun TUI + WebUI launcher and supervisor.
use std::ffi::OsString;
use std::fs::File;
use std::io::Write as _;
use std::os::fd::{AsFd as _, AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::process::{Child, Command};

use crate::{
    cli_args::{AttachArgs, AttachTarget, Cli, LinkSource, Resume},
    daemon, relay,
};
use hya_app::app::files::env_path;

const WEB_READY: Duration = Duration::from_secs(20);
const STOP_GRACE: Duration = Duration::from_secs(8);
const RELOAD_EXIT: i32 = 75;
const EXIT_FILE_ENV: &str = "HYA_TUI_EXIT_FILE";
const FRONTEND_EXEC_STATE_ENV: &str = "HYA_FRONTEND_EXEC_STATE";

pub(crate) fn should_launch(stdin_tty: bool, stdout_tty: bool) -> bool {
    stdin_tty && stdout_tty
}

pub(crate) fn check_bun(found: Option<PathBuf>) -> Result<PathBuf, String> {
    match found {
        Some(p) if p.is_file() => Ok(p),
        Some(p) => Err(format!("Bun not found at {} (the BUN environment variable); bare `hya` runs the TUI and the WebUI with Bun", p.display())),
        None => Err("Bun is required for the TUI and the WebUI but was not found: install the release with `hya update`, or install Bun from https://bun.sh or set BUN=<path>. Other subcommands (`hya server`, `hya exec`, …) do not need it.".into()),
    }
}

fn resolve_asset(
    lbl: &str,
    env: &str,
    inst: &str,
    ws: &str,
    exe: &Path,
    root: &Path,
) -> Result<PathBuf> {
    let has = |d: &Path| d.join("src/main.ts").is_file();
    let dir = if let Some(d) = env_path(env) {
        ensure!(
            has(&d),
            "{env}={} has no src/main.ts: the {lbl} frontend is unavailable; install it with `hya update` or set {env} to a frontend directory",
            d.display()
        );
        d
    } else {
        let beside = |e: &Path| {
            e.parent()
                .and_then(Path::parent)
                .unwrap_or(Path::new(".."))
                .join(inst)
        };
        let mut cands = vec![beside(exe)];
        if let Ok(real) = exe.canonicalize() {
            let c = beside(&real);
            if !cands.contains(&c) {
                cands.push(c);
            }
        }
        if let Some(d) = cands.iter().find(|d| has(d)) {
            d.canonicalize().unwrap_or_else(|_| d.clone())
        } else {
            let w = root.join(ws);
            ensure!(
                has(&w),
                "the {lbl} frontend is unavailable: no src/main.ts in {}; install it with `hya update` or set {env}",
                cands
                    .iter()
                    .chain([&w])
                    .map(|d| d.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            w
        }
    };
    ensure!(
        dir.join("node_modules").is_dir() || dir.join("dist").is_dir(),
        "the {lbl} in {} has no dependencies: run `bun install --frozen-lockfile` in that directory",
        dir.display()
    );
    Ok(dir)
}

#[derive(Clone, Default)]
struct BackendLink {
    url: String,
    db: Option<String>,
    hya: Option<PathBuf>,
    remote: Option<String>,
    token: Option<String>,
    verified: bool,
    pid: Option<u32>,
    started_at: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AttachResumeTarget {
    Http(String),
    Stdin,
    Omitted,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AttachResumeSpec {
    pub(crate) target: AttachResumeTarget,
    pub(crate) transport: Option<String>,
    pub(crate) ca: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ResumeLaunchSpec {
    pub(crate) config: Option<PathBuf>,
    pub(crate) profile: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
    pub(crate) yolo: bool,
    pub(crate) bare: bool,
    pub(crate) bundles: Option<String>,
    pub(crate) pure: bool,
    pub(crate) db: Option<String>,
    pub(crate) attach: Option<AttachResumeSpec>,
}

impl ResumeLaunchSpec {
    pub(crate) fn from_bare_cli(cli: &Cli) -> Self {
        let non_empty = |v: &Option<String>| {
            v.as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        Self {
            config: cli
                .config
                .as_ref()
                .filter(|p| !p.as_os_str().is_empty())
                .cloned(),
            profile: non_empty(&cli.profile),
            model: non_empty(&cli.model),
            effort: non_empty(&cli.effort),
            yolo: cli.yolo,
            bare: cli.bare,
            bundles: non_empty(&cli.bundles),
            pure: cli.pure,
            db: non_empty(&cli.db),
            attach: None,
        }
    }

    pub(crate) fn from_attach_cli(cli: &Cli, args: &AttachArgs, target: &AttachTarget) -> Self {
        let non_empty = |v: &Option<String>| {
            v.as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let (resume_target, is_relay) = match target {
            AttachTarget::Http(u) if is_safe_attach_url(u) => {
                (AttachResumeTarget::Http(u.clone()), false)
            }
            AttachTarget::Http(_) => (AttachResumeTarget::Omitted, false),
            AttachTarget::Relay {
                source: LinkSource::Stdin,
                ..
            } => (AttachResumeTarget::Stdin, true),
            AttachTarget::Relay { .. } => (AttachResumeTarget::Omitted, true),
        };
        Self {
            config: cli
                .config
                .as_ref()
                .filter(|p| !p.as_os_str().is_empty())
                .cloned(),
            profile: non_empty(&cli.profile),
            model: non_empty(&cli.model),
            effort: non_empty(&cli.effort),
            yolo: false,
            bare: false,
            bundles: None,
            pure: false,
            db: None,
            attach: Some(AttachResumeSpec {
                target: resume_target,
                transport: is_relay.then(|| non_empty(&args.transport)).flatten(),
                ca: is_relay
                    .then(|| {
                        args.ca
                            .as_ref()
                            .filter(|p| !p.as_os_str().is_empty())
                            .cloned()
                    })
                    .flatten(),
            }),
        }
    }

    pub(crate) fn format_command(&self, session_id: &str) -> String {
        let mut parts = vec!["hya".to_owned()];
        if let Some(config) = &self.config {
            parts.push("--config".to_owned());
            parts.push(shell_quote(&config.to_string_lossy()));
        }
        if let Some(profile) = self.profile.as_deref().filter(|s| !s.is_empty()) {
            parts.push("--profile".to_owned());
            parts.push(shell_quote(profile));
        }
        if let Some(model) = self.model.as_deref().filter(|s| !s.is_empty()) {
            parts.push("--model".to_owned());
            parts.push(shell_quote(model));
        }
        if let Some(effort) = self.effort.as_deref().filter(|s| !s.is_empty()) {
            parts.push("--effort".to_owned());
            parts.push(shell_quote(effort));
        }
        if let Some(attach) = &self.attach {
            parts.push("attach".to_owned());
            match &attach.target {
                AttachResumeTarget::Http(url) if is_safe_attach_url(url) => {
                    parts.push(shell_quote(url));
                }
                AttachResumeTarget::Stdin => parts.push("-".to_owned()),
                AttachResumeTarget::Http(_) | AttachResumeTarget::Omitted => {}
            }
            if let Some(transport) = attach.transport.as_deref().filter(|s| !s.is_empty()) {
                parts.push("--transport".to_owned());
                parts.push(shell_quote(transport));
            }
            if let Some(ca) = &attach.ca {
                parts.push("--ca".to_owned());
                parts.push(shell_quote(&ca.to_string_lossy()));
            }
        } else {
            if self.yolo {
                parts.push("--yolo".to_owned());
            }
            if self.bare {
                parts.push("--bare".to_owned());
            }
            if let Some(bundles) = self.bundles.as_deref().filter(|s| !s.is_empty()) {
                parts.push("--bundles".to_owned());
                parts.push(shell_quote(bundles));
            }
            if self.pure {
                parts.push("--pure".to_owned());
            }
            if let Some(db) = self.db.as_deref().filter(|s| !s.is_empty()) {
                parts.push("--db".to_owned());
                parts.push(shell_quote(db));
            }
        }
        parts.push("--resume".to_owned());
        parts.push(shell_quote(session_id));
        parts.join(" ")
    }

    pub(crate) fn format_hint(&self, session_id: &str) -> String {
        format!(
            "Resume this session with:\n{}\n",
            self.format_command(session_id)
        )
    }
}

pub(crate) fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'-' | b'.' | b'/' | b':' | b'@' | b'+' | b',' | b'='
                )
        })
    {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

pub(crate) fn is_safe_attach_url(raw: &str) -> bool {
    let Ok(u) = url::Url::parse(raw) else {
        return false;
    };
    matches!(u.scheme(), "http" | "https")
        && u.username().is_empty()
        && u.password().is_none()
        && u.query().is_none()
        && u.fragment().is_none()
}

pub(crate) fn sanitize_url_for_log(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(mut u) if matches!(u.scheme(), "http" | "https") => {
            if !u.username().is_empty() || u.password().is_some() {
                let _ = u.set_username("");
                let _ = u.set_password(None);
            }
            u.set_query(None);
            u.set_fragment(None);
            u.to_string()
        }
        _ => "<redacted-url>".to_owned(),
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct FrontendExecState {
    argv: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    draft: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

enum TuiRunOutcome {
    Exited(i32, Option<ExitMetadata>),
    ExecUpgrade { exe: PathBuf, state_file: PathBuf },
}

fn format_frontends_stopped_log(outcome: &Result<TuiRunOutcome>) -> String {
    match outcome {
        Ok(TuiRunOutcome::Exited(code, exit_meta)) => format!(
            "hya: frontends stopped (exit_code={code}, has_exit_metadata={})",
            exit_meta.is_some()
        ),
        Ok(TuiRunOutcome::ExecUpgrade { exe, .. }) => format!(
            "hya: frontends stopped for in-place supervisor upgrade ({})",
            exe.display()
        ),
        Err(e) => format!("hya: frontends stopped (error: {e})"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ExitMetadata {
    session_id: Option<String>,
    resumable: bool,
    exit_mode: String,
}

fn parse_exit_metadata(txt: &str) -> Option<ExitMetadata> {
    let v: serde_json::Value = serde_json::from_slice(txt.as_bytes()).ok()?;
    let resumable = v.get("resumable")?.as_bool()?;
    let exit_mode = v.get("exit_mode")?.as_str()?.to_owned();
    let session_id = match v.get("session_id") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(s.clone()),
        Some(_) => return None,
    };
    Some(ExitMetadata {
        session_id,
        resumable,
        exit_mode,
    })
}

fn format_exit_resume_hint(spec: &ResumeLaunchSpec, meta: &ExitMetadata) -> Option<String> {
    if !meta.resumable || !matches!(meta.exit_mode.as_str(), "archive" | "background") {
        return None;
    }
    let sid = meta.session_id.as_deref()?.trim();
    if sid.is_empty() || sid.chars().any(char::is_control) {
        return None;
    }
    let lower = sid.to_ascii_lowercase();
    if lower.contains("hya://") || lower.contains("hya+insecure://") {
        return None;
    }
    Some(spec.format_hint(sid))
}

struct CleanupFile<'a>(&'a Path);
impl Drop for CleanupFile<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0);
    }
}

pub(crate) struct LaunchRequest {
    pub(crate) port: u16,
    pub(crate) db: String,
    pub(crate) backend: Option<String>,
    pub(crate) resume: Option<Resume>,
    pub(crate) flags: hya_app::app::RunFlags,
    pub(crate) state_dir: PathBuf,
    /// The profile that chose `db`; the TUI uses it for its own state and for `/reconnect`.
    pub(crate) profile: Option<String>,
    pub(crate) connect: Option<crate::relay_net::link::RelayLink>,
    pub(crate) connect_relay_ca: Option<PathBuf>,
    pub(crate) allow_hosts: Vec<String>,
    pub(crate) resume_launch: ResumeLaunchSpec,
}

struct LaunchCtx {
    bun: PathBuf,
    tui: PathBuf,
    web: PathBuf,
    current_link: Option<PathBuf>,
    cwd: PathBuf,
    exe: PathBuf,
    port: u16,
    web_status: PathBuf,
    web_slot: Arc<tokio::sync::Mutex<Option<Child>>>,
    profile: Option<String>,
}

struct CurrentWebPaths {
    static_dir: Option<PathBuf>,
    tab_bun: PathBuf,
    tab_tui_entry: PathBuf,
    tab_hya: Option<PathBuf>,
}

fn resolve_web_current_paths(
    current_link: Option<&Path>,
    fallback_bun: &Path,
    fallback_tui: &Path,
    fallback_hya: Option<&Path>,
    env_bun: bool,
    env_tui: bool,
    env_web: bool,
) -> CurrentWebPaths {
    if let Some(cur) = current_link {
        let static_cand = cur.join("lib/hya/tui-web/dist/web");
        let static_dir =
            (!env_web && static_cand.join("index.html").is_file()).then_some(static_cand);
        let bun_cand = cur.join("lib/hya/bin/bun");
        let tab_bun = if !env_bun && bun_cand.is_file() {
            bun_cand
        } else {
            fallback_bun.to_path_buf()
        };
        let tui_cand = cur.join("lib/hya/tui/src/main.ts");
        let tab_tui_entry = if !env_tui && tui_cand.is_file() {
            tui_cand
        } else {
            fallback_tui.join("src/main.ts")
        };
        let hya_cand = cur.join("bin/hya");
        let tab_hya = if fallback_hya.is_some() && hya_cand.is_file() {
            Some(hya_cand)
        } else {
            fallback_hya.map(Path::to_path_buf)
        };
        return CurrentWebPaths {
            static_dir,
            tab_bun,
            tab_tui_entry,
            tab_hya,
        };
    }
    CurrentWebPaths {
        static_dir: None,
        tab_bun: fallback_bun.to_path_buf(),
        tab_tui_entry: fallback_tui.join("src/main.ts"),
        tab_hya: fallback_hya.map(Path::to_path_buf),
    }
}

fn tui_command_argv(
    bun: &Path,
    tui_entry: &Path,
    cwd: &Path,
    b: &BackendLink,
    hya_override: Option<&Path>,
) -> Vec<OsString> {
    let mut a: Vec<OsString> = vec![
        bun.to_path_buf().into(),
        "--config=/dev/null".into(),
        tui_entry.to_path_buf().into(),
    ];
    if !b.url.is_empty() {
        a.extend(["--server".into(), b.url.as_str().into()]);
    }
    a.extend(["--dir".into(), cwd.to_path_buf().into()]);
    if let Some(db) = &b.db {
        a.extend(["--db".into(), db.into()]);
    }
    if let Some(h) = hya_override.or(b.hya.as_deref()) {
        a.extend(["--hya".into(), h.to_path_buf().into()]);
    }
    if let Some(r) = &b.remote {
        a.extend(["--remote".into(), "--server-label".into(), r.into()]);
    }
    a
}

impl LaunchCtx {
    fn tui_argv(&self, b: &BackendLink) -> Vec<OsString> {
        tui_command_argv(&self.bun, &self.tui.join("src/main.ts"), &self.cwd, b, None)
    }
    fn web_argv(&self, b: &BackendLink) -> Vec<OsString> {
        let paths = resolve_web_current_paths(
            self.current_link.as_deref(),
            &self.bun,
            &self.tui,
            b.hya.as_deref(),
            env_path("BUN").is_some(),
            env_path("HYA_TUI_DIR").is_some(),
            env_path("HYA_TUI_WEB_DIR").is_some(),
        );
        let mut a: Vec<OsString> = vec![
            self.bun.clone().into(),
            "--config=/dev/null".into(),
            self.web.join("src/main.ts").into(),
            "--host".into(),
            "127.0.0.1".into(),
            "--port".into(),
            self.port.to_string().into(),
            "--cwd".into(),
            self.cwd.clone().into(),
        ];
        if let Some(static_dir) = paths.static_dir {
            a.extend(["--static-dir".into(), static_dir.into()]);
        }
        a.extend(["--shift-enter-lf".into(), "--".into()]);
        a.extend(tui_command_argv(
            &paths.tab_bun,
            &paths.tab_tui_entry,
            &self.cwd,
            b,
            paths.tab_hya.as_deref(),
        ));
        a.push("--web-tab".into());
        a
    }
    async fn run_web(&self, b: &BackendLink) {
        let res = start_web_host(
            &self.web_argv(b),
            &self.web,
            self.port,
            b,
            self.profile.as_deref(),
            &self.web_slot,
        )
        .await;
        hya_app::app::startup_trace::mark("frontend_web_ready", None);
        let (msg, val) = match res {
            Ok(u) => (format!("hya: WebUI Ready({u:?})"), json!({ "url": u })),
            Err(r) => (format!("hya: WebUI Failed({r:?})"), json!({ "error": r })),
        };
        eprintln!("{msg}");
        atomic_json(&self.web_status, &val);
    }
}

fn frontend_env(cmd: &mut std::process::Command, b: &BackendLink, profile: Option<&str>) {
    cmd.env_remove(relay::LINK_ENV);
    cmd.env_remove(FRONTEND_EXEC_STATE_ENV);
    // The TUI finds its state by HYA_STATE_PROFILE. HYA_PROFILE goes on only for an explicit
    // --profile: a server the TUI starts must keep applying Projects' own `profile` overlays.
    if let Some(p) = profile {
        cmd.env("HYA_STATE_PROFILE", p);
    }
    if let Some(p) = hya_app::app::config::cli_profile() {
        cmd.env("HYA_PROFILE", p);
    }
    // A server the TUI starts must read the same config, and so the same profiles.
    if let Some(c) = hya_app::app::config::selected_config_path() {
        cmd.env("HYA_CONFIG", std::path::absolute(&c).unwrap_or(c));
    }
    match &b.token {
        Some(t) => cmd.env(relay::TOKEN_ENV, t),
        None => cmd.env_remove(relay::TOKEN_ENV),
    };
}

fn daemon_notes(r: &daemon::Ready, db: &str) -> Vec<String> {
    let f = &r.discovery;
    let first = if r.started {
        let log = daemon::log_path(db).map_or_else(String::new, |p| p.display().to_string());
        format!(
            "hya: started the backend daemon pid {} at {} (db {db}, log {log})",
            f.pid, f.url
        )
    } else {
        format!(
            "hya: using the running backend daemon pid {} at {} (hya {}); --model/--yolo/--bare/--bundles/--pure/--allow-host of this launch do not apply",
            f.pid, f.url, f.version
        )
    };
    std::iter::once(first)
        .chain(daemon::version_note(f).map(|n| format!("hya: {n}")))
        .collect()
}

fn atomic_json(path: &Path, v: &serde_json::Value) {
    if let Ok(b) = serde_json::to_vec(v) {
        let _ = daemon::atomic_write(path, &b);
    }
}

pub(crate) async fn run(req: LaunchRequest) -> Result<()> {
    run_with_bridge(req, None).await
}
pub(crate) async fn run_with_bridge(
    req: LaunchRequest,
    paired: Option<relay::Bridge>,
) -> Result<()> {
    hya_app::app::startup_trace::mark("frontend_launch", None);
    let exec_state = take_frontend_exec_state();
    let bun = check_bun(hya_app::app::plugins::find_bun()).map_err(anyhow::Error::msg)?;
    let exe = std::env::current_exe().context("find the hya binary")?;
    let current_link = crate::install_layout::active_current_link();
    let m = Path::new(env!("CARGO_MANIFEST_DIR"));
    let root = m.parent().and_then(Path::parent).unwrap_or(m);
    let tui = resolve_asset(
        "TUI",
        "HYA_TUI_DIR",
        "lib/hya/tui",
        "packages/hya-tui",
        &exe,
        root,
    )?;
    let web = resolve_asset(
        "WebUI host",
        "HYA_TUI_WEB_DIR",
        "lib/hya/tui-web",
        "packages/hya-tui-web",
        &exe,
        root,
    )?;
    let cwd = std::env::current_dir().context("read the working directory")?;

    let (ready_link, cold_spec, _bridge, notes) = if paired.is_some() || req.connect.is_some() {
        let opts = relay::BridgeOptions {
            client: crate::relay_net::client::ClientConfig {
                extra_ca_pem: req.connect_relay_ca.clone(),
                ..Default::default()
            },
            ..Default::default()
        };
        let br = match paired {
            Some(b) => b,
            None => {
                relay::Bridge::start(
                    req.connect.clone().context("missing link")?,
                    opts,
                    relay::stderr_log(),
                )
                .await?
            }
        };
        let bl = BackendLink {
            url: br.url(),
            hya: Some(exe.clone()),
            remote: Some(br.label().into()),
            token: Some(br.token().into()),
            verified: true,
            ..Default::default()
        };
        let n = format!("hya: relay bridge to {} on {}", br.label(), br.url());
        (Some(bl), None, Some(br), vec![n])
    } else if let Some(url) = &req.backend {
        let safe_url = sanitize_url_for_log(url);
        let safe_base = safe_url.trim_end_matches('/');
        ensure!(
            crate::discovery::probe(url, Duration::from_secs(2)).await,
            "no hya server answers at {safe_base} (GET {safe_base}/v2/health); start one (`hya server start`) or check the URL"
        );
        (
            Some(BackendLink {
                url: url.clone(),
                verified: true,
                ..Default::default()
            }),
            None,
            None,
            vec![format!("hya: attached to {safe_base}")],
        )
    } else {
        if let Some(path) = hya_app::app::config::first_run_config_bootstrap()? {
            eprintln!(
                "hya: created default config at {}\nhya: edit the starter config to add a provider",
                path.display()
            );
            let home = env_path("HOME");
            let cwd = std::env::current_dir().ok();
            if let Some(hint) =
                crate::migrate::first_run_migration_hint(home.as_deref(), cwd.as_deref())
            {
                eprintln!("hya: {hint}");
            }
        }
        let _ = hya_app::app::builtin_selection_for(
            req.flags.runtime.bare,
            req.flags.runtime.bundles.as_deref(),
        )?;
        ensure!(
            crate::store::database_paths(&req.db)?.is_some(),
            "the backend daemon needs a database file; {:?} is in memory (pass --db <path>)",
            req.db
        );
        if let Some(d) = crate::discovery::running(&req.db).await {
            let r = daemon::Ready {
                discovery: d,
                started: false,
            };
            let n = daemon_notes(&r, &req.db);
            let bl = BackendLink {
                url: r.discovery.url,
                db: Some(req.db.clone()),
                hya: Some(exe.clone()),
                verified: true,
                pid: Some(r.discovery.pid),
                started_at: Some(r.discovery.started_at),
                ..Default::default()
            };
            (Some(bl), None, None, n)
        } else {
            (
                None,
                Some(daemon::DaemonSpec {
                    db: req.db.clone(),
                    flags: req.flags.clone(),
                    allow_hosts: req.allow_hosts.clone(),
                    exe: exe.clone(),
                }),
                None,
                Vec::new(),
            )
        }
    };

    let log_file = req.state_dir.join("hya.log");
    let log = std::fs::create_dir_all(&req.state_dir).and_then(|()| daemon::open_log(&log_file))?;
    let mut signals = crate::signals::Signals::install()?;
    let launch_dir = tempfile::Builder::new().prefix("hya-launch-").tempdir()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(launch_dir.path(), std::fs::Permissions::from_mode(0o700))?;
    }
    // Fallible setup stays above: after detach, stderr points at the log file.
    let term = Terminal::detach(&log)?;
    let ctx = Arc::new(LaunchCtx {
        bun,
        tui,
        web,
        current_link,
        cwd,
        exe,
        port: req.port,
        web_status: launch_dir.path().join("web-status.json"),
        web_slot: Arc::new(tokio::sync::Mutex::new(None)),
        profile: req.profile.clone(),
    });

    let (tui_backend, sr_file, bg) = if let Some(bl) = ready_link {
        let src = bl
            .db
            .as_deref()
            .or(bl.remote.as_deref())
            .unwrap_or("(explicit --backend)");
        eprintln!(
            "hya {}: bare launch pid {} in {} (backend {}, db {src})",
            env!("CARGO_PKG_VERSION"),
            std::process::id(),
            ctx.cwd.display(),
            sanitize_url_for_log(&bl.url)
        );
        notes.iter().for_each(|n| eprintln!("{n}"));
        hya_app::app::startup_trace::mark("frontend_backend_ready", None);
        let (c2, b2) = (Arc::clone(&ctx), bl.clone());
        (bl, None, tokio::spawn(async move { c2.run_web(&b2).await }))
    } else {
        let spec = cold_spec.context("missing daemon spec")?;
        eprintln!(
            "hya {}: bare launch pid {} in {} (starting daemon concurrently, db {})",
            env!("CARGO_PKG_VERSION"),
            std::process::id(),
            ctx.cwd.display(),
            req.db
        );
        let srp = launch_dir.path().join("server-ready.json");
        let (c2, bdb, bsr) = (Arc::clone(&ctx), req.db.clone(), srp.clone());
        let bg = tokio::spawn(async move {
            match daemon::start(&spec, daemon::START_WAIT).await {
                Ok(r) => {
                    hya_app::app::startup_trace::mark("frontend_backend_ready", None);
                    atomic_json(&bsr, &daemon::ready_json(&r, &bdb));
                    daemon_notes(&r, &bdb).iter().for_each(|n| eprintln!("{n}"));
                    let bl = BackendLink {
                        url: r.discovery.url,
                        db: Some(bdb),
                        hya: Some(c2.exe.clone()),
                        verified: true,
                        pid: Some(r.discovery.pid),
                        started_at: Some(r.discovery.started_at),
                        ..Default::default()
                    };
                    c2.run_web(&bl).await;
                }
                Err(e) => {
                    let m = format!("{e:#}");
                    eprintln!("hya: backend daemon start failed: {m}");
                    atomic_json(&bsr, &json!({ "error": m }));
                    atomic_json(
                        &c2.web_status,
                        &json!({ "error": "backend failed to start" }),
                    );
                }
            }
        });
        (
            BackendLink {
                db: Some(req.db),
                hya: Some(ctx.exe.clone()),
                ..Default::default()
            },
            Some(srp),
            bg,
        )
    };

    let (argv, initial_rstate) = if let Some(es) = exec_state {
        let mut a: Vec<OsString> = vec![
            ctx.bun.clone().into(),
            "--config=/dev/null".into(),
            ctx.tui.join("src/main.ts").into(),
        ];
        a.extend(rewrite_exec_tui_args(&es.argv, &ctx.exe, &ctx.web_status));
        (a, Some(format_reload_env(es.draft, es.reason)))
    } else {
        let mut a = ctx.tui_argv(&tui_backend);
        if let Some(p) = &sr_file {
            a.extend(["--server-ready-file".into(), p.into()]);
        }
        a.extend(["--web-status-file".into(), ctx.web_status.clone().into()]);
        match &req.resume {
            Some(Resume::Continue) => a.push("--continue".into()),
            Some(Resume::Pick) => a.push("--resume".into()),
            Some(Resume::Session(id)) => a.extend(["--resume".into(), id.into()]),
            None => {}
        }
        (a, None)
    };
    let outcome = run_tui(
        &argv,
        &ctx.tui,
        initial_rstate,
        &term,
        &tui_backend,
        ctx.profile.as_deref(),
        &ctx.web_slot,
        &mut signals,
        launch_dir.path(),
    )
    .await;
    bg.abort();
    if let Some(mut host) = ctx.web_slot.lock().await.take() {
        stop_child(&mut host, "web host").await;
    }
    eprintln!("{}", format_frontends_stopped_log(&outcome));
    term.restore();
    match outcome {
        Ok(TuiRunOutcome::ExecUpgrade { exe, state_file }) => {
            drop(launch_dir);
            Err(exec_replace_process(&exe, &state_file))
        }
        Ok(TuiRunOutcome::Exited(code, exit_meta)) => {
            if code == 0
                && let Some(meta) = exit_meta
                && let Some(hint) = format_exit_resume_hint(&req.resume_launch, &meta)
            {
                let _ = std::io::stdout().write_all(hint.as_bytes());
            }
            let _ = std::io::stdout().flush();
            drop(launch_dir);
            std::process::exit(code);
        }
        Err(e) => {
            eprintln!("hya: see {} for the WebUI log", log_file.display());
            Err(e)
        }
    }
}

async fn start_web_host(
    argv: &[OsString],
    dir: &Path,
    port: u16,
    b: &BackendLink,
    profile: Option<&str>,
    slot: &Arc<tokio::sync::Mutex<Option<Child>>>,
) -> Result<String, String> {
    let Some((prog, args)) = argv.split_first() else {
        return Err("empty web host command".into());
    };
    let mut cmd = Command::new(prog);
    frontend_env(cmd.as_std_mut(), b, profile);
    let mut ch = cmd
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("could not start the web host: {e}"))?;
    let err_txt = Arc::new(Mutex::new(String::new()));
    if let Some(se) = ch.stderr.take() {
        let keep = Arc::clone(&err_txt);
        tokio::spawn(async move {
            let mut ls = BufReader::new(se).lines();
            while let Ok(Some(l)) = ls.next_line().await {
                eprintln!("[webui] {l}");
                if let Ok(mut t) = keep.lock()
                    && t.len() < 4096
                {
                    t.push_str(&l);
                    t.push('\n');
                }
            }
        });
    }
    let Some(so) = ch.stdout.take() else {
        return Err("web host stdout unavailable".into());
    };
    *slot.lock().await = Some(ch);
    let mut ls = BufReader::new(so).lines();
    match tokio::time::timeout(WEB_READY, async {
        while let Ok(Some(l)) = ls.next_line().await {
            eprintln!("[webui] {l}");
            if let Some(u) = l
                .trim()
                .strip_prefix("hya-tui-web listening on ")
                .and_then(|r| r.split_whitespace().next())
            {
                return Some(u.to_owned());
            }
        }
        None
    })
    .await
    {
        Ok(Some(u)) => {
            tokio::spawn(async move {
                while let Ok(Some(l)) = ls.next_line().await {
                    eprintln!("[webui] {l}");
                }
            });
            Ok(u)
        }
        Ok(None) => {
            let mut ch = slot.lock().await.take();
            let code = match ch.as_mut() {
                Some(c) => tokio::time::timeout(Duration::from_secs(5), c.wait())
                    .await
                    .ok()
                    .and_then(|r| r.ok())
                    .and_then(|s| s.code()),
                None => None,
            };
            tokio::time::sleep(Duration::from_millis(50)).await;
            let txt = err_txt.lock().map(|t| t.clone()).unwrap_or_default();
            if txt.contains("in use") {
                return Err(format!("port {port} is in use"));
            }
            let Some(c) = code else {
                return Err("web host exited by a signal".into());
            };
            Err(txt
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map_or_else(
                    || format!("web host exited with code {c}"),
                    |l| format!("web host exited with code {c}: {l}"),
                ))
        }
        Err(_) => {
            if let Some(mut c) = slot.lock().await.take() {
                stop_child(&mut c, "web host").await;
            }
            Err(format!(
                "the web host printed no readiness line within {} s",
                WEB_READY.as_secs()
            ))
        }
    }
}

fn format_reload_env(draft: Option<serde_json::Value>, reason: Option<String>) -> String {
    let mut state = serde_json::Map::new();
    if let Some(d) = draft {
        state.insert("draft".into(), d);
    }
    if let Some(r) = reason {
        state.insert("reason".into(), serde_json::Value::String(r));
    }
    serde_json::Value::Object(state).to_string()
}

fn write_frontend_exec_state(state: &FrontendExecState) -> Result<PathBuf> {
    let mut f = tempfile::Builder::new()
        .prefix("hya-frontend-exec-")
        .suffix(".json")
        .tempfile()
        .context("create frontend exec state temp file")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(f.path(), std::fs::Permissions::from_mode(0o600))
            .context("chmod 0600 frontend exec state file")?;
    }
    let bytes = serde_json::to_vec(state).context("serialize frontend exec state")?;
    f.write_all(&bytes)
        .and_then(|()| f.flush())
        .context("write frontend exec state")?;
    let (_, path) = f
        .keep()
        .map_err(|e| anyhow::Error::new(e.error).context("persist frontend exec state file"))?;
    Ok(path)
}

fn take_frontend_exec_state_from(path: &Path) -> Option<FrontendExecState> {
    let raw = std::fs::read_to_string(path).ok();
    let _ = std::fs::remove_file(path);
    let txt = raw?;
    let mut state: FrontendExecState = serde_json::from_str(&txt).ok()?;
    state.reason = state
        .reason
        .filter(|r| matches!(r.as_str(), "reload" | "update" | "restart"));
    Some(state)
}

fn take_frontend_exec_state() -> Option<FrontendExecState> {
    let p = std::env::var_os(FRONTEND_EXEC_STATE_ENV)?;
    if p.is_empty() {
        return None;
    }
    take_frontend_exec_state_from(Path::new(&p))
}

fn rewrite_exec_tui_args(
    saved_argv: &[String],
    new_exe: &Path,
    new_web_status: &Path,
) -> Vec<OsString> {
    let mut out = Vec::with_capacity(saved_argv.len() + 2);
    let mut saw_web_status = false;
    let mut i = 0;
    while i < saved_argv.len() {
        let a = saved_argv[i].as_str();
        if a == "--hya" && i + 1 < saved_argv.len() {
            out.push("--hya".into());
            out.push(new_exe.to_path_buf().into());
            i += 2;
            continue;
        }
        if a == "--web-status-file" && i + 1 < saved_argv.len() {
            out.push("--web-status-file".into());
            out.push(new_web_status.to_path_buf().into());
            saw_web_status = true;
            i += 2;
            continue;
        }
        if a == "--server-ready-file" && i + 1 < saved_argv.len() {
            i += 2;
            continue;
        }
        out.push(OsString::from(&saved_argv[i]));
        i += 1;
    }
    if !saw_web_status {
        out.push("--web-status-file".into());
        out.push(new_web_status.to_path_buf().into());
    }
    out
}

fn exec_upgrade_target(self_root: Option<&Path>, active_root: Option<&Path>) -> Option<PathBuf> {
    let next = active_root?;
    if self_root == Some(next) {
        return None;
    }
    let bin = next.join("bin/hya");
    bin.is_file().then_some(bin)
}

fn resolve_active_tui_prefix(
    active_root: Option<&Path>,
    fallback_prefix: &[OsString],
    fallback_dir: &Path,
    env_bun: bool,
    env_tui: bool,
) -> (Vec<OsString>, PathBuf) {
    let Some(root) = active_root else {
        return (fallback_prefix.to_vec(), fallback_dir.to_path_buf());
    };
    let bun = if !env_bun && root.join("lib/hya/bin/bun").is_file() {
        OsString::from(root.join("lib/hya/bin/bun"))
    } else {
        fallback_prefix[0].clone()
    };
    let tui_dir = if !env_tui && root.join("lib/hya/tui/src/main.ts").is_file() {
        root.join("lib/hya/tui")
    } else {
        fallback_dir.to_path_buf()
    };
    (
        vec![
            bun,
            "--config=/dev/null".into(),
            tui_dir.join("src/main.ts").into(),
        ],
        tui_dir,
    )
}

async fn reload_web_host_assets(web_slot: &Arc<tokio::sync::Mutex<Option<Child>>>) -> bool {
    let mut guard = web_slot.lock().await;
    let Some(ch) = guard.as_mut() else {
        return false;
    };
    if ch.try_wait().is_ok_and(|s| s.is_some()) {
        return false;
    }
    let Some(pid) = ch.id().and_then(|p| i32::try_from(p).ok()) else {
        return false;
    };
    // SAFETY: `pid` is the live `hya-tui-web` child process owned by this supervisor.
    unsafe { libc::kill(pid, libc::SIGHUP) == 0 }
}

#[cfg(unix)]
fn exec_replace_process(exe: &Path, state_file: &Path) -> anyhow::Error {
    use std::os::unix::process::CommandExt as _;
    let orig_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let err = std::process::Command::new(exe)
        .args(&orig_args)
        .env(FRONTEND_EXEC_STATE_ENV, state_file)
        .exec();
    let _ = std::fs::remove_file(state_file);
    anyhow::Error::new(err).context(format!("execv {}", exe.display()))
}

#[allow(clippy::too_many_arguments)]
async fn run_tui(
    argv: &[OsString],
    dir: &Path,
    initial_rstate: Option<String>,
    term: &Terminal,
    b: &BackendLink,
    profile: Option<&str>,
    web_slot: &Arc<tokio::sync::Mutex<Option<Child>>>,
    signals: &mut crate::signals::Signals,
    tmp: &Path,
) -> Result<TuiRunOutcome> {
    ensure!(
        argv.len() >= 3,
        "TUI command needs Bun, --config flag, and an entry script"
    );
    let (mut prefix, mut cur_dir, rf, ef) = (
        argv[..3].to_vec(),
        dir.to_path_buf(),
        tmp.join("reload.json"),
        tmp.join("exit.json"),
    );
    let _cleanup_exit = CleanupFile(&ef);
    let mut reloaded = initial_rstate.is_some();
    let (mut cur, mut rstate) = (argv.to_vec(), initial_rstate);
    hya_app::app::startup_trace::mark("tui_supervisor_entry", None);
    loop {
        match std::fs::remove_file(&ef) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("remove stale exit metadata file {}", ef.display()));
            }
        }
        let (prog, args) = cur.split_first().context("empty TUI command")?;
        let [stdin, stdout, stderr] = term.stdio()?;
        let mut cmd = Command::new(prog);
        let sc = cmd.as_std_mut();
        frontend_env(sc, b, profile);
        for k in [
            "HYA_SERVER_VERIFIED",
            "HYA_SERVER_PID",
            "HYA_SERVER_STARTED_AT",
        ] {
            sc.env_remove(k);
        }
        if !reloaded && b.verified && !b.url.is_empty() {
            sc.env("HYA_SERVER_VERIFIED", "1");
            if let Some(p) = b.pid {
                sc.env("HYA_SERVER_PID", p.to_string());
            }
            if let Some(t) = b.started_at {
                sc.env("HYA_SERVER_STARTED_AT", t.to_string());
            }
        }
        sc.env("HYA_TUI_SUPERVISED", "1")
            .env("HYA_TUI_RELOAD_FILE", &rf)
            .env(EXIT_FILE_ENV, &ef)
            .env("HYA_TUI_SUPERVISOR", std::process::id().to_string());
        match &rstate {
            Some(s) => sc.env("HYA_TUI_RELOAD", s),
            None => sc.env_remove("HYA_TUI_RELOAD"),
        };
        let mut ch = cmd
            .args(args)
            .current_dir(&cur_dir)
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr)
            .kill_on_drop(true)
            .spawn()?;
        let code = tokio::select! {
            biased;
            sig = signals.recv_sig() => { eprintln!("hya: signal {sig}; stopping the TUI"); stop_child(&mut ch, "TUI").await; return Ok(TuiRunOutcome::Exited(128 + sig, None)); }
            st = ch.wait() => st.map(exit_code)?,
        };
        if code == RELOAD_EXIT
            && let Ok(txt) = std::fs::read_to_string(&rf)
        {
            let _ = std::fs::remove_file(&rf);
            let _ = std::fs::remove_file(&ef);
            if let Some((na, dr, reason)) = parse_reload(&txt) {
                if reason.as_deref() == Some("update") {
                    if reload_web_host_assets(web_slot).await {
                        eprintln!("hya: signalled web host (SIGHUP) to reload static assets");
                    }
                    let self_root = crate::install_layout::self_release_root();
                    let active_root = crate::install_layout::active_release_root();
                    if let Some(candidate_bin) =
                        exec_upgrade_target(self_root.as_deref(), active_root.as_deref())
                    {
                        let next_exe =
                            crate::install_layout::active_bin_hya().unwrap_or(candidate_bin);
                        match write_frontend_exec_state(&FrontendExecState {
                            argv: na.clone(),
                            draft: dr.clone(),
                            reason: reason.clone(),
                        }) {
                            Ok(state_file) => {
                                return Ok(TuiRunOutcome::ExecUpgrade {
                                    exe: next_exe,
                                    state_file,
                                });
                            }
                            Err(e) => {
                                eprintln!(
                                    "hya: failed to persist supervisor exec state ({e}); falling back to in-process TUI reload"
                                );
                            }
                        }
                    }
                    let (next_prefix, next_dir) = resolve_active_tui_prefix(
                        active_root.as_deref(),
                        &prefix,
                        &cur_dir,
                        env_path("BUN").is_some(),
                        env_path("HYA_TUI_DIR").is_some(),
                    );
                    prefix = next_prefix;
                    cur_dir = next_dir;
                }
                eprintln!("hya: reloading TUI ({} args)", na.len());
                cur = prefix
                    .iter()
                    .cloned()
                    .chain(na.into_iter().map(OsString::from))
                    .collect();
                rstate = Some(format_reload_env(dr, reason));
                reloaded = true;
                continue;
            }
        }
        let exit_meta = if code == 0 {
            std::fs::read_to_string(&ef)
                .ok()
                .and_then(|txt| parse_exit_metadata(&txt))
        } else {
            None
        };
        return Ok(TuiRunOutcome::Exited(code, exit_meta));
    }
}

fn parse_reload(txt: &str) -> Option<(Vec<String>, Option<serde_json::Value>, Option<String>)> {
    let v: serde_json::Value = serde_json::from_slice(txt.as_bytes()).ok()?;
    let argv = v
        .get("argv")?
        .as_array()?
        .iter()
        .map(|e| e.as_str().map(str::to_owned))
        .collect::<Option<_>>()?;
    let draft = v.get("draft").and_then(|d| {
        let (t, c) = (d.get("text")?.as_str()?, d.get("cursor")?.as_f64()?);
        (c.is_finite() && c >= 0.0 && c.fract() == 0.0)
            .then(|| json!({ "text": t, "cursor": c as u64 }))
    });
    let reason = v
        .get("reason")
        .and_then(|r| r.as_str())
        .filter(|r| matches!(*r, "reload" | "update" | "restart"))
        .map(str::to_owned);
    Some((argv, draft, reason))
}

fn exit_code(st: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt as _;
    st.code()
        .or_else(|| st.signal().map(|s| 128 + s))
        .unwrap_or(1)
}

async fn stop_child(ch: &mut Child, name: &str) {
    if ch.try_wait().is_ok_and(|s| s.is_some()) {
        return;
    }
    if let Some(pid) = ch.id().and_then(|p| i32::try_from(p).ok()) {
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
    if tokio::time::timeout(STOP_GRACE, ch.wait()).await.is_err() {
        eprintln!("hya: {name} ignored SIGTERM; killing it");
        let _ = ch.kill().await;
    }
}

struct Terminal([OwnedFd; 3]);
impl Terminal {
    fn detach(log: &File) -> std::io::Result<Self> {
        let fds = [
            std::io::stdin().as_fd().try_clone_to_owned()?,
            std::io::stdout().as_fd().try_clone_to_owned()?,
            std::io::stderr().as_fd().try_clone_to_owned()?,
        ];
        let null = File::open("/dev/null")?;
        Self::dup([null.as_raw_fd(), log.as_raw_fd(), log.as_raw_fd()])?;
        Ok(Self(fds))
    }
    fn dup(srcs: [libc::c_int; 3]) -> std::io::Result<()> {
        let _ = std::io::stdout().flush();
        for (d, s) in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO]
            .into_iter()
            .zip(srcs)
        {
            if unsafe { libc::dup2(s, d) } == -1 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }
    fn restore(&self) {
        let _ = Self::dup(self.0.each_ref().map(AsRawFd::as_raw_fd));
    }
    fn stdio(&self) -> std::io::Result<[Stdio; 3]> {
        Ok([
            Stdio::from(self.0[0].try_clone()?),
            Stdio::from(self.0[1].try_clone()?),
            Stdio::from(self.0[2].try_clone()?),
        ])
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::cli_args::{Cli, Command, FlagCaps, resolve_attach_target, validate_flag_caps};
    use clap::Parser as _;

    fn parse_cli(argv: &[&str]) -> Cli {
        Cli::try_parse_from(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"))
    }

    #[test]
    fn resume_command_quoting_and_bare_or_attach_flag_reconstruction() {
        for safe in [
            "hysec_01JXYZ",
            "/home/user/.config/hya/config.toml",
            "openai/gpt-5.4",
            "@coder",
            "full,-network",
            "http://127.0.0.1:8080",
        ] {
            assert_eq!(shell_quote(safe), safe);
        }
        assert_eq!(shell_quote(""), "''");
        assert_eq!(
            shell_quote("/tmp/my hya/config.toml"),
            "'/tmp/my hya/config.toml'"
        );
        assert_eq!(
            shell_quote("/tmp/it's/sessions.db"),
            "'/tmp/it'\\''s/sessions.db'"
        );
        assert_eq!(shell_quote("openai/gpt-5#high"), "'openai/gpt-5#high'");
        assert_eq!(shell_quote("http://[::1]:8080"), "'http://[::1]:8080'");
        assert_eq!(shell_quote("$(whoami);rm -rf /"), "'$(whoami);rm -rf /'");

        let plain = ResumeLaunchSpec::from_bare_cli(&parse_cli(&["hya"]));
        assert_eq!(plain.format_command("hysec_01J"), "hya --resume hysec_01J");
        assert_eq!(
            plain.format_hint("hysec_01J"),
            "Resume this session with:\nhya --resume hysec_01J\n"
        );

        let full = ResumeLaunchSpec::from_bare_cli(&parse_cli(&[
            "hya",
            "--config",
            "/tmp/my config/hya.toml",
            "--profile",
            "work",
            "-m",
            "anthropic/claude-sonnet",
            "--effort",
            "high",
            "--yolo",
            "--bundles",
            "full,-network",
            "--pure",
            "--db",
            "/tmp/a'b/sessions.db",
            "-c",
            "--web-port",
            "4000",
            "--allow-host",
            "hya.lan",
        ]));
        let cmd = full.format_command("hysec_01J");
        assert_eq!(
            cmd,
            "hya --config '/tmp/my config/hya.toml' --profile work --model anthropic/claude-sonnet --effort high --yolo --bundles full,-network --pure --db '/tmp/a'\\''b/sessions.db' --resume hysec_01J"
        );
        assert!(!cmd.contains("--continue"));
        assert!(!cmd.contains("-c "));
        assert!(!cmd.contains("--web-port"));
        assert!(!cmd.contains("--allow-host"));
        assert!(!cmd.contains("--dangerously-skip-permissions"));

        let bare_and_resume = ResumeLaunchSpec::from_bare_cli(&parse_cli(&[
            "hya",
            "--bare",
            "--yolo",
            "-r",
            "old_session",
        ]));
        let bare_cmd = bare_and_resume.format_command("new_session");
        assert_eq!(bare_cmd, "hya --yolo --bare --resume new_session");
        let reparsed = Cli::try_parse_from(bare_cmd.split_whitespace()).unwrap();
        assert!(validate_flag_caps(&reparsed, "hya", FlagCaps::FULL_RUNTIME).is_ok());
        assert_eq!(reparsed.resume.as_deref(), Some("new_session"));

        let cli_http = parse_cli(&[
            "hya",
            "--profile",
            "work",
            "-m",
            "openai/gpt-5",
            "attach",
            "http://127.0.0.1:8080/",
            "--web-port",
            "4100",
            "-c",
        ]);
        let Command::Attach(args_http) = cli_http.command.as_ref().unwrap() else {
            panic!("expected attach");
        };
        let target_http = resolve_attach_target(args_http).unwrap();
        let spec_http = ResumeLaunchSpec::from_attach_cli(&cli_http, args_http, &target_http);
        let http_cmd = spec_http.format_command("hysec_http");
        assert_eq!(
            http_cmd,
            "hya --profile work --model openai/gpt-5 attach http://127.0.0.1:8080 --resume hysec_http"
        );
        let reparsed = Cli::try_parse_from(http_cmd.split_whitespace()).unwrap();
        assert!(crate::cli_args::reject_bare_only_flags(&reparsed).is_ok());
        assert!(validate_flag_caps(&reparsed, "hya attach", FlagCaps::ATTACH).is_ok());

        for secret_target in [
            "hya://relay.example.com:8766/room123#supersecretpsk",
            "hya+insecure://127.0.0.1:8766/room123#supersecretpsk",
            "http://user:supersecret@127.0.0.1:8080",
            "http://bearertoken@127.0.0.1:8080",
            "https://hya.example.com:8443?token=supersecret",
            "https://hya.example.com:8443#supersecret",
        ] {
            let cli_secret = parse_cli(&["hya", "attach", secret_target]);
            let Command::Attach(args_secret) = cli_secret.command.as_ref().unwrap() else {
                panic!("expected attach");
            };
            let target_secret = resolve_attach_target(args_secret).unwrap();
            let spec_secret =
                ResumeLaunchSpec::from_attach_cli(&cli_secret, args_secret, &target_secret);
            let cmd = spec_secret.format_command("hysec_sec");
            assert_eq!(cmd, "hya attach --resume hysec_sec", "for {secret_target}");
            assert!(!cmd.contains("supersecret"));
            assert!(!cmd.contains("bearertoken"));
            assert!(!cmd.contains("hya://"));
            assert!(!cmd.contains("hya+insecure://"));
        }

        let cli_relay_opts = parse_cli(&[
            "hya",
            "attach",
            "hya://relay.example.com:8766/room123#pskvalue",
            "--transport",
            "ws",
            "--ca",
            "/tmp/my ca/root.pem",
        ]);
        let Command::Attach(args_relay_opts) = cli_relay_opts.command.as_ref().unwrap() else {
            panic!("expected attach");
        };
        let target_relay_opts = resolve_attach_target(args_relay_opts).unwrap();
        let spec_relay_opts =
            ResumeLaunchSpec::from_attach_cli(&cli_relay_opts, args_relay_opts, &target_relay_opts);
        let relay_cmd = spec_relay_opts.format_command("hysec_relay");
        assert_eq!(
            relay_cmd,
            "hya attach --transport ws --ca '/tmp/my ca/root.pem' --resume hysec_relay"
        );
        assert!(!relay_cmd.contains("pskvalue"));
        assert!(!relay_cmd.contains("room123"));

        let cli_stdin = parse_cli(&["hya", "attach", "-", "--transport", "grpc"]);
        let Command::Attach(args_stdin) = cli_stdin.command.as_ref().unwrap() else {
            panic!("expected attach");
        };
        let target_stdin = resolve_attach_target(args_stdin).unwrap();
        let spec_stdin = ResumeLaunchSpec::from_attach_cli(&cli_stdin, args_stdin, &target_stdin);
        assert_eq!(
            spec_stdin.format_command("hysec_in"),
            "hya attach - --transport grpc --resume hysec_in"
        );
    }

    #[test]
    fn exit_metadata_hint_gating_cleanup_and_log_redaction() {
        let spec = ResumeLaunchSpec {
            yolo: true,
            ..Default::default()
        };

        let archive = parse_exit_metadata(
            r#"{"session_id":"hysec_01J","resumable":true,"exit_mode":"archive"}"#,
        )
        .unwrap();
        assert_eq!(
            format_exit_resume_hint(&spec, &archive).as_deref(),
            Some("Resume this session with:\nhya --yolo --resume hysec_01J\n")
        );

        let bg = parse_exit_metadata(
            r#"{"session_id":"hysec_02J","resumable":true,"exit_mode":"background"}"#,
        )
        .unwrap();
        assert_eq!(
            format_exit_resume_hint(&spec, &bg).as_deref(),
            Some("Resume this session with:\nhya --yolo --resume hysec_02J\n")
        );

        for rejected in [
            r#"{"session_id":"hysec_03J","resumable":false,"exit_mode":"archive"}"#,
            r#"{"session_id":"hysec_04J","resumable":true,"exit_mode":"signal"}"#,
            r#"{"session_id":null,"resumable":true,"exit_mode":"archive"}"#,
            r#"{"session_id":"bad\nid","resumable":true,"exit_mode":"archive"}"#,
            r#"{"session_id":"hya://x/r#secret","resumable":true,"exit_mode":"archive"}"#,
        ] {
            let meta = parse_exit_metadata(rejected).unwrap();
            assert_eq!(format_exit_resume_hint(&spec, &meta), None, "{rejected}");
        }

        assert_eq!(parse_exit_metadata("not json"), None);
        assert_eq!(parse_exit_metadata(r#"{"resumable":"yes"}"#), None);
        assert_eq!(parse_exit_metadata(""), None);

        let dir = tempfile::tempdir().unwrap();
        let exit_path = dir.path().join("exit.json");
        assert!(std::fs::read_to_string(&exit_path).is_err());
        std::fs::write(&exit_path, "{}").unwrap();
        assert!(exit_path.exists());
        {
            let _guard = CleanupFile(&exit_path);
        }
        assert!(!exit_path.exists());

        let secret_meta = parse_exit_metadata(
            r#"{"session_id":"hya://relay.example/room#TOP_SECRET_PSK","resumable":true,"exit_mode":"archive"}"#,
        )
        .unwrap();
        let outcome: Result<TuiRunOutcome> = Ok(TuiRunOutcome::Exited(0, Some(secret_meta)));
        let line = format_frontends_stopped_log(&outcome);
        assert_eq!(
            line,
            "hya: frontends stopped (exit_code=0, has_exit_metadata=true)"
        );
        assert!(!line.contains("TOP_SECRET_PSK"));
        assert!(!line.contains("hya://"));

        let empty_outcome: Result<TuiRunOutcome> = Ok(TuiRunOutcome::Exited(130, None));
        assert_eq!(
            format_frontends_stopped_log(&empty_outcome),
            "hya: frontends stopped (exit_code=130, has_exit_metadata=false)"
        );

        let sanitized =
            sanitize_url_for_log("https://user:pass-secret@example.test:8443/api?token=qsec#fsec");
        assert_eq!(sanitized, "https://example.test:8443/api");
        assert!(!sanitized.contains("pass-secret"));
        assert!(!sanitized.contains("qsec"));
        assert!(!sanitized.contains("fsec"));
        assert_eq!(
            sanitize_url_for_log("hya://relay.example/room#psk"),
            "<redacted-url>"
        );
    }

    #[test]
    fn parse_reload_preserves_draft_and_reason() {
        let (argv, draft, reason) = parse_reload(
            r#"{"argv":["--session","hysec_1"],"draft":{"text":"hi","cursor":2},"reason":"update"}"#,
        )
        .unwrap();
        assert_eq!(argv, vec!["--session", "hysec_1"]);
        assert_eq!(draft, Some(json!({"text": "hi", "cursor": 2})));
        assert_eq!(reason.as_deref(), Some("update"));

        let (_, _, unknown) =
            parse_reload(r#"{"argv":["--session","hysec_2"],"reason":"bogus"}"#).unwrap();
        assert_eq!(unknown, None);
    }

    #[test]
    fn current_web_paths_exec_upgrade_state_and_tui_prefix_resolution() {
        let root = tempfile::tempdir().unwrap();
        let rel_old = root.path().join("lib/hya/releases/0.64.0-aaa");
        let rel_new = root.path().join("lib/hya/releases/0.65.0-bbb");
        for rel in [&rel_old, &rel_new] {
            std::fs::create_dir_all(rel.join("bin")).unwrap();
            std::fs::create_dir_all(rel.join("lib/hya/bin")).unwrap();
            std::fs::create_dir_all(rel.join("lib/hya/tui/src")).unwrap();
            std::fs::create_dir_all(rel.join("lib/hya/tui-web/dist/web")).unwrap();
            std::fs::write(rel.join("bin/hya"), b"bin").unwrap();
            std::fs::write(rel.join("lib/hya/bin/bun"), b"bun").unwrap();
            std::fs::write(rel.join("lib/hya/tui/src/main.ts"), b"// tui").unwrap();
            std::fs::write(rel.join("lib/hya/tui-web/dist/web/index.html"), b"<html/>").unwrap();
        }
        let current = root.path().join("lib/hya/current");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&rel_new, &current).unwrap();

        let resolved = resolve_web_current_paths(
            Some(&current),
            &rel_old.join("lib/hya/bin/bun"),
            &rel_old.join("lib/hya/tui"),
            Some(&rel_old.join("bin/hya")),
            false,
            false,
            false,
        );
        assert_eq!(
            resolved.static_dir,
            Some(current.join("lib/hya/tui-web/dist/web"))
        );
        assert_eq!(resolved.tab_bun, current.join("lib/hya/bin/bun"));
        assert_eq!(
            resolved.tab_tui_entry,
            current.join("lib/hya/tui/src/main.ts")
        );
        assert_eq!(resolved.tab_hya, Some(current.join("bin/hya")));

        // Respects explicit env overrides
        let overridden = resolve_web_current_paths(
            Some(&current),
            Path::new("/custom/bun"),
            Path::new("/custom/tui"),
            Some(&rel_old.join("bin/hya")),
            true,
            true,
            true,
        );
        assert_eq!(overridden.static_dir, None);
        assert_eq!(overridden.tab_bun, PathBuf::from("/custom/bun"));
        assert_eq!(
            overridden.tab_tui_entry,
            PathBuf::from("/custom/tui/src/main.ts")
        );

        // Exec upgrade target only fires when active_release_root != self_release_root
        assert_eq!(
            exec_upgrade_target(Some(&rel_old), Some(&rel_new)),
            Some(rel_new.join("bin/hya"))
        );
        assert_eq!(exec_upgrade_target(Some(&rel_new), Some(&rel_new)), None);
        assert_eq!(exec_upgrade_target(None, None), None);

        // Re-resolving TUI prefix updates bun and entry script from active_root
        let old_prefix = vec![
            OsString::from(rel_old.join("lib/hya/bin/bun")),
            OsString::from("--config=/dev/null"),
            OsString::from(rel_old.join("lib/hya/tui/src/main.ts")),
        ];
        let (next_prefix, next_dir) = resolve_active_tui_prefix(
            Some(&rel_new),
            &old_prefix,
            &rel_old.join("lib/hya/tui"),
            false,
            false,
        );
        assert_eq!(next_dir, rel_new.join("lib/hya/tui"));
        assert_eq!(
            next_prefix[0],
            OsString::from(rel_new.join("lib/hya/bin/bun"))
        );
        assert_eq!(
            next_prefix[2],
            OsString::from(rel_new.join("lib/hya/tui/src/main.ts"))
        );

        // FrontendExecState persists with 0600 and is deleted when consumed
        let state = FrontendExecState {
            argv: vec![
                "--server".into(),
                "http://127.0.0.1:4096".into(),
                "--hya".into(),
                "/old/hya".into(),
                "--server-ready-file".into(),
                "/tmp/old-ready.json".into(),
                "--web-status-file".into(),
                "/tmp/old-web.json".into(),
                "--session".into(),
                "hysec_9".into(),
            ],
            draft: Some(json!({"text": "draft text", "cursor": 4})),
            reason: Some("update".into()),
        };
        let state_path = write_frontend_exec_state(&state).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&state_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let consumed = take_frontend_exec_state_from(&state_path).unwrap();
        assert_eq!(consumed, state);
        assert!(!state_path.exists());
        assert_eq!(take_frontend_exec_state_from(&state_path), None);

        // Arg rewriting replaces stale --hya & --web-status-file and drops --server-ready-file
        let rewritten = rewrite_exec_tui_args(
            &consumed.argv,
            Path::new("/new/hya"),
            Path::new("/tmp/new-web.json"),
        );
        assert_eq!(
            rewritten,
            vec![
                OsString::from("--server"),
                OsString::from("http://127.0.0.1:4096"),
                OsString::from("--hya"),
                OsString::from("/new/hya"),
                OsString::from("--web-status-file"),
                OsString::from("/tmp/new-web.json"),
                OsString::from("--session"),
                OsString::from("hysec_9"),
            ]
        );
    }
}
