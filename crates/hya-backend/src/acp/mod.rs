//! ACP v1 stdio frontend to the local database's backend.
use crate::daemon;
use agent_client_protocol::{
    Client, ConnectTo, Error, Result, Stdio,
    schema::ProtocolVersion,
    v1::{ConnectionTo, Responder, schema as acp},
};
use base64::Engine as _;
use futures::{
    FutureExt, StreamExt,
    future::{BoxFuture, poll_fn},
    stream::BoxStream,
};
use hya_api::{
    sdk::{Sdk, SdkError, SessionMirror},
    v2 as pb,
};
use hya_app::app::config;
use hya_app::app::pending::{QuestionInfo, QuestionOption};
use hya_engine::engine::SessionEngine;
use hya_server::server::{
    ACP_SESSION_DEFAULTS_PATH, AcpSessionDefaultsRequest, AcpSessionDefaultsResponse,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
    process::Stdio as ProcStdio,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    task::Poll,
    time::Duration,
};
use tokio::{net::UnixListener, process::Command, sync::Notify};
use tokio_util::{
    sync::{CancellationToken, DropGuard},
    task::TaskTracker,
};

use acp::*;
use pb::{
    ApprovalScope as ASc, AuthStatus, FinishReason, InteractionType,
    PermissionGroupDecision as PGD, Role, TodoStatus, ToolExecutionState as TES, TurnState,
    respond_interaction_request::Response as R, stream_event::Payload as P,
};

mod recovery;

type Editor = ConnectionTo<Client>;
type Live<'a> = BoxStream<'a, std::result::Result<pb::StreamFrame, SdkError>>;
type SdkRes<T> = std::result::Result<T, SdkError>;
const TUI_COMMANDS: [&str; 4] = ["help", "model", "clear", "sessions"];
const TURN_POLL: Duration = Duration::from_millis(350);
const BUSY_MS: [u64; 10] = [100, 150, 250, 400, 600, 800, 1000, 1000, 1000, 1000];
const BUSY_ADMISSION_TIMEOUT: Duration = Duration::from_secs(10);
const GROUP_ALLOW: [(&str, &str, ASc); 4] = [
    ("allow_step", "Allow for this step", ASc::Step),
    ("allow_turn", "Allow for this turn", ASc::Turn),
    ("allow_session", "Allow for this session", ASc::Session),
    ("allow_always", "Always allow", ASc::Always),
];

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
fn ne(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_owned())
}
fn js<'a>(v: Option<&'a Value>, k: &str) -> Option<&'a str> {
    v.and_then(|v| v[k].as_str())
}
fn inv(m: impl Into<String>) -> Error {
    Error::invalid_params().data(m.into())
}
fn is_auth_required(e: &Error) -> bool {
    e.code == Error::auth_required().code
}
/// A failed turn. A provider can fail without a cause, so the JSON-RPC
/// message falls back to a generic one rather than going out empty.
fn failed_turn(code: String, msg: String) -> Error {
    if code == "provider_auth" {
        let hint = "Configure the provider or run `hya auth login <provider>` in a terminal.";
        return Error::auth_required().data(json!({"code": code, "message": msg, "hint": hint}));
    }
    let msg = if msg.trim().is_empty() {
        "Turn failed without an error message".to_owned()
    } else {
        msg
    };
    Error::new(-32011, msg).data(json!({"code": code}))
}
/// `-32012`: a valid MCP server from `mcpServers` could not start. The daemon's
/// message names the server and the failing phase; malformed input stays `-32602`.
fn peers(e: &anyhow::Error) -> Error {
    match e.downcast_ref::<tonic::Status>() {
        Some(s) if s.code() == tonic::Code::Unavailable => {
            Error::new(-32012, s.message()).data(json!({"code": "mcp_startup_failed"}))
        }
        Some(status) => inv(status.message()),
        None => inv(e.to_string()),
    }
}
fn unk(id: &str) -> Error {
    Error::new(-32002, "Unknown session").data(json!({"sessionId": id}))
}
fn miss(c: &str) -> bool {
    matches!(c, "session_not_found" | "invalid_argument")
}
fn api(e: SdkError) -> Error {
    match e {
        SdkError::Api { ref code, .. } if code == "session_busy" => {
            Error::new(-32010, "Session is busy")
        }
        SdkError::Api { code, message } if code == "invalid_argument" => inv(message),
        other => Error::into_internal_error(other),
    }
}
fn ok<T>(r: SdkRes<T>) -> Result<T> {
    r.map_err(api)
}
fn sok<T>(id: &str, r: SdkRes<T>) -> Result<T> {
    match r {
        Err(SdkError::Api { code, .. }) if miss(&code) => Err(unk(id)),
        other => ok(other),
    }
}
fn roots_error(e: SdkError) -> Error {
    match e {
        SdkError::Api { code, message } if code == "project_untrusted" => inv(message),
        other => api(other),
    }
}
fn roots_session_result<T>(id: &str, r: SdkRes<T>) -> Result<T> {
    match r {
        Err(SdkError::Api { code, .. }) if code == "session_not_found" => Err(unk(id)),
        other => other.map_err(roots_error),
    }
}
fn ev_of(f: pb::StreamFrame) -> Option<pb::StreamEvent> {
    match f.frame {
        Some(pb::stream_frame::Frame::Event(e)) => Some(e),
        _ => None,
    }
}
fn wants_of(c: &ClientCapabilities) -> u8 {
    let sc = c.session.as_ref();
    let e = u8::from(c.elicitation.as_ref().is_some_and(|x| x.form.is_some()));
    let co = u8::from(sc.is_some_and(|s| s.compaction.is_some()));
    let n = u8::from(sc.is_some_and(|s| s.notices.is_some()));
    e | (co << 1) | (n << 2)
}
async fn paginate<T, R, Fut: std::future::Future<Output = SdkRes<R>>>(
    mut f: impl FnMut(pb::PageRequest) -> Fut,
    mut ex: impl FnMut(R) -> (Vec<T>, Option<pb::PageInfo>),
) -> Result<Vec<T>> {
    let (mut out, mut cursor) = (Vec::new(), String::new());
    loop {
        let (items, info) = ex(ok(f(pb::PageRequest { cursor, limit: 500 }).await)?);
        out.extend(items);
        let Some(n) = info.filter(|n| n.has_more) else {
            return Ok(out);
        };
        cursor = n.next_cursor;
    }
}
async fn usable_models(sdk: &Sdk) -> Result<Vec<pb::ModelSummary>> {
    let mut models = paginate(
        |p| async move { sdk.list_models(&p).await },
        |r| (r.models, r.page),
    )
    .await?;
    models.retain(|m| {
        matches!(
            AuthStatus::try_from(m.auth),
            Ok(AuthStatus::Credentialed | AuthStatus::NotApplicable)
        )
    });
    Ok(models)
}

/// Terminal sign-in methods for the providers declared in `models.toml` that lack a
/// usable credential. A declared provider is `Unauthenticated` when it has no credential
/// source. Local runtimes, declared or found by local discovery, need no credential.
fn sign_in_methods(
    declared: &HashSet<String>,
    providers: Vec<pb::ProviderSummary>,
) -> impl Iterator<Item = AuthMethod> + '_ {
    providers.into_iter().filter_map(move |p| {
        (declared.contains(&p.id)
            && !config::is_local_provider(&p.id)
            && matches!(
                AuthStatus::try_from(p.auth),
                Ok(AuthStatus::Unauthenticated
                    | AuthStatus::AuthRequired
                    | AuthStatus::AuthRejected)
            ))
        .then(|| {
            AuthMethod::Terminal(
                AuthMethodTerminal::new(format!("login:{}", p.id), format!("Sign in to {}", p.id))
                    .args(vec!["--login".into(), p.id]),
            )
        })
    })
}

fn auth_snapshot(models: &[pb::ModelSummary], saved: Vec<String>) -> AuthStatusResponse {
    let state = if models.is_empty() {
        AuthState::Unauthenticated
    } else if models
        .iter()
        .any(|m| m.auth == AuthStatus::Credentialed as i32)
    {
        AuthState::Authenticated
    } else {
        AuthState::NotRequired
    };
    // ListProviderAuth returns only sorted provider IDs, never the credentials.
    AuthStatusResponse::new(state).accounts(saved.into_iter().map(AuthAccount::new).collect())
}

// A daemon handoff can retire a pooled HTTP connection while ACP is waiting
// for a turn. Only repeat observations. A prompt, approval or cancellation
// may already have been applied even when its response never arrived.
async fn read_during_turn<T, F: std::future::Future<Output = SdkRes<T>>>(
    mut read: impl FnMut() -> F,
) -> SdkRes<T> {
    let mut delays = [50, 100, 200].into_iter();
    loop {
        let result = read().await;
        // reqwest reports a truncated HTTP body as Decode. Malformed JSON
        // is a separate SdkError::StreamDecode and must surface immediately.
        if let Err(SdkError::Http(e)) = &result
            && (e.is_connect() || e.is_request() || e.is_body() || e.is_decode() || e.is_timeout())
            && let Some(ms) = delays.next()
        {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            continue;
        }
        return result;
    }
}

async fn next_events(
    sdk: &Sdk,
    id: &str,
    since: u64,
) -> SdkRes<Option<(u64, Vec<pb::StreamEvent>)>> {
    let p = sdk.list_events(id, since).await?;
    Ok((p.next_seq > since).then_some((p.next_seq, p.events)))
}

fn defaults_http() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30))
        .build()
}
/// Whether the daemon at `url` has the session-defaults route. `hya acp` also accepts
/// daemons from before it; those answer 404 for the path.
async fn serves_session_defaults(url: &str) -> reqwest::Result<bool> {
    let probe = defaults_http()?
        .get(format!("{url}{ACP_SESSION_DEFAULTS_PATH}"))
        .send()
        .await?;
    Ok(probe.status() != reqwest::StatusCode::NOT_FOUND)
}
async fn session_defaults(
    url: &str,
    req: &AcpSessionDefaultsRequest,
) -> Result<AcpSessionDefaultsResponse> {
    let response = defaults_http()
        .map_err(Error::into_internal_error)?
        .post(format!("{url}{ACP_SESSION_DEFAULTS_PATH}"))
        .json(req)
        .send()
        .await
        .map_err(Error::into_internal_error)?;
    if !response.status().is_success() {
        let status = response.status();
        let body = response.json::<Value>().await.unwrap_or_default();
        let error = &body["error"];
        // A missing route answers 404 without the API's error body.
        if status == reqwest::StatusCode::NOT_FOUND && error.is_null() {
            return Err(Error::method_not_found().data(
                "the running hya daemon is older than this `hya acp` and does not serve `session/options`; run `hya server restart` for this database",
            ));
        }
        return Err(api(SdkError::Api {
            code: error["code"].as_str().unwrap_or_default().into(),
            message: error["message"]
                .as_str()
                .map_or_else(|| status.to_string(), str::to_owned),
        }));
    }
    response
        .json::<AcpSessionDefaultsResponse>()
        .await
        .map_err(Error::into_internal_error)
}

async fn checked_cwd(cwd: &Path) -> Result<PathBuf> {
    let bad = || inv("cwd must be an existing absolute directory");
    cwd.is_absolute().then_some(()).ok_or_else(bad)?;
    let canon = tokio::fs::canonicalize(cwd).await.map_err(|_| bad())?;
    tokio::fs::metadata(&canon)
        .await
        .is_ok_and(|m| m.is_dir())
        .then_some(())
        .ok_or_else(bad)?;
    hya_app::app::config::preflight_trust(&canon, None).map_err(|e| inv(e.to_string()))?;
    Ok(canon)
}

fn session_instructions(prompt: SystemPrompt) -> Result<String> {
    if prompt.mode != SystemPromptMode::Append {
        return Err(inv("systemPrompt only supports append mode"));
    }
    let blocks = prompt
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::Text(block) => Ok(block.text.as_str()),
            _ => Err(inv("systemPrompt content must contain only text blocks")),
        })
        .collect::<Result<Vec<_>>>()?;
    let text = blocks.join("\n\n");
    SessionEngine::validate_session_instructions(Some(&text)).map_err(|e| inv(e.to_string()))?;
    Ok(text)
}

fn validate_initial_options(initial: &[InitialSessionConfigOption]) -> Result<()> {
    let mut seen = HashSet::new();
    for option in initial {
        if !seen.insert(&option.config_id) {
            return Err(inv(format!(
                "duplicate config option `{}`",
                option.config_id.0
            )));
        }
    }
    Ok(())
}

#[derive(Default)]
struct Config(
    Vec<pb::PermissionModeSummary>,
    Vec<pb::ModelSummary>,
    String,
    String,
    String,
);
impl Config {
    async fn read(sdk: &Sdk, s: &pb::SessionInfo) -> Result<Self> {
        let modes = ok(sdk.list_session_permission_modes(&s.id).await)?.modes;
        let models = usable_models(sdk).await?;
        let mut c = Self(modes, models, String::new(), String::new(), String::new());
        c.follow(s);
        Ok(c)
    }
    fn follow(&mut self, s: &pb::SessionInfo) {
        self.2.clone_from(&s.permission_mode);
        self.set_model(s.model.as_ref());
    }
    fn set_model(&mut self, model: Option<&pb::ModelRef>) {
        match model {
            Some(m) => {
                self.3 = format!("{}/{}", m.provider_id, m.model_id);
                self.4.clone_from(&m.variant);
            }
            None => {
                self.3.clear();
                self.4.clear();
            }
        }
    }
    fn cur(&self) -> Option<&pb::ModelSummary> {
        self.1.iter().find(|m| m.id == self.3)
    }
    fn model_ref(&self) -> Option<String> {
        (!self.3.is_empty())
            .then(|| ne(&self.4).map_or_else(|| self.3.clone(), |e| format!("{}#{e}", self.3)))
    }
    fn views(&self) -> (SessionModeState, Vec<SessionConfigOption>) {
        use SessionConfigOption as O;
        use SessionConfigOptionCategory as C;
        use SessionConfigSelectOption as S;
        let (mut ms, mut sm, mut md) = (Vec::new(), Vec::new(), Vec::new());
        for m in &self.0 {
            let d = ne(&m.description);
            ms.push(SessionMode::new(m.id.clone(), m.title.clone()).description(d.clone()));
            sm.push(S::new(m.id.clone(), m.title.clone()).description(d));
        }
        if self.cur().is_none() && !self.3.is_empty() {
            md.push(S::new(self.3.clone(), self.3.clone()));
        }
        for m in &self.1 {
            let n = if m.display_name.is_empty() {
                &m.id
            } else {
                &m.display_name
            };
            md.push(S::new(m.id.clone(), n.clone()).description(m.id.clone()));
        }
        let mut opts = vec![
            O::select("mode", "Mode", self.2.clone(), sm).category(C::Mode),
            O::select("model", "Model", self.3.clone(), md).category(C::Model),
        ];
        let eff = self.cur().map_or(&[][..], |m| &m.reasoning_variants);
        if !eff.is_empty() {
            let mut ch = vec![S::new("default", "default")];
            for e in eff {
                ch.push(S::new(e.clone(), e.clone()));
            }
            let cur = ne(&self.4).unwrap_or_else(|| "default".into());
            if cur != "default" && !eff.iter().any(|e| e == &cur) {
                ch.push(S::new(cur.clone(), cur.clone()));
            }
            opts.push(O::select("effort", "Thinking effort", cur, ch).category(C::ThoughtLevel));
        }
        (SessionModeState::new(self.2.clone(), ms), opts)
    }
    fn update(
        &self,
        sid: &str,
        id: &str,
        val: &SessionConfigOptionValue,
    ) -> Result<pb::UpdateSessionRequest> {
        let u = || inv(format!("unknown value for `{id}`"));
        let v = val.as_value_id().ok_or_else(u)?.0.as_ref();
        let mut req = pb::UpdateSessionRequest {
            session: sid.into(),
            ..Default::default()
        };
        let mr = |m: &str, e: &str| ne(e).map_or_else(|| m.into(), |e| format!("{m}#{e}"));
        let eff = self.cur().map_or(&[][..], |m| &m.reasoning_variants);
        match id {
            "mode" if self.0.iter().any(|m| m.id == v) => req.permission_mode = Some(v.into()),
            "model" if v == self.3 => req.model = Some(mr(v, &self.4)),
            "model" => {
                let m = self.1.iter().find(|m| m.id == v).ok_or_else(u)?;
                let carry = !m.reasoning_variants.is_empty() && !self.4.is_empty();
                req.model = Some(mr(v, if carry { &self.4 } else { "" }));
            }
            "effort" if v == "default" => req.model = Some(mr(&self.3, "")),
            "effort"
                if eff.iter().any(|e| e == v)
                    || (!eff.is_empty()
                        && crate::provider::ReasoningEffort::parse(v).is_some()) =>
            {
                req.model = Some(mr(&self.3, v));
            }
            "mode" | "effort" => return Err(u()),
            _ => return Err(inv(format!("unknown config option `{id}`"))),
        }
        Ok(req)
    }
}

struct SessionSnapshot {
    additional_roots: Vec<String>,
    permission_mode: String,
    model: Option<String>,
    instructions: Option<String>,
}

impl SessionSnapshot {
    fn capture(info: &pb::SessionInfo, cfg: &Config) -> Self {
        Self {
            additional_roots: info.additional_roots.clone(),
            permission_mode: cfg.2.clone(),
            model: cfg.model_ref(),
            instructions: info.instructions.clone(),
        }
    }

    async fn restore(self, sdk: &Sdk, id: &str, info: &pb::SessionInfo, cfg: &Config) {
        if info.additional_roots != self.additional_roots {
            let _ = sdk
                .update_session(pb::UpdateSessionRequest {
                    session: id.into(),
                    additional_roots: Some(pb::AdditionalRoots {
                        roots: self.additional_roots,
                    }),
                    ..Default::default()
                })
                .await;
        }
        if cfg.2 != self.permission_mode && !self.permission_mode.is_empty() {
            let _ = sdk
                .update_session(pb::UpdateSessionRequest {
                    session: id.into(),
                    permission_mode: Some(self.permission_mode),
                    ..Default::default()
                })
                .await;
        }
        if cfg.model_ref() != self.model {
            let _ = sdk
                .update_session(pb::UpdateSessionRequest {
                    session: id.into(),
                    model: Some(self.model.unwrap_or_default()),
                    ..Default::default()
                })
                .await;
        }
        if info.instructions != self.instructions {
            let _ = sdk
                .update_session(pb::UpdateSessionRequest {
                    session: id.into(),
                    instructions: Some(pb::SessionInstructionsPatch {
                        text: self.instructions.unwrap_or_default(),
                    }),
                    ..Default::default()
                })
                .await;
        }
    }
}

async fn bridge_mcp(
    lis: UnixListener,
    s: McpServerStdio,
    cwd: PathBuf,
    stop: CancellationToken,
) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let (st, _) = tokio::select! { a = lis.accept() => a?, () = stop.cancelled() => return Ok(()) };
    anyhow::ensure!(
        st.peer_cred()?.uid() == unsafe { libc::geteuid() },
        "unexpected MCP peer"
    );
    let mut cmd = Command::new(&s.command);
    cmd.args(s.args)
        .envs(s.env.into_iter().map(|v| (v.name, v.value)))
        .current_dir(cwd);
    cmd.stdin(ProcStdio::piped())
        .stdout(ProcStdio::piped())
        .stderr(ProcStdio::inherit());
    let mut ch = crate::plugin::child_io::GroupChild::spawn(&mut cmd)
        .with_context(|| format!("start {}", s.command.display()))?;
    let (mut rd, mut wr) = st.into_split();
    let (stdout, stdin) = ch.take_stdio();
    let mut ci = stdin.context("missing MCP input")?;
    let mut co = stdout.context("missing MCP output")?;
    let copied = tokio::select! {
        r = tokio::io::copy(&mut rd, &mut ci) => r,
        r = tokio::io::copy(&mut co, &mut wr) => r,
        r = ch.wait() => { anyhow::ensure!(r?.success(), "MCP server exited non-zero"); return Ok(()); }
        () = stop.cancelled() => Ok(0),
    };
    ch.kill_group()?;
    ch.wait().await?;
    copied?;
    Ok(())
}

fn validate_peers(servers: &[McpServer]) -> Result<()> {
    for srv in servers {
        match srv {
            McpServer::Stdio(s) => {
                if !s.command.is_absolute() {
                    return Err(inv("MCP command must be an absolute path"));
                }
            }
            McpServer::Http(_) | McpServer::Sse(_) => {}
            _ => return Err(inv("unsupported MCP server transport")),
        }
    }
    Ok(())
}

async fn open_peers(
    url: &str,
    cwd: &Path,
    model: String,
    servers: Vec<McpServer>,
    sid: &str,
    temp_chat: bool,
) -> anyhow::Result<(DropGuard, CancellationToken)> {
    let (mut dir, stop, mut peers) = (None, CancellationToken::new(), Vec::new());
    let guard = stop.clone().drop_guard();
    for srv in servers {
        let mut p = pb::SessionMcpPeer::default();
        let (tr, u, hdrs) = match srv {
            McpServer::Stdio(s) => {
                anyhow::ensure!(
                    s.command.is_absolute(),
                    "MCP command must be an absolute path"
                );
                let d = match &dir {
                    Some(d) => d,
                    None => {
                        let mut b = tempfile::Builder::new();
                        b.prefix("hya-acp-")
                            .permissions(std::fs::Permissions::from_mode(0o700));
                        dir.insert(b.tempdir_in("/tmp")?)
                    }
                };
                let sock = d
                    .path()
                    .join(format!("peer-{}", hya_domain::domain::SessionId::new()));
                let lis = UnixListener::bind(&sock)?;
                (p.name, p.socket) = (s.name.clone(), sock.to_string_lossy().into());
                peers.push(p);
                let (cwd, stop, name) = (cwd.to_path_buf(), stop.clone(), s.name.clone());
                tokio::spawn(async move {
                    if let Err(e) = bridge_mcp(lis, s, cwd, stop).await {
                        eprintln!("hya acp: MCP server `{name}`: {e:#}");
                    }
                });
                continue;
            }
            McpServer::Http(s) => {
                p.name = s.name;
                ("http", s.url, s.headers)
            }
            McpServer::Sse(s) => {
                p.name = s.name;
                ("sse", s.url, s.headers)
            }
            _ => anyhow::bail!("unsupported MCP server transport"),
        };
        for h in hdrs {
            p.headers.push(pb::McpHeader {
                name: h.name,
                value: h.value,
            });
        }
        (p.url, p.transport) = (u, tr.into());
        peers.push(p);
    }
    let req = pb::OpenMcpSessionRequest {
        workdir: cwd.to_string_lossy().into(),
        model,
        peers,
        session: sid.into(),
        ephemeral: false,
        temp_chat,
    };
    let mut cli = pb::mcp_client::McpClient::connect(url.to_owned()).await?;
    let mut lease = cli.open_mcp_session(req).await?.into_inner();
    anyhow::ensure!(
        lease.message().await?.is_some(),
        "MCP lease ended before the session was ready"
    );
    let disc = CancellationToken::new();
    let closed = disc.clone();
    tokio::spawn(async move {
        tokio::select! { _ = lease.message() => closed.cancel(), () = stop.cancelled() => {} }
    });
    Ok((guard, disc))
}

/// The daemon serving this database. `hya update` and `hya server restart` replace it with
/// one on a new port, so the URL is re-resolved whenever the cached one stops answering.
#[derive(Default)]
struct Backend {
    spec: Option<daemon::DaemonSpec>,
    url: Mutex<String>,
    /// The daemon at `url` predates `CreateTurnRequest.await_background_work`.
    no_follow: AtomicBool,
}
impl Backend {
    /// The URL of the daemon now serving the database. With `start`, launch one when none
    /// runs (as `hya acp` does at startup); otherwise only adopt a daemon started elsewhere.
    async fn live(&self, start: bool) -> Result<String> {
        let cur = lock(&self.url).clone();
        let Some(spec) = &self.spec else {
            return Ok(cur);
        };
        if crate::discovery::probe(&cur, Duration::from_secs(2)).await {
            return Ok(cur);
        }
        let url = if start {
            daemon::start(spec, daemon::START_WAIT)
                .await
                .map_err(|e| Error::internal_error().data(format!("{e:#}")))?
                .discovery
                .url
        } else {
            crate::discovery::running(&spec.db)
                .await
                .ok_or_else(|| Error::internal_error().data("the hya daemon is not running"))?
                .url
        };
        if *lock(&self.url) != url {
            self.no_follow.store(false, Relaxed);
        }
        lock(&self.url).clone_from(&url);
        Ok(url)
    }
    async fn sdk(&self, dir: &str) -> Result<Sdk> {
        Sdk::for_local_daemon(self.live(true).await?, dir).map_err(Error::into_internal_error)
    }
    /// Only the bound daemon's advertised capability counts: an older daemon
    /// (404 or no `steering` capability) or an unreachable one is unsupported.
    async fn supports_steering(&self) -> bool {
        let Ok(url) = self.live(false).await else {
            return false;
        };
        if url.is_empty() {
            return false;
        }
        let Ok(sdk) = Sdk::for_local_daemon(&url, "") else {
            return false;
        };
        sdk.supports_steering().await
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum SteerTarget {
    Pending,
    Bound(String),
    Closed,
}

/// One admitted ACP prompt, shared with `_session/steering` requests so they
/// bind to the public turn id the prompt actually received.
struct ActivePrompt {
    cancel: CancellationToken,
    stopping: AtomicBool,
    waiting: AtomicBool,
    steerable: AtomicBool,
    target: tokio::sync::watch::Sender<SteerTarget>,
}
impl ActivePrompt {
    fn new(cancel: CancellationToken, steerable: bool) -> Arc<Self> {
        let (target, _) = tokio::sync::watch::channel(SteerTarget::Pending);
        Arc::new(Self {
            cancel,
            stopping: AtomicBool::default(),
            waiting: AtomicBool::default(),
            steerable: AtomicBool::new(steerable),
            target,
        })
    }
    fn bind(&self, turn: &str) {
        self.waiting.store(false, Relaxed);
        if !turn.is_empty() {
            self.target
                .send_replace(SteerTarget::Bound(turn.to_owned()));
        }
    }
    fn close(&self) {
        self.target.send_replace(SteerTarget::Closed);
    }
    fn stopped(&self) -> bool {
        self.stopping.load(Relaxed) || self.cancel.is_cancelled()
    }
}

#[derive(Default)]
struct SteerOrder {
    next: u64,
    serving: u64,
    skipped: HashSet<u64>,
}

/// Advances one ticket in the session's arrival-order steering queue.
struct SteerSlot<'a>(&'a Session);
impl Drop for SteerSlot<'_> {
    fn drop(&mut self) {
        let mut order = lock(&self.0.steer_order);
        order.serving += 1;
        let SteerOrder {
            serving, skipped, ..
        } = &mut *order;
        while skipped.remove(serving) {
            *serving += 1;
        }
        drop(order);
        self.0.steer_wake.notify_waiters();
    }
}

/// Editor MCP servers attached to a session, kept to reattach them on a new daemon.
struct Peers {
    cwd: PathBuf,
    model: String,
    servers: Vec<McpServer>,
    temp: bool,
    lease: Mutex<(String, DropGuard, CancellationToken)>,
}

struct Session {
    backend: Arc<Backend>,
    sdk: Mutex<(String, Arc<Sdk>)>,
    id: String,
    workdir: PathBuf,
    observed: Mutex<(SessionMirror, Updates)>,
    replayed_users: HashSet<String>,
    active: Mutex<Option<Arc<ActivePrompt>>>,
    /// The turn that this open editor admitted and lost with the daemon. The
    /// next prompt looks for its restore before anything is admitted.
    interrupted: Mutex<Option<Interrupted>>,
    /// Written and read under `active`: set once a handler has removed this
    /// session from `Agent::sessions`. No prompt starts on it afterwards.
    closed: AtomicBool,
    steer_order: Mutex<SteerOrder>,
    steer_wake: Notify,
    idle: Arc<Notify>,
    seen: AtomicU64,
    plan_operations: bool,
    stopping: AtomicBool,
    peers: Option<Peers>,
    config: Mutex<Config>,
    commands: Vec<String>,
    /// Offered after cancelling a wait, scoped to this open ACP session.
    stop_target: Mutex<Option<String>>,
    _watch: DropGuard,
}
impl Session {
    fn sdk(&self) -> Arc<Sdk> {
        lock(&self.sdk).1.clone()
    }
    /// Follows the daemon to its current URL. With `peers`, also reattaches editor MCP
    /// servers whenever the daemon URL changes.
    async fn rebind(&self, start: bool, peers: bool) -> Result<()> {
        let url = self.backend.live(start).await?;
        {
            let mut s = lock(&self.sdk);
            if s.0 != url {
                let sdk = Sdk::for_local_daemon(&url, s.1.directory())
                    .map_err(Error::into_internal_error)?;
                *s = (url.clone(), Arc::new(sdk));
            }
        }
        let Some(p) = self.peers.as_ref().filter(|_| peers) else {
            return Ok(());
        };
        let (old, closed) = {
            let l = lock(&p.lease);
            (l.0.clone(), l.2.is_cancelled())
        };
        let gone = || Error::new(-32011, "Session MCP connection closed");
        if old == url {
            return if closed { Err(gone()) } else { Ok(()) };
        }
        let (g, d) = open_peers(
            &url,
            &p.cwd,
            p.model.clone(),
            p.servers.clone(),
            &self.id,
            p.temp,
        )
        .await
        .map_err(|e| gone().data(format!("{e:#}")))?;
        *lock(&p.lease) = (url, g, d);
        Ok(())
    }
    fn wm(&self) -> u64 {
        self.seen.load(Relaxed)
    }
    fn send(&self, c: &Editor, u: SessionUpdate) -> Result<()> {
        c.send_notification(SessionNotification::new(self.id.clone(), u))
    }
    fn cancel(&self) {
        if let Some(t) = lock(&self.active).as_ref() {
            t.stopping.store(true, Relaxed);
            t.cancel.cancel();
        }
    }
    /// For a handler that removed this session from `Agent::sessions`: a
    /// request that would start a prompt on it from now on finds it unknown.
    fn close(&self) {
        let active = lock(&self.active);
        self.closed.store(true, Relaxed);
        drop(active);
        self.cancel();
    }
    fn is_closed(&self) -> bool {
        let _active = lock(&self.active);
        self.closed.load(Relaxed)
    }
    /// Makes `prompt` the session's prompt unless one is active (`false`).
    fn install(&self, prompt: &Arc<ActivePrompt>) -> Result<bool> {
        let mut active = lock(&self.active);
        if self.closed.load(Relaxed) {
            return Err(unk(&self.id));
        }
        if active.is_some() {
            return Ok(false);
        }
        *active = Some(prompt.clone());
        Ok(true)
    }
    fn active_prompt(&self) -> Option<Arc<ActivePrompt>> {
        lock(&self.active).clone()
    }
    fn next_steer_ticket(&self) -> u64 {
        let mut order = lock(&self.steer_order);
        let ticket = order.next;
        order.next += 1;
        ticket
    }
    async fn begin_steer<'a>(
        &'a self,
        ticket: u64,
        cancel: &CancellationToken,
    ) -> Result<SteerSlot<'a>> {
        loop {
            let notified = self.steer_wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if lock(&self.steer_order).serving == ticket {
                return Ok(SteerSlot(self));
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    let mut order = lock(&self.steer_order);
                    if order.serving == ticket {
                        return Ok(SteerSlot(self));
                    }
                    order.skipped.insert(ticket);
                    self.steer_wake.notify_waiters();
                    return Err(Error::request_cancelled());
                }
                () = &mut notified => {}
            }
        }
    }
    // Idle streaming, waiting and pre-prompt catch-up continue the same load replay.
    fn observe(&self, c: &Editor, ev: pb::StreamEvent) -> Result<()> {
        self.observe_with_wants(c, 0, ev)
    }
    fn observe_with_wants(&self, c: &Editor, w: u8, ev: pb::StreamEvent) -> Result<()> {
        self.observe_event(c, w, ev, false)
    }
    fn resync_observed(&self) {
        let (mirror, _) = &mut *lock(&self.observed);
        let f = pb::stream_frame::Frame::Resync(pb::ResyncFrame {
            last_seq: mirror.last_seq,
        });
        mirror.apply(&pb::StreamFrame { frame: Some(f) });
    }
    fn observe_event(&self, c: &Editor, w: u8, ev: pb::StreamEvent, waiting: bool) -> Result<()> {
        if ev.seq != 0 && ev.seq <= self.wm() {
            return Ok(());
        }
        if (ev.session.is_empty() || ev.session == self.id)
            && (w & 4) != 0
            && let Some(P::ExtensionEvent(x)) = &ev.payload
            && let Some(n) = effort_fallback_notice(x)
        {
            self.send(c, SessionUpdate::Notice(n))?;
        }
        if ev.session.is_empty() || ev.session == self.id {
            let (mirror, updates) = &mut *lock(&self.observed);
            // A new turn no longer needs the preceding turn's message bodies or offsets.
            if let Some(P::MessageStarted(m)) = &ev.payload
                && m.role == Role::User as i32
                && mirror.message(&m.message).is_none()
            {
                // Older replayed prompts must neither clear offsets nor replace
                // the latest user message used by busy_turn_id.
                if self.replayed_users.contains(&m.message) {
                    return self.publish(c, &ev);
                }
                *mirror = SessionMirror::default();
                updates.1.clear();
                updates.2.clear();
            }
            let frame = pb::StreamFrame {
                frame: Some(pb::stream_frame::Frame::Event(ev)),
            };
            mirror.apply(&frame);
            let Some(pb::stream_frame::Frame::Event(ev)) = &frame.frame else {
                return Ok(());
            };
            if let Some(msg) = updated_message(mirror, ev) {
                // Consume even hidden chunks so the idle watcher cannot emit them again.
                for update in updates.message(msg) {
                    if waiting {
                        if let Some(progress) = previous_tool_progress(update) {
                            self.send(c, progress)?;
                        }
                    } else {
                        self.send(c, update)?;
                    }
                }
            }
            return self.publish(c, ev);
        }
        self.publish(c, &ev)
    }
    fn publish(&self, c: &Editor, ev: &pb::StreamEvent) -> Result<()> {
        if ev.seq != 0 && ev.seq <= self.wm() {
            return Ok(());
        }
        if ev.session.is_empty() || ev.session == self.id {
            match &ev.payload {
                Some(P::SessionUpdated(u)) => {
                    if let Some(t) = &u.title {
                        self.send(
                            c,
                            SessionUpdate::SessionInfoUpdate(
                                SessionInfoUpdate::new().title(t.clone()),
                            ),
                        )?;
                    }
                    if u.permission_mode.is_some() || u.model.is_some() {
                        let mut cfg = lock(&self.config);
                        if let Some(m) = &u.permission_mode {
                            cfg.2.clone_from(m);
                        }
                        if let Some(m) = &u.model {
                            let (id, ef) = m.split_once('#').unwrap_or((m, ""));
                            (cfg.3, cfg.4) = (id.into(), ef.into());
                        }
                        self.seen.fetch_max(ev.seq, Relaxed);
                        if let Some(m) = &u.permission_mode {
                            self.send(
                                c,
                                SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(m.clone())),
                            )?;
                        }
                        self.send(
                            c,
                            SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(
                                cfg.views().1,
                            )),
                        )?;
                    }
                }
                Some(P::TodoUpdated(t)) => {
                    self.send(c, plan(&t.items, &self.id, self.plan_operations))?;
                }
                _ => {}
            }
        }
        self.seen.fetch_max(ev.seq, Relaxed);
        Ok(())
    }
    fn stop_notice(&self, c: &Editor, w: u8, s: &pb::ServerStopping) -> Result<()> {
        if matches!(s.reason.as_str(), "upgrade" | "handoff") {
            return Ok(());
        }
        if !self.stopping.swap(true, Relaxed) && (w & 4) != 0 {
            let n = Notice::new(NoticeSeverity::Warning, "The hya daemon is stopping")
                .description(&*s.reason);
            self.send(c, SessionUpdate::Notice(n))?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct SessionGateState {
    next: u64,
    serving: u64,
    skipped: HashSet<u64>,
    active: usize,
}

#[derive(Default)]
struct SessionGate {
    state: Mutex<SessionGateState>,
    wake: Notify,
}

struct SessionGateTicket {
    agent: Arc<Agent>,
    id: SessionId,
    gate: Arc<SessionGate>,
    ticket: u64,
    acquired: bool,
}

impl SessionGateTicket {
    async fn acquire(&mut self, cancel: &CancellationToken) -> Result<()> {
        loop {
            if cancel.is_cancelled() {
                return Err(Error::request_cancelled());
            }
            let notified = self.gate.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if lock(&self.gate.state).serving == self.ticket {
                self.acquired = true;
                return Ok(());
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(Error::request_cancelled()),
                () = &mut notified => {}
            }
        }
    }
}

impl Drop for SessionGateTicket {
    fn drop(&mut self) {
        let should_remove = {
            let mut state = lock(&self.gate.state);
            if self.acquired || state.serving == self.ticket {
                state.serving += 1;
                loop {
                    let serving = state.serving;
                    if !state.skipped.remove(&serving) {
                        break;
                    }
                    state.serving += 1;
                }
            } else {
                state.skipped.insert(self.ticket);
            }
            state.active -= 1;
            state.active == 0
        };
        self.gate.wake.notify_waiters();
        if should_remove {
            let mut gates = lock(&self.agent.session_gates);
            if let Some(current) = gates.get(&self.id)
                && Arc::ptr_eq(current, &self.gate)
                && lock(&current.state).active == 0
            {
                gates.remove(&self.id);
            }
        }
    }
}

async fn delete_orphan(sdk: &Sdk, id: &str, shutdown: &CancellationToken) {
    let limit = if shutdown.is_cancelled() {
        Duration::from_millis(500)
    } else {
        Duration::from_secs(2)
    };
    let _ = tokio::time::timeout(limit, sdk.delete_session(id)).await;
}

#[derive(Default)]
struct Agent {
    backend: Arc<Backend>,
    model: Option<String>,
    temp: bool,
    /// The daemon found at startup serves the session-defaults route.
    options: bool,
    client: OnceLock<ClientCapabilities>,
    last_auth: tokio::sync::Mutex<Option<AuthStatusResponse>>,
    sessions: Mutex<HashMap<SessionId, Arc<Session>>>,
    session_gates: Mutex<HashMap<SessionId, Arc<SessionGate>>>,
    shutdown: CancellationToken,
    work: TaskTracker,
}
impl Agent {
    fn reserve_session_gate(self: &Arc<Self>, id: &SessionId) -> SessionGateTicket {
        // Count this ticket before the previous holder can remove the idle gate.
        let mut gates = lock(&self.session_gates);
        let gate = gates.entry(id.clone()).or_default().clone();
        let ticket = {
            let mut state = lock(&gate.state);
            let ticket = state.next;
            state.next += 1;
            state.active += 1;
            ticket
        };
        SessionGateTicket {
            agent: self.clone(),
            id: id.clone(),
            gate,
            ticket,
            acquired: false,
        }
    }
    fn spawn_cancellable<R, F, Fut>(self: &Arc<Self>, rp: Responder<R>, f: F) -> Result<()>
    where
        R: agent_client_protocol::JsonRpcResponse + Send + 'static,
        F: FnOnce(Arc<Self>, CancellationToken) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<R>> + Send,
    {
        let agent = self.clone();
        let cancel = self.shutdown.child_token();
        self.work.spawn(async move {
            let rc = rp.cancellation();
            let run = f(agent, cancel.clone());
            let res = tokio::select! {
                biased;
                () = cancel.cancelled() => Err(Error::request_cancelled()),
                () = rc.cancelled() => {
                    cancel.cancel();
                    Err(Error::request_cancelled())
                }
                r = run => r,
            };
            let _ = rp.respond_with_result(res);
        });
        Ok(())
    }
    fn ready(&self) -> Result<&ClientCapabilities> {
        self.client.get().ok_or_else(Error::invalid_request)
    }
    fn session(&self, id: &SessionId) -> Result<Arc<Session>> {
        self.ready()?;
        lock(&self.sessions)
            .get(id)
            .cloned()
            .ok_or_else(|| unk(&id.0))
    }
    async fn opened_root(&self, id: &SessionId) -> Result<Arc<Session>> {
        self.ready()?;
        // Only root sessions are ever inserted here, and a session's parent is immutable.
        if let Ok(s) = self.session(id) {
            return Ok(s);
        }
        let sdk = self.backend.sdk("").await?;
        root_session(&sdk, &id.0).await?;
        Err(unk(&id.0))
    }
    async fn terminal_auth_methods(&self) -> Result<Vec<AuthMethod>> {
        let declared: HashSet<String> = config::provider_declarations()
            .map_err(|e| Error::internal_error().data(format!("{e:#}")))?
            .into_iter()
            .map(|d| d.id)
            .collect();
        let url = self.backend.live(true).await?;
        let transport = tonic::transport::Endpoint::from_shared(url)
            .map_err(Error::into_internal_error)?
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(30))
            .connect_lazy();
        let mut cli = pb::catalog_client::CatalogClient::new(transport);
        let (mut methods, mut cursor) = (Vec::new(), String::new());
        loop {
            let r = cli
                .list_providers(pb::ListProvidersRequest {
                    page: Some(pb::PageRequest { cursor, limit: 500 }),
                    ..Default::default()
                })
                .await
                .map_err(Error::into_internal_error)?
                .into_inner();
            methods.extend(sign_in_methods(&declared, r.providers));
            let Some(next) = r.page.filter(|p| p.has_more) else {
                return Ok(methods);
            };
            cursor = next.next_cursor;
        }
    }
    async fn read_auth(&self) -> Result<AuthStatusResponse> {
        let url = self.backend.live(true).await?;
        let sdk = Sdk::for_local_daemon(&url, "").map_err(Error::into_internal_error)?;
        let saved = async {
            let transport = tonic::transport::Endpoint::from_shared(url)
                .map_err(Error::into_internal_error)?
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(30))
                .connect_lazy();
            let mut cli = pb::auth_client::AuthClient::new(transport);
            let r = cli
                .list_provider_auth(pb::ListProviderAuthRequest {})
                .await
                .map_err(Error::into_internal_error)?;
            Ok::<_, Error>(r.into_inner().provider_ids)
        };
        let (models, saved) = tokio::try_join!(usable_models(&sdk), saved)?;
        let mut status = auth_snapshot(&models, saved);
        // An explicit offline invocation needs no credentials, even if a daemon
        // shared with another client has credentialed models in its catalog.
        if self.model.as_deref() == Some("hya/offline") {
            status.state = AuthState::NotRequired;
        }
        Ok(status)
    }
    fn auth_status(self: &Arc<Self>, rp: Responder<AuthStatusResponse>) -> Result<()> {
        if let Err(e) = self.ready() {
            return rp.respond_with_error(e);
        }
        let agent = self.clone();
        let cancel = self.shutdown.child_token();
        self.work.spawn(async move {
            let rc = rp.cancellation();
            // Serialize snapshots and their reports so interleaved requests and refreshes
            // cannot overwrite a newer status with an older one.
            let mut last = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    let _ = rp.respond_with_error(Error::request_cancelled());
                    return;
                }
                () = rc.cancelled() => {
                    cancel.cancel();
                    let _ = rp.respond_with_error(Error::request_cancelled());
                    return;
                }
                guard = agent.last_auth.lock() => guard,
            };
            let res = tokio::select! {
                biased;
                () = cancel.cancelled() => Err(Error::request_cancelled()),
                () = rc.cancelled() => {
                    cancel.cancel();
                    Err(Error::request_cancelled())
                }
                r = agent.read_auth() => r,
            };
            match res {
                Ok(status) => {
                    let _ = rp.respond(status.clone());
                    *last = Some(status);
                }
                Err(e) => {
                    let _ = rp.respond_with_error(e);
                }
            }
        });
        Ok(())
    }
    async fn refresh_auth(&self, c: &Editor) {
        let res: Result<()> = async {
            self.ready()?;
            let mut last = self.last_auth.lock().await;
            let status = self.read_auth().await?;
            if last.as_ref() != Some(&status) {
                c.send_notification(
                    AuthStatusUpdateNotification::new(status.state.clone())
                        .accounts(status.accounts.clone()),
                )?;
                *last = Some(status);
            }
            Ok(())
        }
        .await;
        if let Err(e) = res {
            tracing::debug!(%e, "ACP auth status refresh failed");
        }
    }
    async fn initialize(&self, req: InitializeRequest) -> Result<InitializeResponse> {
        let terminal_auth = req.client_capabilities.auth.terminal;
        self.client
            .set(req.client_capabilities)
            .map_err(|_| Error::invalid_request())?;
        let s = SessionCapabilities::new()
            .list(SessionListCapabilities::new())
            .additional_directories(SessionAdditionalDirectoriesCapabilities::new())
            .delete(SessionDeleteCapabilities::new())
            .resume(SessionResumeCapabilities::new())
            .close(SessionCloseCapabilities::new())
            .title(SessionTitleCapabilities::new())
            .archive(SessionArchiveCapabilities::new())
            .status(SessionStatusCapabilities::new())
            .options(self.options.then(SessionOptionsCapabilities::new))
            .system_prompt(SessionSystemPromptCapabilities::new())
            .fork((!self.temp).then(SessionForkCapabilities::new));
        let p = PromptCapabilities::new().image(true).embedded_context(true);
        let m = McpCapabilities::new().http(true).sse(true);
        let caps = AgentCapabilities::new()
            .load_session(true)
            .auth(AgentAuthCapabilities::new().status(AuthStatusCapabilities::new()))
            .prompt_capabilities(p)
            .mcp_capabilities(m)
            .session_capabilities(s);
        let info = Implementation::new("hya", crate::version::VERSION);
        let methods = if terminal_auth {
            self.terminal_auth_methods().await?
        } else {
            Vec::new()
        };
        let response = InitializeResponse::new(ProtocolVersion::V1)
            .agent_info(info)
            .agent_capabilities(caps)
            .auth_methods(methods);
        if self.backend.supports_steering().await {
            let mut meta = serde_json::Map::new();
            meta.insert("steering".into(), json!({"supported": true}));
            return Ok(response.meta(meta));
        }
        Ok(response)
    }
    async fn prompt(
        self: &Arc<Self>,
        req: PromptRequest,
        rp: Responder<PromptResponse>,
        c: Editor,
    ) -> Result<()> {
        let prep: Result<_> = async {
            let s = self.opened_root(&req.session_id).await?;
            let kind = prompt_turn(req.prompt, &s.commands)?;
            if let pb::create_turn_request::Kind::Command(c) = &kind
                && !s.commands.contains(&c.command)
            {
                return Err(inv(format!("/{} is only available in the TUI", c.command)));
            }
            let (wants, cancel) = (
                self.ready().map_or(0, wants_of),
                self.shutdown.child_token(),
            );
            let steerable = lock(&s.interrupted).is_none()
                && matches!(kind, pb::create_turn_request::Kind::Prompt(_));
            let prompt = ActivePrompt::new(cancel.clone(), steerable);
            if !s.install(&prompt)? {
                return Err(Error::new(-32010, "Session is busy"));
            }
            Ok((s, kind, wants, cancel, prompt))
        }
        .await;
        let (s, kind, wants, cancel, prompt) = match prep {
            Ok(v) => v,
            Err(e) => return rp.respond_with_error(e),
        };
        let agent = self.clone();
        self.work.spawn(async move {
            let rc = rp.cancellation();
            let run = async {
                if let pb::create_turn_request::Kind::Command(cmd) = &kind
                    && cmd.command == recovery::COMMAND
                {
                    return recovery::stop(&s, &c, &cmd.arguments, &cancel).await;
                }
                // Reattaching editor MCP servers waits for the daemon to start them.
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Ok(PromptResponse::new(StopReason::Cancelled)),
                    r = s.rebind(true, true) => r?,
                }
                run_turn(&s, c.clone(), kind, wants, &cancel, &prompt).await
            };
            tokio::pin!(run);
            let r = tokio::select! {
                r = &mut run => r,
                () = rc.cancelled() => {
                    prompt.stopping.store(true, Relaxed);
                    cancel.cancel();
                    run.await
                }
            };
            if r.as_ref().is_err_and(is_auth_required) {
                agent.refresh_auth(&c).await;
            }
            if prompt.waiting.load(Relaxed)
                && prompt.stopping.load(Relaxed)
                && r.is_ok()
                && !agent.shutdown.is_cancelled()
                && !s.is_closed()
            {
                recovery::cancelled_wait(&s, &c, wants).await;
            }
            let mut a = lock(&s.active);
            let _ = rp.respond_with_result(r);
            if let Some(p) = a.take() {
                p.close();
            }
            s.idle.notify_waiters();
        });
        Ok(())
    }
    fn steering(
        self: &Arc<Self>,
        params: Value,
        rp: Responder<Value>,
        client: Editor,
    ) -> Result<()> {
        let input = match self.ready().and_then(|_| steer_params(&params)) {
            Ok(input) => input,
            Err(e) => return rp.respond_with_error(e),
        };
        let s = match self.session(&input.session) {
            Ok(s) => s,
            Err(e) => {
                // A child session gets the same rejection as other session methods.
                let agent = self.clone();
                self.work.spawn(async move {
                    let e = agent.opened_root(&input.session).await.err().unwrap_or(e);
                    let _ = rp.respond_with_error(e);
                });
                return Ok(());
            }
        };
        // Bind the prompt identity when the request arrives, not after waiting
        // in the FIFO or probing the daemon: a later prompt must not inherit it.
        let active = s.active_prompt();
        let ticket = s.next_steer_ticket();
        let (agent, cancel) = (self.clone(), self.shutdown.child_token());
        self.work.spawn(async move {
            let rc = rp.cancellation();
            let run = steer_request(&agent, s, ticket, input, active, client, &cancel);
            tokio::pin!(run);
            let result = tokio::select! { biased; () = rc.cancelled() => { cancel.cancel(); run.await } r = &mut run => r };
            let _ = rp.respond_with_result(result);
        });
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    fn open<R: agent_client_protocol::JsonRpcResponse + Send + 'static>(
        self: &Arc<Self>,
        cwd: PathBuf,
        additional_directories: Vec<PathBuf>,
        servers: Vec<McpServer>,
        existing: Option<SessionId>,
        fork: bool,
        do_replay: bool,
        initial: Vec<InitialSessionConfigOption>,
        system_prompt: Option<SystemPrompt>,
        rp: Responder<R>,
        c: Editor,
        mk: impl FnOnce(String, SessionModeState, Vec<SessionConfigOption>) -> R + Send + 'static,
    ) -> Result<()> {
        if let Err(e) = validate_initial_options(&initial) {
            return rp.respond_with_error(e);
        }
        let instructions = match system_prompt.map(session_instructions).transpose() {
            Ok(text) => text,
            Err(e) => return rp.respond_with_error(e),
        };
        if let Err(e) = self.ready() {
            return rp.respond_with_error(e);
        }
        let mut gate = existing.as_ref().map(|id| self.reserve_session_gate(id));
        let agent = self.clone();
        let cancel = self.shutdown.child_token();
        self.work.spawn(async move {
            let rc = rp.cancellation();
            let created = existing.is_none() || fork;
            let res = {
                let run = async {
                    if let Some(gate) = gate.as_mut() {
                        gate.acquire(&cancel).await?;
                    }
                    let opened = agent
                        .build_session(
                            &cwd,
                            additional_directories,
                            servers,
                            existing.as_ref().map(|id| id.0.as_ref()),
                            fork,
                            do_replay,
                            &initial,
                            instructions,
                            &cancel,
                        )
                        .await;
                    if !cancel.is_cancelled()
                        && (existing.is_none() || opened.as_ref().is_err_and(is_auth_required))
                    {
                        tokio::select! {
                            biased;
                            () = cancel.cancelled() => {}
                            () = agent.refresh_auth(&c) => {}
                        }
                    }
                    let opened = opened?;
                    if cancel.is_cancelled() {
                        if created {
                            delete_orphan(&opened.0.sdk(), &opened.0.id, &agent.shutdown).await;
                        }
                        return Err(Error::request_cancelled());
                    }
                    Ok(opened)
                };
                tokio::pin!(run);
                tokio::select! {
                    biased;
                    r = &mut run => r,
                    () = rc.cancelled() => {
                        cancel.cancel();
                        run.await
                    }
                }
            };
            let (sess, modes, opts, rep, cmds, st, stop, w) = match res {
                Ok(v) => v,
                Err(e) => {
                    let _ = rp.respond_with_error(e);
                    return;
                }
            };
            for u in rep {
                if sess.send(&c, u).is_err() {
                    if created {
                        delete_orphan(&sess.sdk(), &sess.id, &agent.shutdown).await;
                    }
                    return;
                }
            }
            let weak = Arc::downgrade(&sess);
            let responded = {
                let mut sessions = lock(&agent.sessions);
                let id = SessionId::new(sess.id.clone());
                // The session object this one replaces takes no prompt once this answers.
                if let Some(p) = sessions.get(&id) {
                    p.close();
                }
                if rp.respond(mk(sess.id.clone(), modes, opts)).is_ok() {
                    sessions.insert(id, sess.clone());
                    true
                } else {
                    false
                }
            };
            if !responded {
                if created {
                    delete_orphan(&sess.sdk(), &sess.id, &agent.shutdown).await;
                }
                return;
            }
            let _ = sess.send(
                &c,
                SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(cmds)),
            );
            agent.work.spawn(watch_run(weak, st, c, w, stop));
        });
        Ok(())
    }
    fn delete_session(
        self: &Arc<Self>,
        session_id: SessionId,
        rp: Responder<DeleteSessionResponse>,
    ) -> Result<()> {
        if let Err(e) = self.ready() {
            return rp.respond_with_error(e);
        }
        let mut gate = self.reserve_session_gate(&session_id);
        self.spawn_cancellable(rp, move |a, cancel| async move {
            gate.acquire(&cancel).await?;
            let sdk = a.backend.sdk("").await?;
            root_session(&sdk, &session_id.0).await?;
            let session = lock(&a.sessions).remove(&session_id);
            if let Some(s) = session {
                s.close();
                // The prompt still needs the daemon session to observe the cancelled turn.
                when_idle(&Arc::downgrade(&s), |_| ()).await;
            }
            sok(&session_id.0, sdk.delete_session(&session_id.0).await)
                .map(|()| DeleteSessionResponse::new())
        })
    }
    async fn options(&self, req: SessionOptionsRequest) -> Result<SessionOptionsResponse> {
        self.ready()?;
        let canon = checked_cwd(&req.cwd).await?;
        let dir = canon.to_str().ok_or_else(Error::invalid_params)?;
        let url = self.backend.live(true).await?;
        let sdk = Sdk::for_local_daemon(&url, dir).map_err(Error::into_internal_error)?;
        let cfg = if let Some(id) = req.session_id {
            let info = sok(&id.0, sdk.get_session(&id.0).await)?;
            Config::read(&sdk, &info).await?
        } else {
            let req = AcpSessionDefaultsRequest {
                workdir: dir.into(),
                model: self.model.clone().unwrap_or_default(),
                temp_chat: self.temp,
            };
            let call = session_defaults(&url, &req);
            let (defaults, models) = tokio::try_join!(call, usable_models(&sdk))?;
            let mut cfg = Config(
                defaults.modes,
                models,
                defaults.permission_mode,
                String::new(),
                String::new(),
            );
            cfg.set_model(defaults.model.as_ref());
            cfg
        };
        let (modes, opts) = cfg.views();
        Ok(SessionOptionsResponse::new()
            .modes(modes)
            .config_options(opts))
    }
    #[allow(clippy::type_complexity, clippy::too_many_arguments)]
    async fn build_session(
        &self,
        cwd: &Path,
        additional_directories: Vec<PathBuf>,
        servers: Vec<McpServer>,
        existing: Option<&str>,
        fork: bool,
        do_replay: bool,
        initial: &[InitialSessionConfigOption],
        mut instructions: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<(
        Arc<Session>,
        SessionModeState,
        Vec<SessionConfigOption>,
        Vec<SessionUpdate>,
        Vec<AvailableCommand>,
        Live<'static>,
        CancellationToken,
        u8,
    )> {
        let client = self.ready()?;
        let wants = wants_of(client);
        let plan_operations = client.plan.is_some();
        let (canon, url, sdk, additional_roots, id, created, replace) = {
            let prep = async {
                if fork && self.temp {
                    // The method is normally unavailable for temp agents, but child IDs are
                    // explicitly invalid even here. Do not start a daemon for a disabled method.
                    if let Some(id) = existing
                        && let Ok(url) = self.backend.live(false).await
                        && let Ok(sdk) = Sdk::for_local_daemon(url, "")
                        && let Ok(info) = sdk.get_session(id).await
                    {
                        require_root(&info)?;
                    }
                    return Err(Error::method_not_found());
                }
                let canon = checked_cwd(cwd).await?;
                let dir = canon.to_str().ok_or_else(Error::invalid_params)?;
                let url = self.backend.live(true).await?;
                let sdk =
                    Arc::new(Sdk::for_local_daemon(&url, dir).map_err(Error::into_internal_error)?);
                let mut additional_roots = additional_directories
                    .into_iter()
                    .map(|path| {
                        path.into_os_string()
                            .into_string()
                            .map_err(|_| Error::invalid_params())
                    })
                    .collect::<Result<Vec<_>>>()?;
                let (id, created, replace) = match (existing, fork) {
                    (Some(id), true) => {
                        root_session(&sdk, id).await?;
                        (
                            roots_session_result(id, sdk.fork_session(id).await)?.id,
                            true,
                            true,
                        )
                    }
                    (Some(id), false) => (id.to_owned(), false, true),
                    (None, _) => {
                        let req = pb::CreateSessionRequest {
                            workdir: Some(dir.into()),
                            model: self.model.clone().unwrap_or_default(),
                            ephemeral: true,
                            temp_chat: self.temp,
                            additional_roots: std::mem::take(&mut additional_roots),
                            instructions: instructions.take(),
                            ..Default::default()
                        };
                        (
                            sdk.create_session(req).await.map_err(roots_error)?.id,
                            true,
                            false,
                        )
                    }
                };
                Ok((canon, url, sdk, additional_roots, id, created, replace))
            };
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(Error::request_cancelled()),
                r = prep => r?,
            }
        };
        let mut replayed_users = HashSet::new();
        let setup = async {
            let mut info = root_session(&sdk, &id).await?;
            if !created && Path::new(&info.workdir) != canon {
                return Err(inv("cwd must match the session workdir"));
            }
            validate_peers(&servers)?;
            let mut cfg = Config::read(&sdk, &info).await?;
            let (sr, ir) = (sdk.as_ref(), id.as_str());
            let raw = paginate(
                |p| async move { sr.list_session_commands(ir, &p).await },
                |r| (r.commands, r.page),
            )
            .await?;
            let (mut cmds, mut names) = (Vec::new(), Vec::new());
            for c in raw {
                if c.name == recovery::COMMAND
                    || c.scope == "builtin" && TUI_COMMANDS.contains(&c.name.as_str())
                {
                    continue;
                }
                let i = ne(&c.argument_hint)
                    .map(|h| AvailableCommandInput::Unstructured(UnstructuredCommandInput::new(h)));
                names.push(c.name.clone());
                cmds.push(AvailableCommand::new(c.name, c.description).input(i));
            }
            if !names.iter().any(|name| name == "compact") {
                names.push("compact".into());
                cmds.push(AvailableCommand::new("compact", "Compact the context"));
            }
            names.push(recovery::COMMAND.into());
            cmds.push(recovery::command());
            if do_replay {
                info = root_session(&sdk, &id).await?;
                cfg.follow(&info);
            }
            // Later setup writes may advance info.last_seq past events missing from the replay.
            let since = info.last_seq;
            let stream = ok(sdk.stream_session(&id, since).await)?;
            let workdir = PathBuf::from(&info.workdir);
            let mut replay = Vec::new();
            let mut u = Updates(workdir.clone(), HashMap::new(), HashMap::new());
            let mut mirror = SessionMirror::default();
            if do_replay {
                let msgs = paginate(
                    |p| async move { sr.list_messages_page(ir, &p).await },
                    |r| (r.messages, r.page),
                )
                .await?;
                let mut markers = HashSet::new();
                if wants & 2 != 0 {
                    let mut since = 0;
                    while let Some((next, events)) = ok(next_events(&sdk, &id, since).await)? {
                        since = next;
                        markers.extend(events.into_iter().filter_map(
                            |event| match event.payload {
                                Some(P::CompactionApplied(c)) => Some(c.message),
                                _ => None,
                            },
                        ));
                    }
                }
                for m in &msgs {
                    if m.role == Role::User as i32 {
                        replayed_users.insert(m.id.clone());
                    }
                    if markers.contains(&m.id) {
                        replay.push(completed_compaction(m.id.clone().into(), Some(m)));
                    } else {
                        replay.extend(u.message(m));
                    }
                }
                // Only the latest turn can still receive deltas.
                let start = msgs
                    .iter()
                    .rposition(|m| m.role == Role::User as i32)
                    .unwrap_or(0);
                mirror =
                    SessionMirror::from_messages(msgs.into_iter().skip(start).collect(), since);
                let todo = ok(sdk.todo(&id).await)?;
                if !todo.items.is_empty() {
                    replay.push(plan(&todo.items, &id, plan_operations));
                }
            }
            Ok((
                info, cfg, stream, cmds, names, workdir, replay, u, mirror, since,
            ))
        };
        let ready = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(Error::request_cancelled()),
            r = setup => r,
        };
        let res = async {
            let (mut info, mut cfg, stream, cmds, names, workdir, replay, u, mirror, since) = ready?;
            // Don't drop a write in flight. Use its response to roll back if the
            // editor cancels before the new MCP lease has been acquired.
            let snapshot = (!created).then(|| SessionSnapshot::capture(&info, &cfg));
            let peers = async {
                // Load and resume supply the full list, even when it is empty. The roots are stored
                // after the other setup steps and before the options: a request that fails changes
                // no root, and a rejected root changes no option.
                if !created {
                    info = roots_session_result(
                        &id,
                        sdk.update_session(pb::UpdateSessionRequest {
                            session: id.clone(),
                            additional_roots: Some(pb::AdditionalRoots {
                                roots: additional_roots,
                            }),
                            ..Default::default()
                        })
                        .await,
                    )?;
                }
                // Keep this after every fallible setup step: a request that fails changes no option.
                for option in initial {
                    if cancel.is_cancelled() {
                        return Err(Error::request_cancelled());
                    }
                    if let Ok(req) = cfg.update(&id, &option.config_id.0, &option.value) {
                        info = ok(sdk.update_session(req).await)?;
                        cfg.follow(&info);
                    }
                }
                // The last update step before leasing MCP peers: the daemon can still reject an
                // option, but not instructions that passed `session_instructions`.
                if cancel.is_cancelled() {
                    return Err(Error::request_cancelled());
                }
                if let Some(text) = instructions
                    && info.instructions.as_deref() != Some(text.as_str())
                {
                    info = ok(sdk
                        .update_session(pb::UpdateSessionRequest {
                            session: id.clone(),
                            instructions: Some(pb::SessionInstructionsPatch { text }),
                            ..Default::default()
                        })
                        .await)?;
                }
                let has_p = !servers.is_empty();
                if replace || has_p {
                    let model = self.model.clone().unwrap_or_default();
                    let (g, d) = tokio::select! {
                        biased;
                        () = cancel.cancelled() => return Err(Error::request_cancelled()),
                        r = open_peers(&url, &canon, model.clone(), servers.clone(), &id, self.temp) => {
                            r.map_err(|e| peers(&e))?
                        }
                    };
                    Ok(has_p.then(|| Peers {
                        cwd: canon.clone(),
                        model,
                        servers,
                        temp: self.temp,
                        lease: Mutex::new((url.clone(), g, d)),
                    }))
                } else {
                    Ok(None)
                }
            }
            .await;
            let peers = match peers {
                Ok(peers) => peers,
                Err(err) => {
                    if let Some(prev) = snapshot {
                        prev.restore(&sdk, &id, &info, &cfg).await;
                    }
                    return Err(err);
                }
            };
            let (modes, opts) = cfg.views();
            let stop = self.shutdown.child_token();
            let sess = Arc::new(Session {
                workdir,
                observed: Mutex::new((mirror, u)),
                replayed_users,
                backend: self.backend.clone(),
                sdk: Mutex::new((url.clone(), sdk.clone())),
                id: id.clone(),
                active: Mutex::default(),
                interrupted: Mutex::default(),
                closed: AtomicBool::default(),
                steer_order: Mutex::default(),
                steer_wake: Notify::new(),
                idle: Arc::default(),
                seen: AtomicU64::new(if do_replay { since } else { info.last_seq }),
                plan_operations,
                stopping: AtomicBool::default(),
                peers,
                commands: names,
                stop_target: Mutex::default(),
                config: Mutex::new(cfg),
                _watch: stop.clone().drop_guard(),
            });
            Ok((sess, modes, opts, replay, cmds, stream, stop, wants))
        }
        .await;
        if res.is_err() && created {
            delete_orphan(&sdk, &id, &self.shutdown).await;
        }
        res
    }
    async fn list(&self, req: ListSessionsRequest) -> Result<ListSessionsResponse> {
        self.ready()?;
        let (include_archived, archived_only) = match req.archived {
            None | Some(SessionArchiveFilter::Exclude) => (false, false),
            Some(SessionArchiveFilter::Include) => (true, false),
            Some(SessionArchiveFilter::Only) => (false, true),
            Some(_) => return Err(inv("unknown archive filter")),
        };
        let sdk = self.backend.sdk("").await?;
        let page = pb::PageRequest {
            cursor: req.cursor.unwrap_or_default(),
            limit: 100,
        };
        let cwd = match req.cwd {
            Some(c) => Some(tokio::fs::canonicalize(&c).await.unwrap_or(c)),
            None => None,
        };
        let project_id = match &cwd {
            Some(c) => match ok(sdk.resolve_project(&c.to_string_lossy()).await)? {
                Some(p) => p.id,
                None => return Ok(ListSessionsResponse::new(Vec::new())),
            },
            None => String::new(),
        };
        let resp = ok(sdk
            .list_sessions_request(&pb::ListSessionsRequest {
                page: Some(page),
                include_archived,
                archived_only,
                project_id,
                ..Default::default()
            })
            .await)?;
        let mut out = Vec::new();
        for s in resp.sessions {
            let keep = s.parent.is_empty() && !s.ephemeral && !s.temp_chat;
            if keep && cwd.as_ref().is_none_or(|c| Path::new(&s.workdir) == c) {
                let ts = s
                    .time_updated
                    .and_then(|t| serde_json::to_value(t).ok())
                    .and_then(|v| v.as_str().map(str::to_owned));
                out.push(
                    SessionInfo::new(s.id, s.workdir)
                        .additional_directories(
                            s.additional_roots.into_iter().map(PathBuf::from).collect(),
                        )
                        .title(ne(&s.title))
                        .updated_at(ts)
                        .archived(s.archived),
                );
            }
        }
        let next = resp.page.filter(|p| p.has_more).map(|p| p.next_cursor);
        Ok(ListSessionsResponse::new(out).next_cursor(next))
    }
    async fn set_title(&self, req: SetSessionTitleRequest) -> Result<SetSessionTitleResponse> {
        self.ready()?;
        let title = req.title.trim();
        if title.is_empty() {
            return Err(inv("title must not be empty"));
        }
        let id = req.session_id.0.as_ref();
        let sdk = self.backend.sdk("").await?;
        root_session(&sdk, id).await?;
        let info = sok(
            id,
            sdk.update_session(pb::UpdateSessionRequest {
                session: id.into(),
                title: Some(title.into()),
                ..Default::default()
            })
            .await,
        )?;
        Ok(SetSessionTitleResponse::new(info.title))
    }
    async fn set_archived(&self, id: &SessionId, archived: bool) -> Result<()> {
        self.ready()?;
        let sdk = self.backend.sdk("").await?;
        root_session(&sdk, &id.0).await?;
        if archived && let Some(s) = lock(&self.sessions).remove(id) {
            s.close();
        }
        sok(
            &id.0,
            sdk.update_session(pb::UpdateSessionRequest {
                session: id.0.to_string(),
                archived: Some(archived),
                ..Default::default()
            })
            .await,
        )?;
        Ok(())
    }
    async fn session_status(&self, req: SessionStatusRequest) -> Result<SessionStatusResponse> {
        self.ready()?;
        if lock(&self.sessions).contains_key(&req.session_id) {
            return Ok(SessionStatusResponse::new(SessionStatus::Open));
        }
        let url = self.backend.live(false).await?;
        let sdk = Sdk::for_local_daemon(url, "").map_err(Error::into_internal_error)?;
        let id = &req.session_id.0;
        sok(id, sdk.get_session(id).await)?;
        Ok(SessionStatusResponse::new(SessionStatus::Saved))
    }
    async fn configure(
        &self,
        id: &SessionId,
        opt: Option<&str>,
        val: SessionConfigOptionValue,
        c: &Editor,
    ) -> Result<Vec<SessionConfigOption>> {
        let s = self.opened_root(id).await?;
        s.rebind(true, false).await?;
        let sdk = s.sdk();
        let refi = if opt == Some("effort") {
            Some(ok(sdk.get_session(&s.id).await)?)
        } else {
            None
        };
        let req = {
            let mut cfg = lock(&s.config);
            if let Some(i) = &refi
                && i.last_seq >= s.wm()
            {
                cfg.follow(i);
            }
            cfg.update(&s.id, opt.unwrap_or("mode"), &val)?
        };
        let info = ok(sdk.update_session(req).await)?;
        let mut cfg = lock(&s.config);
        let prev = cfg.2.clone();
        if info.last_seq >= s.wm() {
            cfg.follow(&info);
        }
        let opts = cfg.views().1;
        if cfg.2 != prev && opt.is_some() {
            s.send(
                c,
                SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(cfg.2.clone())),
            )?;
        }
        if opt.is_none() {
            s.send(
                c,
                SessionUpdate::ConfigOptionUpdate(ConfigOptionUpdate::new(opts.clone())),
            )?;
        }
        Ok(opts)
    }
}

fn require_root(info: &pb::SessionInfo) -> Result<()> {
    if info.parent.is_empty() {
        Ok(())
    } else {
        Err(inv("Subagent child sessions are not available over ACP"))
    }
}

async fn root_session(sdk: &Sdk, id: &str) -> Result<pb::SessionInfo> {
    let info = sok(id, sdk.get_session(id).await)?;
    require_root(&info)?;
    Ok(info)
}

async fn watch_run(
    session: Weak<Session>,
    stream: Live<'static>,
    c: Editor,
    w: u8,
    stop: CancellationToken,
) {
    let body = async {
        let Some(id) = session.upgrade().map(|t| t.id.clone()) else {
            return;
        };
        let (mut live, mut refi) = (Some(stream), None::<pb::SessionInfo>);
        loop {
            let Some((mut since, sdk)) = session.upgrade().map(|t| (t.wm(), t.sdk())) else {
                return;
            };
            let caught = loop {
                match next_events(&sdk, &id, since).await {
                    Ok(None) => break true,
                    Err(_) => break false,
                    Ok(Some((next, evs))) => {
                        for ev in evs {
                            if when_idle(&session, |t| t.observe_with_wants(&c, w, ev))
                                .await
                                .transpose()
                                .is_err()
                            {
                                return;
                            }
                        }
                        since = next;
                        when_idle(&session, |t| t.seen.fetch_max(since, Relaxed)).await;
                    }
                }
            };
            if let Some(mut s) = live.take().filter(|_| caught) {
                if let Some(i) = refi.take() {
                    when_idle(&session, |t| {
                        if i.last_seq >= t.wm() {
                            lock(&t.config).follow(&i);
                        }
                    })
                    .await;
                }
                while let Some(Ok(fr)) = s.next().await {
                    let Some(ev) = ev_of(fr) else { break };
                    let r = match &ev.payload {
                        Some(P::ServerStopping(st)) => session
                            .upgrade()
                            .map_or(Ok(()), |t| t.stop_notice(&c, w, st)),
                        _ => when_idle(&session, |t| t.observe_with_wants(&c, w, ev))
                            .await
                            .unwrap_or(Ok(())),
                    };
                    if r.is_err() {
                        return;
                    }
                }
                when_idle(&session, Session::resync_observed).await;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
            refi = match sdk.get_session(&id).await {
                Ok(i) => Some(i),
                Err(SdkError::Api { code, .. }) if miss(&code) => return,
                Err(_) => {
                    // A restarted daemon (`hya update`) listens elsewhere; follow it.
                    if let Some(t) = session.upgrade() {
                        let _ = t.rebind(false, false).await;
                    }
                    continue;
                }
            };
            let Some(since) = session.upgrade().map(|t| t.wm()) else {
                return;
            };
            live = sdk.stream_session(&id, since).await.ok();
            if live.is_some()
                && let Some(t) = session.upgrade()
            {
                t.stopping.store(false, Relaxed);
            }
        }
    };
    tokio::select! { () = stop.cancelled() => {} () = body => {} }
}
async fn when_idle<T>(s: &Weak<Session>, f: impl FnOnce(&Session) -> T) -> Option<T> {
    loop {
        let idle = {
            let t = s.upgrade()?;
            // Register before checking active so prompt completion cannot be missed.
            let notified = t.idle.clone().notified_owned();
            let active = lock(&t.active);
            if active.is_none() {
                return Some(f(&t));
            }
            notified
        };
        idle.await;
    }
}

fn tool_kind(n: &str, input: Option<&Value>) -> ToolKind {
    match n {
        "read" | "ls" | "skill" | "list_agents" | "list_channel" | "project_activity" => {
            ToolKind::Read
        }
        "write" | "edit" => ToolKind::Edit,
        "apply_patch" | "patch" => input.and_then(patch_kind).unwrap_or(ToolKind::Edit),
        "bash" | "job" | "task" | "workflow" => ToolKind::Execute,
        "grep" | "glob" | "find" | "lsp" | "search_agent" => ToolKind::Search,
        "todo" | "rewrite" => ToolKind::Think,
        "webfetch" | "websearch" | "fetch" | "search" => ToolKind::Fetch,
        "plan_exit" | "plan" => ToolKind::SwitchMode,
        _ => ToolKind::Other,
    }
}

fn patch_kind(input: &Value) -> Option<ToolKind> {
    let patch = match (input.get("patchText"), input.get("patch")) {
        (Some(p), None) | (None, Some(p)) => p.as_str()?,
        _ => return None,
    };
    let mut lines = patch.trim().lines();
    if lines.next()? != "*** Begin Patch" || lines.next_back()? != "*** End Patch" {
        return None;
    }
    let first = lines.next()?;
    let targets = crate::tool::path::patch_input_paths(input).count();
    match targets {
        1 if first.starts_with("*** Delete File: ") && lines.next().is_none() => {
            Some(ToolKind::Delete)
        }
        2 if first.starts_with("*** Update File: ")
            && lines.next()?.starts_with("*** Move to: ")
            && lines.all(|l| l.starts_with([' ', '+', '-', '@']) || l == "*** End of File") =>
        {
            Some(ToolKind::Move)
        }
        _ => None,
    }
}

fn prompt_turn(
    blocks: Vec<ContentBlock>,
    cmds: &[String],
) -> Result<pb::create_turn_request::Kind> {
    let prompt = prompt_content(blocks)?;
    Ok(match prompt_command(&prompt, cmds) {
        Some(cmd) => pb::create_turn_request::Kind::Command(cmd),
        None => pb::create_turn_request::Kind::Prompt(prompt),
    })
}

/// The text and attachments of ACP content blocks.
fn prompt_content(blocks: Vec<ContentBlock>) -> Result<pb::PromptTurn> {
    let (mut text, mut atts) = (String::new(), Vec::new());
    let attach = |name, mime, data: &str, uri: Option<String>| -> Result<pb::PromptAttachment> {
        let data = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|e| inv(format!("image data: {e}")))?;
        let path = uri
            .as_deref()
            .and_then(|u| u.strip_prefix("file://"))
            .unwrap_or_default()
            .into();
        Ok(pb::PromptAttachment {
            name,
            mime,
            data,
            path,
        })
    };
    let fname = |u: &str| u.rsplit('/').next().unwrap_or(u).to_owned();
    for b in blocks {
        match b {
            ContentBlock::Text(c) => text.push_str(&c.text),
            ContentBlock::ResourceLink(l) => {
                let _ = write!(text, " [{}]({}) ", l.name, l.uri);
            }
            ContentBlock::Image(i) => {
                let n = i
                    .uri
                    .as_deref()
                    .map_or_else(|| format!("image-{}", atts.len() + 1), fname);
                atts.push(attach(n, i.mime_type, &i.data, i.uri)?);
            }
            ContentBlock::Resource(r) => match r.resource {
                EmbeddedResourceResource::TextResourceContents(t) => {
                    let _ = write!(
                        text,
                        "\n<resource uri=\"{}\">\n{}\n</resource>\n",
                        t.uri, t.text
                    );
                }
                EmbeddedResourceResource::BlobResourceContents(b)
                    if b.mime_type
                        .as_deref()
                        .is_some_and(|m| m.starts_with("image/")) =>
                {
                    atts.push(attach(
                        fname(&b.uri),
                        b.mime_type.unwrap_or_default(),
                        &b.blob,
                        Some(b.uri),
                    )?);
                }
                _ => return Err(inv("only text and image resources can be embedded")),
            },
            _ => return Err(inv("audio prompts are not supported")),
        }
    }
    Ok(pb::PromptTurn {
        text,
        attachments: atts,
    })
}

/// The command `prompt` runs: text without attachments that starts with a
/// command name in `cmds` or a built-in TUI-only command, which is still a
/// command (`session/prompt` rejects it unless `cmds` names it).
fn prompt_command(prompt: &pb::PromptTurn, cmds: &[String]) -> Option<pb::CommandTurn> {
    let rest = prompt.text.trim_start().strip_prefix('/')?;
    if !prompt.attachments.is_empty() {
        return None;
    }
    let (name, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    (cmds.iter().any(|c| c == name) || TUI_COMMANDS.contains(&name)).then(|| {
        let mut cmd = pb::CommandTurn::default();
        (cmd.command, cmd.arguments) = (name.into(), args.trim().into());
        cmd
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SteerParams {
    session_id: SessionId,
    prompt: Vec<ContentBlock>,
    #[serde(rename = "_meta", default)]
    meta: Option<SteerMeta>,
}
#[derive(Deserialize, Default)]
struct SteerMeta {
    #[serde(default)]
    steering: Option<SteerBehavior>,
    #[serde(default)]
    hya: Option<SteerHya>,
}
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SteerBehavior {
    #[serde(default)]
    idle_behavior: Option<String>,
}
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SteerHya {
    #[serde(default)]
    expected_turn_id: Option<String>,
    #[serde(default)]
    client_message_id: Option<String>,
}
struct SteerInput {
    session: SessionId,
    prompt: Vec<ContentBlock>,
    prompt_required: bool,
    expected_turn_id: Option<String>,
    client_message_id: Option<String>,
}
fn steer_params(params: &Value) -> Result<SteerInput> {
    let p: SteerParams = serde_json::from_value(params.clone())
        .map_err(|e| inv(format!("invalid steering params: {e}")))?;
    let meta = p.meta.unwrap_or_default();
    let prompt_required = match meta.steering.and_then(|s| s.idle_behavior) {
        None => false,
        Some(idle) if idle == "promptRequired" => true,
        Some(idle) => return Err(inv(format!("unknown idleBehavior `{idle}`"))),
    };
    let hya = meta.hya.unwrap_or_default();
    Ok(SteerInput {
        session: p.session_id,
        prompt: p.prompt,
        prompt_required,
        expected_turn_id: hya.expected_turn_id.filter(|id| !id.is_empty()),
        client_message_id: hya.client_message_id.filter(|id| !id.is_empty()),
    })
}
fn steer_injected(turn: &str, message: &str) -> Value {
    json!({
        "outcome": "injected",
        "_meta": {"hya": {"turnId": turn, "messageId": message}}
    })
}
fn steer_prompt_required() -> Value {
    json!({"outcome": "promptRequired", "reason": "noRunningTurn"})
}
fn steer_failed(reason: &str) -> Value {
    json!({"outcome": "failed", "reason": reason})
}
fn steer_unsupported() -> Error {
    Error::method_not_found().data("the bound hya daemon does not support session steering")
}
fn steer_stopped(prompt_required: bool, has_expected: bool) -> Value {
    if has_expected {
        steer_failed("turnMismatch")
    } else if prompt_required {
        steer_prompt_required()
    } else {
        steer_failed("stopped")
    }
}
fn release_active(s: &Session, state: &Arc<ActivePrompt>) {
    let mut a = lock(&s.active);
    if a.as_ref().is_some_and(|p| Arc::ptr_eq(p, state)) {
        a.take();
    }
    drop(a);
    state.close();
    s.idle.notify_waiters();
}

fn turn_failure_update(error: &Error, wants: u8) -> SessionUpdate {
    let title: &str = error.message.as_ref();
    let detail: Vec<&str> = [
        js(error.data.as_ref(), "message")
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != title),
        js(error.data.as_ref(), "hint")
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ]
    .into_iter()
    .flatten()
    .collect();
    let detail = (!detail.is_empty()).then(|| detail.join(" "));
    if wants & 4 != 0 {
        let mut notice = Notice::new(NoticeSeverity::Error, title);
        if let Some(detail) = detail {
            notice = notice.description(detail);
        }
        SessionUpdate::Notice(notice)
    } else {
        let text = match detail {
            Some(detail) => format!("{title}: {detail}"),
            None => title.to_owned(),
        };
        SessionUpdate::AgentMessageChunk(ContentChunk::new(text.into()))
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_new_turn(
    agent: Arc<Agent>,
    s: Arc<Session>,
    client: Editor,
    turn: String,
    cancel: CancellationToken,
    prompt: Arc<ActivePrompt>,
    wants: u8,
    live: Live<'static>,
    wm: u64,
) {
    let sdk = s.sdk();
    let mut out = Output::new(&s, client.clone(), turn.clone(), wm, wants);
    out.16 = !s.backend.no_follow.load(Relaxed);
    let res: Result<()> = async {
        out.replay_before_turn().await?;
        out.drive(live, &cancel).await?;
        Ok(())
    }
    .await;
    // Withdraw pending interactions before any further RPC on the error path.
    out.8.clear();
    if let Err(error) = res {
        let (status, detail) = if cancel.is_cancelled() {
            (CompactionStatus::Cancelled, None)
        } else {
            (CompactionStatus::Failed, Some(error.message.to_string()))
        };
        let _ = out.finish_compaction(status, detail);
        let _ = sdk.cancel_matching_turn(&s.id, &turn).await;
        if is_auth_required(&error) {
            agent.refresh_auth(&client).await;
        }
        if !cancel.is_cancelled() && !agent.shutdown.is_cancelled() && !s.is_closed() {
            let _ = s.send(&client, turn_failure_update(&error, wants));
        }
    }
    release_active(&s, &prompt);
}

/// The turn whose `hya.steer` record holds `key`, read from the session projection.
async fn recorded_steer_turn(sdk: &Sdk, session: &str, key: &str) -> SdkRes<Option<String>> {
    let info = sdk.get_session(session).await?;
    let Some(Ok(extensions)) = info.extensions.as_ref().map(serde_json::to_value) else {
        return Ok(None);
    };
    Ok(extensions["hya.steer"].as_array().and_then(|records| {
        records
            .iter()
            .find(|r| {
                (r["kind"] == "applied" || r["kind"] == "opened")
                    && r["payload"]["clientMessageId"] == key
            })
            .and_then(|r| r["payload"]["turnId"].as_str())
            .map(str::to_owned)
    }))
}

async fn start_new_turn(
    agent: &Arc<Agent>,
    s: &Arc<Session>,
    prompt: pb::PromptTurn,
    client_message_id: Option<String>,
    client: Editor,
    stop: &CancellationToken,
) -> Result<Value> {
    // Confirm idle under the same admission slot a `session/prompt` checks,
    // so a racing prompt cannot run a parallel turn.
    let cancel = agent.shutdown.child_token();
    let state = ActivePrompt::new(cancel.clone(), true);
    if !s.install(&state)? {
        return Ok(steer_failed("sessionBusy"));
    }
    // Like `session/prompt`, a new turn needs the editor MCP servers on the current daemon.
    let rebound = tokio::select! {
        biased;
        () = stop.cancelled() => Err(Error::request_cancelled()),
        () = cancel.cancelled() => Ok(()),
        r = s.rebind(true, true) => r,
    };
    if let Err(e) = rebound {
        release_active(s, &state);
        return Err(e);
    }
    if stop.is_cancelled() {
        release_active(s, &state);
        return Err(Error::request_cancelled());
    }
    // The session was closed while the editor MCP servers were reattached.
    if s.is_closed() {
        release_active(s, &state);
        return Err(unk(&s.id));
    }
    if state.stopped() {
        release_active(s, &state);
        return Ok(steer_failed("stopped"));
    }
    let sdk = s.sdk();
    let wm = s.wm();
    let live = tokio::select! {
        biased;
        () = stop.cancelled() => {
            release_active(s, &state);
            return Err(Error::request_cancelled());
        }
        () = cancel.cancelled() => {
            release_active(s, &state);
            return if s.is_closed() {
                Err(unk(&s.id))
            } else {
                Ok(steer_failed("stopped"))
            };
        }
        r = read_during_turn(|| sdk.stream_session_with_descendants(&s.id, wm, true)) => match r {
            Ok(stream) => stream,
            Err(SdkError::Api { code, .. }) if code == "session_not_found" => {
                release_active(s, &state);
                return Err(unk(&s.id));
            }
            Err(_) => {
                release_active(s, &state);
                return Ok(steer_failed("backendError"));
            }
        },
    };
    if s.is_closed() {
        release_active(s, &state);
        return Err(unk(&s.id));
    }
    if state.stopped() {
        release_active(s, &state);
        return Ok(steer_failed("stopped"));
    }
    let kind = pb::create_turn_request::Kind::Prompt(prompt);
    let turn = match create_turn(s, &sdk, kind, client_message_id).await {
        Ok(t) if !t.id.is_empty() => t,
        Ok(_) => {
            release_active(s, &state);
            return Ok(steer_failed("backendError"));
        }
        Err(SdkError::Api { code, .. }) if code == "session_busy" => {
            release_active(s, &state);
            return Ok(steer_failed("sessionBusy"));
        }
        Err(SdkError::Api { code, message }) if code == "invalid_argument" => {
            release_active(s, &state);
            return Err(inv(message));
        }
        Err(SdkError::Api { code, .. }) if code == "session_not_found" => {
            release_active(s, &state);
            return Err(unk(&s.id));
        }
        Err(_) => {
            release_active(s, &state);
            return Ok(steer_failed("backendError"));
        }
    };
    state.bind(&turn.id);
    let wants = agent.ready().map_or(0, wants_of);
    agent.work.spawn(drive_new_turn(
        agent.clone(),
        s.clone(),
        client,
        turn.id,
        cancel,
        state,
        wants,
        live,
        wm,
    ));
    Ok(json!({"outcome": "startedNewTurn"}))
}

/// `cancel` fires when the editor cancels the request or the agent shuts down.
#[allow(clippy::too_many_arguments)]
async fn steer_request(
    agent: &Arc<Agent>,
    s: Arc<Session>,
    ticket: u64,
    input: SteerInput,
    active: Option<Arc<ActivePrompt>>,
    client: Editor,
    cancel: &CancellationToken,
) -> Result<Value> {
    let _slot = s.begin_steer(ticket, cancel).await?;
    if cancel.is_cancelled() {
        return Err(Error::request_cancelled());
    }
    if s.rebind(true, false).await.is_err() {
        return Ok(steer_failed("backendError"));
    }
    let sdk = s.sdk();
    if !sdk.supports_steering().await {
        return Err(steer_unsupported());
    }
    if cancel.is_cancelled() {
        return Err(Error::request_cancelled());
    }
    // Only the content's static validation comes before a recorded key: the
    // daemon answers a key it recorded, also for text that names a command.
    let prompt = prompt_content(input.prompt)?;
    let recorded = match &input.client_message_id {
        Some(key) => match recorded_steer_turn(&sdk, &s.id, key).await {
            Ok(turn) => turn,
            Err(SdkError::Api { code, .. }) if code == "session_not_found" => {
                return Err(unk(&s.id));
            }
            Err(_) => return Ok(steer_failed("backendError")),
        },
        None => None,
    };
    if recorded.is_none() && prompt_command(&prompt, &s.commands).is_some() {
        return Ok(steer_failed("notSteerable"));
    }
    if cancel.is_cancelled() {
        return Err(Error::request_cancelled());
    }
    let expected = input.expected_turn_id.is_some();
    let target = match (recorded, &active) {
        // A retry: the daemon replays its receipt or rejects other content or target.
        (Some(turn), _) => input.expected_turn_id.clone().unwrap_or(turn),
        (None, Some(p)) => {
            if p.stopped() {
                return Ok(steer_stopped(input.prompt_required, expected));
            }
            if !p.steerable.load(Relaxed) {
                // The target is compared first: only a steer for this prompt's turn is notSteerable.
                let named = match (&input.expected_turn_id, &*p.target.borrow()) {
                    (None, _) => true,
                    (Some(expected), SteerTarget::Bound(turn)) => expected == turn,
                    (Some(_), _) => false,
                };
                return Ok(steer_failed(if named {
                    "notSteerable"
                } else {
                    "turnMismatch"
                }));
            }
            let mut rx = p.target.subscribe();
            let mut state = rx.borrow().clone();
            while matches!(state, SteerTarget::Pending) {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Err(Error::request_cancelled()),
                    () = p.cancel.cancelled() => return Ok(steer_stopped(input.prompt_required, expected)),
                    next = rx.wait_for(|t| !matches!(t, SteerTarget::Pending)) => {
                        state = match next {
                            Ok(t) => t.clone(),
                            Err(_) => SteerTarget::Closed,
                        };
                    }
                }
            }
            let SteerTarget::Bound(turn) = state else {
                // The captured prompt ended before it received a public turn id.
                if p.stopped() {
                    return Ok(steer_stopped(input.prompt_required, expected));
                }
                if expected {
                    return Ok(steer_failed("turnMismatch"));
                }
                if input.prompt_required {
                    return Ok(steer_prompt_required());
                }
                return start_new_turn(agent, &s, prompt, input.client_message_id, client, cancel)
                    .await;
            };
            if p.stopped() {
                return Ok(steer_stopped(input.prompt_required, expected));
            }
            if let Some(expected) = &input.expected_turn_id
                && expected != &turn
            {
                return Ok(steer_failed("turnMismatch"));
            }
            turn
        }
        (None, None) => match &input.expected_turn_id {
            Some(expected) => expected.clone(),
            None => {
                if input.prompt_required {
                    return Ok(steer_prompt_required());
                }
                return start_new_turn(agent, &s, prompt, input.client_message_id, client, cancel)
                    .await;
            }
        },
    };
    let request = pb::SteerTurnRequest {
        session: s.id.clone(),
        turn: target,
        prompt: Some(prompt.clone()),
        client_message_id: input.client_message_id.clone(),
    };
    // The daemon can hold a steer without bound. A cancelled request still gets
    // its outcome; after shutdown nobody is left to answer.
    let sent = tokio::select! {
        biased;
        () = agent.shutdown.cancelled() => return Err(Error::request_cancelled()),
        r = sdk.steer_turn(&request) => r,
    };
    let response = match sent {
        Ok(r) => r,
        Err(SdkError::Api { code, .. }) if code == "session_not_found" => {
            return Err(unk(&s.id));
        }
        Err(SdkError::Api { code, message }) if code == "invalid_argument" => {
            return Err(inv(message));
        }
        // The daemon refuses a steer while it deletes the session or shuts down.
        Err(SdkError::Api { code, .. }) if code == "session_busy" => {
            return Ok(steer_failed("sessionBusy"));
        }
        Err(_) => return Ok(steer_failed("backendError")),
    };
    match response.outcome.as_str() {
        // The key was recorded by the new turn it started.
        "injected" if response.turn_id == response.message_id => {
            Ok(json!({"outcome": "startedNewTurn"}))
        }
        "injected" => Ok(steer_injected(&response.turn_id, &response.message_id)),
        "noActiveTurn" => {
            // Stop can release the captured prompt while the daemon processes the steer.
            if cancel.is_cancelled() {
                return Err(Error::request_cancelled());
            }
            if active.as_ref().is_some_and(|p| p.stopped()) {
                return Ok(steer_stopped(input.prompt_required, expected));
            }
            if expected {
                return Ok(steer_failed("turnMismatch"));
            }
            if input.prompt_required {
                return Ok(steer_prompt_required());
            }
            if s.active_prompt().is_some() {
                return Ok(steer_failed("sessionBusy"));
            }
            start_new_turn(agent, &s, prompt, input.client_message_id, client, cancel).await
        }
        "turnMismatch" => Ok(steer_failed("turnMismatch")),
        "notSteerable" => Ok(steer_failed("notSteerable")),
        _ => Ok(steer_failed("backendError")),
    }
}

fn waiting_for_turn(wants: u8) -> SessionUpdate {
    let title = "Waiting for the previous turn to finish";
    let detail = "Your prompt has not started yet.";
    if wants & 4 != 0 {
        SessionUpdate::Notice(Notice::new(NoticeSeverity::Info, title).description(detail))
    } else {
        SessionUpdate::AgentThoughtChunk(ContentChunk::new(format!("{title}. {detail}\n").into()))
    }
}

// Keep the ID from load, but never present another turn's inputs, outputs or
// assistant text as part of the pending prompt. Label tools first seen here.
fn previous_tool_progress(update: SessionUpdate) -> Option<SessionUpdate> {
    match update {
        SessionUpdate::ToolCall(call) => Some(SessionUpdate::ToolCall(
            ToolCall::new(call.tool_call_id, "Previous turn tool").status(call.status),
        )),
        SessionUpdate::ToolCallUpdate(call) => {
            Some(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                call.tool_call_id,
                ToolCallUpdateFields::new().status(call.fields.status),
            )))
        }
        _ => None,
    }
}

/// A turn whose daemon went away while its prompt was open.
#[derive(Clone)]
struct Interrupted {
    /// The admitted turn and the user messages that belong to its prompt
    /// (steers and wake-up turns).
    turns: HashSet<String>,
    /// Event position before the turn; its restore comes later.
    since: u64,
}

/// The latest restore of an interrupted turn.
struct Restored {
    turn: String,
    /// Whether it started at or before the session's stream position.
    streamed: bool,
    /// Usage of its assistant messages up to the session's stream position.
    usage: Option<Usage>,
}

/// Whether `result` means that the daemon went away with the turn, so a restart
/// may restore it. A live daemon that fails a request keeps its own error.
fn lost_turn(result: &Result<StopReason>, stopping: bool, unreachable: bool) -> bool {
    match result {
        Ok(reason) => *reason == StopReason::Cancelled && stopping,
        Err(e) => e.code == Error::internal_error().code && (stopping || unreachable),
    }
}

fn turn_interrupted() -> Error {
    failed_turn(
        "turn_interrupted".into(),
        "Connection to the turn was interrupted. Hya may restore it. If the restored turn is still running, the next prompt here reconnects to it and is not submitted.".into(),
    )
}

/// Follow only the restart links from our admitted turn, through every restart
/// since. Another user turn, even one with identical text, is not ours.
async fn restored_turn(
    sdk: &Sdk,
    sid: &str,
    interrupted: &Interrupted,
    streamed: u64,
) -> Result<Option<Restored>> {
    let mut since = interrupted.since;
    let mut turns = interrupted.turns.clone();
    let mut found: Option<Restored> = None;
    // Whether the events being read answer the latest restore.
    let mut own = false;
    let mut assistants = HashSet::new();
    while let Some((next, events)) = ok(read_during_turn(|| next_events(sdk, sid, since)).await)? {
        for ev in events {
            match ev.payload {
                Some(P::ExtensionEvent(x)) if x.bundle == "hya.restart" && x.kind == "restored" => {
                    let link =
                        serde_json::to_value(x.payload).map_err(Error::into_internal_error)?;
                    if link["interruptedTurnId"]
                        .as_str()
                        .is_some_and(|id| turns.contains(id))
                        && let Some(turn) = link["turnId"].as_str()
                    {
                        turns.insert(turn.to_owned());
                        found = Some(Restored {
                            turn: turn.to_owned(),
                            streamed: false,
                            usage: None,
                        });
                    }
                }
                Some(P::ExtensionEvent(x)) => {
                    if let Some(r) = &found
                        && let Some(message) = steer_applied_message(&x, &r.turn)
                    {
                        turns.insert(message);
                    }
                }
                Some(P::MessageStarted(m)) if m.role == Role::User as i32 => {
                    own = found.is_some() && turns.contains(&m.message);
                    if let Some(r) = found.as_mut().filter(|r| r.turn == m.message) {
                        r.streamed = ev.seq <= streamed;
                    }
                }
                Some(P::MessageStarted(m)) if own && m.role == Role::Assistant as i32 => {
                    assistants.insert(m.message);
                }
                Some(P::TokensRecorded(t))
                    if ev.seq <= streamed && assistants.contains(&t.message) =>
                {
                    if let Some(r) = &mut found {
                        record_turn_usage(&mut r.usage, &t.message, &t);
                    }
                }
                _ => {}
            }
        }
        since = next;
    }
    Ok(found)
}

/// Follow a restored turn that is still running, for a prompt that is not submitted.
async fn reattach(
    session: &Session,
    client: Editor,
    wants: u8,
    cancel: &CancellationToken,
    prompt: &ActivePrompt,
    wm: u64,
    restored: Restored,
) -> Result<PromptResponse> {
    let Restored {
        turn,
        streamed,
        usage,
    } = restored;
    let (sdk, sid) = (session.sdk(), &session.id);
    prompt.bind(&turn);
    let live = ok(read_during_turn(|| sdk.stream_session_with_descendants(sid, wm, true)).await)?;
    let mut out = Output::new(session, client, turn, wm, wants);
    if streamed {
        out.3 = Phase::Active;
    }
    out.10 = usage;
    out.18 = true;
    session.send(&out.1, SessionUpdate::AgentMessageChunk(ContentChunk::new(
        "Reconnected to the restored turn. This prompt was not submitted. Use Stop to cancel the restored turn.\n".into(),
    )))?;
    // The stream carries no history: read what the turn did before it opened.
    let result = async {
        out.replay().await?;
        out.drive(live, cancel).await
    }
    .await;
    // The restored turn is not cancelled on an error, so the next prompt can
    // reattach to it, or to its own restore after another restart.
    let user_stop = cancel.is_cancelled() && result.is_ok();
    if !user_stop && lost_turn(&result, session.stopping.load(Relaxed), true) {
        return Err(turn_interrupted());
    }
    lock(&session.interrupted).take();
    result.map(|reason| PromptResponse::new(reason).usage(out.10))
}

async fn run_turn(
    session: &Session,
    client: Editor,
    kind: pb::create_turn_request::Kind,
    wants: u8,
    cancel: &CancellationToken,
    prompt: &ActivePrompt,
) -> Result<PromptResponse> {
    let cancelled = || Ok(PromptResponse::new(StopReason::Cancelled));
    let sdk = session.sdk();
    let (sid, wm) = (&session.id, session.wm());
    // The daemon answered the rebind, so a stop notice belongs to its predecessor.
    session.stopping.store(false, Relaxed);
    let interrupted = lock(&session.interrupted).clone();
    if let Some(interrupted) = interrupted {
        let recovered = tokio::select! {
            () = cancel.cancelled() => return cancelled(),
            result = restored_turn(&sdk, sid, &interrupted, wm) => result?,
        };
        let Some(recovered) = recovered else {
            lock(&session.interrupted).take();
            return Err(failed_turn("restore_unavailable".into(),
                "No matching restored turn was found. This prompt was not submitted. Check the session in Hya before sending new work.".into()));
        };
        let turn = &recovered.turn;
        let state =
            ok(read_during_turn(|| sdk.wait_turn(sid, turn, Duration::from_millis(1))).await)?
                .state();
        if !matches!(
            state,
            TurnState::Finished | TurnState::Cancelled | TurnState::Failed
        ) {
            return reattach(session, client, wants, cancel, prompt, wm, recovered).await;
        }
        // Nothing is left to reconnect to: this prompt runs as usual, after the
        // rest of the restored turn's output.
        lock(&session.interrupted).take();
        let steerable = matches!(kind, pb::create_turn_request::Kind::Prompt(_));
        prompt.steerable.store(steerable, Relaxed);
    }
    if matches!(&kind, pb::create_turn_request::Kind::Command(c) if c.command == "compact") {
        return run_compact(session, client, wants, cancel).await;
    }
    let mut live =
        ok(read_during_turn(|| sdk.stream_session_with_descendants(sid, wm, true)).await)?;
    let mut waited = false;
    let mut needs_replay = true;
    let (mut seen, mut not_ans, mut backoff) = (wm, HashSet::new(), BUSY_MS.as_slice());
    let deadline = tokio::time::Instant::now() + BUSY_ADMISSION_TIMEOUT;
    let timeout = busy_admission_timeout(session, &sdk, deadline);
    tokio::pin!(timeout);
    let turn = 'admit: loop {
        for delay in backoff.iter().map(Some).chain([None]) {
            if cancel.is_cancelled() {
                return cancelled();
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(timeout.await);
            }
            // Never race a sent create against cancellation or the deadline.
            // If admitted, bind and drive that turn even when its reply is late.
            match create_turn(session, &sdk, kind.clone(), None).await {
                Ok(t) => break 'admit t,
                Err(SdkError::Api { code, .. }) if code == "session_busy" => {
                    prompt.waiting.store(true, Relaxed);
                    // Only the admitted prompt drives interactions. Check on each
                    // retry since the running turn can ask after we start waiting.
                    let pending = tokio::select! {
                        biased;
                        () = cancel.cancelled() => return cancelled(),
                        error = &mut timeout => return Err(error),
                        r = read_during_turn(|| sdk.has_pending_interactions(sid)) => ok(r)?,
                    };
                    if pending {
                        return Err(Error::new(
                            -32010,
                            "Session is busy. Resolve the pending permission or question in Hya, then retry this prompt.",
                        ));
                    }
                    if !waited {
                        session.send(&client, waiting_for_turn(wants))?;
                        waited = true;
                    }
                    // Subscribe first, then fill the gap before a newer live event
                    // can advance the watermark past a missed tool completion.
                    if needs_replay {
                        loop {
                            let page = tokio::select! {
                                biased;
                                () = cancel.cancelled() => return cancelled(),
                                error = &mut timeout => return Err(error),
                                r = read_during_turn(|| next_events(&sdk, sid, seen)) => ok(r)?,
                            };
                            let Some((next, events)) = page else { break };
                            for ev in events {
                                session.observe_event(&client, 0, ev, true)?;
                            }
                            seen = next;
                        }
                        needs_replay = false;
                    }
                    // The idle watcher pauses for this prompt. Drain queued updates
                    // at the short retries too, without adding a wait or resetting
                    // the backoff. The poll loop below handles longer waits.
                    if delay.is_some() {
                        while !cancel.is_cancelled() && tokio::time::Instant::now() < deadline {
                            let Some(frame) = live.next().now_or_never() else {
                                break;
                            };
                            let Some(Ok(frame)) = frame else {
                                // Leave reconnects to the regular poll/drive paths.
                                live = futures::stream::empty().boxed();
                                break;
                            };
                            let Some(ev) = ev_of(frame) else {
                                needs_replay = true;
                                break;
                            };
                            seen = seen.max(ev.seq);
                            session.observe_event(&client, 0, ev, true)?;
                        }
                    }
                }
                Err(e) => return Err(api(e)),
            }
            let Some(&ms) = delay else { break };
            tokio::select! {
                biased;
                () = cancel.cancelled() => return cancelled(),
                error = &mut timeout => return Err(error),
                () = tokio::time::sleep(Duration::from_millis(ms)) => {}
            }
        }
        backoff = &[];
        let poll = tokio::time::sleep(Duration::from_secs(1));
        tokio::pin!(poll);
        loop {
            let fr = tokio::select! {
                biased;
                () = cancel.cancelled() => return cancelled(),
                error = &mut timeout => return Err(error),
                () = &mut poll => break,
                f = live.next() => f,
            };
            let Some(ev) = (match fr {
                Some(Ok(f)) => ev_of(f),
                _ => {
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => return cancelled(),
                        error = &mut timeout => return Err(error),
                        result = async {
                            let stream = ok(read_during_turn(|| {
                                sdk.stream_session_with_descendants(sid, seen, true)
                            })
                            .await)?;
                            (&mut poll).await;
                            Ok::<_, Error>(stream)
                        } => live = result?,
                    }
                    None
                }
            }) else {
                needs_replay = true;
                break;
            };
            seen = seen.max(ev.seq);
            let finished = match &ev.payload {
                Some(P::MessageStarted(m)) if m.role != Role::Assistant as i32 => {
                    not_ans.insert(m.message.clone());
                    false
                }
                Some(P::SessionReverted(_)) => true,
                Some(P::MessageFinished(m))
                    if m.finish != FinishReason::ToolCalls as i32
                        && !not_ans.contains(&m.message) =>
                {
                    true
                }
                _ => false,
            };
            session.observe_event(&client, 0, ev, true)?;
            if finished {
                break;
            }
        }
    };
    prompt.bind(&turn.id);
    let mut out = Output::new(session, client, turn.id.clone(), seen, wants);
    if waited {
        out.3 = Phase::Waiting;
    }
    out.16 = !session.backend.no_follow.load(Relaxed);
    let res = async {
        // Backfill only pre-turn events here; applying this turn's durable
        // events before its live stream could put Applied ahead of Progress.
        out.replay_before_turn().await?;
        out.drive(live, cancel).await
    }
    .await;
    // Withdraw before any further RPC on the error path, too.
    out.8.clear();
    let mut unreachable = false;
    if let Err(error) = &res {
        let (status, detail) = if cancel.is_cancelled() {
            (CompactionStatus::Cancelled, None)
        } else {
            (CompactionStatus::Failed, Some(error.message.to_string()))
        };
        let _ = out.finish_compaction(status, detail);
        // A user cancel would replace the shutdown cause that a restart restores.
        if cancel.is_cancelled() || !session.stopping.load(Relaxed) {
            unreachable = matches!(
                read_during_turn(|| sdk.cancel_matching_turn(sid, &turn.id)).await,
                Err(SdkError::Http(_))
            );
        }
    }
    if !cancel.is_cancelled()
        && !turn.id.is_empty()
        && lost_turn(&res, session.stopping.load(Relaxed), unreachable)
    {
        let mut turns = std::mem::take(&mut out.17);
        turns.insert(turn.id);
        *lock(&session.interrupted) = Some(Interrupted { turns, since: wm });
        return Err(turn_interrupted());
    }
    res.map(|reason| PromptResponse::new(reason).usage(out.10))
}

/// Admit `kind` as a turn that stays open until the background jobs and
/// subagents it starts have finished and their results have been reported
/// (`await_background_work`), so `session/prompt` ends with the real end of
/// the work. A daemon that predates that field gets a plain turn.
async fn create_turn(
    session: &Session,
    sdk: &Sdk,
    kind: pb::create_turn_request::Kind,
    client_message_id: Option<String>,
) -> SdkRes<pb::TurnInfo> {
    if !session.backend.no_follow.load(Relaxed) {
        if let Some(t) = crate::headless::create_turn_awaiting_work(
            sdk,
            &session.id,
            kind.clone(),
            client_message_id.clone(),
        )
        .await?
        {
            return Ok(t);
        }
        session.backend.no_follow.store(true, Relaxed);
    }
    sdk.create_turn_request(&pb::CreateTurnRequest {
        session: session.id.to_string(),
        kind: Some(kind),
        await_background_work: false,
        client_message_id,
    })
    .await
}

// The mirror retains the last user message, which may be a steer. WaitTurn
// resolves it to the original turn. Zero would wait for completion, and a
// projected Admitted state alone does not prove that the turn is running.
async fn busy_turn_id(session: &Session, sdk: &Sdk) -> Option<String> {
    let user = lock(&session.observed)
        .0
        .messages()
        .into_iter()
        .find(|m| m.role == Role::User as i32)?
        .id
        .clone();
    let turn = sdk
        .wait_turn(&session.id, &user, Duration::from_millis(1))
        .await
        .ok()?;
    (turn.session == session.id && turn.state() == TurnState::Running && !turn.id.is_empty())
        .then_some(turn.id)
}

async fn busy_admission_timeout(
    session: &Session,
    sdk: &Sdk,
    deadline: tokio::time::Instant,
) -> Error {
    // Look up the optional ID during the final backoff, within the same budget.
    tokio::time::sleep_until(deadline - Duration::from_millis(100)).await;
    let mut data = json!({"timeoutMs": BUSY_ADMISSION_TIMEOUT.as_millis()});
    if let Ok(Some(id)) = tokio::time::timeout_at(deadline, busy_turn_id(session, sdk)).await {
        data["turnId"] = json!(id);
    }
    tokio::time::sleep_until(deadline).await;
    let message = format!(
        "Session is still busy after {} seconds. This prompt did not start. \
         Check the running turn in the original client or Hya TUI, then retry when it finishes.",
        BUSY_ADMISSION_TIMEOUT.as_secs(),
    );
    Error::new(-32010, message).data(data)
}

async fn run_compact(
    session: &Session,
    client: Editor,
    wants: u8,
    cancel: &CancellationToken,
) -> Result<PromptResponse> {
    let sdk = session.sdk();
    let wm = session.wm();
    let mut live = ok(sdk.stream_session(&session.id, wm).await)?;
    let mut out = Output::new(session, client, String::new(), wm, wants);
    out.replay().await?;
    let res = {
        let request = sdk.compact_session(&session.id);
        tokio::pin!(request);
        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => break None,
                Some(frame) = live.next() => out.frame(frame).await?,
                result = &mut request => break Some(result),
            }
        }
    };
    let Some(res) = res else {
        out.finish_compaction(CompactionStatus::Cancelled, None)?;
        return Ok(PromptResponse::new(StopReason::Cancelled));
    };
    // The POST and the session stream use separate connections. Give the
    // stream a chance to deliver its final progress frame before using the
    // response as a fallback (e.g. if the rewrite failed before `after`).
    if wants & 2 != 0
        && !out.13
        && let Ok(result) = tokio::time::timeout(Duration::from_millis(100), async {
            while !out.13 {
                let Some(frame) = live.next().await else {
                    break;
                };
                out.frame(frame).await?;
            }
            Ok::<(), Error>(())
        })
        .await
    {
        result?;
    }
    out.replay().await?;
    match res {
        Ok(_) => {
            out.finish_compaction(CompactionStatus::Cancelled, None)?;
            Ok(PromptResponse::new(StopReason::EndTurn))
        }
        Err(e) => {
            let e = api(e);
            out.finish_compaction(CompactionStatus::Failed, Some(e.message.to_string()))?;
            Err(e)
        }
    }
}

fn completed_compaction(id: CompactionId, message: Option<&pb::MessageInfo>) -> SessionUpdate {
    let mut sum = String::new();
    if let Some(m) = message {
        for p in &m.parts {
            if let Some(pb::part_info::Kind::Text(t)) = &p.kind {
                sum.push_str(&t.text);
            }
        }
    }
    let mut update = CompactionUpdate::new(id, CompactionStatus::Completed);
    if !sum.is_empty() {
        update = update.summary(vec![sum.into()]);
    }
    SessionUpdate::CompactionUpdate(update)
}

/// A provider error is being retried: tell the editor why the turn waits.
fn retry_notice(x: &pb::ExtensionEvent) -> Option<Notice> {
    use hya_engine::core_kernel::kernel::round_retry::{BUNDLE, KIND, RoundRetry};
    if x.bundle != BUNDLE || x.kind != KIND {
        return None;
    }
    let payload = serde_json::to_value(x.payload.as_ref()?).ok()?;
    let r = RoundRetry::parse(&x.bundle, &x.kind, &payload)?;
    let n = Notice::new(NoticeSeverity::Warning, r.summary());
    Some(if r.error.is_empty() {
        n
    } else {
        n.description(r.error)
    })
}

/// A requested reasoning effort was unsupported and downgraded along the fallback chain.
fn effort_fallback_notice(x: &pb::ExtensionEvent) -> Option<Notice> {
    use hya_engine::core_kernel::kernel::effort_fallback::{BUNDLE, EffortFallback, KIND};
    if x.bundle != BUNDLE || x.kind != KIND {
        return None;
    }
    let payload = serde_json::to_value(x.payload.as_ref()?).ok()?;
    let fb = EffortFallback::parse(&x.bundle, &x.kind, &payload)?;
    let n = Notice::new(NoticeSeverity::Warning, fb.summary());
    Some(if fb.reason.is_empty() {
        n
    } else {
        n.description(fb.reason)
    })
}

fn record_turn_usage(sum: &mut Option<Usage>, turn: &str, event: &pb::TokensRecorded) {
    if event.message != turn {
        return;
    }
    if let Some(usage) = event.usage {
        let sum = sum.get_or_insert_with(|| Usage::new(0, 0, 0));
        sum.input_tokens += usage.input;
        sum.output_tokens += usage.output;
        *sum.thought_tokens.get_or_insert(0) += usage.reasoning;
        *sum.cached_read_tokens.get_or_insert(0) += usage.cache_read;
        *sum.cached_write_tokens.get_or_insert(0) += usage.cache_write;
        // `output` already includes `reasoning` (hya.v2 `TokenUsage`).
        sum.total_tokens += usage.input + usage.cache_read + usage.cache_write + usage.output;
    }
}

/// A persisted steer receipt (`hya.steer` / `applied`) precedes the steered
/// user message (`messageId`) in the same batch. It marks a segment boundary
/// inside the owning ACP prompt rather than a new turn.
fn steer_applied_message(x: &pb::ExtensionEvent, turn: &str) -> Option<String> {
    if x.bundle != "hya.steer" || x.kind != "applied" {
        return None;
    }
    let payload = serde_json::to_value(x.payload.as_ref()?).ok()?;
    if payload.get("turnId")?.as_str()? != turn {
        return None;
    }
    payload
        .get("messageId")?
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

// The stream and durable catch-up can still contain earlier events after
// CreateTurn succeeds. Only our user message ends the wait on both paths.
#[derive(PartialEq, Eq)]
enum Phase {
    Waiting,
    Active,
    Other,
}

struct Output<'a>(
    &'a Session,
    Editor,
    String,
    Phase,
    SessionMirror,
    Updates,
    u8,
    HashSet<String>, // Forwarded or already resolved interaction IDs.
    HashMap<String, BoxFuture<'a, Result<()>>>,
    crate::headless::Asks,
    Option<Usage>,
    Option<String>,       // Latest assistant message of this turn.
    Option<CompactionId>, // Active ACP compaction, if any.
    bool,                 // A compaction ended without a fold; its outcome is still open.
    Option<UsageUpdate>,  // Latest context usage sent this turn; refreshed with cost at the end.
    HashSet<String>,      // Assistant messages of this turn, wake-up turns included.
    bool,                 // The turn awaits background work: wake-up turns belong to this prompt.
    HashSet<String>, // User messages inside this turn: steers (`hya.steer` applied) and wake-ups.
    bool,            // Reattached to a restore already streamed by the idle watcher.
);
impl<'a> Output<'a> {
    fn new(session: &'a Session, client: Editor, turn: String, wm: u64, wants: u8) -> Self {
        Self(
            session,
            client,
            turn,
            Phase::Other,
            SessionMirror::from_messages(Vec::new(), wm),
            Updates(session.workdir.clone(), HashMap::new(), HashMap::new()),
            wants,
            HashSet::new(),
            HashMap::new(),
            crate::headless::Asks::new(session.id.clone()),
            None,
            None,
            None,
            false,
            None,
            HashSet::new(),
            false,
            HashSet::new(),
            false,
        )
    }

    async fn frame(&mut self, frame: SdkRes<pb::StreamFrame>) -> Result<()> {
        match frame.ok().map(ev_of) {
            Some(Some(ev)) => self.event(ev).await,
            _ => {
                self.resync();
                Ok(())
            }
        }
    }

    fn finish_compaction(&mut self, status: CompactionStatus, error: Option<String>) -> Result<()> {
        if let Some(id) = self.12.take() {
            let mut update = CompactionUpdate::new(id, status);
            if let Some(error) = error {
                update = update.error(error);
            }
            self.0
                .send(&self.1, SessionUpdate::CompactionUpdate(update))?;
        }
        Ok(())
    }

    async fn drain_turn(&mut self, live: &mut Live<'_>) -> Result<()> {
        // WaitTurn can beat the live-only compaction frames. Read through the
        // assistant's finish, bounded by one poll interval if the stream stalls.
        let deadline = tokio::time::Instant::now() + TURN_POLL;
        loop {
            let awaiting_finish = self.6 & 2 != 0
                && self
                    .11
                    .as_deref()
                    .and_then(|id| self.4.message(id))
                    .is_none_or(|m| {
                        m.finish == FinishReason::Unspecified as i32
                            || m.finish == FinishReason::ToolCalls as i32
                    });
            let next = if awaiting_finish {
                tokio::time::timeout_at(deadline, live.next()).await.ok()
            } else {
                live.next().now_or_never()
            };
            let Some(Some(Ok(frame))) = next else { break };
            let Some(event) = ev_of(frame) else {
                self.resync();
                break;
            };
            self.event(event).await?;
        }
        Ok(())
    }

    async fn drive(
        &mut self,
        mut live: Live<'_>,
        cancel: &CancellationToken,
    ) -> Result<StopReason> {
        let sdk = self.0.sdk();
        let (sid, turn, mut cancelling) = (self.0.id.clone(), self.2.clone(), false);
        loop {
            let wait = read_during_turn(|| sdk.wait_turn(&sid, &turn, TURN_POLL));
            tokio::pin!(wait);
            let mut reconn = false;
            let info = loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled(), if !cancelling => {
                        cancelling = true;
                        self.8.clear();
                        ok(sdk.cancel_matching_turn(&sid, &turn).await)?;
                    }
                    // Observe turn stops and interaction resolutions before a ready editor answer.
                    info = &mut wait => break ok(info)?,
                    f = live.next(), if !reconn => match f.and_then(|r| r.ok()).map(ev_of) {
                        Some(Some(e)) => self.event(e).await?,
                        Some(None) => {
                            self.resync();
                            self.replay().await?;
                            if self.3 == Phase::Active && !cancelling {
                                self.reconcile_interactions(&sdk, &sid, &turn).await?;
                            }
                        }
                        None => { self.resync(); reconn = true; }
                    },
                    r = poll_fn(|cx| {
                        let ready = self.8.iter_mut().find_map(|(id, task)| {
                            match task.as_mut().poll(cx) {
                                Poll::Ready(result) => Some((id.clone(), result)),
                                Poll::Pending => None,
                            }
                        });
                        let Some((id, result)) = ready else { return Poll::Pending };
                        self.8.remove(&id);
                        Poll::Ready(result)
                    }), if !cancelling && !self.8.is_empty() => r?,
                }
            };
            if let Ok(TurnState::Finished | TurnState::Cancelled | TurnState::Failed) =
                TurnState::try_from(info.state)
            {
                self.8.clear();
                if !reconn {
                    self.drain_turn(&mut live).await?;
                }
                self.replay().await?;
                // A side call or descendant may have recorded cost after the latest
                // context update. Refresh from the projection, not the event stream.
                if let Some(mut usage) = self.14.take()
                    && let Ok(session) = sdk.get_session(&sid).await
                {
                    let cost = session.total_cost.map(|c| Cost::new(c.amount, "USD"));
                    if usage.cost != cost {
                        usage.cost = cost;
                        self.0.send(&self.1, SessionUpdate::UsageUpdate(usage))?;
                    }
                }
                if cancelling || cancel.is_cancelled() || info.state == TurnState::Cancelled as i32
                {
                    self.finish_compaction(CompactionStatus::Cancelled, None)?;
                    return Ok(StopReason::Cancelled);
                }
                if info.state == TurnState::Failed as i32 {
                    return Err(failed_turn(info.error_code, info.error_message));
                }
                self.finish_compaction(CompactionStatus::Cancelled, None)?;
                return Ok(match FinishReason::try_from(info.finish) {
                    Ok(FinishReason::Length) => StopReason::MaxTokens,
                    Ok(FinishReason::Refusal) => StopReason::Refusal,
                    _ => StopReason::EndTurn,
                });
            }
            if reconn {
                live = ok(read_during_turn(|| {
                    sdk.stream_session_with_descendants(&sid, self.4.last_seq, true)
                })
                .await)?;
                self.replay().await?;
            }
            if self.3 == Phase::Active && !cancelling {
                self.reconcile_interactions(&sdk, &sid, &turn).await?;
            }
        }
    }
    async fn reconcile_interactions(&mut self, sdk: &Sdk, sid: &str, turn: &str) -> Result<()> {
        let Ok(all) = read_during_turn(|| sdk.list_all_interactions()).await else {
            return Ok(());
        };
        let mut live_ids = HashSet::with_capacity(all.len());
        let mut pending = Vec::new();
        for a in all {
            live_ids.insert(a.id.clone());
            if self.9.belongs(sdk, &a.session).await {
                pending.push(a);
            }
        }
        // The daemon pages by offset. A resolution on an earlier page can shift
        // an unanswered request past the cursor. Confirm absence before withdrawing it.
        if self.8.keys().any(|id| !live_ids.contains(id)) {
            let Ok(confirm) = read_during_turn(|| sdk.list_all_interactions()).await else {
                return Ok(());
            };
            live_ids.extend(confirm.into_iter().map(|a| a.id));
            self.8.retain(|id, _| live_ids.contains(id));
        }
        // A later turn could have started between WaitTurn and the list.
        // Validate a restored turn *after* taking the snapshot before asking.
        if self.18 && !pending.is_empty() {
            let state =
                ok(read_during_turn(|| sdk.wait_turn(sid, turn, Duration::from_millis(1))).await)?;
            if state.state() != TurnState::Running {
                return Ok(());
            }
        }
        for a in pending {
            self.ask(a);
        }
        Ok(())
    }
    fn resync(&mut self) {
        let f = pb::stream_frame::Frame::Resync(pb::ResyncFrame {
            last_seq: self.4.last_seq,
        });
        self.4.apply(&pb::StreamFrame { frame: Some(f) });
        self.0.resync_observed();
    }
    async fn replay_before_turn(&mut self) -> Result<()> {
        self.replay_events(true).await
    }
    async fn replay(&mut self) -> Result<()> {
        self.replay_events(false).await
    }
    async fn replay_events(&mut self, before_turn: bool) -> Result<()> {
        let sdk = self.0.sdk();
        while let Some((next, evs)) =
            ok(read_during_turn(|| next_events(&sdk, &self.0.id, self.4.last_seq)).await)?
        {
            for ev in evs {
                if before_turn
                    && matches!(&ev.payload, Some(P::MessageStarted(m)) if m.message == self.2)
                {
                    return Ok(());
                }
                self.event(ev).await?;
            }
            self.4.last_seq = next;
        }
        Ok(())
    }
    async fn event(&mut self, ev: pb::StreamEvent) -> Result<()> {
        if ev.seq != 0 && ev.seq <= self.4.last_seq {
            return Ok(());
        }
        let own = ev.session.is_empty() || ev.session == self.0.id;
        let manual = self.2.is_empty();
        if self.13
            && !manual
            && own
            && !matches!(
                &ev.payload,
                Some(
                    P::SessionCostChanged(_)
                        | P::PermissionRequested(_)
                        | P::QuestionRequested(_)
                        | P::InteractionResolved(_)
                        | P::SessionGrantChanged(_)
                        | P::SessionGenerationChanged(_)
                )
            )
        {
            // The turn went on, so there was nothing to fold. After an error
            // report the rewrite failed, and the end of the turn says how.
            self.13 = false;
            if !matches!(&ev.payload, Some(P::ErrorReported(_))) {
                self.finish_compaction(CompactionStatus::Cancelled, None)?;
            }
        }
        match &ev.payload {
            Some(P::CompactionProgress(progress))
                if own
                    && (manual || self.3 == Phase::Active)
                    && self.6 & 2 != 0
                    && progress.manual == manual =>
            {
                if progress.active {
                    if self.12.is_none() {
                        let id = CompactionId::new(uuid::Uuid::new_v4().to_string());
                        self.0.send(
                            &self.1,
                            SessionUpdate::CompactionUpdate(CompactionUpdate::new(
                                id.clone(),
                                CompactionStatus::InProgress,
                            )),
                        )?;
                        self.12 = Some(id);
                    }
                } else {
                    // The end frame also follows a failed rewrite. The POST
                    // response (manual) or the turn's next event tells which.
                    self.13 = manual || self.12.is_some();
                }
            }
            Some(P::MessageStarted(m)) if own && m.message == self.2 => self.3 = Phase::Active,
            // Keep the wake-up turns of this prompt: a restart can interrupt one.
            Some(P::MessageStarted(m))
                if own
                    && !manual
                    && self.3 == Phase::Active
                    && self.16
                    && m.role == Role::User as i32 =>
            {
                self.17.insert(m.message.clone());
            }
            // A later user message starts another turn unless it is a steer
            // already attributed to this turn by `hya.steer` applied, or a
            // wake-up turn under `await_background_work` (a job notice or
            // subagent mail), whose output also belongs to this prompt.
            Some(P::MessageStarted(m))
                if own
                    && self.3 == Phase::Active
                    && !self.16
                    && !self.17.contains(&m.message)
                    && m.role == Role::User as i32 =>
            {
                self.3 = Phase::Other
            }
            // Turn IDs identify user messages; usage belongs to the assistant messages
            // that follow. The kernel reuses one across a turn's tool-call rounds.
            Some(P::MessageStarted(m))
                if own && self.3 == Phase::Active && m.role == Role::Assistant as i32 =>
            {
                self.11 = Some(m.message.clone());
                self.15.insert(m.message.clone());
            }
            Some(P::PermissionRequested(p)) if self.3 == Phase::Active && !self.18 => {
                if let Some(a) = &p.interaction {
                    self.ask(a.clone());
                }
            }
            Some(P::QuestionRequested(q)) if self.3 == Phase::Active && !self.18 => {
                if let Some(a) = &q.interaction {
                    self.ask(a.clone());
                }
            }
            Some(P::InteractionResolved(r)) => {
                // Dropping an unanswered SDK request sends $/cancel_request. Remember the
                // ID even if the request hasn't reached the editor yet.
                self.7.insert(r.request.clone());
                self.8.remove(&r.request);
            }
            Some(P::ExtensionEvent(x)) if own => {
                // The applied receipt carries the steered message ID and must be
                // seen even before `self.3` flips back for a replayed turn.
                if let Some(mid) = steer_applied_message(x, &self.2) {
                    self.17.insert(mid);
                }
                if self.3 == Phase::Active
                    && self.6 & 4 != 0
                    && let Some(n) = retry_notice(x).or_else(|| effort_fallback_notice(x))
                {
                    self.0.send(&self.1, SessionUpdate::Notice(n))?;
                }
            }
            _ => {}
        }
        if let Some(P::ServerStopping(s)) = &ev.payload {
            self.0.stop_notice(&self.1, self.6, s)?;
        }
        if !own {
            return Ok(());
        }
        if !manual && self.3 != Phase::Active {
            self.4.last_seq = self.4.last_seq.max(ev.seq);
            return self
                .0
                .observe_event(&self.1, 0, ev, self.3 == Phase::Waiting);
        }
        if manual || self.18 {
            // The session mirror renders the messages: compaction does not own the
            // running turn, and the idle watcher already streamed part of a restored one.
            self.0.observe(&self.1, ev.clone())?;
        } else {
            self.0.publish(&self.1, &ev)?;
        }
        if let Some(P::TokensRecorded(t)) = &ev.payload
            && own
            && !t.message.is_empty()
        {
            // The first message of a restored turn may have started before the reattach.
            if self.18 || self.15.contains(&t.message) {
                record_turn_usage(&mut self.10, &t.message, t);
            }
            let sz = lock(&self.0.config).cur().map_or(0, |m| m.context_limit);
            if let Some(u) = t.usage.as_ref().filter(|_| sz > 0) {
                let used = u.input + u.cache_read + u.cache_write + u.output;
                let cost = self
                    .0
                    .sdk()
                    .get_session(&self.0.id)
                    .await
                    .ok()
                    .and_then(|s| s.total_cost)
                    .map(|c| Cost::new(c.amount, "USD"));
                let usage = UsageUpdate::new(used, sz).cost(cost);
                self.14 = Some(usage.clone());
                self.0.send(&self.1, SessionUpdate::UsageUpdate(usage))?;
            }
        }
        let frame = pb::StreamFrame {
            frame: Some(pb::stream_frame::Frame::Event(ev)),
        };
        self.4.apply(&frame);
        let Some(pb::stream_frame::Frame::Event(ev)) = &frame.frame else {
            return Ok(());
        };
        if let Some(P::CompactionApplied(c)) = &ev.payload
            && own
            && let Some(id) = self.12.take()
        {
            self.0.send(
                &self.1,
                completed_compaction(id, self.4.message(&c.message)),
            )?;
        }
        if manual || self.18 {
            return Ok(());
        }
        if let Some(msg) = updated_message(&self.4, ev)
            && msg.role == Role::Assistant as i32
        {
            for u in self.5.message(msg) {
                self.0.send(&self.1, u)?;
            }
        }
        Ok(())
    }
    fn ask(&mut self, a: pb::Interaction) {
        if self.7.insert(a.id.clone()) {
            self.8.insert(
                a.id.clone(),
                answer_ask(self.0, self.1.clone(), (self.6 & 1) != 0, a).boxed(),
            );
        }
    }
}

async fn answer_ask(s: &Session, c: Editor, elicit: bool, ask: pb::Interaction) -> Result<()> {
    let resp = if ask.r#type == InteractionType::Permission as i32 {
        let p = serde_json::to_value(&ask.payload).unwrap_or_default();
        let mut title = ask.title.clone();
        if let Some(g) = &ask.group {
            let mut subjs = Vec::new();
            for m in &g.sample_members {
                let pv = (m.action == "external_directory")
                    .then(|| serde_json::to_value(&m.input).ok())
                    .flatten();
                let x = js(pv.as_ref(), "path")
                    .and_then(ne)
                    .unwrap_or_else(|| m.resource.clone());
                if !x.is_empty() && !subjs.contains(&x) {
                    subjs.push(x);
                }
            }
            title = format!("{title} · {} calls · {}", g.member_count, g.group_pattern);
            if !subjs.is_empty() {
                let _ = write!(title, " · Subjects: {}", subjs.join(", "));
            }
        }
        let f = ask_fields(
            js(Some(&p), "action"),
            js(Some(&p), "resource"),
            js(Some(&p), "tool").unwrap_or_default(),
            p.get("input"),
        )
        .title(title);
        let call = ToolCallUpdate::new(js(Some(&p), "callId").unwrap_or(&ask.id).to_owned(), f);
        let mut opts = Vec::new();
        if let Some(g) = &ask.group {
            for &(id, l, sc) in &GROUP_ALLOW {
                if g.available_scopes.contains(&(sc as i32)) {
                    let k = if sc == ASc::Always {
                        PermissionOptionKind::AllowAlways
                    } else {
                        PermissionOptionKind::AllowOnce
                    };
                    opts.push(PermissionOption::new(id, l, k));
                }
            }
            opts.push(PermissionOption::new(
                "deny_group",
                "Deny group",
                PermissionOptionKind::RejectOnce,
            ));
        } else {
            opts.push(PermissionOption::new(
                "allow",
                "Allow once",
                PermissionOptionKind::AllowOnce,
            ));
            if p["always"].as_array().is_some_and(|a| !a.is_empty()) {
                opts.push(PermissionOption::new(
                    "always",
                    "Always allow",
                    PermissionOptionKind::AllowAlways,
                ));
            }
            opts.push(PermissionOption::new(
                "deny",
                "Reject once",
                PermissionOptionKind::RejectOnce,
            ));
        }
        let sel = match c
            .send_request(RequestPermissionRequest::new(s.id.clone(), call, opts))
            .block_task()
            .await
            .map(|r| r.outcome)
        {
            Ok(RequestPermissionOutcome::Selected(x)) => x.option_id.0,
            _ => "deny".into(),
        };
        if let Some(g) = &ask.group {
            let sc = GROUP_ALLOW.iter().find_map(|&(id, _, sc)| {
                (sel.as_ref() == id && g.available_scopes.contains(&(sc as i32))).then_some(sc)
            });
            let dec = if sc.is_some() {
                PGD::Allow
            } else {
                PGD::DenyGroup
            } as i32;
            R::PermissionGroup(pb::PermissionGroupResponse {
                decision: dec,
                scope: sc.map_or(0, |x| x as i32),
                budget: None,
            })
        } else {
            R::Permission(pb::PermissionResponse {
                allowed: matches!(sel.as_ref(), "allow" | "always"),
                persist: sel.as_ref() == "always",
            })
        }
    } else {
        question_response(&s.id, &c, elicit, &ask).await?
    };
    let r = match resp {
        R::PermissionGroup(g) => s.sdk().respond_permission_group(&ask, g).await,
        r => s.sdk().respond_interaction(&ask.id, r).await,
    };
    match r {
        Ok(_) => Ok(()),
        Err(SdkError::Api { code, .. }) if code == "not_found" => Ok(()),
        Err(e) => Err(api(e)),
    }
}

async fn question_response(
    session: &str,
    editor: &Editor,
    elicit: bool,
    ask: &pb::Interaction,
) -> Result<R> {
    let mut payload = serde_json::to_value(&ask.payload).map_err(Error::into_internal_error)?;
    let questions: Vec<QuestionInfo> = if let Some(questions) = payload.get_mut("questions") {
        serde_json::from_value(questions.take()).map_err(Error::into_internal_error)?
    } else {
        vec![QuestionInfo {
            question: ask.title.clone(),
            header: ask.detail.clone(),
            options: ask
                .options
                .iter()
                .map(|label| QuestionOption {
                    label: label.clone(),
                    description: String::new(),
                })
                .collect(),
            multiple: None,
            custom: None,
            default: None,
        }]
    };
    let answers = if elicit {
        form_answers(session, editor, &ask.title, &questions).await
    } else if questions
        .iter()
        .all(|q| !q.options.is_empty() && q.multiple != Some(true))
    {
        choose_answers(session, editor, &ask.id, &questions).await
    } else {
        return Ok(R::Question(pb::QuestionResponse {
            rejected: true,
            unsupported_reason: "ACP client does not advertise `elicitation.form`, which is required to display free-text or multi-select questions".into(),
            ..Default::default()
        }));
    };
    Ok(match answers {
        Some(answers) => R::QuestionBatch(pb::QuestionBatchResponse { answers }),
        None => R::Question(pb::QuestionResponse {
            rejected: true,
            ..Default::default()
        }),
    })
}

async fn form_answers(
    session: &str,
    editor: &Editor,
    title: &str,
    questions: &[QuestionInfo],
) -> Option<Vec<pb::QuestionAnswer>> {
    // ACP v1 serializes properties in key order.
    let width = questions.len().saturating_sub(1).to_string().len();
    let question_key = |i| format!("q{i:0width$}");
    let mut schema = ElicitationSchema::new();
    for (i, q) in questions.iter().enumerate() {
        let key = question_key(i);
        let mut description = q.header.clone();
        for option in &q.options {
            if !option.description.is_empty() {
                let _ = write!(description, "\n{}: {}", option.label, option.description);
            }
        }
        let description = ne(description.trim());
        let custom = q.custom == Some(true);
        if q.options.is_empty() {
            let field = StringPropertySchema::new()
                .title(q.question.clone())
                .description(description)
                .default_value(q.default.clone());
            schema = schema.property(key, field, q.default.is_none());
        } else {
            let labels = q.options.iter().map(|o| o.label.clone()).collect();
            if q.multiple == Some(true) {
                let field = MultiSelectPropertySchema::new(labels)
                    .title(q.question.clone())
                    .description(description);
                schema = schema.property(key.clone(), field, !custom);
            } else {
                let field = StringPropertySchema::new()
                    .title(q.question.clone())
                    .description(description)
                    .enum_values(labels);
                schema = schema.property(key.clone(), field, !custom);
            }
            if custom {
                let field =
                    StringPropertySchema::new().title(format!("{} (other / custom)", q.question));
                // Paseo and T3 Code recognize `_other` as a companion input.
                schema = schema.property(format!("{key}_other"), field, false);
            }
        }
    }
    let form = ElicitationFormMode::new(ElicitationSessionScope::new(session.to_owned()), schema);
    let message = if questions.len() == 1 {
        title.to_owned()
    } else {
        "Answer the agent's questions".into()
    };
    let response = editor
        .send_request(CreateElicitationRequest::new(form, message))
        .block_task()
        .await;
    match response.map(|r| r.action) {
        Ok(ElicitationAction::Accept(a)) => {
            let mut content = a.content.unwrap_or_default();
            questions
                .iter()
                .enumerate()
                .map(|(i, q)| {
                    use ElicitationContentValue::{String as Text, StringArray};
                    let key = question_key(i);
                    let select = !q.options.is_empty();
                    if select
                        && q.custom == Some(true)
                        && let Some(Text(text)) = content
                            .remove(&format!("{key}_other"))
                            .or_else(|| content.remove(&format!("{key}_custom")))
                        && let Some(text) = ne(text.trim())
                    {
                        return Some(pb::QuestionAnswer { labels: vec![text] });
                    }
                    let multiple = select && q.multiple == Some(true);
                    let labels = match content.remove(&key) {
                        Some(StringArray(mut labels)) if multiple => {
                            let mut seen = HashSet::new();
                            labels.retain(|label| seen.insert(label.clone()));
                            labels
                        }
                        Some(Text(text)) if !text.is_empty() => vec![text],
                        None | Some(Text(_)) if !select => Vec::new(),
                        None if multiple => Vec::new(),
                        _ => return None,
                    };
                    if select
                        && labels
                            .iter()
                            .any(|label| !q.options.iter().any(|o| o.label == *label))
                    {
                        return None;
                    }
                    Some(pb::QuestionAnswer { labels })
                })
                .collect()
        }
        _ => None,
    }
}

async fn choose_answers(
    session: &str,
    editor: &Editor,
    request: &str,
    questions: &[QuestionInfo],
) -> Option<Vec<pb::QuestionAnswer>> {
    let mut answers = Vec::with_capacity(questions.len());
    for (i, q) in questions.iter().enumerate() {
        let mut options: Vec<_> = q
            .options
            .iter()
            .enumerate()
            .map(|(j, o)| {
                PermissionOption::new(
                    format!("opt_{j}"),
                    o.label.clone(),
                    PermissionOptionKind::AllowOnce,
                )
            })
            .collect();
        options.push(PermissionOption::new(
            "cancel",
            "Cancel",
            PermissionOptionKind::RejectOnce,
        ));
        let call = ToolCallUpdate::new(
            format!("{request}:q{i}"),
            ToolCallUpdateFields::new().title(q.question.clone()),
        );
        let response = editor
            .send_request(RequestPermissionRequest::new(
                session.to_owned(),
                call,
                options,
            ))
            .block_task()
            .await
            .ok()?;
        let RequestPermissionOutcome::Selected(selected) = response.outcome else {
            return None;
        };
        let index = selected
            .option_id
            .0
            .strip_prefix("opt_")?
            .parse::<usize>()
            .ok()?;
        answers.push(pb::QuestionAnswer {
            labels: vec![q.options.get(index)?.label.clone()],
        });
    }
    Some(answers)
}

fn updated_message<'a>(
    mirror: &'a SessionMirror,
    ev: &pb::StreamEvent,
) -> Option<&'a pb::MessageInfo> {
    let mid = match &ev.payload {
        Some(P::PartStarted(p)) => &p.message,
        Some(P::PartAppended(p)) => &p.message,
        Some(P::PartReplaced(p)) => &p.message,
        Some(P::PartsAdded(p)) => &p.message,
        Some(P::ToolStateChanged(p)) => &p.message,
        _ => return None,
    };
    mirror.message(mid)
}

struct Updates(PathBuf, HashMap<String, usize>, HashMap<String, i32>);
impl Updates {
    fn message(&mut self, msg: &pb::MessageInfo) -> Vec<SessionUpdate> {
        let user = msg.role == Role::User as i32;
        if !user && msg.role != Role::Assistant as i32 {
            return Vec::new();
        }
        msg.parts
            .iter()
            .filter_map(|p| self.part(&msg.id, user, p))
            .collect()
    }
    fn part(&mut self, mid: &str, user: bool, part: &pb::PartInfo) -> Option<SessionUpdate> {
        // One Hya assistant message can span several model calls. Editors group
        // chunks by messageId, so keep each part at its position among tools.
        let ch = |b: ContentBlock| {
            let id = if user {
                MessageId::new(mid)
            } else {
                MessageId::new(format!("{mid}:{}", part.id))
            };
            ContentChunk::new(b).message_id(id)
        };
        let mut delta = |id: &str, text: &str| {
            let p = self.1.entry(id.into()).or_default();
            let d = text.get(*p..).filter(|d| !d.is_empty())?;
            *p = text.len();
            Some(ch(d.to_owned().into()))
        };
        Some(match part.kind.as_ref()? {
            pb::part_info::Kind::Text(t) => {
                let c = delta(&part.id, &t.text)?;
                if user {
                    SessionUpdate::UserMessageChunk(c)
                } else {
                    SessionUpdate::AgentMessageChunk(c)
                }
            }
            pb::part_info::Kind::Reasoning(r) if !user => {
                SessionUpdate::AgentThoughtChunk(delta(&part.id, &r.text)?)
            }
            pb::part_info::Kind::Attachment(a) if user => {
                if self.1.insert(part.id.clone(), 0).is_some() {
                    return None;
                }
                let blk = if a.path.is_empty() {
                    let lbl = if a.mime.is_empty() {
                        format!("[Image: {}]", a.name)
                    } else {
                        format!("[Image: {} ({})]", a.name, a.mime)
                    };
                    lbl.into()
                } else {
                    ContentBlock::ResourceLink(
                        ResourceLink::new(&*a.name, format!("file://{}", a.path))
                            .mime_type(ne(&a.mime)),
                    )
                };
                SessionUpdate::UserMessageChunk(ch(blk))
            }
            pb::part_info::Kind::ToolCall(t) if !user && !t.call_id.is_empty() => self.tool(t)?,
            _ => return None,
        })
    }
    fn tool(&mut self, t: &pb::ToolCallPart) -> Option<SessionUpdate> {
        // Load can already include a later state than the first event in catch-up.
        let prev = self.2.get(&t.call_id).copied();
        if prev.is_some_and(|state| {
            state == t.state
                || state == TES::Running as i32 && t.state == TES::Pending as i32
                || matches!(TES::try_from(state), Ok(TES::Ok | TES::Error | TES::Denied))
        }) {
            return None;
        }
        self.2.insert(t.call_id.clone(), t.state);
        let st = TES::try_from(t.state).unwrap_or_default();
        let status = match st {
            TES::Running => ToolCallStatus::InProgress,
            TES::Ok => ToolCallStatus::Completed,
            TES::Error | TES::Denied => ToolCallStatus::Failed,
            _ => ToolCallStatus::Pending,
        };
        let inp = serde_json::from_slice::<Value>(t.input_json.as_bytes()).ok();
        let out = serde_json::from_slice::<Value>(t.output_json.as_bytes()).ok();
        let raw_p = js(inp.as_ref(), "path");
        let path = raw_p
            .filter(|r| !r.contains("://"))
            .map(|r| norm_path(&self.0.join(r), false));
        let shown = path
            .as_ref()
            .map(|p| p.strip_prefix(&self.0).unwrap_or(p).display().to_string())
            .or_else(|| raw_p.map(str::to_owned));
        let dtitle = match (
            t.tool.as_str(),
            js(inp.as_ref(), "command"),
            js(inp.as_ref(), "pattern"),
        ) {
            ("read", ..) => format!("Read {}", shown.unwrap_or_default()),
            ("write", ..) => format!("Write {}", shown.unwrap_or_default()),
            ("edit", ..) => format!("Edit {}", shown.unwrap_or_default()),
            ("bash", Some(cmd), _) => cmd.into(),
            ("grep", _, Some(pat)) => format!("grep {pat}"),
            ("todo", ..) => "Update plan".into(),
            _ => t.tool.clone(),
        };
        let (locs, mut content) = file_details(&t.tool, inp.as_ref(), path);
        let title = js(out.as_ref(), "title").and_then(ne).unwrap_or(dtitle);
        let txt = match st {
            TES::Ok if content.is_empty() => js(out.as_ref(), "output"),
            TES::Error | TES::Denied => Some(t.error_message.as_str()),
            _ => None,
        };
        if let Some(s) = txt.filter(|s| !s.is_empty()) {
            content.push(ToolCallContent::from(s.to_owned()));
        }
        let mut flds = ToolCallUpdateFields::new()
            .status(status)
            .title(title)
            .kind(tool_kind(&t.tool, inp.as_ref()));
        flds = flds
            .content(content)
            .locations(locs)
            .raw_input(inp)
            .raw_output(out);
        let upd = ToolCallUpdate::new(t.call_id.clone(), flds);
        Some(if prev.is_none() {
            SessionUpdate::ToolCall(ToolCall::try_from(upd).ok()?.name(t.tool.clone()))
        } else {
            SessionUpdate::ToolCallUpdate(upd)
        })
    }
}

fn ask_fields(
    action: Option<&str>,
    resource: Option<&str>,
    tool: &str,
    input: Option<&Value>,
) -> ToolCallUpdateFields {
    let fa = action.filter(|n| matches!(*n, "read" | "edit" | "write" | "grep"));
    let name = fa.unwrap_or(if tool.is_empty() {
        action.unwrap_or_default()
    } else {
        tool
    });
    let (kind, locs, content) = if action == Some("external_directory") {
        let mut locs = Vec::new();
        if let Some(p) = resource
            .map(|p| match p.strip_suffix("/*") {
                Some("") => "/",
                Some(d) => d,
                None => p,
            })
            .map(Path::new)
            .filter(|p| p.is_absolute())
        {
            locs.push(ToolCallLocation::new(norm_path(p, true)));
        }
        (ToolKind::Other, locs, Vec::new())
    } else {
        let ok_p = js(input, "path").is_none_or(|p| !p.contains("://"));
        let path = resource
            .filter(|r| fa.is_some() && ok_p && !r.contains("://"))
            .map(Path::new)
            .filter(|p| p.is_absolute())
            .map(|p| norm_path(p, true));
        let (locs, content) = file_details(name, input, path);
        let kind_name = if matches!(tool, "apply_patch" | "patch") {
            tool
        } else {
            name
        };
        (tool_kind(kind_name, input), locs, content)
    };
    ToolCallUpdateFields::new()
        .kind(kind)
        .locations(locs)
        .content(content)
        .raw_input(input.cloned())
}
fn norm_path(path: &Path, resolve: bool) -> PathBuf {
    let (mut base, tail) = if resolve {
        path.ancestors()
            .find_map(|a| {
                std::fs::canonicalize(a)
                    .ok()
                    .and_then(|r| path.strip_prefix(a).ok().map(|t| (r, t)))
            })
            .unwrap_or_else(|| (PathBuf::new(), path))
    } else {
        (PathBuf::new(), path)
    };
    for c in tail.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                base.pop();
            }
            other => base.push(other.as_os_str()),
        }
    }
    base
}
fn file_details(
    tool: &str,
    input: Option<&Value>,
    path: Option<PathBuf>,
) -> (Vec<ToolCallLocation>, Vec<ToolCallContent>) {
    let Some(path) = path else {
        return (Vec::new(), Vec::new());
    };
    let line = input
        .and_then(|i| i["offset"].as_u64())
        .and_then(|l| u32::try_from(l).ok());
    let mut content = Vec::new();
    match (tool, input) {
        ("write", _) => {
            if let Some(text) = js(input, "content") {
                content.push(ToolCallContent::Diff(Diff::new(path.clone(), text)));
            }
        }
        ("edit", Some(args)) => {
            // Show each requested pair without reading the file before approval.
            let edits = args["edits"]
                .as_array()
                .map_or(std::slice::from_ref(args), Vec::as_slice);
            for edit in edits {
                if let (Some(old), Some(new)) = (edit["old"].as_str(), edit["new"].as_str()) {
                    content.push(ToolCallContent::Diff(
                        Diff::new(path.clone(), new).old_text(old.to_owned()),
                    ));
                }
            }
        }
        _ => {}
    }
    (vec![ToolCallLocation::new(path).line(line)], content)
}
fn plan(items: &[pb::TodoItem], session_id: &str, operations: bool) -> SessionUpdate {
    // There is one todo list per session; use its session ID on replay and live updates.
    if operations && items.is_empty() {
        return SessionUpdate::PlanRemoved(PlanRemoved::new(session_id.to_owned()));
    }
    let mut out = Vec::with_capacity(items.len());
    for i in items {
        let st = match TodoStatus::try_from(i.status) {
            Ok(TodoStatus::InProgress) => PlanEntryStatus::InProgress,
            Ok(TodoStatus::Completed) => PlanEntryStatus::Completed,
            _ => PlanEntryStatus::Pending,
        };
        out.push(PlanEntry::new(&*i.content, PlanEntryPriority::Medium, st));
    }
    if operations {
        SessionUpdate::PlanUpdate(PlanUpdate::new(PlanUpdateContent::items(
            session_id.to_owned(),
            out,
        )))
    } else {
        SessionUpdate::Plan(Plan::new(out))
    }
}

pub(super) async fn run(
    db: String,
    flags: hya_app::app::RunFlags,
    temp: bool,
) -> anyhow::Result<()> {
    let _ =
        hya_app::app::builtin_selection_for(flags.runtime.bare, flags.runtime.bundles.as_deref())?;
    let model = flags.model.clone();
    let spec = daemon::DaemonSpec {
        db,
        flags,
        allow_hosts: Vec::new(),
        exe: crate::install_layout::active_bin_hya()?,
    };
    let url = daemon::start(&spec, daemon::START_WAIT)
        .await?
        .discovery
        .url;
    let boot = Sdk::for_local_daemon(&url, "")?.bootstrap().await?;
    let ver = boot.location.as_ref().map_or("", |l| l.version.as_str());
    anyhow::ensure!(
        semver::Version::parse(ver).is_ok_and(|v| v >= semver::Version::new(0, 54, 0)),
        "ACP requires hya backend 0.54.0 or newer (found {ver}). Run `hya server restart` for this database."
    );
    let options = serves_session_defaults(&url).await?;
    let agent = Arc::new(Agent {
        backend: Arc::new(Backend {
            spec: Some(spec),
            url: Mutex::new(url),
            no_follow: AtomicBool::default(),
        }),
        model,
        temp,
        options,
        ..Default::default()
    });
    let res = endpoint(&agent).connect_to(Stdio::new()).await;
    agent.shutdown.cancel();
    agent.work.close();
    agent.work.wait().await;
    res?;
    Ok(())
}

fn endpoint(agent: &Arc<Agent>) -> impl ConnectTo<Client> + use<> {
    macro_rules! on {
        ($b:expr, $a:ident, |$r:ident: $ty:ty, $rp:ident, $c:pat_param| $body:expr) => {{
            let $a = agent.clone();
            $b.on_receive_request(
                async move |$r: $ty, $rp, $c| $body,
                agent_client_protocol::on_receive_request!(),
            )
        }};
    }
    macro_rules! open {
        ($b:expr, $r:ident: $ty:ty, $roots:expr, $ex:expr, $fk:expr, $re:expr, $initial:expr, $mk:expr) => {
            on!($b, a, |$r: $ty, rp, c| a.open(
                $r.cwd,
                $roots,
                $r.mcp_servers,
                $ex,
                $fk,
                $re,
                $initial,
                $r.system_prompt,
                rp,
                c,
                $mk
            ))
        };
    }
    let b = agent_client_protocol::Agent.v1().name("hya");
    let b = on!(b, a, |_r: AuthStatusRequest, rp, _| a.auth_status(rp));
    let b = on!(b, a, |r: InitializeRequest, rp, _| rp
        .respond_with_result(a.initialize(r).await));
    let b = on!(b, _a, |_r: AuthenticateRequest, rp, _| rp
        .respond_with_error(inv(
            "hya does not support agent-side authentication"
        )));
    let b = open!(b, r: NewSessionRequest, r.additional_directories, None, false, false, r.config_options, |id, m, o| NewSessionResponse::new(id).modes(m).config_options(o));
    let b = open!(b, r: LoadSessionRequest, r.additional_directories, Some(r.session_id), false, true, r.config_options, |_, m, o| LoadSessionResponse::new().modes(m).config_options(o));
    let b = open!(b, r: ResumeSessionRequest, r.additional_directories, Some(r.session_id), false, false, r.config_options, |_, m, o| ResumeSessionResponse::new().modes(m).config_options(o));
    let b = open!(b, r: ForkSessionRequest, Vec::new(), Some(r.session_id), true, false, r.config_options, |id, m, o| ForkSessionResponse::new(id).modes(m).config_options(o));
    let b = on!(b, a, |r: SessionOptionsRequest, rp, _| {
        if let Err(e) = a.ready() {
            return rp.respond_with_error(e);
        }
        let mut gate = r.session_id.as_ref().map(|id| a.reserve_session_gate(id));
        a.spawn_cancellable(rp, move |a, cancel| async move {
            if let Some(gate) = gate.as_mut() {
                gate.acquire(&cancel).await?;
            }
            a.options(r).await
        })
    });
    let b = on!(b, a, |r: ListSessionsRequest, rp, _| {
        if let Err(e) = a.ready() {
            return rp.respond_with_error(e);
        }
        a.spawn_cancellable(rp, move |a, _| async move { a.list(r).await })
    });
    let b = on!(b, a, |r: SetSessionTitleRequest, rp, _| {
        if let Err(e) = a.ready() {
            return rp.respond_with_error(e);
        }
        if r.title.trim().is_empty() {
            return rp.respond_with_error(inv("title must not be empty"));
        }
        let mut gate = a.reserve_session_gate(&r.session_id);
        a.spawn_cancellable(rp, move |a, cancel| async move {
            gate.acquire(&cancel).await?;
            a.set_title(r).await
        })
    });
    let b = on!(b, a, |r: ArchiveSessionRequest, rp, _| {
        if let Err(e) = a.ready() {
            return rp.respond_with_error(e);
        }
        let mut gate = a.reserve_session_gate(&r.session_id);
        a.spawn_cancellable(rp, move |a, cancel| async move {
            gate.acquire(&cancel).await?;
            a.set_archived(&r.session_id, true)
                .await
                .map(|()| ArchiveSessionResponse::new())
        })
    });
    let b = on!(b, a, |r: UnarchiveSessionRequest, rp, _| {
        if let Err(e) = a.ready() {
            return rp.respond_with_error(e);
        }
        let mut gate = a.reserve_session_gate(&r.session_id);
        a.spawn_cancellable(rp, move |a, cancel| async move {
            gate.acquire(&cancel).await?;
            a.set_archived(&r.session_id, false)
                .await
                .map(|()| UnarchiveSessionResponse::new())
        })
    });
    let b = on!(b, a, |r: SessionStatusRequest, rp, _| {
        if let Err(e) = a.ready() {
            return rp.respond_with_error(e);
        }
        let mut gate = a.reserve_session_gate(&r.session_id);
        a.spawn_cancellable(rp, move |a, cancel| async move {
            gate.acquire(&cancel).await?;
            a.session_status(r).await
        })
    });
    let b = on!(b, a, |r: DeleteSessionRequest, rp, _| a
        .delete_session(r.session_id, rp));
    let b = on!(b, a, |r: SetSessionModeRequest, rp, c| {
        if let Err(e) = a.ready() {
            return rp.respond_with_error(e);
        }
        let v = SessionConfigOptionValue::value_id(r.mode_id.0.to_string());
        let mut gate = a.reserve_session_gate(&r.session_id);
        a.spawn_cancellable(rp, move |a, cancel| async move {
            gate.acquire(&cancel).await?;
            a.configure(&r.session_id, None, v, &c)
                .await
                .map(|_| SetSessionModeResponse::new())
        })
    });
    let b = on!(b, a, |r: SetSessionConfigOptionRequest, rp, c| {
        if let Err(e) = a.ready() {
            return rp.respond_with_error(e);
        }
        let mut gate = a.reserve_session_gate(&r.session_id);
        a.spawn_cancellable(rp, move |a, cancel| async move {
            gate.acquire(&cancel).await?;
            a.configure(&r.session_id, Some(&r.config_id.0), r.value, &c)
                .await
                .map(SetSessionConfigOptionResponse::new)
        })
    });
    let b = on!(b, a, |r: PromptRequest, rp, c| a.prompt(r, rp, c).await);
    let b = on!(b, a, |r: CloseSessionRequest, rp, _| {
        if let Err(e) = a.ready() {
            return rp.respond_with_error(e);
        }
        let mut gate = a.reserve_session_gate(&r.session_id);
        a.spawn_cancellable(rp, move |a, cancel| async move {
            gate.acquire(&cancel).await?;
            a.opened_root(&r.session_id).await.map(|s| {
                lock(&a.sessions).remove(&r.session_id);
                s.close();
                CloseSessionResponse::new()
            })
        })
    });
    // Catch-all for extension methods (any method starting with `_`). It is
    // registered last so every standard request hits its specific handler.
    let b = on!(b, a, |r: AgentRequest, rp, c| {
        match r {
            AgentRequest::ExtMethodRequest(ext) if ext.method.as_ref() == "_session/steering" => {
                let params = serde_json::from_str::<Value>(ext.params.get())
                    .map_err(|e| inv(format!("invalid steering params: {e}")));
                match params {
                    Ok(params) => a.steering(params, rp, c),
                    Err(e) => rp.respond_with_error(e),
                }
            }
            _ => rp.respond_with_error(Error::method_not_found()),
        }
    });
    let a = agent.clone();
    b.on_receive_notification(
        async move |r: CancelNotification, _| {
            if let Ok(s) = a.session(&r.session_id) {
                s.cancel();
            }
            Ok(())
        },
        agent_client_protocol::on_receive_notification!(),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use agent_client_protocol::{Channel, TransportFrame};
    use futures::StreamExt;
    use hya_api::v2 as pb;
    use serde_json::{Value, json};
    use std::{
        path::{Path, PathBuf},
        time::Duration,
    };

    #[tokio::test]
    async fn handoff_poll_repeats_the_same_wait_after_a_lost_connection() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let body = r#"{"id":"t","state":"TURN_STATE_FINISHED"}"#;
            for n in 0..3 {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                assert_eq!(
                    line,
                    "POST /v2/sessions/s/turns/t/wait?timeoutMs=350 HTTP/1.1\r\n"
                );
                while line != "\r\n" {
                    line.clear();
                    assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                }
                // Lose the first response entirely, then lose the second body.
                if n != 0 {
                    let header =
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
                    socket.write_all(header.as_bytes()).await.unwrap();
                    if n == 2 {
                        socket.write_all(body.as_bytes()).await.unwrap();
                    }
                }
            }
        });
        let sdk = Sdk::for_local_daemon(url, "").unwrap();
        let turn = read_during_turn(|| sdk.wait_turn("s", "t", TURN_POLL))
            .await
            .unwrap();
        assert_eq!(turn.id, "t");
        assert_eq!(turn.state, TurnState::Finished as i32);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn handoff_poll_bounds_retries_and_returns_api_errors_immediately() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sdk = Sdk::for_local_daemon(format!("http://{}", listener.local_addr().unwrap()), "")
            .unwrap();
        let server = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                drop(socket);
            }
        });
        let mut attempts = 0;
        let result = read_during_turn(|| {
            attempts += 1;
            sdk.list_interactions()
        })
        .await;
        server.abort();
        assert!(matches!(result, Err(SdkError::Http(_))));
        assert_eq!(attempts, 4);

        let mut attempts = 0;
        let result = read_during_turn(|| {
            attempts += 1;
            std::future::ready(Err::<(), _>(SdkError::Api {
                code: "session_busy".into(),
                message: "busy".into(),
            }))
        })
        .await;
        assert!(matches!(result, Err(SdkError::Api { .. })));
        assert_eq!(attempts, 1);
    }

    #[test]
    fn builtin_tool_kinds() {
        for (name, kind) in [
            ("plan_exit", ToolKind::SwitchMode),
            ("apply_patch", ToolKind::Edit),
            ("glob", ToolKind::Search),
            ("find", ToolKind::Search),
            ("ls", ToolKind::Read),
            ("lsp", ToolKind::Search),
            ("job", ToolKind::Execute),
            ("rewrite", ToolKind::Think),
            ("ask_user", ToolKind::Other),
        ] {
            assert_eq!(tool_kind(name, None), kind, "{name}");
        }
    }

    #[test]
    fn patch_tool_kind_uses_a_special_kind_only_for_one_delete_or_move() {
        for (patch, kind) in [
            ("*** Delete File: old.txt", ToolKind::Delete),
            (
                "*** Update File: old.txt\n*** Move to: new.txt",
                ToolKind::Move,
            ),
            (
                "*** Update File: old.txt\n*** Move to: new.txt\n@@\n-old\n+new",
                ToolKind::Move,
            ),
            ("*** Add File: new.txt\n+contents", ToolKind::Edit),
            (
                "*** Delete File: a.txt\n*** Delete File: b.txt",
                ToolKind::Edit,
            ),
            (
                "*** Update File: a.txt\n*** Move to: b.txt\n*** Delete File: c.txt",
                ToolKind::Edit,
            ),
        ] {
            let patch = format!("*** Begin Patch\n{patch}\n*** End Patch");
            for key in ["patchText", "patch"] {
                let input = json!({key: patch});
                assert_eq!(
                    tool_kind("apply_patch", Some(&input)),
                    kind,
                    "{key}: {patch}"
                );
            }
        }
    }

    #[test]
    fn system_prompt_joins_text_blocks_and_limits_bytes() {
        use hya_engine::engine::MAX_SESSION_INSTRUCTIONS_BYTES as LIMIT;
        let prompt = |first: String| {
            SystemPrompt::new(vec![ContentBlock::from(first), ContentBlock::from("end")])
        };
        let text = session_instructions(prompt("first".into())).unwrap();
        assert_eq!(text, "first\n\nend");

        // Count bytes in the final joined text, including its separator.
        let first = "é".repeat((LIMIT - 5) / 2);
        assert_eq!(
            session_instructions(prompt(format!("{first}x")))
                .unwrap()
                .len(),
            LIMIT
        );
        let err = session_instructions(prompt(format!("{first}é"))).unwrap_err();
        assert_eq!(serde_json::to_value(err).unwrap()["code"], -32602);
    }

    #[tokio::test]
    async fn invalid_system_prompts_fail_before_session_setup() {
        let agent = Arc::new(Agent::default());
        let (mut editor, adapter) = Channel::duplex();
        let task = tokio::spawn(endpoint(&agent).connect_to(adapter));
        let mut call = async |id: u64, method: &str, params: Value| {
            let msg = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
            editor
                .tx
                .unbounded_send(TransportFrame::Single(serde_json::from_value(msg).unwrap()))
                .unwrap();
            let Some(TransportFrame::Single(m)) =
                tokio::time::timeout(Duration::from_secs(5), editor.rx.next())
                    .await
                    .unwrap()
            else {
                panic!()
            };
            serde_json::to_value(m).unwrap()
        };
        let init = call(1, "initialize", json!({"protocolVersion":1})).await;
        assert_eq!(
            init["result"]["agentCapabilities"]["sessionCapabilities"]["systemPrompt"],
            json!({})
        );
        for (i, (method, prompt)) in [
            (
                "session/new",
                json!({"mode":"override", "content":[{"type":"text", "text":"hello"}]}),
            ),
            ("session/load", json!({"mode":"append", "content":[]})),
            (
                "session/resume",
                json!({"mode":"append", "content":[{"type":"image", "mimeType":"image/png", "data":"AQ=="}]}),
            ),
            (
                "session/fork",
                json!({"mode":"_future", "content":[{"type":"text", "text":"hello"}]}),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            // If validation doesn't happen first, this invalid cwd masks the
            // prompt error (and still also returns -32602).
            let res = call(
                i as u64 + 2,
                method,
                json!({"cwd":"relative", "mcpServers":[], "sessionId":"s", "systemPrompt":prompt}),
            )
            .await;
            assert_eq!(res["error"]["code"], -32602, "{method}: {res}");
            let data = res["error"]["data"].as_str().unwrap();
            assert!(data.contains("systemPrompt") || data.contains("instructions"), "{method}: {res}");
        }
        assert!(lock(&agent.sessions).is_empty());
        drop(editor);
        let _ = task.await;
    }

    #[test]
    fn initial_options_reject_duplicates_and_decode_as_select() {
        let request: NewSessionRequest = serde_json::from_value(json!({
            "cwd": "/work",
            "mcpServers": [],
            "configOptions": [
                {"configId": "mode", "value": "plan"},
                {"configId": "model", "type": "select", "value": "hya/offline"}
            ]
        }))
        .unwrap();
        assert!(validate_initial_options(&request.config_options).is_ok());
        let mode = &request.config_options[0];
        assert_eq!(mode.value.as_value_id().unwrap().0.as_ref(), "plan");
        let err = validate_initial_options(&[mode.clone(), mode.clone()]).unwrap_err();
        assert_eq!(serde_json::to_value(err).unwrap()["code"], -32602);
    }

    #[test]
    fn prompt_usage_accumulates_billed_rounds_of_its_turn() {
        let mut sum = None;
        for (message, factor) in [("other-turn", 100), ("", 100), ("turn", 1), ("turn", 2)] {
            record_turn_usage(
                &mut sum,
                "turn",
                &pb::TokensRecorded {
                    message: message.into(),
                    usage: Some(pb::TokenUsage {
                        input: factor,
                        output: factor * 3,
                        reasoning: factor * 2,
                        cache_read: factor * 4,
                        cache_write: factor * 5,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            );
        }
        let response = PromptResponse::new(StopReason::EndTurn).usage(sum);
        assert_eq!(
            serde_json::to_value(response).unwrap()["usage"],
            json!({
                "totalTokens": 39, "inputTokens": 3, "outputTokens": 9,
                "thoughtTokens": 6, "cachedReadTokens": 12, "cachedWriteTokens": 15
            })
        );
    }

    #[test]
    fn assistant_chunks_keep_their_place_around_tools_on_stream_and_replay() {
        use pb::part_info::Kind;
        let part = |id: &str, kind| pb::PartInfo {
            id: id.into(),
            kind: Some(kind),
        };
        let text = |s: &str| Kind::Text(pb::TextPart { text: s.into() });
        let mut msg = pb::MessageInfo {
            id: "m".into(),
            role: Role::Assistant as i32,
            parts: vec![part("intro", text("Check"))],
            ..Default::default()
        };
        let updates = || Updates("/w".into(), HashMap::new(), HashMap::new());
        let mut live = updates();
        let first = serde_json::to_value(live.message(&msg)).unwrap();
        msg.parts[0] = part("intro", text("Checking"));
        msg.parts.push(part(
            "tool",
            Kind::ToolCall(pb::ToolCallPart {
                call_id: "call".into(),
                tool: "read".into(),
                state: pb::ToolExecutionState::Ok as i32,
                ..Default::default()
            }),
        ));
        msg.parts.push(part(
            "thought",
            Kind::Reasoning(pb::ReasoningPart {
                text: "Verified".into(),
                ..Default::default()
            }),
        ));
        msg.parts.push(part("answer", text("Done")));
        let rest = serde_json::to_value(live.message(&msg)).unwrap();
        assert_eq!(rest[0]["content"]["text"], "ing");
        assert_eq!(rest[0]["messageId"], first[0]["messageId"]);
        assert_eq!(rest[1]["sessionUpdate"], "tool_call");
        assert_eq!(rest[1]["toolCallId"], "call");
        assert_eq!(rest[2]["sessionUpdate"], "agent_thought_chunk");
        assert_eq!(rest[3]["sessionUpdate"], "agent_message_chunk");
        let ids = [0, 2, 3].map(|i| rest[i]["messageId"].as_str().unwrap());
        assert_eq!(HashSet::from(ids).len(), 3, "{rest}");
        assert!(live.message(&msg).is_empty());

        let replay = serde_json::to_value(updates().message(&msg)).unwrap();
        assert_eq!(replay[0]["content"]["text"], "Checking");
        assert_eq!(replay[0]["messageId"], ids[0]);
        assert_eq!(
            replay.as_array().unwrap()[1..],
            rest.as_array().unwrap()[1..]
        );
    }

    #[test]
    fn prompt_turn_handles_commands_images_and_updates_dedupe() {
        let cmds = ["review".to_owned()];
        let Ok(pb::create_turn_request::Kind::Command(c)) = prompt_turn(
            vec![ContentBlock::Text(TextContent::new("/review  src/lib.rs "))],
            &cmds,
        ) else {
            panic!("expected command")
        };
        assert_eq!(
            (c.command.as_str(), c.arguments.as_str()),
            ("review", "src/lib.rs")
        );
        let img = ContentBlock::Image(
            ImageContent::new("aGk=", "image/png").uri("file:///w/shot.png".to_owned()),
        );
        let Ok(pb::create_turn_request::Kind::Prompt(p)) =
            prompt_turn(vec![ContentBlock::Text(TextContent::new("hi")), img], &[])
        else {
            panic!("expected prompt")
        };
        assert_eq!(
            (
                p.attachments[0].name.as_str(),
                p.attachments[0].data.as_slice()
            ),
            ("shot.png", b"hi".as_slice())
        );

        let mut upd = Updates(PathBuf::from("/w"), HashMap::new(), HashMap::new());
        let part = pb::PartInfo {
            id: "p".into(),
            kind: Some(pb::part_info::Kind::ToolCall(pb::ToolCallPart {
                call_id: "c".into(),
                tool: "edit".into(),
                input_json: r#"{"path":"../outside.rs","old":"x","new":"y"}"#.into(),
                state: pb::ToolExecutionState::Running as i32,
                ..Default::default()
            })),
        };
        let msg = pb::MessageInfo {
            id: "m".into(),
            role: pb::Role::Assistant as i32,
            parts: vec![part],
            ..Default::default()
        };
        assert_eq!(upd.message(&msg).len(), 1);
        assert!(upd.message(&msg).is_empty());
        let fields = ask_fields(Some("external_directory"), Some("/*"), "grep", None);
        assert_eq!(
            fields.locations.unwrap(),
            [ToolCallLocation::new(Path::new("/"))]
        );
    }

    #[test]
    fn batch_edit_approval_and_updates_show_each_requested_pair() {
        let input = json!({"path":"a.rs", "edits":[
            {"old":"two", "new":""}, {"old":"one", "new":"ONE\n1"}
        ]});
        let ask = ask_fields(Some("edit"), Some("/w/a.rs"), "edit", Some(&input));
        assert_eq!(ask.kind, Some(ToolKind::Edit));
        assert_eq!(ask.locations.unwrap(), [ToolCallLocation::new("/w/a.rs")]);
        assert_eq!(ask.raw_input, Some(input.clone()));
        let diffs = serde_json::to_value(ask.content.unwrap()).unwrap();
        assert_eq!(
            diffs,
            json!([
                {"type":"diff", "path":"/w/a.rs", "oldText":"two", "newText":""},
                {"type":"diff", "path":"/w/a.rs", "oldText":"one", "newText":"ONE\n1"}
            ])
        );
        let mut updates = Updates("/w".into(), HashMap::new(), HashMap::new());
        let mut call = pb::ToolCallPart {
            call_id: "batch".into(),
            tool: "edit".into(),
            input_json: input.to_string(),
            state: TES::Running as i32,
            ..Default::default()
        };
        let running = serde_json::to_value(updates.tool(&call).unwrap()).unwrap();
        assert_eq!(running["content"], diffs);
        call.state = TES::Error as i32;
        call.error_message = "overlap".into();
        let failed = serde_json::to_value(updates.tool(&call).unwrap()).unwrap();
        assert_eq!(failed["content"][1], diffs[1]);
        assert_eq!(failed["content"][2]["content"]["text"], "overlap");

        for other in [
            json!({"path":"local://a", "edits": input["edits"]}),
            json!({"path":"a.rs", "edits":[{"op":"replace", "pos":"1#AB", "lines":["x"]}]}),
        ] {
            let ask = ask_fields(Some("edit"), Some("/w/a.rs"), "edit", Some(&other));
            assert!(ask.content.unwrap().is_empty());
        }
    }

    #[test]
    fn failed_and_denied_file_edits_append_error_text_after_diff() {
        let cases = [
            (
                "edit",
                r#"{"path":"src/lib.rs","old":"a","new":"b"}"#,
                TES::Error,
                "old text not found",
            ),
            (
                "edit",
                r#"{"path":"src/lib.rs","old":"a","new":"b"}"#,
                TES::Denied,
                "permission denied",
            ),
            (
                "write",
                r#"{"path":"src/new.rs","content":"fn main() {}"}"#,
                TES::Error,
                "read-only filesystem",
            ),
            (
                "write",
                r#"{"path":"src/new.rs","content":"fn main() {}"}"#,
                TES::Denied,
                "write denied by user",
            ),
        ];

        for (i, (tool, input_json, final_state, err_msg)) in cases.into_iter().enumerate() {
            let call_id = format!("call-{i}");
            let make_part = |state: TES, error_message: &str| pb::ToolCallPart {
                call_id: call_id.clone(),
                tool: tool.into(),
                input_json: input_json.into(),
                state: state as i32,
                error_message: error_message.into(),
                ..Default::default()
            };

            // Live transition: Running -> Error/Denied emits ToolCall then ToolCallUpdate.
            let mut live = Updates("/w".into(), HashMap::new(), HashMap::new());
            let running =
                serde_json::to_value(live.tool(&make_part(TES::Running, "")).unwrap()).unwrap();
            assert_eq!(running["sessionUpdate"], "tool_call");
            assert_eq!(running["content"].as_array().unwrap().len(), 1);
            assert_eq!(running["content"][0]["type"], "diff");

            let failed =
                serde_json::to_value(live.tool(&make_part(final_state, err_msg)).unwrap()).unwrap();
            assert_eq!(failed["sessionUpdate"], "tool_call_update");
            assert_eq!(failed["status"], "failed");
            let content = failed["content"].as_array().unwrap();
            assert_eq!(content.len(), 2, "{failed}");
            assert_eq!(content[0]["type"], "diff");
            assert_eq!(content[1]["type"], "content");
            assert_eq!(content[1]["content"]["text"], err_msg);

            // Replay: directly observing Error/Denied emits ToolCall with diff and error text.
            let mut replay = Updates("/w".into(), HashMap::new(), HashMap::new());
            let replayed =
                serde_json::to_value(replay.tool(&make_part(final_state, err_msg)).unwrap())
                    .unwrap();
            assert_eq!(replayed["sessionUpdate"], "tool_call");
            assert_eq!(replayed["status"], "failed");
            let content = replayed["content"].as_array().unwrap();
            assert_eq!(content.len(), 2, "{replayed}");
            assert_eq!(content[0]["type"], "diff");
            assert_eq!(content[1]["type"], "content");
            assert_eq!(content[1]["content"]["text"], err_msg);

            // Empty error_message must not append an empty text block.
            let mut empty_err = Updates("/w".into(), HashMap::new(), HashMap::new());
            let replayed_empty =
                serde_json::to_value(empty_err.tool(&make_part(final_state, "")).unwrap()).unwrap();
            let content = replayed_empty["content"].as_array().unwrap();
            assert_eq!(content.len(), 1, "{replayed_empty}");
            assert_eq!(content[0]["type"], "diff");
        }

        // TES::Ok keeps only the diff without duplicating output text.
        for (tool, input_json) in [
            ("edit", r#"{"path":"src/lib.rs","old":"a","new":"b"}"#),
            ("write", r#"{"path":"src/new.rs","content":"fn main() {}"}"#),
        ] {
            let mut ok_upd = Updates("/w".into(), HashMap::new(), HashMap::new());
            let ok = serde_json::to_value(
                ok_upd
                    .tool(&pb::ToolCallPart {
                        call_id: format!("ok-{tool}"),
                        tool: tool.into(),
                        input_json: input_json.into(),
                        output_json: r#"{"output":"wrote file"}"#.into(),
                        state: TES::Ok as i32,
                        ..Default::default()
                    })
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(ok["status"], "completed");
            let content = ok["content"].as_array().unwrap();
            assert_eq!(content.len(), 1, "{ok}");
            assert_eq!(content[0]["type"], "diff");
        }
    }

    #[tokio::test]
    async fn initialize_advertises_auth_status() {
        let response = Agent::default()
            .initialize(InitializeRequest::new(ProtocolVersion::V1))
            .await
            .unwrap();
        let wire = serde_json::to_value(response).unwrap();
        assert_eq!(wire["agentCapabilities"]["auth"]["status"], json!({}));

        // Boolean options are a capability of their own. Agents must not send
        // notices or compaction updates that the client did not advertise.
        let wants = |session: serde_json::Value| {
            let caps: ClientCapabilities =
                serde_json::from_value(json!({ "session": session })).unwrap();
            wants_of(&caps) & 6
        };
        assert_eq!(wants(json!({ "configOptions": { "boolean": {} } })), 0);
        assert_eq!(wants(json!({ "notices": {} })), 4);
        assert_eq!(wants(json!({ "compaction": {} })), 2);
    }

    #[tokio::test]
    async fn session_options_need_a_daemon_with_the_defaults_route() {
        use axum::{Json, Router, routing::post};

        async fn daemon(app: Router) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            url
        }
        let defaults = || async {
            Json(AcpSessionDefaultsResponse {
                permission_mode: "default".into(),
                model: None,
                modes: Vec::new(),
            })
        };
        // A daemon from before the route answers 404 for its path.
        let old = daemon(Router::new()).await;
        let new = daemon(Router::new().route(ACP_SESSION_DEFAULTS_PATH, post(defaults))).await;
        let req = AcpSessionDefaultsRequest {
            workdir: "/w".into(),
            model: String::new(),
            temp_chat: false,
        };
        for (url, served) in [(old, false), (new, true)] {
            assert_eq!(serves_session_defaults(&url).await.unwrap(), served);
            let agent = Agent {
                options: served,
                ..Default::default()
            };
            let caps = agent
                .initialize(InitializeRequest::new(ProtocolVersion::V1))
                .await
                .unwrap();
            let wire = serde_json::to_value(caps).unwrap();
            let advertised = &wire["agentCapabilities"]["sessionCapabilities"]["options"];
            assert_eq!(advertised.is_object(), served, "{wire}");
            match session_defaults(&url, &req).await {
                Ok(found) => assert!(served && found.permission_mode == "default"),
                Err(e) => {
                    assert!(!served);
                    assert_eq!(e.code, Error::method_not_found().code);
                    let why = e.data.unwrap().to_string();
                    assert!(why.contains("hya server restart"), "{why}");
                }
            }
        }
    }

    #[tokio::test]
    async fn session_snapshot_restore_clears_originally_unset_model() {
        use axum::{Json, Router, extract::State, routing::patch};

        let recorded: Arc<Mutex<Vec<pb::UpdateSessionRequest>>> = Arc::default();
        let app = Router::new()
            .route(
                "/v2/sessions/{id}",
                patch(
                    |State(log): State<Arc<Mutex<Vec<pb::UpdateSessionRequest>>>>,
                     Json(req): Json<pb::UpdateSessionRequest>| async move {
                        let id = req.session.clone();
                        lock(&log).push(req);
                        Json(pb::SessionInfo {
                            id,
                            ..Default::default()
                        })
                    },
                ),
            )
            .with_state(recorded.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let sdk = Sdk::for_local_daemon(&url, "").unwrap();

        // Case 1: originally unset model mutated to non-empty -> restore sends model: Some("").
        let info = pb::SessionInfo {
            id: "s1".into(),
            permission_mode: "default".into(),
            model: None,
            ..Default::default()
        };
        let mut cfg = Config::default();
        cfg.follow(&info);
        assert_eq!(cfg.model_ref(), None);
        let snapshot = SessionSnapshot::capture(&info, &cfg);

        let mutated = pb::SessionInfo {
            model: Some(pb::ModelRef {
                provider_id: "fake".into(),
                model_id: "wrong".into(),
                variant: String::new(),
            }),
            ..info.clone()
        };
        cfg.follow(&mutated);
        assert_eq!(cfg.model_ref().as_deref(), Some("fake/wrong"));

        snapshot.restore(&sdk, "s1", &mutated, &cfg).await;
        {
            let calls = lock(&recorded);
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].session, "s1");
            assert_eq!(calls[0].model.as_deref(), Some(""));
        }

        // Config::follow with model: None clears the cached model_ref.
        cfg.follow(&info);
        assert_eq!(cfg.model_ref(), None);

        // Case 2: originally set model with effort variant -> restore sends original ref.
        lock(&recorded).clear();
        let with_model = pb::SessionInfo {
            id: "s2".into(),
            permission_mode: "default".into(),
            model: Some(pb::ModelRef {
                provider_id: "fake".into(),
                model_id: "orig".into(),
                variant: "high".into(),
            }),
            ..Default::default()
        };
        cfg.follow(&with_model);
        let snapshot = SessionSnapshot::capture(&with_model, &cfg);
        let mutated2 = pb::SessionInfo {
            model: Some(pb::ModelRef {
                provider_id: "fake".into(),
                model_id: "other".into(),
                variant: String::new(),
            }),
            ..with_model.clone()
        };
        cfg.follow(&mutated2);
        snapshot.restore(&sdk, "s2", &mutated2, &cfg).await;
        {
            let calls = lock(&recorded);
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].session, "s2");
            assert_eq!(calls[0].model.as_deref(), Some("fake/orig#high"));
        }

        server.abort();
    }

    #[test]
    fn auth_status_reports_usable_models_and_display_only_accounts() {
        let model = |auth: AuthStatus| pb::ModelSummary {
            auth: auth as i32,
            ..Default::default()
        };
        let local = model(AuthStatus::NotApplicable);
        assert_eq!(
            serde_json::to_value(auth_snapshot(&[], vec![])).unwrap(),
            json!({"state": "unauthenticated"})
        );
        assert_eq!(
            serde_json::to_value(auth_snapshot(std::slice::from_ref(&local), vec![])).unwrap(),
            json!({"state": "not_required"})
        );
        assert_eq!(
            serde_json::to_value(auth_snapshot(
                &[local, model(AuthStatus::Credentialed)],
                vec!["openai".into(), "other".into()],
            ))
            .unwrap(),
            json!({"state": "authenticated", "accounts": [{"label": "openai"}, {"label": "other"}]})
        );
    }

    #[test]
    fn sign_in_is_offered_only_for_declared_providers_that_lack_a_credential() {
        let row = |id: &str, auth: AuthStatus| pb::ProviderSummary {
            id: id.into(),
            auth: auth as i32,
            ..Default::default()
        };
        let declared = [
            "no_key", "expired", "rejected", "saved", "process", "ollama",
        ]
        .map(String::from)
        .into();
        let rows = vec![
            row("no_key", AuthStatus::Unauthenticated),
            row("expired", AuthStatus::AuthRequired),
            row("rejected", AuthStatus::AuthRejected),
            row("saved", AuthStatus::Credentialed),
            row("process", AuthStatus::NotApplicable),
            // A declared local runtime, then two providers that are not declared.
            row("ollama", AuthStatus::Unauthenticated),
            row("lmstudio", AuthStatus::Unauthenticated),
            row("discovered", AuthStatus::AuthRequired),
        ];
        let wire = serde_json::to_value(sign_in_methods(&declared, rows).collect::<Vec<_>>());
        assert_eq!(
            wire.unwrap(),
            json!([
                {"type": "terminal", "id": "login:no_key", "name": "Sign in to no_key", "args": ["--login", "no_key"]},
                {"type": "terminal", "id": "login:expired", "name": "Sign in to expired", "args": ["--login", "expired"]},
                {"type": "terminal", "id": "login:rejected", "name": "Sign in to rejected", "args": ["--login", "rejected"]},
            ])
        );
    }

    #[test]
    fn provider_auth_failure_is_auth_required() {
        assert!(is_auth_required(&failed_turn(
            "provider_auth".into(),
            "sign in".into()
        )));
        assert!(!is_auth_required(&failed_turn(
            "provider_error".into(),
            "failed".into()
        )));
    }

    #[test]
    fn failed_turns_always_carry_a_message() {
        let wire = |e: Error| serde_json::to_value(e).unwrap();
        let e = wire(failed_turn(String::new(), String::new()));
        assert_eq!(e["code"], -32011);
        assert_eq!(e["message"], "Turn failed without an error message");
        let e = wire(failed_turn("provider_error".into(), "HTTP 400".into()));
        assert_eq!(
            e,
            json!({"code": -32011, "message": "HTTP 400", "data": {"code": "provider_error"}})
        );
    }

    #[derive(Default)]
    struct LifecycleMock {
        workdir: String,
        created_id: Mutex<String>,
        forked_id: Mutex<String>,
        block_commands: AtomicBool,
        block_messages: AtomicBool,
        block_mcp: AtomicBool,
        block_delete_for: Mutex<Option<String>>,
        commands_started: Notify,
        messages_started: Notify,
        mcp_started: Notify,
        delete_started: Notify,
        gate: Notify,
        deleted: Mutex<Vec<String>>,
        modes_set: Mutex<Vec<(String, String)>>,
    }

    struct MockMcpSvc(Arc<LifecycleMock>);

    impl tonic::server::ServerStreamingService<pb::OpenMcpSessionRequest> for MockMcpSvc {
        type Response = pb::OpenMcpSessionResponse;
        type ResponseStream = futures::stream::BoxStream<
            'static,
            std::result::Result<pb::OpenMcpSessionResponse, tonic::Status>,
        >;
        type Future = futures::future::BoxFuture<
            'static,
            std::result::Result<tonic::Response<Self::ResponseStream>, tonic::Status>,
        >;

        fn call(&mut self, _request: tonic::Request<pb::OpenMcpSessionRequest>) -> Self::Future {
            let mock = self.0.clone();
            Box::pin(async move {
                if mock.block_mcp.swap(false, Relaxed) {
                    mock.mcp_started.notify_one();
                    mock.gate.notified().await;
                }
                let stream =
                    futures::stream::once(async { Ok(pb::OpenMcpSessionResponse::default()) })
                        .chain(futures::stream::pending());
                Ok(tonic::Response::new(
                    Box::pin(stream) as Self::ResponseStream
                ))
            })
        }
    }

    async fn spawn_lifecycle_mock(mock: Arc<LifecycleMock>) -> String {
        use axum::{
            Json, Router,
            extract::{Path as RoutePath, State},
            routing::{get, post},
        };
        let app =
            Router::new()
                .route(
                    "/hya.v2.Mcp/OpenMcpSession",
                    post(
                        |State(m): State<Arc<LifecycleMock>>,
                         req: axum::http::Request<axum::body::Body>| async move {
                            let mut grpc = tonic::server::Grpc::new(tonic::codec::ProstCodec::<
                                pb::OpenMcpSessionResponse,
                                pb::OpenMcpSessionRequest,
                            >::default(
                            ));
                            grpc.server_streaming(MockMcpSvc(m), req).await
                        },
                    ),
                )
                .route(
                    "/v2/health",
                    get(|| async {
                        Json(pb::GetHealthResponse {
                            ok: true,
                            version: "0.68.0".into(),
                            capabilities: vec!["steering".into()],
                            ..Default::default()
                        })
                    }),
                )
                .route(
                    "/v2/sessions",
                    post(|State(m): State<Arc<LifecycleMock>>| async move {
                        let id = lock(&m.created_id).clone();
                        Json(json!({
                            "session": {
                                "id": id,
                                "workdir": m.workdir,
                                "permissionMode": "default",
                            }
                        }))
                    }),
                )
                .route(
                    "/v2/sessions/{session}/fork",
                    post(|State(m): State<Arc<LifecycleMock>>| async move {
                        let id = lock(&m.forked_id).clone();
                        Json(json!({
                            "session": {
                                "id": id,
                                "workdir": m.workdir,
                                "permissionMode": "default",
                            }
                        }))
                    }),
                )
                .route(
                    "/v2/sessions/{session}",
                    get(
                        |State(m): State<Arc<LifecycleMock>>,
                         RoutePath(session): RoutePath<String>| async move {
                            Json(json!({
                                "id": session,
                                "workdir": m.workdir,
                                "permissionMode": "default",
                            }))
                        },
                    )
                    .patch(
                        |State(m): State<Arc<LifecycleMock>>,
                         RoutePath(session): RoutePath<String>,
                         Json(body): Json<Value>| async move {
                            let mode = body
                                .get("permissionMode")
                                .and_then(Value::as_str)
                                .unwrap_or("default")
                                .to_owned();
                            if body.get("permissionMode").is_some() {
                                lock(&m.modes_set).push((session.clone(), mode.clone()));
                            }
                            Json(json!({
                                "id": session,
                                "workdir": m.workdir,
                                "permissionMode": mode,
                            }))
                        },
                    )
                    .delete(
                        |State(m): State<Arc<LifecycleMock>>,
                         RoutePath(session): RoutePath<String>| async move {
                            let should_block = lock(&m.block_delete_for)
                                .as_deref()
                                .is_some_and(|target| target == session);
                            if should_block {
                                m.delete_started.notify_one();
                                m.gate.notified().await;
                            }
                            lock(&m.deleted).push(session);
                            Json(json!({}))
                        },
                    ),
                )
                .route(
                    "/v2/permission-modes",
                    get(|| async {
                        Json(json!({
                            "modes": [
                                {"id": "default", "title": "Default"},
                                {"id": "plan", "title": "Plan"}
                            ]
                        }))
                    }),
                )
                .route("/v2/models", get(|| async { Json(json!({"models": []})) }))
                .route(
                    "/v2/commands",
                    get(|State(m): State<Arc<LifecycleMock>>| async move {
                        if m.block_commands.swap(false, Relaxed) {
                            m.commands_started.notify_one();
                            m.gate.notified().await;
                        }
                        Json(json!({"commands": []}))
                    }),
                )
                .route(
                    "/v2/sessions/{session}/messages",
                    get(|State(m): State<Arc<LifecycleMock>>| async move {
                        if m.block_messages.swap(false, Relaxed) {
                            m.messages_started.notify_one();
                            m.gate.notified().await;
                        }
                        Json(json!({"messages": []}))
                    }),
                )
                .route(
                    "/v2/sessions/{session}/todo",
                    get(|| async { Json(json!({"items": []})) }),
                )
                .route(
                    "/v2/sessions/{session}/events",
                    get(|| async { Json(json!({"events": []})) }),
                )
                .route("/v2/sessions/{session}/events/stream", get(|| async { "" }))
                .route(
                    "/v2/sessions/{session}/turns/{turn}/steer",
                    post(
                        |RoutePath((_session, turn)): RoutePath<(String, String)>| async move {
                            Json(pb::SteerTurnResponse {
                                outcome: "injected".into(),
                                turn_id: turn,
                                message_id: "U2".into(),
                            })
                        },
                    ),
                )
                .with_state(mock);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    #[tokio::test]
    async fn slow_session_open_does_not_block_cancel_steer_or_other_session() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let mock = Arc::new(LifecycleMock {
            workdir: cwd.to_string_lossy().into_owned(),
            block_mcp: AtomicBool::new(true),
            ..Default::default()
        });
        let agent = steering_agent(spawn_lifecycle_mock(mock.clone()).await);
        let cancel_t = CancellationToken::new();
        lock(&agent.sessions).insert(
            SessionId::new("T"),
            steering_session(
                &agent,
                "T",
                Some(bound_prompt(cancel_t.clone(), true, "T1")),
            ),
        );
        let (mut editor, task) = start_rpc(agent.clone()).await;
        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        let _ = rpc_recv(&mut editor, 1).await;

        rpc_send(
            &editor,
            Some(2),
            "session/load",
            json!({"sessionId": "S", "cwd": cwd, "mcpServers": []}),
        );
        tokio::time::timeout(Duration::from_secs(5), mock.mcp_started.notified())
            .await
            .unwrap();

        // While session/load("S") is blocked in MCP startup, another session stays responsive.
        rpc_send(
            &editor,
            Some(3),
            "_session/steering",
            steering_call("T", "steer other", json!({})),
        );
        let steered = rpc_recv(&mut editor, 3).await;
        assert_eq!(steered["result"]["outcome"], "injected", "{steered}");

        rpc_send(
            &editor,
            Some(4),
            "session/status",
            json!({"sessionId": "T"}),
        );
        let status = rpc_recv(&mut editor, 4).await;
        assert_eq!(status["result"]["status"], "open", "{status}");

        rpc_send(&editor, None, "session/cancel", json!({"sessionId": "T"}));
        assert!(
            tokio::time::timeout(Duration::from_secs(2), cancel_t.cancelled())
                .await
                .is_ok(),
            "session/cancel should not wait for slow session/load"
        );

        mock.gate.notify_waiters();
        let loaded = rpc_recv(&mut editor, 2).await;
        assert!(loaded.get("result").is_some(), "{loaded}");
        assert!(lock(&agent.sessions).contains_key(&SessionId::new("S")));
        drop(editor);
        let _ = task.await;
        agent.shutdown.cancel();
        agent.work.close();
        agent.work.wait().await;
        assert!(lock(&agent.session_gates).is_empty());
    }

    #[tokio::test]
    async fn session_delete_waiting_for_when_idle_does_not_block_other_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let mock = Arc::new(LifecycleMock {
            workdir: cwd.to_string_lossy().into_owned(),
            ..Default::default()
        });
        let agent = steering_agent(spawn_lifecycle_mock(mock.clone()).await);
        let cancel_s = CancellationToken::new();
        let active_s = bound_prompt(cancel_s.clone(), true, "S1");
        let sess_s = steering_session(&agent, "S", Some(active_s.clone()));
        let cancel_t = CancellationToken::new();
        lock(&agent.sessions).insert(SessionId::new("S"), sess_s.clone());
        lock(&agent.sessions).insert(
            SessionId::new("T"),
            steering_session(
                &agent,
                "T",
                Some(bound_prompt(cancel_t.clone(), true, "T1")),
            ),
        );
        let (mut editor, task) = start_rpc(agent.clone()).await;
        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        let _ = rpc_recv(&mut editor, 1).await;

        rpc_send(
            &editor,
            Some(2),
            "session/delete",
            json!({"sessionId": "S"}),
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(2), cancel_s.cancelled())
                .await
                .is_ok(),
            "delete should close and cancel S before waiting for when_idle"
        );
        assert!(sess_s.is_closed());
        assert!(!lock(&agent.sessions).contains_key(&SessionId::new("S")));

        // While delete("S") awaits when_idle, other sessions stay responsive.
        rpc_send(
            &editor,
            Some(3),
            "session/status",
            json!({"sessionId": "T"}),
        );
        let status = rpc_recv(&mut editor, 3).await;
        assert_eq!(status["result"]["status"], "open", "{status}");

        rpc_send(&editor, None, "session/cancel", json!({"sessionId": "T"}));
        assert!(
            tokio::time::timeout(Duration::from_secs(2), cancel_t.cancelled())
                .await
                .is_ok(),
            "session/cancel on T must not be blocked by delete on S"
        );

        release_active(&sess_s, &active_s);
        let deleted = rpc_recv(&mut editor, 2).await;
        assert!(deleted.get("result").is_some(), "{deleted}");
        assert_eq!(*lock(&mock.deleted), vec!["S".to_owned()]);
        drop(editor);
        let _ = task.await;
        agent.shutdown.cancel();
        agent.work.close();
        agent.work.wait().await;
        assert!(lock(&agent.session_gates).is_empty());
    }

    #[tokio::test]
    async fn same_session_lifecycle_requests_run_in_fifo_order() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let mock = Arc::new(LifecycleMock {
            workdir: cwd.to_string_lossy().into_owned(),
            block_messages: AtomicBool::new(true),
            ..Default::default()
        });
        let agent = steering_agent(spawn_lifecycle_mock(mock.clone()).await);
        let (mut editor, task) = start_rpc(agent.clone()).await;
        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        let _ = rpc_recv(&mut editor, 1).await;

        // Back-to-back load + delete for the same session: delete runs after load.
        rpc_send(
            &editor,
            Some(2),
            "session/load",
            json!({"sessionId": "S1", "cwd": cwd, "mcpServers": []}),
        );
        tokio::time::timeout(Duration::from_secs(5), mock.messages_started.notified())
            .await
            .unwrap();
        rpc_send(
            &editor,
            Some(3),
            "session/delete",
            json!({"sessionId": "S1"}),
        );
        // Ensure the dispatcher has read and queued the delete request.
        rpc_send(&editor, Some(4), "_unknown", json!({}));
        let _ = rpc_recv(&mut editor, 4).await;
        assert!(lock(&mock.deleted).is_empty(), "delete must wait for load");

        mock.gate.notify_waiters();
        let loaded = rpc_recv(&mut editor, 2).await;
        assert!(loaded.get("result").is_some(), "{loaded}");
        let deleted = rpc_recv(&mut editor, 3).await;
        assert!(deleted.get("result").is_some(), "{deleted}");
        assert!(!lock(&agent.sessions).contains_key(&SessionId::new("S1")));
        assert_eq!(*lock(&mock.deleted), vec!["S1".to_owned()]);

        // Back-to-back load + set_mode for the same session: set_mode runs after load.
        mock.block_messages.store(true, Relaxed);
        rpc_send(
            &editor,
            Some(5),
            "session/load",
            json!({"sessionId": "S2", "cwd": cwd, "mcpServers": []}),
        );
        tokio::time::timeout(Duration::from_secs(5), mock.messages_started.notified())
            .await
            .unwrap();
        rpc_send(
            &editor,
            Some(6),
            "session/set_mode",
            json!({"sessionId": "S2", "modeId": "plan"}),
        );
        rpc_send(&editor, Some(7), "_unknown", json!({}));
        let _ = rpc_recv(&mut editor, 7).await;

        mock.gate.notify_waiters();
        let loaded2 = rpc_recv(&mut editor, 5).await;
        assert!(loaded2.get("result").is_some(), "{loaded2}");
        let mode_res = rpc_recv(&mut editor, 6).await;
        assert!(mode_res.get("result").is_some(), "{mode_res}");
        assert_eq!(
            *lock(&mock.modes_set),
            vec![("S2".to_owned(), "plan".to_owned())]
        );

        drop(editor);
        let _ = task.await;
        agent.shutdown.cancel();
        agent.work.close();
        agent.work.wait().await;
        assert!(lock(&agent.session_gates).is_empty());
    }

    #[tokio::test]
    async fn cancelling_reload_during_mcp_restores_session_options() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let mock = Arc::new(LifecycleMock {
            workdir: cwd.to_string_lossy().into_owned(),
            block_mcp: AtomicBool::new(true),
            ..Default::default()
        });
        let agent = steering_agent(spawn_lifecycle_mock(mock.clone()).await);
        let (mut editor, task) = start_rpc(agent.clone()).await;
        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        let _ = rpc_recv(&mut editor, 1).await;
        rpc_send(
            &editor,
            Some(2),
            "session/load",
            json!({
                "sessionId": "S", "cwd": cwd, "mcpServers": [],
                "configOptions": [{"configId": "mode", "value": "plan"}]
            }),
        );
        tokio::time::timeout(Duration::from_secs(5), mock.mcp_started.notified())
            .await
            .unwrap();
        rpc_send(&editor, None, "$/cancel_request", json!({"requestId": 2}));
        let reply = rpc_recv(&mut editor, 2).await;
        assert_eq!(reply["error"]["code"], -32800, "{reply}");
        assert_eq!(
            *lock(&mock.modes_set),
            [("S".into(), "plan".into()), ("S".into(), "default".into())]
        );
        assert!(lock(&mock.deleted).is_empty());
        mock.gate.notify_waiters();
        drop(editor);
        let _ = task.await;
        agent.shutdown.cancel();
        agent.work.close();
        agent.work.wait().await;
    }

    #[tokio::test]
    async fn cancelling_in_flight_new_or_fork_removes_orphaned_daemon_session() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let mock = Arc::new(LifecycleMock {
            workdir: cwd.to_string_lossy().into_owned(),
            created_id: Mutex::new("NEW_ORPHAN".into()),
            forked_id: Mutex::new("FORK_ORPHAN".into()),
            block_commands: AtomicBool::new(true),
            ..Default::default()
        });
        let agent = steering_agent(spawn_lifecycle_mock(mock.clone()).await);
        let (mut editor, task) = start_rpc(agent.clone()).await;
        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        let _ = rpc_recv(&mut editor, 1).await;

        // Cancel in-flight session/new after daemon created NEW_ORPHAN.
        rpc_send(
            &editor,
            Some(2),
            "session/new",
            json!({"cwd": cwd, "mcpServers": []}),
        );
        tokio::time::timeout(Duration::from_secs(5), mock.commands_started.notified())
            .await
            .unwrap();
        rpc_send(&editor, None, "$/cancel_request", json!({"requestId": 2}));
        let cancelled_new = rpc_recv(&mut editor, 2).await;
        assert_eq!(cancelled_new["error"]["code"], -32800, "{cancelled_new}");
        assert!(!lock(&agent.sessions).contains_key(&SessionId::new("NEW_ORPHAN")));
        assert!(lock(&mock.deleted).contains(&"NEW_ORPHAN".to_owned()));

        // Cancel in-flight session/fork after daemon created FORK_ORPHAN and blocked in MCP.
        mock.block_mcp.store(true, Relaxed);
        rpc_send(
            &editor,
            Some(3),
            "session/fork",
            json!({"sessionId": "SRC", "cwd": cwd, "mcpServers": []}),
        );
        tokio::time::timeout(Duration::from_secs(5), mock.mcp_started.notified())
            .await
            .unwrap();
        rpc_send(&editor, None, "$/cancel_request", json!({"requestId": 3}));
        let cancelled_fork = rpc_recv(&mut editor, 3).await;
        assert_eq!(cancelled_fork["error"]["code"], -32800, "{cancelled_fork}");
        assert!(!lock(&agent.sessions).contains_key(&SessionId::new("FORK_ORPHAN")));
        assert!(lock(&mock.deleted).contains(&"FORK_ORPHAN".to_owned()));

        mock.gate.notify_waiters();
        drop(editor);
        let _ = task.await;
        agent.shutdown.cancel();
        agent.work.close();
        agent.work.wait().await;
        assert!(lock(&agent.session_gates).is_empty());
    }

    #[tokio::test]
    async fn shutdown_does_not_wait_for_held_open_or_delete_and_cleans_orphan() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(dir.path()).unwrap();
        let mock = Arc::new(LifecycleMock {
            workdir: cwd.to_string_lossy().into_owned(),
            created_id: Mutex::new("SHUTDOWN_ORPHAN".into()),
            block_commands: AtomicBool::new(true),
            block_mcp: AtomicBool::new(true),
            block_delete_for: Mutex::new(Some("S_DEL".into())),
            ..Default::default()
        });
        let agent = steering_agent(spawn_lifecycle_mock(mock.clone()).await);
        let (mut editor, task) = start_rpc(agent.clone()).await;
        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        let _ = rpc_recv(&mut editor, 1).await;

        rpc_send(
            &editor,
            Some(2),
            "session/new",
            json!({"cwd": cwd, "mcpServers": []}),
        );
        tokio::time::timeout(Duration::from_secs(5), mock.commands_started.notified())
            .await
            .unwrap();

        rpc_send(
            &editor,
            Some(3),
            "session/load",
            json!({"sessionId": "S_LOAD", "cwd": cwd, "mcpServers": []}),
        );
        tokio::time::timeout(Duration::from_secs(5), mock.mcp_started.notified())
            .await
            .unwrap();

        rpc_send(
            &editor,
            Some(4),
            "session/delete",
            json!({"sessionId": "S_DEL"}),
        );
        tokio::time::timeout(Duration::from_secs(5), mock.delete_started.notified())
            .await
            .unwrap();

        drop(editor);
        let _ = task.await;
        agent.shutdown.cancel();
        agent.work.close();
        let ended = tokio::time::timeout(Duration::from_secs(2), agent.work.wait()).await;
        mock.gate.notify_waiters();
        assert!(
            ended.is_ok(),
            "shutdown waited for held open or delete requests"
        );
        assert!(lock(&mock.deleted).contains(&"SHUTDOWN_ORPHAN".to_owned()));
        assert!(lock(&agent.session_gates).is_empty());
    }

    #[tokio::test]
    async fn session_management_uses_projected_title_archive_and_status() {
        use axum::{
            Json, Router,
            extract::{Path as RoutePath, Query, State},
            http::StatusCode,
            response::IntoResponse,
            routing::get,
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let row = Arc::new(Mutex::new(pb::SessionInfo {
            id: "session".into(),
            workdir: "/w".into(),
            ephemeral: true,
            ..Default::default()
        }));
        let app = Router::new()
            .route(
                "/v2/sessions",
                get(
                    |State(row): State<Arc<Mutex<pb::SessionInfo>>>,
                     Query(q): Query<HashMap<String, String>>| async move {
                        assert_eq!(q.get("page.limit").map(String::as_str), Some("100"));
                        let row = lock(&row);
                        let visible = if q.contains_key("archivedOnly") {
                            row.archived
                        } else {
                            q.contains_key("includeArchived") || !row.archived
                        };
                        Json(pb::ListSessionsResponse {
                            sessions: if visible { vec![row.clone()] } else { vec![] },
                            ..Default::default()
                        })
                    },
                ),
            )
            .route(
                "/v2/sessions/{id}",
                get(
                    |State(row): State<Arc<Mutex<pb::SessionInfo>>>,
                     RoutePath(id): RoutePath<String>| async move {
                        let row = lock(&row);
                        if id == row.id {
                            Json(row.clone()).into_response()
                        } else {
                            (
                                StatusCode::NOT_FOUND,
                                Json(json!({
                                    "error": {"code":"session_not_found", "message":"unknown"}
                                })),
                            )
                                .into_response()
                        }
                    },
                )
                .patch(
                    |State(row): State<Arc<Mutex<pb::SessionInfo>>>,
                     RoutePath(id): RoutePath<String>,
                     Json(req): Json<pb::UpdateSessionRequest>| async move {
                        let mut row = lock(&row);
                        assert_eq!(row.id, id);
                        assert_eq!(req.session, id);
                        if let Some(title) = req.title {
                            row.title = title;
                            row.ephemeral = false;
                        }
                        if let Some(archived) = req.archived {
                            row.archived = archived;
                        }
                        Json(row.clone())
                    },
                ),
            )
            .with_state(row.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let a = Agent {
            backend: Arc::new(Backend {
                url: Mutex::new(url.clone()),
                spec: None,
                no_follow: AtomicBool::default(),
            }),
            ..Default::default()
        };
        a.initialize(InitializeRequest::new(ProtocolVersion::V1))
            .await
            .unwrap();
        let id = SessionId::new("session");
        let status = || a.session_status(SessionStatusRequest::new(id.clone()));
        assert_eq!(status().await.unwrap().status, SessionStatus::Saved);
        assert!(lock(&row).ephemeral);
        let missing = a
            .session_status(SessionStatusRequest::new("missing"))
            .await
            .unwrap_err();
        assert_eq!(serde_json::to_value(&missing).unwrap()["code"], -32002);
        assert_eq!(missing.data, Some(json!({"sessionId":"missing"})));

        let cancel = CancellationToken::new();
        lock(&a.sessions).insert(
            id.clone(),
            Arc::new(Session {
                backend: a.backend.clone(),
                sdk: Mutex::new((
                    url.clone(),
                    Arc::new(Sdk::for_local_daemon(url, "").unwrap()),
                )),
                id: id.0.to_string(),
                workdir: "/w".into(),
                observed: Mutex::new((
                    SessionMirror::default(),
                    Updates("/w".into(), HashMap::new(), HashMap::new()),
                )),
                replayed_users: HashSet::new(),
                active: Mutex::new(Some(ActivePrompt::new(cancel.clone(), true))),
                interrupted: Mutex::default(),
                closed: AtomicBool::default(),
                steer_order: Mutex::default(),
                steer_wake: Notify::new(),
                idle: Arc::default(),
                seen: AtomicU64::default(),
                plan_operations: false,
                stopping: AtomicBool::default(),
                peers: None,
                config: Mutex::default(),
                commands: Vec::new(),
                stop_target: Mutex::default(),
                _watch: CancellationToken::new().drop_guard(),
            }),
        );
        assert_eq!(status().await.unwrap().status, SessionStatus::Open);
        assert!(!cancel.is_cancelled());
        let list = |filter: Option<SessionArchiveFilter>| {
            a.list(ListSessionsRequest::new().archived(filter))
        };
        assert!(list(None).await.unwrap().sessions.is_empty());
        let renamed = a
            .set_title(SetSessionTitleRequest::new(id.clone(), "  Title  "))
            .await
            .unwrap();
        assert_eq!(renamed.title, "Title");
        assert_eq!(
            a.set_title(SetSessionTitleRequest::new(id.clone(), "   "))
                .await
                .unwrap_err(),
            inv("title must not be empty"),
        );
        let listed = list(None).await.unwrap().sessions;
        assert_eq!(listed[0].title.as_deref(), Some("Title"));
        assert_eq!(listed[0].archived, Some(false));
        a.set_archived(&id, true).await.unwrap();
        assert!(cancel.is_cancelled());
        assert_eq!(status().await.unwrap().status, SessionStatus::Saved);
        assert!(list(None).await.unwrap().sessions.is_empty());
        assert!(
            list(Some(SessionArchiveFilter::Exclude))
                .await
                .unwrap()
                .sessions
                .is_empty()
        );
        for filter in [SessionArchiveFilter::Include, SessionArchiveFilter::Only] {
            assert_eq!(
                list(Some(filter)).await.unwrap().sessions[0].archived,
                Some(true)
            );
        }
        a.set_archived(&id, false).await.unwrap();
        assert_eq!(list(None).await.unwrap().sessions[0].archived, Some(false));
        assert!(
            list(Some(SessionArchiveFilter::Only))
                .await
                .unwrap()
                .sessions
                .is_empty()
        );

        lock(&row).parent = "parent".into();
        let before = lock(&row).clone();
        let agent = Arc::new(Agent {
            backend: a.backend.clone(),
            ..Default::default()
        });
        let (mut editor, adapter) = Channel::duplex();
        let task = tokio::spawn(endpoint(&agent).connect_to(adapter));
        let tx = editor.tx.clone();
        let send = |id, method: &str, params: Value| {
            let mut frame = json!({"jsonrpc":"2.0", "method": method, "params": params});
            if let Some(id) = id {
                frame["id"] = json!(id);
            }
            tx.unbounded_send(TransportFrame::Single(
                serde_json::from_value(frame).unwrap(),
            ))
            .unwrap();
        };
        send(Some(1_u64), "initialize", json!({"protocolVersion":1}));
        let Some(TransportFrame::Single(frame)) =
            tokio::time::timeout(Duration::from_secs(10), editor.rx.next())
                .await
                .unwrap()
        else {
            panic!("expected initialize response");
        };
        assert_eq!(
            serde_json::to_value(frame).unwrap()["result"]["protocolVersion"],
            1
        );
        let workdir = std::env::current_dir().unwrap();
        // The child check comes before `configOptions` are applied.
        let open = json!({
            "cwd": workdir,
            "mcpServers": [],
            "configOptions": [{"configId":"mode","type":"select","value":"plan"}],
        });
        for (i, (method, extra)) in [
            ("load", open.clone()),
            ("resume", open.clone()),
            ("fork", open),
            (
                "prompt",
                json!({"prompt":[{"type":"text","text":"child prompt"}]}),
            ),
            ("close", json!({})),
            ("delete", json!({})),
            ("set_mode", json!({"modeId":"plan"})),
            (
                "set_config_option",
                json!({"configId":"mode","value":"plan"}),
            ),
            ("set_title", json!({"title":"Changed"})),
            ("archive", json!({})),
        ]
        .into_iter()
        .enumerate()
        {
            let mut params = extra;
            params["sessionId"] = json!(id.0);
            send(Some(i as u64 + 2), &format!("session/{method}"), params);
        }
        send(None, "session/cancel", json!({"sessionId":id.0}));
        send(Some(12), "session/list", json!({}));
        send(
            Some(13),
            "_session/steering",
            json!({"sessionId":id.0, "prompt":[{"type":"text","text":"x"}]}),
        );
        drop(tx);
        let mut by_id = HashMap::new();
        for _ in 0..12 {
            let Some(TransportFrame::Single(frame)) =
                tokio::time::timeout(Duration::from_secs(10), editor.rx.next())
                    .await
                    .unwrap()
            else {
                panic!("expected a response");
            };
            let wire = serde_json::to_value(frame).unwrap();
            by_id.insert(wire["id"].as_u64().unwrap(), wire);
        }
        for n in (2..=11).chain([13]) {
            let wire = &by_id[&n];
            assert_eq!(wire["error"]["code"], -32602, "{wire}");
            assert_eq!(
                wire["error"]["data"],
                "Subagent child sessions are not available over ACP"
            );
        }
        assert_eq!(by_id[&12]["result"]["sessions"], json!([]));
        assert_eq!(*lock(&row), before);
        assert!(lock(&agent.sessions).is_empty());
        drop(editor);
        let _ = task.await;
        server.abort();
    }

    #[tokio::test]
    async fn temp_agent_rejects_fork_and_initializes_v1() {
        let agent = Arc::new(Agent {
            temp: true,
            ..Default::default()
        });
        let (mut editor, adapter) = Channel::duplex();
        let task = tokio::spawn(endpoint(&agent).connect_to(adapter));
        let send = |id: u64, method: &str, params: Value| {
            let msg = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
            editor
                .tx
                .unbounded_send(TransportFrame::Single(serde_json::from_value(msg).unwrap()))
                .unwrap();
        };
        send(
            1,
            "initialize",
            json!({"protocolVersion":1, "clientCapabilities":{}}),
        );
        let Some(TransportFrame::Single(m)) =
            tokio::time::timeout(Duration::from_secs(5), editor.rx.next())
                .await
                .unwrap()
        else {
            panic!()
        };
        let v = serde_json::to_value(m).unwrap();
        assert_eq!(v["result"]["protocolVersion"], 1);
        assert!(v["result"]["agentCapabilities"]["sessionCapabilities"]["fork"].is_null());
        send(
            2,
            "session/fork",
            json!({"sessionId":"s","cwd":"/tmp","mcpServers":[]}),
        );
        let Some(TransportFrame::Single(m)) =
            tokio::time::timeout(Duration::from_secs(5), editor.rx.next())
                .await
                .unwrap()
        else {
            panic!()
        };
        assert_eq!(serde_json::to_value(m).unwrap()["error"]["code"], -32601);
        drop(editor);
        let _ = task.await;
    }

    #[derive(Default)]
    struct SteerMock {
        calls: Mutex<Vec<(String, String, pb::SteerTurnRequest)>>,
        creates: Mutex<Vec<pb::CreateTurnRequest>>,
        order: Mutex<Vec<&'static str>>,
        recorded: Mutex<Vec<Value>>,
        replies: Mutex<std::collections::VecDeque<(String, String, String)>>,
        failure: Mutex<Option<(u16, String, String)>>,
        stream_failure: Mutex<Option<(u16, String, String)>>,
        health: AtomicBool,
        block_health: AtomicBool,
        block_session: AtomicBool,
        block_stream: AtomicBool,
        block_first: AtomicBool,
        /// The `CreateTurnRequest` fields of an older daemon.
        create_fields: Mutex<Option<&'static [&'static str]>>,
        started: Notify,
        gate: Notify,
        stream_sse: Mutex<Option<String>>,
        wait_turn: Mutex<Option<pb::TurnInfo>>,
        block_wait: AtomicBool,
        wait_error: AtomicBool,
        wait_started: Notify,
        wait_gate: Notify,
        cancellations: Mutex<Vec<String>>,
        auth_requests: AtomicU64,
    }
    impl SteerMock {
        async fn steer(
            self: Arc<Self>,
            session: String,
            turn: String,
            req: pb::SteerTurnRequest,
        ) -> std::result::Result<
            axum::Json<pb::SteerTurnResponse>,
            (axum::http::StatusCode, axum::Json<Value>),
        > {
            lock(&self.calls).push((session, turn.clone(), req));
            if self
                .block_first
                .swap(false, std::sync::atomic::Ordering::AcqRel)
            {
                self.started.notify_one();
                self.gate.notified().await;
            }
            if let Some((status, code, message)) = lock(&self.failure).take() {
                let status = axum::http::StatusCode::from_u16(status).unwrap();
                return Err((
                    status,
                    axum::Json(json!({"error":{"code":code,"message":message}})),
                ));
            }
            let (outcome, turn_id, message_id) = lock(&self.replies)
                .pop_front()
                .unwrap_or_else(|| ("injected".into(), turn, "U2".into()));
            Ok(axum::Json(pb::SteerTurnResponse {
                outcome,
                turn_id,
                message_id,
            }))
        }
    }
    async fn spawn_steer_mock(mock: Arc<SteerMock>) -> String {
        use axum::{
            Json, Router,
            extract::{Path as RoutePath, State},
            response::IntoResponse,
            routing::{get, post},
        };
        let app = Router::new()
            .route(
                "/v2/sessions/{session}/events/stream",
                get(|State(m): State<Arc<SteerMock>>| async move {
                    lock(&m.order).push("stream");
                    if m.block_stream.swap(false, Relaxed) {
                        m.started.notify_one();
                        m.gate.notified().await;
                    }
                    if let Some((status, code, message)) = lock(&m.stream_failure).take() {
                        let status = axum::http::StatusCode::from_u16(status).unwrap();
                        return (
                            status,
                            Json(json!({"error":{"code":code,"message":message}})),
                        )
                            .into_response();
                    }
                    ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], lock(&m.stream_sse).clone().unwrap_or_default()).into_response()
                }),
            )
            .route(
                "/v2/sessions/{session}/events",
                get(|State(m): State<Arc<SteerMock>>| async move {
                    if lock(&m.stream_sse).is_some() {
                        Json(json!({})).into_response()
                    } else {
                        axum::http::StatusCode::NOT_FOUND.into_response()
                    }
                }),
            )
            .route(
                "/v2/sessions/{session}/turns/{turn}/wait",
                post(|State(m): State<Arc<SteerMock>>| async move {
                    if m.block_wait.swap(false, Relaxed) {
                        m.wait_started.notify_one();
                        m.wait_gate.notified().await;
                    }
                    if m.wait_error.load(Relaxed) {
                        return (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({"error":{"code":"internal","message":"wait failed"}})),
                        )
                            .into_response();
                    }
                    match lock(&m.wait_turn).clone() {
                        Some(info) => Json(info).into_response(),
                        None => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }),
            )
            .route(
                "/v2/sessions/{session}/turns/{turn}/cancel",
                post(
                    |State(m): State<Arc<SteerMock>>,
                     RoutePath((_session, turn)): RoutePath<(String, String)>| async move {
                        lock(&m.cancellations).push(turn);
                        m.wait_gate.notify_one();
                        Json(json!({"state":"TURN_STATE_CANCELLED"}))
                    },
                ),
            )
            .route(
                "/v2/models",
                get(|State(m): State<Arc<SteerMock>>| async move {
                    m.auth_requests.fetch_add(1, Relaxed);
                    Json(pb::ListModelsResponse::default())
                }),
            )
            .route(
                "/hya.v2.Auth/ListProviderAuth",
                post(|State(m): State<Arc<SteerMock>>| async move {
                    m.auth_requests.fetch_add(1, Relaxed);
                    axum::http::StatusCode::OK
                }),
            )
            .route(
                "/v2/health",
                get(|State(m): State<Arc<SteerMock>>| async move {
                    if m.block_health.swap(false, Relaxed) {
                        m.started.notify_one();
                        m.gate.notified().await;
                    }
                    Json(pb::GetHealthResponse {
                        ok: true,
                        version: "0.68.0".into(),
                        capabilities: if m.health.load(std::sync::atomic::Ordering::Acquire) {
                            vec!["steering".into()]
                        } else {
                            Vec::new()
                        },
                        ..Default::default()
                    })
                }),
            )
            .route(
                "/v2/sessions/{session}/turns/{turn}/steer",
                post(
                    |State(m): State<Arc<SteerMock>>,
                     RoutePath((session, turn)): RoutePath<(String, String)>,
                     Json(req): Json<pb::SteerTurnRequest>| async move {
                        m.steer(session, turn, req).await
                    },
                ),
            )
            .route(
                "/v2/sessions/{session}",
                get(
                    |State(m): State<Arc<SteerMock>>,
                     RoutePath(session): RoutePath<String>| async move {
                        if m.block_session.swap(false, Relaxed) {
                            m.started.notify_one();
                            m.gate.notified().await;
                        }
                        Json(json!({
                            "id": session,
                            "extensions": {"hya.steer": lock(&m.recorded).clone()},
                        }))
                    },
                )
                .delete(|| async { Json(json!({})) })
                .patch(|RoutePath(session): RoutePath<String>| async move {
                    Json(json!({"id": session}))
                }),
            )
            .route(
                "/v2/sessions/{session}/turns",
                post(
                    |State(m): State<Arc<SteerMock>>,
                     RoutePath(session): RoutePath<String>,
                     Json(body): Json<serde_json::Map<String, Value>>| async move {
                        lock(&m.order).push("create");
                        // An older daemon rejects the first field it does not know.
                        let unknown = lock(&m.create_fields).and_then(|known| {
                            let field = body.keys().find(|k| !known.contains(&k.as_str()))?;
                            Some(<serde_json::Error as serde::de::Error>::unknown_field(
                                field, known,
                            ))
                        });
                        lock(&m.creates).push(serde_json::from_value(Value::Object(body)).unwrap());
                        if let Some(e) = unknown {
                            let message = format!(
                                "invalid request body: Failed to deserialize the JSON body into the target type: {e}"
                            );
                            return Err((
                                axum::http::StatusCode::BAD_REQUEST,
                                Json(json!({"error":{"code":"invalid_argument","message":message}})),
                            ));
                        }
                        Ok(Json(pb::CreateTurnResponse {
                            turn: Some(pb::TurnInfo {
                                id: "N1".into(),
                                session,
                                ..Default::default()
                            }),
                        }))
                    },
                ),
            )
            .route(
                "/hya.v2.Mcp/OpenMcpSession",
                post(|State(m): State<Arc<SteerMock>>| async move {
                    m.started.notify_one();
                    m.gate.notified().await;
                    axum::http::StatusCode::OK
                }),
            )
            .with_state(mock);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }
    fn steering_agent(url: String) -> Arc<Agent> {
        Arc::new(Agent {
            backend: Arc::new(Backend {
                spec: None,
                url: Mutex::new(url),
                no_follow: AtomicBool::new(true),
            }),
            ..Default::default()
        })
    }
    fn steering_session(
        agent: &Agent,
        id: &str,
        active: Option<Arc<ActivePrompt>>,
    ) -> Arc<Session> {
        let url = lock(&agent.backend.url).clone();
        let sdk = Arc::new(Sdk::for_local_daemon(url.clone(), "").unwrap());
        Arc::new(Session {
            backend: agent.backend.clone(),
            sdk: Mutex::new((url, sdk)),
            id: id.into(),
            workdir: "/w".into(),
            observed: Mutex::new((
                SessionMirror::default(),
                Updates("/w".into(), HashMap::new(), HashMap::new()),
            )),
            replayed_users: HashSet::new(),
            active: Mutex::new(active),
            interrupted: Mutex::default(),
            closed: AtomicBool::default(),
            steer_order: Mutex::default(),
            steer_wake: Notify::new(),
            idle: Arc::default(),
            seen: AtomicU64::default(),
            plan_operations: false,
            stopping: AtomicBool::default(),
            peers: None,
            config: Mutex::default(),
            commands: Vec::new(),
            stop_target: Mutex::default(),
            _watch: CancellationToken::new().drop_guard(),
        })
    }
    fn bound_prompt(cancel: CancellationToken, steerable: bool, turn: &str) -> Arc<ActivePrompt> {
        let prompt = ActivePrompt::new(cancel, steerable);
        prompt.bind(turn);
        prompt
    }
    fn rpc_send(editor: &Channel, id: Option<u64>, method: &str, params: Value) {
        let mut msg = json!({"jsonrpc":"2.0","method":method,"params":params});
        if let Some(id) = id {
            msg["id"] = json!(id);
        }
        editor
            .tx
            .unbounded_send(TransportFrame::Single(serde_json::from_value(msg).unwrap()))
            .unwrap();
    }
    async fn rpc_recv(editor: &mut Channel, id: u64) -> Value {
        loop {
            let Some(TransportFrame::Single(frame)) =
                tokio::time::timeout(Duration::from_secs(5), editor.rx.next())
                    .await
                    .unwrap()
            else {
                panic!("channel closed");
            };
            let wire = serde_json::to_value(frame).unwrap();
            if wire["id"] == json!(id) {
                return wire;
            }
        }
    }
    async fn start_rpc(agent: Arc<Agent>) -> (Channel, tokio::task::JoinHandle<Result<()>>) {
        let (editor, adapter) = Channel::duplex();
        let task = tokio::spawn(endpoint(&agent).connect_to(adapter));
        (editor, task)
    }
    fn steering_call(session: &str, text: &str, meta: Value) -> Value {
        json!({
            "sessionId": session,
            "prompt": [{"type":"text","text":text}],
            "_meta": meta,
        })
    }

    #[derive(Default)]
    struct BusyAdmission {
        attempts: AtomicU64,
        checked: Notify,
        admitting: Notify,
        release: Notify,
        cancellations: Mutex<Vec<(String, Value)>>,
    }

    // Drive session/prompt over ACP. The daemon can hold the successful retry's
    // HTTP response after admission until cancellation or the retry deadline.
    async fn busy_prompt(
        busy_attempts: u64,
        pending: bool,
    ) -> (Channel, Arc<Session>, Arc<BusyAdmission>) {
        busy_prompt_with_replay(busy_attempts, pending, None).await
    }

    async fn busy_prompt_with_replay(
        busy_attempts: u64,
        pending: bool,
        stalled: Option<Arc<Notify>>,
    ) -> (Channel, Arc<Session>, Arc<BusyAdmission>) {
        use axum::{
            Json, Router,
            extract::{Path as RoutePath, State},
            http::StatusCode,
            routing::{get, post},
        };
        let mock = Arc::new(BusyAdmission::default());
        let app = Router::new()
            .route("/v2/sessions/S/events/stream", get(|| async { "" }))
            .route(
                "/v2/sessions/S/events",
                get(|| async move {
                    if let Some(started) = stalled {
                        started.notify_one();
                        std::future::pending::<()>().await;
                    }
                    Json(json!({}))
                }),
            )
            .route(
                "/v2/sessions/S/turns",
                post(move |State(m): State<Arc<BusyAdmission>>| async move {
                    if m.attempts.fetch_add(1, Relaxed) < busy_attempts {
                        return Err((
                            StatusCode::CONFLICT,
                            Json(json!({"error":{"code":"session_busy","message":"busy"}})),
                        ));
                    }
                    m.admitting.notify_one();
                    m.release.notified().await;
                    Ok(Json(json!({"turn":{"session":"S","id":"new"}})))
                }),
            )
            .route(
                "/v2/interactions",
                get(move |State(m): State<Arc<BusyAdmission>>| async move {
                    m.checked.notify_one();
                    Json(if pending {
                        json!({"interactions":[{"session":"S"}]})
                    } else {
                        json!({})
                    })
                }),
            )
            .route(
                "/v2/sessions/S/turns/steer/wait",
                post(|uri: axum::http::Uri| async move {
                    assert_eq!(uri.query(), Some("timeoutMs=1"));
                    Json(json!({"session":"S","id":"owner","state":"TURN_STATE_RUNNING"}))
                }),
            )
            .route(
                "/v2/sessions/S/turns/new/wait",
                post(|| async {
                    Json(json!({"session":"S","id":"new","state":"TURN_STATE_FINISHED"}))
                }),
            )
            .route(
                "/v2/sessions/S/turns/{turn}/cancel",
                post(
                    |State(m): State<Arc<BusyAdmission>>,
                     RoutePath(id): RoutePath<String>,
                     body: Option<Json<Value>>| async move {
                        lock(&m.cancellations).push((id, body.map_or(Value::Null, |b| b.0)));
                        Json(json!({"state":"TURN_STATE_CANCELLED"}))
                    },
                ),
            )
            .with_state(mock.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let agent = steering_agent(format!("http://{}", listener.local_addr().unwrap()));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let session = steering_session(&agent, "S", None);
        lock(&session.observed).0 = SessionMirror::from_messages(
            vec![pb::MessageInfo {
                id: "steer".into(),
                role: Role::User as i32,
                ..Default::default()
            }],
            0,
        );
        lock(&agent.sessions).insert(SessionId::new("S"), session.clone());
        let (mut editor, _task) = start_rpc(agent).await;
        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        let _ = rpc_recv(&mut editor, 1).await;
        rpc_send(
            &editor,
            Some(2),
            "session/prompt",
            json!({"sessionId":"S","prompt":[{"type":"text","text":"next"}]}),
        );
        tokio::time::timeout(Duration::from_secs(3), mock.checked.notified())
            .await
            .unwrap();
        (editor, session, mock)
    }

    #[tokio::test]
    async fn busy_admission_deadline_includes_stalled_replay() {
        let started = Arc::new(Notify::new());
        let (mut editor, _session, mock) =
            busy_prompt_with_replay(u64::MAX, false, Some(started.clone())).await;
        tokio::time::timeout(Duration::from_secs(3), started.notified())
            .await
            .unwrap();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(9)).await;
        tokio::time::resume();
        let wire = rpc_recv(&mut editor, 2).await;
        assert_eq!(wire["error"]["code"], -32010, "{wire}");
        assert_eq!(wire["error"]["data"]["timeoutMs"], 10000);
        assert_eq!(mock.attempts.load(Relaxed), 1);
        assert!(lock(&mock.cancellations).is_empty());
    }

    #[tokio::test]
    async fn busy_admission_has_one_deadline_and_reports_the_confirmed_turn() {
        let (mut editor, _session, mock) = busy_prompt(u64::MAX, false).await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(9)).await;
        tokio::time::resume();
        let wire = rpc_recv(&mut editor, 2).await;
        let error = &wire["error"];
        assert_eq!(error["code"], -32010, "{wire}");
        assert_eq!(error["data"], json!({"turnId":"owner","timeoutMs":10000}));
        assert!(error["message"].as_str().unwrap().contains("retry"));
        assert!(mock.attempts.load(Relaxed) > 1);
        assert!(lock(&mock.cancellations).is_empty());
    }

    #[tokio::test]
    async fn busy_admission_omits_a_finished_turn_from_the_error() {
        let (mut editor, session, mock) = busy_prompt(u64::MAX, false).await;
        lock(&session.observed).0 = SessionMirror::from_messages(
            vec![pb::MessageInfo {
                id: "new".into(),
                role: Role::User as i32,
                ..Default::default()
            }],
            0,
        );
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(9)).await;
        tokio::time::resume();
        let wire = rpc_recv(&mut editor, 2).await;
        assert_eq!(wire["error"]["code"], -32010, "{wire}");
        assert_eq!(wire["error"]["data"], json!({"timeoutMs":10000}));
        assert!(lock(&mock.cancellations).is_empty());
    }

    #[tokio::test]
    async fn busy_admission_pending_interaction_fails_before_retry() {
        let (mut editor, _session, mock) = busy_prompt(u64::MAX, true).await;
        let wire = rpc_recv(&mut editor, 2).await;
        assert_eq!(wire["error"]["code"], -32010, "{wire}");
        assert!(
            wire["error"]["message"]
                .as_str()
                .unwrap()
                .contains("pending permission or question")
        );
        assert_eq!(mock.attempts.load(Relaxed), 1);
        assert!(lock(&mock.cancellations).is_empty());
    }

    #[tokio::test]
    async fn busy_admission_cancel_leaves_the_running_turn_alone() {
        let (mut editor, _session, mock) = busy_prompt(u64::MAX, false).await;
        rpc_send(&editor, None, "session/cancel", json!({"sessionId":"S"}));
        let wire = rpc_recv(&mut editor, 2).await;
        assert_eq!(wire["result"]["stopReason"], "cancelled", "{wire}");
        assert!(lock(&mock.cancellations).is_empty());
    }

    #[tokio::test]
    async fn busy_admission_drives_a_successful_retry_even_after_the_deadline() {
        let (mut editor, _session, mock) = busy_prompt(1, false).await;
        tokio::time::timeout(Duration::from_secs(3), mock.admitting.notified())
            .await
            .unwrap();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(11)).await;
        tokio::time::resume();
        mock.release.notify_one();
        let wire = rpc_recv(&mut editor, 2).await;
        assert_eq!(wire["result"]["stopReason"], "end_turn", "{wire}");
        assert_eq!(mock.attempts.load(Relaxed), 2);
        assert!(lock(&mock.cancellations).is_empty());
    }

    #[tokio::test]
    async fn busy_admission_cancel_during_create_targets_only_the_new_turn() {
        let (mut editor, session, mock) = busy_prompt(1, false).await;
        tokio::time::timeout(Duration::from_secs(3), mock.admitting.notified())
            .await
            .unwrap();
        let prompt = session.active_prompt().unwrap();
        rpc_send(&editor, None, "session/cancel", json!({"sessionId":"S"}));
        tokio::time::timeout(Duration::from_secs(3), prompt.cancel.cancelled())
            .await
            .unwrap();
        mock.release.notify_one();
        let wire = rpc_recv(&mut editor, 2).await;
        assert_eq!(wire["result"]["stopReason"], "cancelled", "{wire}");
        assert_eq!(
            *lock(&mock.cancellations),
            [("new".to_owned(), json!({"onlyIfCurrent":true}))]
        );
    }

    #[tokio::test]
    async fn initialize_advertises_steering_only_when_the_daemon_supports_it() {
        for (health, expected) in [(true, true), (false, false)] {
            let mock = Arc::new(SteerMock::default());
            mock.health
                .store(health, std::sync::atomic::Ordering::Release);
            let url = spawn_steer_mock(mock).await;
            let agent = Agent {
                backend: Arc::new(Backend {
                    spec: None,
                    url: Mutex::new(url),
                    no_follow: AtomicBool::default(),
                }),
                ..Default::default()
            };
            let wire = serde_json::to_value(
                agent
                    .initialize(InitializeRequest::new(ProtocolVersion::V1))
                    .await
                    .unwrap(),
            )
            .unwrap();
            if expected {
                assert_eq!(wire["_meta"]["steering"]["supported"], true, "{wire}");
            } else {
                assert!(wire.get("_meta").is_none(), "{wire}");
            }
        }
    }

    #[tokio::test]
    async fn start_new_turn_opens_stream_before_creating_turn_and_releases_on_stream_error() {
        let mock = Arc::new(SteerMock::default());
        mock.health.store(true, Relaxed);
        let agent = steering_agent(spawn_steer_mock(mock.clone()).await);
        let session = steering_session(&agent, "S", None);
        lock(&agent.sessions).insert(SessionId::new("S"), session.clone());
        let (mut editor, task) = start_rpc(agent.clone()).await;
        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        let _ = rpc_recv(&mut editor, 1).await;

        // 1. Stream opening failure releases ActivePrompt and never calls POST /turns.
        *lock(&mock.stream_failure) = Some((500, "internal".into(), "boom".into()));
        rpc_send(
            &editor,
            Some(2),
            "_session/steering",
            steering_call("S", "first", json!({})),
        );
        let failed = rpc_recv(&mut editor, 2).await;
        assert_eq!(
            failed["result"],
            json!({"outcome":"failed","reason":"backendError"}),
            "{failed}"
        );
        assert!(lock(&mock.creates).is_empty());
        assert!(session.active_prompt().is_none());

        // 2. Normal start opens the session stream strictly before POST /turns.
        lock(&mock.order).clear();
        rpc_send(
            &editor,
            Some(3),
            "_session/steering",
            steering_call("S", "second", json!({})),
        );
        let started = rpc_recv(&mut editor, 3).await;
        assert_eq!(
            started["result"],
            json!({"outcome":"startedNewTurn"}),
            "{started}"
        );
        assert_eq!(*lock(&mock.order), vec!["stream", "create"]);
        assert_eq!(lock(&mock.creates).len(), 1);

        drop(editor);
        let _ = task.await;
    }

    #[tokio::test]
    async fn start_new_turn_aborts_on_session_cancel_during_stream_open() {
        let mock = Arc::new(SteerMock::default());
        mock.health.store(true, Relaxed);
        mock.block_stream.store(true, Relaxed);
        let agent = steering_agent(spawn_steer_mock(mock.clone()).await);
        let session = steering_session(&agent, "S", None);
        lock(&agent.sessions).insert(SessionId::new("S"), session.clone());
        let (mut editor, task) = start_rpc(agent).await;
        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        let _ = rpc_recv(&mut editor, 1).await;
        rpc_send(
            &editor,
            Some(2),
            "_session/steering",
            steering_call("S", "start", json!({})),
        );
        tokio::time::timeout(Duration::from_secs(5), mock.started.notified())
            .await
            .unwrap();
        assert!(session.active_prompt().is_some());
        rpc_send(&editor, None, "session/cancel", json!({"sessionId":"S"}));
        let wire = rpc_recv(&mut editor, 2).await;
        assert_eq!(
            wire["result"],
            json!({"outcome":"failed","reason":"stopped"}),
            "{wire}"
        );
        assert!(session.active_prompt().is_none());
        assert!(lock(&mock.creates).is_empty());
        mock.gate.notify_one();
        drop(editor);
        let _ = task.await;
    }

    #[tokio::test]
    async fn steering_routes_to_the_bind_target_with_content_and_attachments() {
        let mock = Arc::new(SteerMock::default());
        mock.health
            .store(true, std::sync::atomic::Ordering::Release);
        let url = spawn_steer_mock(mock.clone()).await;
        let agent = steering_agent(url);
        let active = bound_prompt(CancellationToken::new(), true, "U1");
        lock(&agent.sessions).insert(
            SessionId::new("S"),
            steering_session(&agent, "S", Some(active.clone())),
        );
        let (mut editor, task) = start_rpc(agent.clone()).await;
        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        assert_eq!(
            rpc_recv(&mut editor, 1).await["result"]["protocolVersion"],
            1
        );
        let params = json!({
            "sessionId": "S",
            "prompt": [
                {"type":"text","text":"adjust the plan"},
                {"type":"image","data":"aGk=","mimeType":"image/png"},
            ],
            "_meta": {
                "steering": {"idleBehavior": "promptRequired"},
                "hya": {"expectedTurnId": "U1", "clientMessageId": "C2"},
            },
        });
        rpc_send(&editor, Some(2), "_session/steering", params);
        let wire = rpc_recv(&mut editor, 2).await;
        assert_eq!(
            wire["result"],
            json!({
                "outcome": "injected",
                "_meta": {"hya": {"turnId": "U1", "messageId": "U2"}}
            }),
            "{wire}"
        );
        let calls = lock(&mock.calls).clone();
        assert_eq!(calls.len(), 1);
        let (session, turn, req) = &calls[0];
        assert_eq!((session.as_str(), turn.as_str()), ("S", "U1"));
        assert_eq!(req.session, "S");
        assert_eq!(req.turn, "U1");
        assert_eq!(req.client_message_id.as_deref(), Some("C2"));
        let prompt = req.prompt.as_ref().unwrap();
        assert_eq!(prompt.text, "adjust the plan");
        assert_eq!(prompt.attachments.len(), 1);
        assert_eq!(prompt.attachments[0].name, "image-1");
        assert_eq!(prompt.attachments[0].mime, "image/png");
        assert_eq!(prompt.attachments[0].data, b"hi");
        assert!(!active.cancel.is_cancelled());
        drop(editor);
        let _ = task.await;
    }

    #[test]
    fn turn_failure_update_formats_notice_and_fallback_with_auth_hint() {
        let auth = failed_turn("provider_auth".into(), "API key expired".into());
        let notice = serde_json::to_value(turn_failure_update(&auth, 4)).unwrap();
        assert_eq!(notice["sessionUpdate"], "notice");
        assert_eq!(notice["severity"], "error");
        assert_eq!(notice["title"], "Authentication required");
        let desc = notice["description"].as_str().unwrap();
        assert!(desc.contains("API key expired"), "{notice}");
        assert!(desc.contains("hya auth login"), "{notice}");

        let fallback = serde_json::to_value(turn_failure_update(&auth, 0)).unwrap();
        assert_eq!(fallback["sessionUpdate"], "agent_message_chunk");
        let text = fallback["content"]["text"].as_str().unwrap();
        assert!(text.contains("Authentication required"), "{fallback}");
        assert!(text.contains("API key expired"), "{fallback}");
        assert!(text.contains("hya auth login"), "{fallback}");

        let generic = failed_turn("provider_error".into(), "rate limited".into());
        let notice = serde_json::to_value(turn_failure_update(&generic, 4)).unwrap();
        assert_eq!(notice["sessionUpdate"], "notice");
        assert_eq!(notice["severity"], "error");
        assert_eq!(notice["title"], "rate limited");
        assert!(notice.get("description").is_none(), "{notice}");

        let fallback = serde_json::to_value(turn_failure_update(&generic, 0)).unwrap();
        assert_eq!(fallback["sessionUpdate"], "agent_message_chunk");
        assert_eq!(fallback["content"]["text"], "rate limited");
    }

    async fn drain_session_updates(editor: &mut Channel) -> Vec<Value> {
        let mut updates = Vec::new();
        while let Ok(Some(TransportFrame::Single(frame))) =
            tokio::time::timeout(Duration::from_millis(150), editor.rx.next()).await
        {
            let wire = serde_json::to_value(frame).unwrap();
            if wire["method"] == "session/update" {
                updates.push(wire["params"]["update"].clone());
            }
        }
        updates
    }

    async fn wait_for_session_idle(session: &Session) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while session.active_prompt().is_some() {
                session.idle.notified().await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn steering_started_turn_failure_finishes_compaction_and_notifies_editor() {
        let mock = Arc::new(SteerMock::default());
        mock.health.store(true, Relaxed);
        let started =
            json!({"seq":"1","session":"S","messageStarted":{"message":"N1","role":"ROLE_USER"}});
        let compacting =
            json!({"seq":"0","session":"S","compactionProgress":{"active":true,"manual":false}});
        *lock(&mock.stream_sse) = Some(format!(
            "data: {}\n\ndata: {}\n\n",
            json!({"event": started}),
            json!({"event": compacting}),
        ));
        *lock(&mock.wait_turn) = Some(pb::TurnInfo {
            id: "N1".into(),
            session: "S".into(),
            state: TurnState::Failed as i32,
            error_code: "provider_error".into(),
            error_message: "upstream overloaded".into(),
            ..Default::default()
        });
        let agent = steering_agent(spawn_steer_mock(mock.clone()).await);
        let session = steering_session(&agent, "S", None);
        lock(&agent.sessions).insert(SessionId::new("S"), session.clone());
        let (mut editor, task) = start_rpc(agent).await;
        rpc_send(
            &editor,
            Some(1),
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {
                    "session": {"compaction": {}, "notices": {}}
                }
            }),
        );
        let _ = rpc_recv(&mut editor, 1).await;

        rpc_send(
            &editor,
            Some(2),
            "_session/steering",
            steering_call("S", "hello", json!({})),
        );
        let wire = rpc_recv(&mut editor, 2).await;
        assert_eq!(wire["result"]["outcome"], "startedNewTurn", "{wire}");

        wait_for_session_idle(&session).await;
        let updates = drain_session_updates(&mut editor).await;

        let compactions: Vec<_> = updates
            .iter()
            .filter(|u| u["sessionUpdate"] == "compaction_update")
            .collect();
        assert_eq!(compactions.len(), 2, "{updates:?}");
        assert_eq!(compactions[0]["status"], "in_progress");
        assert_eq!(compactions[1]["status"], "failed");
        assert_eq!(
            compactions[1]["compactionId"],
            compactions[0]["compactionId"]
        );
        assert_eq!(compactions[1]["error"], "upstream overloaded");

        let notices: Vec<_> = updates
            .iter()
            .filter(|u| u["sessionUpdate"] == "notice")
            .collect();
        assert_eq!(notices.len(), 1, "{updates:?}");
        assert_eq!(notices[0]["severity"], "error");
        assert_eq!(notices[0]["title"], "upstream overloaded");

        assert_eq!(*lock(&mock.cancellations), ["N1".to_owned()]);
        assert_eq!(mock.auth_requests.load(Relaxed), 0);
        drop(editor);
        let _ = task.await;
    }

    #[tokio::test]
    async fn steering_started_turn_auth_failure_refreshes_auth_and_falls_back_to_message_chunk() {
        let mock = Arc::new(SteerMock::default());
        mock.health.store(true, Relaxed);
        let started =
            json!({"seq":"1","session":"S","messageStarted":{"message":"N1","role":"ROLE_USER"}});
        *lock(&mock.stream_sse) = Some(format!("data: {}\n\n", json!({"event": started})));
        *lock(&mock.wait_turn) = Some(pb::TurnInfo {
            id: "N1".into(),
            session: "S".into(),
            state: TurnState::Failed as i32,
            error_code: "provider_auth".into(),
            error_message: "token expired".into(),
            ..Default::default()
        });
        let agent = steering_agent(spawn_steer_mock(mock.clone()).await);
        let session = steering_session(&agent, "S", None);
        lock(&agent.sessions).insert(SessionId::new("S"), session.clone());
        let (mut editor, task) = start_rpc(agent).await;
        rpc_send(
            &editor,
            Some(1),
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        );
        let _ = rpc_recv(&mut editor, 1).await;

        rpc_send(
            &editor,
            Some(2),
            "_session/steering",
            steering_call("S", "hello", json!({})),
        );
        let wire = rpc_recv(&mut editor, 2).await;
        assert_eq!(wire["result"]["outcome"], "startedNewTurn", "{wire}");

        wait_for_session_idle(&session).await;
        let updates = drain_session_updates(&mut editor).await;

        assert!(
            updates.iter().all(|u| u["sessionUpdate"] != "notice"),
            "editors without notices capability must receive a message chunk fallback: {updates:?}"
        );
        let chunks: Vec<_> = updates
            .iter()
            .filter(|u| u["sessionUpdate"] == "agent_message_chunk")
            .collect();
        assert_eq!(chunks.len(), 1, "{updates:?}");
        let text = chunks[0]["content"]["text"].as_str().unwrap();
        assert!(text.contains("Authentication required"), "{text}");
        assert!(text.contains("token expired"), "{text}");
        assert!(text.contains("hya auth login"), "{text}");
        assert!(
            mock.auth_requests.load(Relaxed) >= 1,
            "provider_auth failure must trigger refresh_auth"
        );
        assert!(session.active_prompt().is_none());
        drop(editor);
        let _ = task.await;
    }

    #[tokio::test]
    async fn steering_started_turn_cancel_finishes_compaction_without_error_notice() {
        for wait_error in [false, true] {
            let mock = Arc::new(SteerMock::default());
            mock.health.store(true, Relaxed);
            mock.block_wait.store(true, Relaxed);
            mock.wait_error.store(wait_error, Relaxed);
            let started = json!({"seq":"1","session":"S","messageStarted":{"message":"N1","role":"ROLE_USER"}});
            let compacting = json!({"seq":"0","session":"S","compactionProgress":{"active":true,"manual":false}});
            *lock(&mock.stream_sse) = Some(format!(
                "data: {}\n\ndata: {}\n\n",
                json!({"event": started}),
                json!({"event": compacting}),
            ));
            *lock(&mock.wait_turn) = Some(pb::TurnInfo {
                id: "N1".into(),
                session: "S".into(),
                state: TurnState::Cancelled as i32,
                ..Default::default()
            });
            let agent = steering_agent(spawn_steer_mock(mock.clone()).await);
            let session = steering_session(&agent, "S", None);
            lock(&agent.sessions).insert(SessionId::new("S"), session.clone());
            let (mut editor, task) = start_rpc(agent).await;
            rpc_send(
                &editor,
                Some(1),
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {
                        "session": {"compaction": {}, "notices": {}}
                    }
                }),
            );
            let _ = rpc_recv(&mut editor, 1).await;

            rpc_send(
                &editor,
                Some(2),
                "_session/steering",
                steering_call("S", "hello", json!({})),
            );
            let wire = rpc_recv(&mut editor, 2).await;
            assert_eq!(wire["result"]["outcome"], "startedNewTurn", "{wire}");

            tokio::time::timeout(Duration::from_secs(5), mock.wait_started.notified())
                .await
                .unwrap();
            // Wait until the in_progress compaction update reaches the editor before cancelling.
            let mut updates = Vec::new();
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let Some(TransportFrame::Single(frame)) = editor.rx.next().await else {
                        panic!("channel closed before compaction_update");
                    };
                    let wire = serde_json::to_value(frame).unwrap();
                    if wire["method"] == "session/update" {
                        let update = wire["params"]["update"].clone();
                        let saw_in_progress = update["sessionUpdate"] == "compaction_update"
                            && update["status"] == "in_progress";
                        updates.push(update);
                        if saw_in_progress {
                            break;
                        }
                    }
                }
            })
            .await
            .unwrap();

            rpc_send(&editor, None, "session/cancel", json!({"sessionId":"S"}));
            wait_for_session_idle(&session).await;
            updates.extend(drain_session_updates(&mut editor).await);

            let compactions: Vec<_> = updates
                .iter()
                .filter(|u| u["sessionUpdate"] == "compaction_update")
                .collect();
            assert_eq!(compactions.len(), 2, "wait_error={wait_error}: {updates:?}");
            assert_eq!(compactions[0]["status"], "in_progress");
            assert_eq!(compactions[1]["status"], "cancelled");
            assert_eq!(
                compactions[1]["compactionId"],
                compactions[0]["compactionId"]
            );
            assert!(compactions[1].get("error").is_none(), "{compactions:?}");
            assert!(
                updates.iter().all(|u| u["sessionUpdate"] != "notice"
                    && u["sessionUpdate"] != "agent_message_chunk"),
                "cancelled turn must not emit error notice or fallback chunk (wait_error={wait_error}): {updates:?}"
            );
            assert!(session.active_prompt().is_none());
            drop(editor);
            let _ = task.await;
        }
    }

    #[tokio::test]
    async fn steering_maps_api_errors() {
        let mock = Arc::new(SteerMock::default());
        mock.health
            .store(true, std::sync::atomic::Ordering::Release);
        let url = spawn_steer_mock(mock.clone()).await;
        let agent = steering_agent(url);
        let active = bound_prompt(CancellationToken::new(), true, "U1");
        lock(&agent.sessions).insert(
            SessionId::new("S"),
            steering_session(&agent, "S", Some(active)),
        );
        let (mut editor, task) = start_rpc(agent).await;
        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        let _ = rpc_recv(&mut editor, 1).await;
        lock(&mock.failure).replace((400, "invalid_argument".into(), "bad image".into()));
        rpc_send(
            &editor,
            Some(6),
            "_session/steering",
            steering_call("S", "steer", json!({})),
        );
        let wire = rpc_recv(&mut editor, 6).await;
        assert_eq!(wire["error"]["code"], -32602, "{wire}");
        assert_eq!(wire["error"]["data"], "bad image");
        lock(&mock.failure).replace((404, "session_not_found".into(), "missing".into()));
        rpc_send(
            &editor,
            Some(7),
            "_session/steering",
            steering_call("S", "steer", json!({})),
        );
        let wire = rpc_recv(&mut editor, 7).await;
        assert_eq!(wire["error"]["code"], -32002, "{wire}");
        assert!(mock.health.load(std::sync::atomic::Ordering::Acquire));
        drop(editor);
        let _ = task.await;
    }

    #[tokio::test]
    async fn steering_retry_with_a_recorded_key_replays_its_receipt() {
        let mock = Arc::new(SteerMock::default());
        mock.health
            .store(true, std::sync::atomic::Ordering::Release);
        lock(&mock.recorded).extend([
            json!({"kind":"applied","payload":{"turnId":"U1","messageId":"U2","clientMessageId":"C2"}}),
            json!({"kind":"opened","payload":{"turnId":"N1","clientMessageId":"C3"}}),
        ]);
        lock(&mock.replies).push_back(("injected".into(), "N1".into(), "N1".into()));
        let url = spawn_steer_mock(mock.clone()).await;
        let agent = steering_agent(url);
        let later = bound_prompt(CancellationToken::new(), true, "U9");
        lock(&agent.sessions).insert(SessionId::new("S"), steering_session(&agent, "S", None));
        lock(&agent.sessions).insert(
            SessionId::new("T"),
            steering_session(&agent, "T", Some(later)),
        );
        let (mut editor, task) = start_rpc(agent).await;
        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        let _ = rpc_recv(&mut editor, 1).await;
        // The key started N1: a retry during that turn is not injected into it.
        rpc_send(
            &editor,
            Some(2),
            "_session/steering",
            steering_call("T", "x", json!({"hya":{"clientMessageId":"C3"}})),
        );
        let wire = rpc_recv(&mut editor, 2).await;
        assert_eq!(
            wire["result"],
            json!({"outcome": "startedNewTurn"}),
            "{wire}"
        );
        // The key was injected into U1, which has ended: no new turn starts.
        rpc_send(
            &editor,
            Some(3),
            "_session/steering",
            steering_call("S", "x", json!({"hya":{"clientMessageId":"C2"}})),
        );
        let wire = rpc_recv(&mut editor, 3).await;
        assert_eq!(
            wire["result"],
            json!({"outcome": "injected", "_meta": {"hya": {"turnId": "U1", "messageId": "U2"}}}),
            "{wire}"
        );
        let targets: Vec<_> = lock(&mock.calls)
            .iter()
            .map(|(_, turn, req)| (turn.clone(), req.client_message_id.clone()))
            .collect();
        assert_eq!(
            targets,
            [
                ("N1".to_owned(), Some("C3".to_owned())),
                ("U1".to_owned(), Some("C2".to_owned()))
            ]
        );
        assert!(lock(&mock.creates).is_empty());
        // A new key is recorded by the turn it starts.
        rpc_send(
            &editor,
            Some(4),
            "_session/steering",
            steering_call("S", "x", json!({"hya":{"clientMessageId":"C4"}})),
        );
        let wire = rpc_recv(&mut editor, 4).await;
        assert_eq!(wire["result"]["outcome"], "startedNewTurn", "{wire}");
        assert_eq!(
            lock(&mock.creates)[0].client_message_id.as_deref(),
            Some("C4")
        );
        drop(editor);
        let _ = task.await;
    }

    /// Only a daemon that names `awaitBackgroundWork` as an unknown field
    /// predates it. One that cannot take the key, such as a handoff peer from
    /// before steering, refuses only the key: later prompts still await their
    /// background work.
    #[tokio::test]
    async fn only_an_unknown_await_background_work_field_turns_it_off() {
        const BEFORE_KEYS: &[&str] = &[
            "session",
            "await_background_work",
            "awaitBackgroundWork",
            "prompt",
            "command",
            "shell",
        ];
        const BEFORE_BOTH: &[&str] = &["session", "prompt", "command", "shell"];
        // (daemon fields, key, whether it is refused, awaitBackgroundWork of
        // each create it sends, and of a later unkeyed create)
        for (fields, key, refused, sent, later) in [
            (BEFORE_KEYS, Some("k"), true, &[true][..], true),
            (BEFORE_BOTH, None, false, &[true, false], false),
            (BEFORE_BOTH, Some("k"), true, &[true, false], false),
        ] {
            let row = format!("{fields:?} {key:?}");
            let mock = Arc::new(SteerMock::default());
            mock.health
                .store(true, std::sync::atomic::Ordering::Release);
            lock(&mock.create_fields).replace(fields);
            let agent = Arc::new(Agent {
                backend: Arc::new(Backend {
                    spec: None,
                    url: Mutex::new(spawn_steer_mock(mock.clone()).await),
                    no_follow: AtomicBool::default(),
                }),
                ..Default::default()
            });
            for id in ["idle", "other"] {
                lock(&agent.sessions)
                    .insert(SessionId::new(id), steering_session(&agent, id, None));
            }
            let (mut editor, task) = start_rpc(agent.clone()).await;
            rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
            let _ = rpc_recv(&mut editor, 1).await;
            let meta = key.map_or(json!({}), |k| json!({"hya": {"clientMessageId": k}}));
            rpc_send(
                &editor,
                Some(2),
                "_session/steering",
                steering_call("idle", "x", meta),
            );
            let wire = rpc_recv(&mut editor, 2).await;
            if refused {
                assert_eq!(wire["error"]["code"], -32602, "{row}: {wire}");
                let data = wire["error"]["data"].as_str().unwrap_or_default();
                assert!(
                    data.contains("unknown field `clientMessageId`"),
                    "{row}: {wire}"
                );
            } else {
                assert_eq!(wire["result"]["outcome"], "startedNewTurn", "{row}: {wire}");
            }
            let creates: Vec<_> = lock(&mock.creates)
                .drain(..)
                .map(|c| (c.await_background_work, c.client_message_id))
                .collect();
            let want: Vec<_> = sent.iter().map(|&a| (a, key.map(str::to_owned))).collect();
            assert_eq!(creates, want, "{row}");
            rpc_send(
                &editor,
                Some(3),
                "_session/steering",
                steering_call("other", "y", json!({})),
            );
            let wire = rpc_recv(&mut editor, 3).await;
            assert_eq!(wire["result"]["outcome"], "startedNewTurn", "{row}: {wire}");
            let last = lock(&mock.creates).last().map(|c| c.await_background_work);
            assert_eq!(last, Some(later), "{row}");
            assert_eq!(agent.backend.no_follow.load(Relaxed), !later, "{row}");
            drop(editor);
            let _ = task.await;
        }
    }

    #[tokio::test]
    async fn steering_idle_mismatch_and_non_steerable_do_not_write() {
        let mock = Arc::new(SteerMock::default());
        mock.health
            .store(true, std::sync::atomic::Ordering::Release);
        let url = spawn_steer_mock(mock.clone()).await;
        let agent = steering_agent(url);
        let mismatch = bound_prompt(CancellationToken::new(), true, "U1");
        let command = bound_prompt(CancellationToken::new(), false, "");
        for (id, active) in [
            ("idle", None),
            ("mismatch", Some(mismatch)),
            ("command", Some(command)),
        ] {
            lock(&agent.sessions).insert(SessionId::new(id), steering_session(&agent, id, active));
        }
        let (mut editor, task) = start_rpc(agent).await;
        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        let _ = rpc_recv(&mut editor, 1).await;

        rpc_send(
            &editor,
            Some(2),
            "_session/steering",
            steering_call(
                "idle",
                "x",
                json!({"steering":{"idleBehavior":"promptRequired"}}),
            ),
        );
        let wire = rpc_recv(&mut editor, 2).await;
        assert_eq!(wire["result"]["outcome"], "promptRequired", "{wire}");
        assert_eq!(wire["result"]["reason"], "noRunningTurn");
        assert!(lock(&mock.calls).is_empty());
        assert!(lock(&mock.creates).is_empty());
        rpc_send(
            &editor,
            Some(3),
            "_session/steering",
            steering_call("idle", "x", json!({})),
        );
        let wire = rpc_recv(&mut editor, 3).await;
        assert_eq!(wire["result"]["outcome"], "startedNewTurn", "{wire}");
        {
            let creates = lock(&mock.creates);
            assert_eq!(creates.len(), 1);
            assert_eq!(creates[0].session, "idle");
            let Some(pb::create_turn_request::Kind::Prompt(p)) = &creates[0].kind else {
                panic!("expected prompt turn");
            };
            assert_eq!(p.text, "x");
        }
        rpc_send(
            &editor,
            Some(4),
            "_session/steering",
            steering_call("idle", "x", json!({"steering":{"idleBehavior":"queue"}})),
        );
        assert_eq!(rpc_recv(&mut editor, 4).await["error"]["code"], -32602);
        rpc_send(
            &editor,
            Some(5),
            "_session/steering",
            steering_call("mismatch", "x", json!({"hya":{"expectedTurnId":"U9"}})),
        );
        let wire = rpc_recv(&mut editor, 5).await;
        assert_eq!(wire["result"]["outcome"], "failed", "{wire}");
        assert_eq!(wire["result"]["reason"], "turnMismatch");
        rpc_send(
            &editor,
            Some(6),
            "_session/steering",
            steering_call("command", "/review src", json!({})),
        );
        let wire = rpc_recv(&mut editor, 6).await;
        assert_eq!(wire["result"]["outcome"], "failed", "{wire}");
        assert_eq!(wire["result"]["reason"], "notSteerable");
        // A command still being admitted has no turn an explicit target can match.
        rpc_send(
            &editor,
            Some(11),
            "_session/steering",
            steering_call("command", "x", json!({"hya":{"expectedTurnId":"U9"}})),
        );
        let wire = rpc_recv(&mut editor, 11).await;
        assert_eq!(wire["result"]["outcome"], "failed", "{wire}");
        assert_eq!(wire["result"]["reason"], "turnMismatch");
        rpc_send(
            &editor,
            Some(7),
            "_session/steering",
            steering_call("missing", "x", json!({})),
        );
        assert_eq!(rpc_recv(&mut editor, 7).await["error"]["code"], -32002);
        // A TUI-only command is reported like other commands, also when idle,
        // while `session/prompt` still rejects it as invalid params.
        for (id, session) in [(8, "command"), (9, "idle")] {
            rpc_send(
                &editor,
                Some(id),
                "_session/steering",
                steering_call(session, "/help check the pool", json!({})),
            );
            let wire = rpc_recv(&mut editor, id).await;
            assert_eq!(wire["result"]["outcome"], "failed", "{wire}");
            assert_eq!(wire["result"]["reason"], "notSteerable");
        }
        rpc_send(
            &editor,
            Some(10),
            "session/prompt",
            json!({"sessionId":"idle","prompt":[{"type":"text","text":"/help"}]}),
        );
        let wire = rpc_recv(&mut editor, 10).await;
        assert_eq!(wire["error"]["code"], -32602, "{wire}");
        assert_eq!(wire["error"]["data"], "/help is only available in the TUI");
        assert_eq!(lock(&mock.creates).len(), 1);
        assert!(
            lock(&mock.calls).is_empty(),
            "unconsumed steers must not call the daemon"
        );
        drop(editor);
        let _ = task.await;
    }

    /// What `_session/steering` answers by the local prompt (none, a steerable
    /// or a non-steerable prompt bound to U1, or one being stopped), the
    /// request (`expectedTurnId` U1 or U0, `pr` for `idleBehavior:
    /// "promptRequired"`, `key` for a `clientMessageId` recorded in U1, `cmd`
    /// for the command-shaped text `/help check the pool`), and the daemon's
    /// `SteerTurn` reply ("-": nothing may be sent). `want` is the outcome, the
    /// `failed` reason, or the JSON-RPC error code; `busy` is the daemon's 409
    /// `session_busy` while it deletes the session or shuts down. The target is
    /// compared before steerability, and a recorded key goes to the daemon
    /// before any local answer: it replays the receipt of the same content
    /// (`injected`) and rejects other content (`invalid`).
    const ACP_STEER_ROWS: &[(&str, &str, &str, &str)] = &[
        ("none", "", "-", "startedNewTurn"),
        ("none", "pr", "-", "promptRequired"),
        ("none", "U1", "injected", "injected"),
        ("none", "U0", "noActiveTurn", "turnMismatch"),
        ("none", "U0 pr", "noActiveTurn", "turnMismatch"),
        ("none", "U0", "turnMismatch", "turnMismatch"),
        ("none", "U0", "notSteerable", "notSteerable"),
        ("none", "key", "injected", "injected"),
        ("none", "key", "invalid", "-32602"),
        ("none", "U1", "busy", "sessionBusy"),
        ("none", "U1 pr", "busy", "sessionBusy"),
        ("steerable", "", "injected", "injected"),
        ("steerable", "U1", "injected", "injected"),
        ("steerable", "U0", "-", "turnMismatch"),
        ("steerable", "", "noActiveTurn", "sessionBusy"),
        ("steerable", "pr", "noActiveTurn", "promptRequired"),
        ("steerable", "U1", "noActiveTurn", "turnMismatch"),
        ("steerable", "", "turnMismatch", "turnMismatch"),
        ("steerable", "U1", "notSteerable", "notSteerable"),
        ("steerable", "key", "injected", "injected"),
        ("steerable", "", "busy", "sessionBusy"),
        ("steerable", "U1", "busy", "sessionBusy"),
        ("steerable", "pr", "busy", "sessionBusy"),
        ("command", "", "-", "notSteerable"),
        ("command", "U1", "-", "notSteerable"),
        ("command", "U0", "-", "turnMismatch"),
        ("command", "pr", "-", "notSteerable"),
        ("command", "key", "injected", "injected"),
        ("stopped", "", "-", "stopped"),
        ("stopped", "pr", "-", "promptRequired"),
        ("stopped", "U1", "-", "turnMismatch"),
        ("stopped", "key", "injected", "injected"),
        // A recorded key against each local answer above and against a command.
        ("none", "cmd", "-", "notSteerable"),
        ("none", "key pr", "injected", "injected"),
        ("none", "key pr", "invalid", "-32602"),
        ("none", "key cmd", "injected", "injected"),
        ("none", "key cmd", "invalid", "-32602"),
        ("steerable", "cmd", "-", "notSteerable"),
        ("steerable", "key U0", "invalid", "-32602"),
        ("steerable", "key cmd", "invalid", "-32602"),
        ("command", "cmd", "-", "notSteerable"),
        ("command", "key", "invalid", "-32602"),
        ("command", "key U1", "injected", "injected"),
        ("command", "key U0", "invalid", "-32602"),
        ("command", "key pr", "injected", "injected"),
        ("command", "key cmd", "invalid", "-32602"),
        ("stopped", "cmd", "-", "notSteerable"),
        ("stopped", "key", "invalid", "-32602"),
        ("stopped", "key pr", "injected", "injected"),
        ("stopped", "key U1", "injected", "injected"),
        ("stopped", "key U0", "invalid", "-32602"),
        ("stopped", "key cmd", "injected", "injected"),
        ("stopped", "key cmd", "invalid", "-32602"),
    ];

    #[tokio::test]
    async fn steering_answers_by_the_local_prompt_the_target_and_the_daemon() {
        let mock = Arc::new(SteerMock::default());
        mock.health.store(true, Relaxed);
        lock(&mock.recorded).push(json!({"kind":"applied","payload":{"turnId":"U1","messageId":"U2","clientMessageId":"C2"}}));
        let agent = steering_agent(spawn_steer_mock(mock.clone()).await);
        let (mut editor, task) = start_rpc(agent.clone()).await;
        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        let _ = rpc_recv(&mut editor, 1).await;
        let mut failed = Vec::new();
        for (id, &(local, request, reply, want)) in (2..).zip(ACP_STEER_ROWS) {
            let words: Vec<_> = request.split_whitespace().collect();
            let expected = words.iter().copied().find(|w| w.starts_with('U'));
            let (prompt_required, keyed) = (words.contains(&"pr"), words.contains(&"key"));
            let text = if words.contains(&"cmd") {
                "/help check the pool"
            } else {
                "x"
            };
            let active = match local {
                "none" => None,
                "stopped" => {
                    let cancel = CancellationToken::new();
                    cancel.cancel();
                    Some(bound_prompt(cancel, true, "U1"))
                }
                _ => Some(bound_prompt(
                    CancellationToken::new(),
                    local == "steerable",
                    "U1",
                )),
            };
            lock(&agent.sessions)
                .insert(SessionId::new("S"), steering_session(&agent, "S", active));
            lock(&mock.replies).clear();
            lock(&mock.failure).take();
            match reply {
                "-" => {}
                "invalid" => {
                    let error = "clientMessageId already identifies another input";
                    lock(&mock.failure).replace((400, "invalid_argument".into(), error.into()));
                }
                "busy" => {
                    lock(&mock.failure).replace((
                        409,
                        "session_busy".into(),
                        "session busy".into(),
                    ));
                }
                outcome => {
                    let message = if outcome == "injected" { "U2" } else { "" };
                    lock(&mock.replies).push_back((outcome.into(), "U1".into(), message.into()));
                }
            }
            let (calls, creates) = (lock(&mock.calls).len(), lock(&mock.creates).len());
            let mut meta = json!({"hya": {}});
            if let Some(expected) = expected {
                meta["hya"]["expectedTurnId"] = json!(expected);
            }
            if keyed {
                meta["hya"]["clientMessageId"] = json!("C2");
            }
            if prompt_required {
                meta["steering"] = json!({"idleBehavior": "promptRequired"});
            }
            rpc_send(
                &editor,
                Some(id),
                "_session/steering",
                steering_call("S", text, meta),
            );
            let wire = rpc_recv(&mut editor, id).await;
            let got = match wire["result"]["outcome"].as_str() {
                Some("failed") => wire["result"]["reason"].as_str().unwrap_or("").to_owned(),
                Some(outcome) => outcome.to_owned(),
                None => wire["error"]["code"].to_string(),
            };
            let sent: Vec<_> = lock(&mock.calls)[calls..]
                .iter()
                .map(|(_, turn, req)| (turn.clone(), req.prompt.clone().unwrap_or_default().text))
                .collect();
            let want_sent = match reply {
                "-" => Vec::new(),
                _ => vec![(expected.unwrap_or("U1").to_owned(), text.to_owned())],
            };
            let created = lock(&mock.creates).len() - creates;
            if got != want || sent != want_sent || created != usize::from(want == "startedNewTurn")
            {
                failed.push(format!(
                    "{local} [{request}] reply={reply}: {got}, sent {sent:?}, created {created}; want {want}"
                ));
            }
        }
        assert!(failed.is_empty(), "failing cells:\n{}", failed.join("\n"));
        drop(editor);
        let _ = task.await;
    }

    /// A keyed steer cancelled while its key is looked up is withdrawn, with
    /// a bound prompt (no SteerTurn) or without one (no new turn).
    #[tokio::test]
    async fn steering_cancelled_during_the_key_lookup_is_never_dispatched() {
        for active in [
            Some(bound_prompt(CancellationToken::new(), true, "U1")),
            None,
        ] {
            let mock = Arc::new(SteerMock::default());
            mock.health.store(true, Relaxed);
            let agent = steering_agent(spawn_steer_mock(mock.clone()).await);
            lock(&agent.sessions)
                .insert(SessionId::new("S"), steering_session(&agent, "S", active));
            let (mut editor, task) = start_rpc(agent).await;
            rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
            let _ = rpc_recv(&mut editor, 1).await;
            mock.block_session.store(true, Relaxed);
            rpc_send(
                &editor,
                Some(2),
                "_session/steering",
                steering_call("S", "withdrawn", json!({"hya":{"clientMessageId":"C9"}})),
            );
            tokio::time::timeout(Duration::from_secs(5), mock.started.notified())
                .await
                .unwrap();
            rpc_send(&editor, None, "$/cancel_request", json!({"requestId":2}));
            rpc_send(&editor, Some(3), "_unknown", json!({}));
            let _ = rpc_recv(&mut editor, 3).await;
            mock.gate.notify_one();
            let wire = rpc_recv(&mut editor, 2).await;
            assert_eq!(wire["error"]["code"], -32800, "{wire}");
            assert!(lock(&mock.calls).is_empty());
            assert!(lock(&mock.creates).is_empty());
            drop(editor);
            let _ = task.await;
        }
    }

    #[tokio::test]
    async fn steering_is_not_advertised_or_accepted_by_an_old_daemon() {
        let mock = Arc::new(SteerMock::default());
        let url = spawn_steer_mock(mock.clone()).await;
        let agent = steering_agent(url);
        let cancel = CancellationToken::new();
        let active = bound_prompt(cancel.clone(), true, "U1");
        lock(&agent.sessions).insert(
            SessionId::new("S"),
            steering_session(&agent, "S", Some(active)),
        );
        let (mut editor, task) = start_rpc(agent).await;
        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        let init = rpc_recv(&mut editor, 1).await;
        assert!(init["result"].get("_meta").is_none(), "{init}");
        rpc_send(
            &editor,
            Some(2),
            "_session/steering",
            steering_call("S", "x", json!({})),
        );
        let wire = rpc_recv(&mut editor, 2).await;
        assert_eq!(wire["error"]["code"], -32601, "{wire}");
        assert!(lock(&mock.calls).is_empty());
        assert!(
            !cancel.is_cancelled(),
            "old daemon must not cancel the active prompt"
        );
        drop(editor);
        let _ = task.await;
    }

    #[tokio::test]
    async fn steering_cancelled_during_health_probe_is_never_dispatched() {
        let mock = Arc::new(SteerMock::default());
        mock.health.store(true, Relaxed);
        let agent = steering_agent(spawn_steer_mock(mock.clone()).await);
        let active = bound_prompt(CancellationToken::new(), true, "U1");
        lock(&agent.sessions).insert(
            SessionId::new("S"),
            steering_session(&agent, "S", Some(active.clone())),
        );
        let (mut editor, task) = start_rpc(agent).await;
        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        let _ = rpc_recv(&mut editor, 1).await;
        mock.block_health.store(true, Relaxed);
        rpc_send(
            &editor,
            Some(2),
            "_session/steering",
            steering_call("S", "withdrawn", json!({})),
        );
        tokio::time::timeout(Duration::from_secs(5), mock.started.notified())
            .await
            .unwrap();
        rpc_send(&editor, None, "$/cancel_request", json!({"requestId":2}));
        // The adapter has read the notification once it responds to the next RPC.
        rpc_send(&editor, Some(3), "_unknown", json!({}));
        let _ = rpc_recv(&mut editor, 3).await;
        mock.gate.notify_one();
        let wire = rpc_recv(&mut editor, 2).await;
        assert_eq!(wire["error"]["code"], -32800, "{wire}");
        assert!(lock(&mock.calls).is_empty());
        assert!(lock(&mock.creates).is_empty());
        assert!(!active.cancel.is_cancelled());
        drop(editor);
        let _ = task.await;
    }

    #[tokio::test]
    async fn steering_no_active_reply_after_stop_does_not_restart_the_prompt() {
        let mock = Arc::new(SteerMock::default());
        mock.health.store(true, Relaxed);
        mock.block_first.store(true, Relaxed);
        lock(&mock.replies).push_back(("noActiveTurn".into(), "U1".into(), String::new()));
        let agent = steering_agent(spawn_steer_mock(mock.clone()).await);
        let active = bound_prompt(CancellationToken::new(), true, "U1");
        let session = steering_session(&agent, "S", Some(active.clone()));
        lock(&agent.sessions).insert(SessionId::new("S"), session.clone());
        let (mut editor, task) = start_rpc(agent).await;
        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        let _ = rpc_recv(&mut editor, 1).await;
        rpc_send(
            &editor,
            Some(2),
            "_session/steering",
            steering_call("S", "correction", json!({})),
        );
        tokio::time::timeout(Duration::from_secs(5), mock.started.notified())
            .await
            .unwrap();
        rpc_send(&editor, None, "session/cancel", json!({"sessionId":"S"}));
        tokio::time::timeout(Duration::from_secs(5), active.cancel.cancelled())
            .await
            .unwrap();
        release_active(&session, &active);
        mock.gate.notify_one();
        let wire = rpc_recv(&mut editor, 2).await;
        assert_eq!(
            wire["result"],
            json!({"outcome":"failed","reason":"stopped"})
        );
        assert!(lock(&mock.creates).is_empty());
        drop(editor);
        let _ = task.await;
    }

    fn session_with_stale_peers(agent: &Agent, id: &str) -> Arc<Session> {
        let url = lock(&agent.backend.url).clone();
        let sdk = Arc::new(Sdk::for_local_daemon(url.clone(), "").unwrap());
        let closed = CancellationToken::new();
        closed.cancel();
        Arc::new(Session {
            backend: agent.backend.clone(),
            sdk: Mutex::new((url, sdk)),
            id: id.into(),
            workdir: "/w".into(),
            observed: Mutex::new((
                SessionMirror::default(),
                Updates("/w".into(), HashMap::new(), HashMap::new()),
            )),
            replayed_users: HashSet::new(),
            active: Mutex::default(),
            interrupted: Mutex::default(),
            closed: AtomicBool::default(),
            steer_order: Mutex::default(),
            steer_wake: Notify::new(),
            idle: Arc::default(),
            seen: AtomicU64::default(),
            plan_operations: false,
            stopping: AtomicBool::default(),
            peers: Some(Peers {
                cwd: "/w".into(),
                model: String::new(),
                servers: Vec::new(),
                temp: false,
                lease: Mutex::new((
                    "http://127.0.0.1:1".into(),
                    CancellationToken::new().drop_guard(),
                    closed,
                )),
            }),
            config: Mutex::default(),
            commands: Vec::new(),
            stop_target: Mutex::default(),
            _watch: CancellationToken::new().drop_guard(),
        })
    }

    #[tokio::test]
    async fn start_new_turn_aborts_on_session_cancel_during_rebind() {
        let mock = Arc::new(SteerMock::default());
        mock.health.store(true, Relaxed);
        let agent = steering_agent(spawn_steer_mock(mock.clone()).await);
        let session = session_with_stale_peers(&agent, "S");
        lock(&agent.sessions).insert(SessionId::new("S"), session.clone());
        let (mut editor, task) = start_rpc(agent).await;
        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        let _ = rpc_recv(&mut editor, 1).await;
        rpc_send(
            &editor,
            Some(2),
            "_session/steering",
            steering_call("S", "start", json!({})),
        );
        tokio::time::timeout(Duration::from_secs(5), mock.started.notified())
            .await
            .unwrap();
        assert!(session.active_prompt().is_some());
        rpc_send(&editor, None, "session/cancel", json!({"sessionId":"S"}));
        let wire = rpc_recv(&mut editor, 2).await;
        assert_eq!(
            wire["result"],
            json!({"outcome":"failed","reason":"stopped"}),
            "{wire}"
        );
        assert!(session.active_prompt().is_none());
        assert!(lock(&mock.creates).is_empty());
        mock.gate.notify_one();
        drop(editor);
        let _ = task.await;
    }

    #[tokio::test]
    async fn start_new_turn_returns_unknown_session_on_session_close_during_rebind() {
        let mock = Arc::new(SteerMock::default());
        mock.health.store(true, Relaxed);
        let agent = steering_agent(spawn_steer_mock(mock.clone()).await);
        let session = session_with_stale_peers(&agent, "S");
        lock(&agent.sessions).insert(SessionId::new("S"), session.clone());
        let (mut editor, task) = start_rpc(agent).await;
        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        let _ = rpc_recv(&mut editor, 1).await;
        rpc_send(
            &editor,
            Some(2),
            "_session/steering",
            steering_call("S", "start", json!({})),
        );
        tokio::time::timeout(Duration::from_secs(5), mock.started.notified())
            .await
            .unwrap();
        assert!(session.active_prompt().is_some());
        rpc_send(&editor, Some(3), "session/close", json!({"sessionId":"S"}));
        let closed = rpc_recv(&mut editor, 3).await;
        assert!(closed.get("result").is_some(), "{closed}");
        let wire = rpc_recv(&mut editor, 2).await;
        assert_eq!(
            wire["error"],
            json!({"code":-32002,"message":"Unknown session","data":{"sessionId":"S"}}),
            "{wire}"
        );
        assert!(session.active_prompt().is_none());
        assert!(lock(&mock.creates).is_empty());
        mock.gate.notify_one();
        drop(editor);
        let _ = task.await;
    }

    #[tokio::test]
    async fn start_new_turn_returns_request_cancelled_on_cancel_request_during_rebind() {
        let mock = Arc::new(SteerMock::default());
        mock.health.store(true, Relaxed);
        let agent = steering_agent(spawn_steer_mock(mock.clone()).await);
        let session = session_with_stale_peers(&agent, "S");
        lock(&agent.sessions).insert(SessionId::new("S"), session.clone());
        let (mut editor, task) = start_rpc(agent).await;
        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        let _ = rpc_recv(&mut editor, 1).await;
        rpc_send(
            &editor,
            Some(2),
            "_session/steering",
            steering_call("S", "start", json!({})),
        );
        tokio::time::timeout(Duration::from_secs(5), mock.started.notified())
            .await
            .unwrap();
        assert!(session.active_prompt().is_some());
        rpc_send(&editor, None, "$/cancel_request", json!({"requestId":2}));
        let wire = rpc_recv(&mut editor, 2).await;
        assert_eq!(wire["error"]["code"], -32800, "{wire}");
        assert!(session.active_prompt().is_none());
        assert!(lock(&mock.creates).is_empty());
        mock.gate.notify_one();
        drop(editor);
        let _ = task.await;
    }

    /// `hya acp` exits after the editor leaves although the daemon still holds
    /// a steer for a turn that another client started. The steer queued behind
    /// it ends too, without reaching the daemon or starting a turn.
    #[tokio::test]
    async fn shutdown_does_not_wait_for_a_steer_the_daemon_holds() {
        let mock = Arc::new(SteerMock::default());
        mock.health.store(true, Relaxed);
        mock.block_first.store(true, Relaxed);
        let agent = steering_agent(spawn_steer_mock(mock.clone()).await);
        lock(&agent.sessions).insert(SessionId::new("S"), steering_session(&agent, "S", None));
        let (mut editor, task) = start_rpc(agent.clone()).await;
        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        let _ = rpc_recv(&mut editor, 1).await;
        rpc_send(
            &editor,
            Some(2),
            "_session/steering",
            steering_call("S", "held", json!({"hya":{"expectedTurnId":"U1"}})),
        );
        tokio::time::timeout(Duration::from_secs(5), mock.started.notified())
            .await
            .unwrap();
        rpc_send(
            &editor,
            Some(3),
            "_session/steering",
            steering_call("S", "queued", json!({})),
        );
        // The adapter has read the queued steer once it answers the next RPC.
        rpc_send(&editor, Some(4), "_unknown", json!({}));
        let _ = rpc_recv(&mut editor, 4).await;
        drop(editor);
        let _ = task.await;
        // The shutdown sequence of `run`.
        agent.shutdown.cancel();
        agent.work.close();
        let ended = tokio::time::timeout(Duration::from_secs(2), agent.work.wait()).await;
        mock.gate.notify_one();
        assert!(ended.is_ok(), "shutdown waited for the held steer");
        assert_eq!(lock(&mock.calls).len(), 1);
        assert!(lock(&mock.creates).is_empty());
    }

    /// Each handler that removes a session: a steer queued behind one the
    /// daemon holds starts no turn once the handler answered. It is answered
    /// as a request that came later; the held steer keeps the daemon's answer.
    #[tokio::test]
    async fn a_steer_queued_before_its_session_is_removed_starts_no_turn() {
        for method in ["session/close", "session/delete", "session/archive"] {
            let mock = Arc::new(SteerMock::default());
            mock.health.store(true, Relaxed);
            mock.block_first.store(true, Relaxed);
            let agent = steering_agent(spawn_steer_mock(mock.clone()).await);
            lock(&agent.sessions).insert(SessionId::new("S"), steering_session(&agent, "S", None));
            let (mut editor, task) = start_rpc(agent).await;
            rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
            let _ = rpc_recv(&mut editor, 1).await;
            rpc_send(
                &editor,
                Some(2),
                "_session/steering",
                steering_call("S", "held", json!({"hya":{"expectedTurnId":"U1"}})),
            );
            tokio::time::timeout(Duration::from_secs(5), mock.started.notified())
                .await
                .unwrap();
            rpc_send(
                &editor,
                Some(3),
                "_session/steering",
                steering_call("S", "queued", json!({})),
            );
            rpc_send(&editor, Some(4), method, json!({"sessionId":"S"}));
            let removed = rpc_recv(&mut editor, 4).await;
            assert!(removed.get("result").is_some(), "{method}: {removed}");
            mock.gate.notify_one();
            let held = rpc_recv(&mut editor, 2).await;
            assert_eq!(held["result"]["outcome"], "injected", "{method}: {held}");
            let queued = rpc_recv(&mut editor, 3).await;
            assert_eq!(
                queued["error"],
                json!({"code":-32002,"message":"Unknown session","data":{"sessionId":"S"}}),
                "{method}: {queued}"
            );
            assert!(lock(&mock.creates).is_empty(), "{method}");
            drop(editor);
            let _ = task.await;
        }
    }

    #[tokio::test]
    async fn steering_is_fifo_per_session_and_does_not_block_other_sessions_or_stop() {
        let mock = Arc::new(SteerMock::default());
        mock.health
            .store(true, std::sync::atomic::Ordering::Release);
        mock.block_first
            .store(true, std::sync::atomic::Ordering::Release);
        let url = spawn_steer_mock(mock.clone()).await;
        let agent = steering_agent(url);
        let cancel_s = CancellationToken::new();
        let cancel_t = CancellationToken::new();
        lock(&agent.sessions).insert(
            SessionId::new("S"),
            steering_session(
                &agent,
                "S",
                Some(bound_prompt(cancel_s.clone(), true, "U1")),
            ),
        );
        lock(&agent.sessions).insert(
            SessionId::new("T"),
            steering_session(
                &agent,
                "T",
                Some(bound_prompt(cancel_t.clone(), true, "T1")),
            ),
        );
        let (mut editor, task) = start_rpc(agent).await;
        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        let _ = rpc_recv(&mut editor, 1).await;

        let started = mock.started.notified();
        tokio::pin!(started);
        started.as_mut().enable();
        rpc_send(
            &editor,
            Some(2),
            "_session/steering",
            steering_call("S", "first", json!({})),
        );
        started.await;
        rpc_send(
            &editor,
            Some(3),
            "_session/steering",
            steering_call("S", "second", json!({})),
        );
        rpc_send(
            &editor,
            Some(4),
            "_session/steering",
            steering_call("T", "other", json!({})),
        );
        assert_eq!(
            rpc_recv(&mut editor, 4).await["result"]["outcome"],
            "injected"
        );
        assert_eq!(
            lock(&mock.calls)
                .iter()
                .filter(|(s, _, _)| s == "S")
                .count(),
            1,
            "second steer for S must wait behind the first"
        );
        rpc_send(&editor, None, "session/cancel", json!({"sessionId": "S"}));
        assert!(
            tokio::time::timeout(Duration::from_secs(2), cancel_s.cancelled())
                .await
                .is_ok(),
            "Stop must not wait for the steering FIFO"
        );
        mock.gate.notify_one();
        let mut got = HashMap::new();
        while got.len() < 2 {
            let Some(TransportFrame::Single(frame)) =
                tokio::time::timeout(Duration::from_secs(5), editor.rx.next())
                    .await
                    .unwrap()
            else {
                panic!("channel closed");
            };
            let wire = serde_json::to_value(frame).unwrap();
            if let Some(id) = wire["id"].as_u64()
                && (id == 2 || id == 3)
            {
                got.insert(id, wire);
            }
        }
        assert_eq!(got[&2]["result"]["outcome"], "injected");
        // Stop wins over a still queued input; the already forwarded RPC
        // keeps the daemon's actual admission result.
        assert_eq!(
            got[&3]["result"],
            json!({"outcome":"failed","reason":"stopped"})
        );
        let texts: Vec<_> = lock(&mock.calls)
            .iter()
            .filter(|(s, _, _)| s == "S")
            .map(|(_, _, r)| r.prompt.as_ref().unwrap().text.clone())
            .collect();
        assert_eq!(texts, ["first"]);
        rpc_send(
            &editor,
            Some(5),
            "_session/steering",
            steering_call("S", "after stop", json!({})),
        );
        let wire = rpc_recv(&mut editor, 5).await;
        assert_eq!(wire["result"]["outcome"], "failed", "{wire}");
        assert_eq!(wire["result"]["reason"], "stopped");
        assert_eq!(lock(&mock.calls).len(), 2);
        drop(editor);
        let _ = task.await;
    }

    #[test]
    fn steer_applied_receipt_attributes_only_its_own_turn() {
        let x = pb::ExtensionEvent {
            session_id: "S".into(),
            bundle: "hya.steer".into(),
            kind: "applied".into(),
            payload: Some(
                serde_json::from_value(json!({
                    "turnId": "U1", "messageId": "U2", "assistantId": "A2",
                    "clientMessageId": "C2", "digest": "d",
                }))
                .unwrap(),
            ),
        };
        assert_eq!(steer_applied_message(&x, "U1").as_deref(), Some("U2"));
        assert_eq!(steer_applied_message(&x, "U9"), None);
        let mut other = x.clone();
        other.kind = "finished".into();
        assert_eq!(steer_applied_message(&other, "U1"), None);
    }

    fn permission_interaction(id: &str, session: &str) -> pb::Interaction {
        pb::Interaction {
            id: id.into(),
            session: session.into(),
            r#type: InteractionType::Permission as i32,
            title: format!("Allow {id}"),
            ..Default::default()
        }
    }

    async fn capture_editor_and_session(url: &str) -> (Editor, Channel, Session) {
        let (client, peer) = Channel::duplex();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _agent = tokio::spawn(async move {
            agent_client_protocol::Agent
                .v1()
                .name("capture-editor")
                .on_receive_request(
                    async move |_: InitializeRequest, rp, cx| {
                        let _ = tx.send(cx.clone());
                        rp.respond(InitializeResponse::new(ProtocolVersion::V1))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(client)
                .await
        });
        rpc_send(&peer, Some(1), "initialize", json!({"protocolVersion":1}));
        let editor: Editor = rx.recv().await.unwrap();
        let backend = Arc::new(Backend {
            spec: None,
            url: Mutex::new(url.into()),
            no_follow: AtomicBool::new(true),
        });
        let sdk = Arc::new(Sdk::for_local_daemon(url, "").unwrap());
        let session = Session {
            backend,
            sdk: Mutex::new((url.into(), sdk)),
            id: "S".into(),
            workdir: "/w".into(),
            observed: Mutex::new((
                SessionMirror::default(),
                Updates("/w".into(), HashMap::new(), HashMap::new()),
            )),
            replayed_users: HashSet::new(),
            active: Mutex::default(),
            interrupted: Mutex::default(),
            closed: AtomicBool::default(),
            steer_order: Mutex::default(),
            steer_wake: Notify::new(),
            idle: Arc::default(),
            seen: AtomicU64::default(),
            plan_operations: false,
            stopping: AtomicBool::default(),
            peers: None,
            config: Mutex::default(),
            commands: Vec::new(),
            stop_target: Mutex::default(),
            _watch: CancellationToken::new().drop_guard(),
        };
        (editor, peer, session)
    }

    async fn next_rpc(peer: &mut Channel, method: &str) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let TransportFrame::Single(frame) = tokio::time::timeout_at(deadline, peer.rx.next())
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {method}"))
                .unwrap_or_else(|| panic!("channel closed waiting for {method}"))
            else {
                continue;
            };
            let wire = serde_json::to_value(frame).unwrap();
            if wire.get("method").and_then(Value::as_str) == Some(method) {
                return wire;
            }
        }
    }

    #[tokio::test]
    async fn live_subagent_interaction_resolved_cancels_editor_dialog_immediately() {
        use axum::{Json, Router, routing::get};

        let app = Router::new()
            .route("/v2/sessions/S/events", get(|| async { Json(json!({})) }))
            .route("/v2/interactions", get(|| async { Json(json!({})) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let (editor, mut peer, session) = capture_editor_and_session(&url).await;
        let mut out = Output::new(&session, editor, "U1".into(), 0, 0);
        out.3 = Phase::Active;

        let sub_ask = permission_interaction("perm-sub-1", "sub1");
        out.event(pb::StreamEvent {
            seq: 0,
            session: "sub1".into(),
            payload: Some(P::PermissionRequested(pb::PermissionRequested {
                request: sub_ask.id.clone(),
                interaction: Some(sub_ask),
            })),
            ..Default::default()
        })
        .await
        .unwrap();
        assert!(out.8.contains_key("perm-sub-1"));

        // Poll the spawned ask future once so it transmits `session/request_permission`.
        let _ = poll_fn(|cx| {
            let _ = out.8.get_mut("perm-sub-1").unwrap().as_mut().poll(cx);
            Poll::Ready(())
        })
        .await;
        let req = next_rpc(&mut peer, "session/request_permission").await;
        let req_id = req["id"].clone();

        // Delivering the live descendant resolution drops the future and emits $/cancel_request.
        out.event(pb::StreamEvent {
            seq: 0,
            session: "sub1".into(),
            payload: Some(P::InteractionResolved(pb::InteractionResolved {
                request: "perm-sub-1".into(),
            })),
            ..Default::default()
        })
        .await
        .unwrap();
        assert!(!out.8.contains_key("perm-sub-1"));
        assert!(out.7.contains("perm-sub-1"));

        let cancel = next_rpc(&mut peer, "$/cancel_request").await;
        assert_eq!(cancel["params"]["requestId"], req_id);
        server.abort();
    }

    #[tokio::test]
    async fn post_reconnect_reconciliation_cancels_missed_resolution_and_subscribes_descendants() {
        use axum::{
            Json, Router,
            http::Uri,
            routing::{get, post},
        };
        use std::sync::atomic::AtomicUsize;

        let stream_queries = Arc::new(Mutex::new(Vec::<String>::new()));
        let wait_calls = Arc::new(AtomicUsize::new(0));
        let wait_release = Arc::new(Notify::new());
        let finish_turn = Arc::new(AtomicBool::new(false));
        let reconciled = Arc::new(Notify::new());

        let sq = stream_queries.clone();
        let wc = wait_calls.clone();
        let wr = wait_release.clone();
        let ft = finish_turn.clone();
        let rec = reconciled.clone();
        let app = Router::new()
            .route(
                "/v2/sessions/S/events/stream",
                get(move |uri: Uri| {
                    let sq = sq.clone();
                    async move {
                        lock(&sq).push(uri.query().unwrap_or_default().to_owned());
                        // Keep the reconnected stream open until the turn ends.
                        let (_tx, rx) = tokio::sync::mpsc::channel::<
                            std::result::Result<axum::body::Bytes, std::io::Error>,
                        >(1);
                        let body = axum::body::Body::from_stream(
                            tokio_stream::wrappers::ReceiverStream::new(rx),
                        );
                        axum::response::Response::builder()
                            .header("content-type", "text/event-stream")
                            .body(body)
                            .unwrap()
                    }
                }),
            )
            .route("/v2/sessions/S/events", get(|| async { Json(json!({})) }))
            .route(
                "/v2/interactions",
                get(move || {
                    let rec = rec.clone();
                    async move {
                        rec.notify_one();
                        // Empty snapshot: `perm-missed` was resolved during the disconnect.
                        Json(pb::ListInteractionsResponse {
                            interactions: Vec::new(),
                            page: Some(pb::PageInfo {
                                next_cursor: String::new(),
                                has_more: false,
                            }),
                        })
                    }
                }),
            )
            .route(
                "/v2/sessions/S/turns/U1/wait",
                post(move || {
                    let wc = wc.clone();
                    let wr = wr.clone();
                    let ft = ft.clone();
                    async move {
                        let n = wc.fetch_add(1, Relaxed);
                        if n == 0 {
                            wr.notified().await;
                            return Json(
                                json!({"session":"S","id":"U1","state":"TURN_STATE_RUNNING"}),
                            );
                        }
                        if !ft.load(Relaxed) {
                            wr.notified().await;
                        }
                        Json(
                            json!({"session":"S","id":"U1","state":"TURN_STATE_FINISHED","finish":"FINISH_REASON_STOP"}),
                        )
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let (editor, mut peer, session) = capture_editor_and_session(&url).await;
        let cancel = CancellationToken::new();
        let mut out = Output::new(&session, editor, "U1".into(), 0, 0);
        out.3 = Phase::Active;
        out.ask(permission_interaction("perm-missed", "S"));

        // Start with a stream that immediately drops (EOF) to simulate a network drop.
        let reason = {
            let dropped_stream: Live<'static> = futures::stream::empty().boxed();
            let drive_fut = out.drive(dropped_stream, &cancel);
            tokio::pin!(drive_fut);

            // Drive until `session/request_permission` is sent to the editor.
            let req = tokio::select! {
                r = next_rpc(&mut peer, "session/request_permission") => r,
                res = &mut drive_fut => panic!("drive exited early: {res:?}"),
            };
            let req_id = req["id"].clone();

            // Release the first wait_turn poll so Output::drive reconnects and reconciles.
            wait_release.notify_one();

            let cancel_msg = tokio::select! {
                c = next_rpc(&mut peer, "$/cancel_request") => c,
                res = &mut drive_fut => panic!("drive exited before cancel: {res:?}"),
            };
            assert_eq!(cancel_msg["params"]["requestId"], req_id);

            // Finish the turn cleanly and inspect Output state and reconnect query.
            finish_turn.store(true, Relaxed);
            wait_release.notify_one();
            drive_fut.await.unwrap()
        };
        assert_eq!(reason, StopReason::EndTurn);
        assert!(out.7.contains("perm-missed"));
        assert!(out.8.is_empty());
        assert!(
            lock(&stream_queries)
                .iter()
                .any(|q| q.contains("includeDescendants=true")),
            "reconnect stream must pass includeDescendants=true: {:?}",
            *lock(&stream_queries)
        );

        // Late frame for the already-reconciled ID must not reopen the dialog.
        out.ask(permission_interaction("perm-missed", "S"));
        assert!(out.8.is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn multi_page_snapshot_preserves_later_page_prompts_and_skips_pruning_on_error() {
        use axum::{Json, Router, extract::Query, http::StatusCode, routing::get};
        use hya_api::cursor::paginate as cursor_paginate;
        use std::sync::atomic::AtomicUsize;

        let fail_second_page = Arc::new(AtomicBool::new(false));
        let page_calls = Arc::new(AtomicUsize::new(0));
        let mut items: Vec<pb::Interaction> = (0..50)
            .map(|i| permission_interaction(&format!("other-{i:03}"), "other-session"))
            .collect();
        items.push(permission_interaction("perm-page2", "S"));
        let items = Arc::new(Mutex::new(items));
        let shift = Arc::new(AtomicBool::new(false));
        let shift_flag = shift.clone();
        let fail_flag = fail_second_page.clone();
        let calls = page_calls.clone();
        let items_ref = items.clone();
        let app = Router::new()
            .route(
                "/v2/interactions",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let fail_flag = fail_flag.clone();
                    let shift_flag = shift_flag.clone();
                    let calls = calls.clone();
                    let items_ref = items_ref.clone();
                    async move {
                        let cursor = q.get("page.cursor").cloned().unwrap_or_default();
                        let limit = q
                            .get("page.limit")
                            .and_then(|v| v.parse::<u32>().ok())
                            .unwrap_or(0);
                        calls.fetch_add(1, Relaxed);
                        if !cursor.is_empty() && fail_flag.load(Relaxed) {
                            return Err((StatusCode::INTERNAL_SERVER_ERROR, "transient failure"));
                        }
                        if !cursor.is_empty() && shift_flag.swap(false, Relaxed) {
                            lock(&items_ref).remove(0);
                        }
                        let (interactions, page) = cursor_paginate(
                            lock(&items_ref).clone(),
                            &Some(pb::PageRequest { cursor, limit }),
                        )
                        .unwrap();
                        Ok(Json(pb::ListInteractionsResponse {
                            interactions,
                            page: Some(page),
                        }))
                    }
                }),
            )
            .route(
                "/v2/sessions/{id}",
                get(|| async { Json(json!({"id": "other-session"})) }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let (editor, mut peer, session) = capture_editor_and_session(&url).await;
        let sdk = session.sdk();
        let mut out = Output::new(&session, editor, "U1".into(), 0, 0);
        out.3 = Phase::Active;
        out.ask(permission_interaction("perm-page2", "S"));
        let _ = poll_fn(|cx| {
            let _ = out.8.get_mut("perm-page2").unwrap().as_mut().poll(cx);
            Poll::Ready(())
        })
        .await;
        let _ = next_rpc(&mut peer, "session/request_permission").await;

        // Multi-page reconciliation (>50 items) must keep the page-2 prompt open.
        out.reconcile_interactions(&sdk, "S", "U1").await.unwrap();
        assert!(out.8.contains_key("perm-page2"));
        assert!(page_calls.load(Relaxed) >= 2);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.rx.next())
                .await
                .is_err(),
            "prompt on page 2 must not be cancelled"
        );

        // A failed page fetch during polling must leave active prompts untouched.
        fail_second_page.store(true, Relaxed);
        out.reconcile_interactions(&sdk, "S", "U1").await.unwrap();
        assert!(out.8.contains_key("perm-page2"));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.rx.next())
                .await
                .is_err(),
            "failed page fetch must not cancel active prompt"
        );

        // Removing the first row between reads shifts the last row behind the offset.
        fail_second_page.store(false, Relaxed);
        shift.store(true, Relaxed);
        out.reconcile_interactions(&sdk, "S", "U1").await.unwrap();
        assert!(
            out.8.contains_key("perm-page2"),
            "pending prompt moved to page 1"
        );
        server.abort();
    }

    #[tokio::test]
    async fn descendant_compaction_and_cost_notices_do_not_alter_root_state() {
        let (editor, mut peer, session) = capture_editor_and_session("http://127.0.0.1:1").await;
        let mut out = Output::new(&session, editor, "U1".into(), 0, 2);
        out.3 = Phase::Active;

        let progress = |active| {
            P::CompactionProgress(pb::CompactionProgress {
                active,
                ..Default::default()
            })
        };
        let events = [
            // Root compaction starts.
            pb::StreamEvent {
                seq: 0,
                session: "S".into(),
                payload: Some(progress(true)),
                ..Default::default()
            },
            // Descendant compaction, message, and cost notices must not alter root state.
            pb::StreamEvent {
                seq: 0,
                session: "sub1".into(),
                payload: Some(progress(false)),
                ..Default::default()
            },
            pb::StreamEvent {
                seq: 99,
                session: "sub1".into(),
                payload: Some(P::MessageStarted(pb::MessageStarted {
                    message: "sub-msg".into(),
                    role: Role::Assistant as i32,
                    ..Default::default()
                })),
                ..Default::default()
            },
            pb::StreamEvent {
                seq: 0,
                session: "S".into(),
                payload: Some(P::SessionCostChanged(pb::SessionCostChanged {})),
                ..Default::default()
            },
            // Root CompactionApplied completes the compaction, followed by progress(false).
            pb::StreamEvent {
                seq: 5,
                session: "S".into(),
                payload: Some(P::CompactionApplied(pb::CompactionApplied {
                    message: "C".into(),
                    ..Default::default()
                })),
                ..Default::default()
            },
            pb::StreamEvent {
                seq: 0,
                session: "S".into(),
                payload: Some(progress(false)),
                ..Default::default()
            },
        ];
        for ev in events {
            out.event(ev).await.unwrap();
        }
        assert_eq!(out.4.last_seq, 5);
        assert!(out.4.message("sub-msg").is_none());

        // Also verify SessionCostChanged does not prematurely cancel an open compaction
        // after progress(false) when waiting for the next turn event.
        out.event(pb::StreamEvent {
            seq: 0,
            session: "S".into(),
            payload: Some(progress(true)),
            ..Default::default()
        })
        .await
        .unwrap();
        out.event(pb::StreamEvent {
            seq: 0,
            session: "S".into(),
            payload: Some(progress(false)),
            ..Default::default()
        })
        .await
        .unwrap();
        out.event(pb::StreamEvent {
            seq: 0,
            session: "S".into(),
            payload: Some(P::SessionCostChanged(pb::SessionCostChanged {})),
            ..Default::default()
        })
        .await
        .unwrap();
        assert!(
            out.12.is_some() && out.13,
            "SessionCostChanged must not cancel pending compaction"
        );

        let mut statuses = Vec::new();
        while let Ok(Some(message)) =
            tokio::time::timeout(Duration::from_millis(200), peer.rx.next()).await
        {
            let wire = format!("{message:?}");
            for status in ["in_progress", "completed", "cancelled"] {
                if wire.contains("compaction_update") && wire.contains(status) {
                    statuses.push(status);
                }
            }
        }
        assert_eq!(statuses, ["in_progress", "completed", "in_progress"]);
    }

    async fn capture_editor() -> (Editor, Channel) {
        let (client, peer) = Channel::duplex();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _agent = tokio::spawn(async move {
            agent_client_protocol::Agent
                .v1()
                .name("capture-editor")
                .on_receive_request(
                    async move |_: InitializeRequest, rp, cx| {
                        let _ = tx.send(cx.clone());
                        rp.respond(InitializeResponse::new(ProtocolVersion::V1))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(client)
                .await
        });
        rpc_send(&peer, Some(1), "initialize", json!({"protocolVersion":1}));
        (rx.recv().await.unwrap(), peer)
    }

    #[tokio::test]
    async fn watch_run_resyncs_observed_mirror_on_disconnect() {
        use axum::{Json, Router, extract::Query, routing::get};

        #[derive(Clone, Copy, Debug)]
        enum Gap {
            ResyncFrame,
            StreamError,
            Eof,
        }

        let frame_ev = |v: Value| -> pb::StreamFrame {
            pb::StreamFrame {
                frame: Some(pb::stream_frame::Frame::Event(
                    serde_json::from_value(v).unwrap(),
                )),
            }
        };

        for gap in [Gap::ResyncFrame, Gap::StreamError, Gap::Eof] {
            let events_calls = Arc::new(AtomicU64::new(0));
            let seen_since = Arc::new(Mutex::new(Vec::<u64>::new()));
            let events_calls_q = events_calls.clone();
            let seen_since_q = seen_since.clone();

            let reconnected_sse = [
                json!({"event":{"seq":"0","session":"S","partAppended":{"message":"A","part":"P_text","textDelta":"world"}}}),
                json!({"event":{"seq":"0","session":"S","partAppended":{"message":"A","part":"P_utf8","textDelta":"x"}}}),
                json!({"event":{"seq":"0","session":"S","partAppended":{"message":"A","part":"P_tool","textDelta":"ho hi\"}"}}}),
                json!({"event":{"seq":"3","session":"S","partReplaced":{"message":"A","part":"P_text","text":"hello world"}}}),
                json!({"event":{"seq":"4","session":"S","partReplaced":{"message":"A","part":"P_utf8","text":"hi 😀!"}}}),
                json!({"event":{"seq":"5","session":"S","sessionUpdated":{"title":"done"}}}),
            ]
            .into_iter()
            .map(|f| format!("data: {f}\n\n"))
            .collect::<String>();

            let app = Router::new()
                .route(
                    "/v2/sessions/S",
                    get(|| async { Json(json!({"id":"S","lastSeq":"5"})) }),
                )
                .route(
                    "/v2/sessions/S/events",
                    get(move |Query(q): Query<HashMap<String, String>>| {
                        let calls = events_calls_q.clone();
                        let seen = seen_since_q.clone();
                        async move {
                            let since = q
                                .get("sinceSeq")
                                .and_then(|s| s.parse::<u64>().ok())
                                .unwrap_or(0);
                            lock(&seen).push(since);
                            let n = calls.fetch_add(1, Relaxed);
                            if n == 0 {
                                Json(json!({"nextSeq":"0","events":[]}))
                            } else if since < 2 {
                                Json(json!({
                                    "nextSeq":"2",
                                    "events":[
                                        {"seq":"2","session":"S","sessionUpdated":{"title":"replayed"}}
                                    ]
                                }))
                            } else {
                                Json(json!({"nextSeq":since.to_string(),"events":[]}))
                            }
                        }
                    }),
                )
                .route(
                    "/v2/sessions/S/events/stream",
                    get(move || {
                        let body = reconnected_sse.clone();
                        async move { body }
                    }),
                );

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let agent = steering_agent(format!("http://{}", listener.local_addr().unwrap()));
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let session = steering_session(&agent, "S", None);
            let (editor, mut peer) = capture_editor().await;

            let mut initial: Vec<std::result::Result<pb::StreamFrame, SdkError>> = vec![
                Ok(frame_ev(
                    json!({"seq":"1","session":"S","messageStarted":{"message":"A","role":"ROLE_ASSISTANT"}}),
                )),
                Ok(frame_ev(
                    json!({"seq":"0","session":"S","partStarted":{"message":"A","part":"P_text","kind":"text"}}),
                )),
                Ok(frame_ev(
                    json!({"seq":"0","session":"S","partAppended":{"message":"A","part":"P_text","textDelta":"hel"}}),
                )),
                Ok(frame_ev(
                    json!({"seq":"0","session":"S","partStarted":{"message":"A","part":"P_utf8","kind":"text"}}),
                )),
                Ok(frame_ev(
                    json!({"seq":"0","session":"S","partAppended":{"message":"A","part":"P_utf8","textDelta":"hi "}}),
                )),
                Ok(frame_ev(
                    json!({"seq":"0","session":"S","partStarted":{"message":"A","part":"P_tool","kind":"tool_call","callId":"C1","tool":"bash"}}),
                )),
                Ok(frame_ev(
                    json!({"seq":"0","session":"S","partAppended":{"message":"A","part":"P_tool","textDelta":"{\"cmd\":\"ec"}}),
                )),
            ];
            match gap {
                Gap::ResyncFrame => initial.push(Ok(pb::StreamFrame {
                    frame: Some(pb::stream_frame::Frame::Resync(pb::ResyncFrame {
                        last_seq: 99,
                    })),
                })),
                Gap::StreamError => initial.push(Err(SdkError::Stream("dropped".into()))),
                Gap::Eof => {}
            }

            let stop = CancellationToken::new();
            let watch = tokio::spawn(watch_run(
                Arc::downgrade(&session),
                futures::stream::iter(initial).boxed(),
                editor,
                0,
                stop.clone(),
            ));

            let mut text_chunks = Vec::new();
            let mut utf8_chunks = Vec::new();
            let mut titles = Vec::new();
            tokio::select! {
                () = tokio::time::sleep(Duration::from_secs(5)) => panic!("timed out for {gap:?}"),
                () = async {
                    while let Some(TransportFrame::Single(frame)) = peer.rx.next().await {
                        let wire = serde_json::to_value(frame).unwrap();
                        let update = &wire["params"]["update"];
                        match update["sessionUpdate"].as_str() {
                            Some("agent_message_chunk") => {
                                let mid = update["messageId"].as_str().unwrap_or_default();
                                let text = update["content"]["text"].as_str().unwrap_or_default().to_owned();
                                if mid == "A:P_text" {
                                    text_chunks.push(text);
                                } else if mid == "A:P_utf8" {
                                    utf8_chunks.push(text);
                                }
                            }
                            Some("session_info_update") => {
                                if let Some(title) = update["title"].as_str() {
                                    titles.push(title.to_owned());
                                    if title == "done" {
                                        break;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                } => {}
            }

            stop.cancel();
            let _ = watch.await;
            server.abort();

            assert_eq!(text_chunks, ["hel", "lo world"], "gap={gap:?}");
            assert_eq!(utf8_chunks, ["hi ", "😀!"], "gap={gap:?}");
            assert_eq!(titles, ["replayed", "done"], "gap={gap:?}");
            assert!(
                lock(&seen_since).contains(&1),
                "durable catch-up replay should resume from seq 1 for {gap:?}, got {:?}",
                *lock(&seen_since),
            );
            let tool_input = {
                let (mirror, _) = &*lock(&session.observed);
                let msg = mirror.message("A").unwrap();
                msg.parts
                    .iter()
                    .find(|p| p.id == "P_tool")
                    .and_then(|p| match &p.kind {
                        Some(pb::part_info::Kind::ToolCall(t)) => Some(t.input_json.clone()),
                        _ => None,
                    })
                    .unwrap()
            };
            assert!(
                tool_input.is_empty(),
                "pending tool input_json should be cleared on resync and ignore post-gap deltas for {gap:?}, got {tool_input:?}",
            );
        }
    }

    #[tokio::test]
    async fn output_resync_also_resyncs_observed_mirror() {
        let (editor, mut peer) = capture_editor().await;
        let agent = steering_agent("http://127.0.0.1:1".into());
        let session = steering_session(&agent, "S", None);
        let mut out = Output::new(&session, editor, String::new(), 0, 0);

        for ev in [
            json!({"seq":"1","session":"S","messageStarted":{"message":"A","role":"ROLE_ASSISTANT"}}),
            json!({"seq":"0","session":"S","partStarted":{"message":"A","part":"P_text","kind":"text"}}),
            json!({"seq":"0","session":"S","partAppended":{"message":"A","part":"P_text","textDelta":"hel"}}),
            json!({"seq":"0","session":"S","partStarted":{"message":"A","part":"P_tool","kind":"tool_call","callId":"C1","tool":"bash"}}),
            json!({"seq":"0","session":"S","partAppended":{"message":"A","part":"P_tool","textDelta":"{\"cmd\":\"ec"}}),
        ] {
            out.event(serde_json::from_value(ev).unwrap())
                .await
                .unwrap();
        }

        out.resync();

        // Post-gap deltas must be dropped, while durable replacement emits only the missing suffix.
        for ev in [
            json!({"seq":"0","session":"S","partAppended":{"message":"A","part":"P_text","textDelta":"world"}}),
            json!({"seq":"0","session":"S","partAppended":{"message":"A","part":"P_tool","textDelta":"ho\"}"}}),
            json!({"seq":"2","session":"S","partReplaced":{"message":"A","part":"P_text","text":"hello world"}}),
        ] {
            out.event(serde_json::from_value(ev).unwrap())
                .await
                .unwrap();
        }

        let mut text_chunks = Vec::new();
        while let Ok(Some(TransportFrame::Single(frame))) =
            tokio::time::timeout(Duration::from_millis(200), peer.rx.next()).await
        {
            let wire = serde_json::to_value(frame).unwrap();
            let update = &wire["params"]["update"];
            if update["sessionUpdate"] == "agent_message_chunk" && update["messageId"] == "A:P_text"
            {
                text_chunks.push(update["content"]["text"].as_str().unwrap().to_owned());
            }
        }
        assert_eq!(text_chunks, ["hel", "lo world"]);

        let (mirror, _) = &*lock(&session.observed);
        assert_eq!(mirror.last_seq, 2);
        let tool_input = mirror
            .message("A")
            .unwrap()
            .parts
            .iter()
            .find(|p| p.id == "P_tool")
            .and_then(|p| match &p.kind {
                Some(pb::part_info::Kind::ToolCall(t)) => Some(t.input_json.as_str()),
                _ => None,
            })
            .unwrap();
        assert!(tool_input.is_empty());
    }

    #[tokio::test]
    async fn waiting_replays_tool_completion_before_later_live_events() {
        use axum::{
            Json, Router,
            routing::{get, post},
        };

        // The tool finished between load and subscribe. Only the later title
        // change reaches the live stream, and also marks the end of the test.
        let title = json!({"seq":"5","session":"S","sessionUpdated":{"title":"later"}});
        let stream = format!("data: {}\n\n", json!({"event":title}));
        let completion = json!({"seq":"4","session":"S","toolStateChanged":{
            "message":"A","part":"P","state":"TOOL_EXECUTION_STATE_OK",
            "outputJson":r#"{"output":"private"}"#
        }});
        let app = Router::new()
            .route(
                "/v2/sessions/S/events/stream",
                get(|| async move { stream }),
            )
            .route(
                "/v2/sessions/S/turns",
                post(|| async {
                    (
                        axum::http::StatusCode::CONFLICT,
                        Json(json!({"error":{"code":"session_busy","message":"busy"}})),
                    )
                }),
            )
            .route("/v2/interactions", get(|| async { Json(json!({})) }))
            .route(
                "/v2/sessions/S/events",
                get(|| async move { Json(json!({"nextSeq":"4","events":[completion]})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let agent = steering_agent(format!("http://{}", listener.local_addr().unwrap()));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let session = steering_session(&agent, "S", None);
        let (editor, mut peer) = capture_editor().await;
        for event in [
            json!({"seq":"1","messageStarted":{"message":"A","role":"ROLE_ASSISTANT"}}),
            json!({"seq":"2","partStarted":{"message":"A","part":"P","kind":"tool_call","callId":"C","tool":"bash"}}),
            json!({"seq":"3","toolStateChanged":{"message":"A","part":"P","state":"TOOL_EXECUTION_STATE_RUNNING"}}),
        ] {
            session
                .observe(&editor, serde_json::from_value(event).unwrap())
                .unwrap();
        }
        let cancel = CancellationToken::new();
        let prompt = ActivePrompt::new(cancel.clone(), true);
        let kind = pb::create_turn_request::Kind::Prompt(Default::default());
        let mut completed = 0;
        tokio::select! {
            result = run_turn(&session, editor, kind, 4, &cancel, &prompt) => panic!("{result:?}"),
            () = tokio::time::sleep(Duration::from_secs(5)) => panic!("missing title update"),
            () = async {
                while let Some(TransportFrame::Single(frame)) = peer.rx.next().await {
                    let wire = serde_json::to_value(frame).unwrap();
                    let update = &wire["params"]["update"];
                    if update["title"] == "later" { break; }
                    if update["status"] == "completed" {
                        assert_eq!(update["sessionUpdate"], "tool_call_update");
                        assert_eq!(update["toolCallId"], "C");
                        assert!(!update.to_string().contains("private"));
                        completed += 1;
                    }
                }
            } => {}
        }
        assert_eq!(completed, 1);
    }

    #[tokio::test]
    async fn steered_user_message_stays_inside_the_prompt_segment() {
        let (editor, peer) = capture_editor().await;
        let backend = Arc::new(Backend {
            spec: None,
            url: Mutex::new("http://127.0.0.1:1".into()),
            no_follow: AtomicBool::new(true),
        });
        let sdk = Arc::new(Sdk::for_local_daemon("http://127.0.0.1:1", "").unwrap());
        let session = Session {
            backend,
            sdk: Mutex::new(("http://127.0.0.1:1".into(), sdk)),
            id: "S".into(),
            workdir: "/w".into(),
            observed: Mutex::new((
                SessionMirror::default(),
                Updates("/w".into(), HashMap::new(), HashMap::new()),
            )),
            replayed_users: HashSet::new(),
            active: Mutex::default(),
            interrupted: Mutex::default(),
            closed: AtomicBool::default(),
            steer_order: Mutex::default(),
            steer_wake: Notify::new(),
            idle: Arc::default(),
            seen: AtomicU64::default(),
            plan_operations: false,
            stopping: AtomicBool::default(),
            peers: None,
            config: Mutex::default(),
            commands: Vec::new(),
            stop_target: Mutex::default(),
            _watch: CancellationToken::new().drop_guard(),
        };
        let mut out = Output::new(&session, editor, "U1".into(), 0, 0);
        out.16 = false;
        let ev = |seq, payload| pb::StreamEvent {
            seq,
            session: "S".into(),
            payload: Some(payload),
            ..Default::default()
        };
        let started = |id: &str, role: Role| {
            P::MessageStarted(pb::MessageStarted {
                message: id.into(),
                role: role as i32,
                ..Default::default()
            })
        };
        out.event(ev(1, started("U1", Role::User))).await.unwrap();
        out.event(ev(2, started("A1", Role::Assistant)))
            .await
            .unwrap();
        assert!(out.3 == Phase::Active && out.15.contains("A1"));
        out.event(ev(
            3,
            P::ExtensionEvent(pb::ExtensionEvent {
                session_id: "S".into(),
                bundle: "hya.steer".into(),
                kind: "applied".into(),
                payload: Some(
                    serde_json::from_value(json!({
                        "turnId":"U1", "messageId":"U2", "assistantId":"A2",
                        "clientMessageId":"C2", "digest":"d",
                    }))
                    .unwrap(),
                ),
            }),
        ))
        .await
        .unwrap();
        out.event(ev(4, started("U2", Role::User))).await.unwrap();
        assert!(
            out.3 == Phase::Active,
            "a steered user message must not end the prompt"
        );
        assert!(out.17.contains("U2"));
        out.event(ev(5, started("A2", Role::Assistant)))
            .await
            .unwrap();
        assert!(out.15.contains("A1") && out.15.contains("A2"));
        assert_eq!(out.11.as_deref(), Some("A2"));
        out.event(ev(6, started("U3", Role::User))).await.unwrap();
        assert!(
            out.3 == Phase::Other,
            "an unrelated user message still ends the segment"
        );
        drop(peer);
    }

    #[test]
    fn only_a_daemon_that_went_away_loses_the_turn() {
        let internal = || Err(Error::internal_error());
        assert!(lost_turn(&internal(), true, false));
        assert!(lost_turn(&internal(), false, true));
        assert!(!lost_turn(&internal(), false, false));
        assert!(lost_turn(&Ok(StopReason::Cancelled), true, false));
        assert!(!lost_turn(&Ok(StopReason::Cancelled), false, false));
        assert!(!lost_turn(&Ok(StopReason::EndTurn), true, false));
        let failed = Err(failed_turn("provider_error".into(), String::new()));
        assert!(!lost_turn(&failed, true, true));
    }

    #[tokio::test]
    async fn catchup_keeps_only_the_latest_replayed_user_for_busy_turn_lookup() {
        let agent = steering_agent("http://127.0.0.1:1".into());
        let mut session = steering_session(&agent, "S", None);
        Arc::get_mut(&mut session).unwrap().replayed_users =
            HashSet::from(["U1".into(), "U2".into()]);
        lock(&session.observed).0 = SessionMirror::from_messages(
            vec![pb::MessageInfo {
                id: "U2".into(),
                role: Role::User as i32,
                ..Default::default()
            }],
            1,
        );
        let (editor, _peer) = capture_editor().await;
        for (seq, message) in [(2, "U1"), (3, "U2")] {
            session
                .observe(
                    &editor,
                    serde_json::from_value(json!({
                        "seq": seq.to_string(), "session": "S",
                        "messageStarted": {"message": message, "role": "ROLE_USER"}
                    }))
                    .unwrap(),
                )
                .unwrap();
        }
        let observed = lock(&session.observed);
        assert!(observed.0.message("U1").is_none());
        assert!(observed.0.message("U2").is_some());
        assert_eq!(session.wm(), 3);
    }

    #[tokio::test]
    async fn load_session_deduplicates_seeded_user_prompts_during_catchup_and_streams_later_turns()
    {
        use axum::{Json, Router, extract::Query, routing::get};

        let dir = tempfile::tempdir().unwrap();
        let canon = tokio::fs::canonicalize(dir.path()).await.unwrap();
        let workdir = canon.to_str().unwrap().to_owned();
        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));

        let info = json!({
            "id": "S",
            "workdir": workdir,
            "lastSeq": "1",
        });
        let replay_msgs = json!({
            "messages": [
                {
                    "id": "U1",
                    "session": "S",
                    "role": "ROLE_USER",
                    "parts": [{"id": "p1", "text": {"text": "first"}}]
                },
                {
                    "id": "U2",
                    "session": "S",
                    "role": "ROLE_USER",
                    "parts": [{"id": "p2", "text": {"text": "second"}}]
                }
            ]
        });
        let catchup = json!([
            {"seq":"2","session":"S","messageStarted":{"message":"U1","role":"ROLE_USER"}},
            {"seq":"3","session":"S","partStarted":{"message":"U1","part":"p1","kind":"text"}},
            {"seq":"4","session":"S","partAppended":{"message":"U1","part":"p1","textDelta":"first"}},
            {"seq":"5","session":"S","messageStarted":{"message":"U2","role":"ROLE_USER"}},
            {"seq":"6","session":"S","partStarted":{"message":"U2","part":"p2","kind":"text"}},
            {"seq":"7","session":"S","partAppended":{"message":"U2","part":"p2","textDelta":"second"}}
        ]);
        let live_frames = [
            json!({"seq":"8","session":"S","messageStarted":{"message":"U3","role":"ROLE_USER"}}),
            json!({"seq":"9","session":"S","partStarted":{"message":"U3","part":"p3","kind":"text"}}),
            json!({"seq":"10","session":"S","partAppended":{"message":"U3","part":"p3","textDelta":"later"}}),
            json!({"seq":"11","session":"S","sessionUpdated":{"title":"done"}}),
        ]
        .into_iter()
        .map(|ev| format!("data: {}\n\n", json!({"event": ev})))
        .collect::<String>();

        let info_get = info.clone();
        let info_patch = info.clone();
        let order_cmds = order.clone();
        let order_stream = order.clone();
        let app = Router::new()
            .route(
                "/v2/sessions/S",
                get(move || {
                    let info = info_get.clone();
                    async move { Json(info) }
                })
                .patch(move || {
                    let info = info_patch.clone();
                    async move { Json(info) }
                }),
            )
            .route(
                "/v2/permission-modes",
                get(|| async { Json(json!({"modes": []})) }),
            )
            .route("/v2/models", get(|| async { Json(json!({"models": []})) }))
            .route(
                "/v2/commands",
                get(move || {
                    let order = order_cmds.clone();
                    async move {
                        lock(&order).push("commands");
                        Json(json!({"commands": []}))
                    }
                }),
            )
            .route(
                "/v2/sessions/S/messages",
                get(move || {
                    let msgs = replay_msgs.clone();
                    async move { Json(msgs) }
                }),
            )
            .route(
                "/v2/sessions/S/todo",
                get(|| async { Json(json!({"items": []})) }),
            )
            .route(
                "/v2/sessions/S/events",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let catchup = catchup.clone();
                    async move {
                        let since: u64 = q.get("since").and_then(|s| s.parse().ok()).unwrap_or(0);
                        if since < 7 {
                            Json(json!({"nextSeq": "7", "events": catchup}))
                        } else {
                            Json(json!({"nextSeq": "7", "events": []}))
                        }
                    }
                }),
            )
            .route(
                "/v2/sessions/S/events/stream",
                get(move || {
                    let order = order_stream.clone();
                    let body = live_frames.clone();
                    async move {
                        lock(&order).push("stream");
                        body
                    }
                }),
            )
            .route(
                "/hya.v2.Mcp/OpenMcpSession",
                axum::routing::post(|| async {
                    (
                        [("content-type", "application/grpc"), ("grpc-status", "0")],
                        vec![0u8; 5],
                    )
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let agent = steering_agent(format!("http://{}", listener.local_addr().unwrap()));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (mut editor, _task) = start_rpc(agent).await;

        rpc_send(&editor, Some(1), "initialize", json!({"protocolVersion":1}));
        let _ = rpc_recv(&mut editor, 1).await;

        rpc_send(
            &editor,
            Some(2),
            "session/load",
            json!({
                "sessionId": "S",
                "cwd": workdir,
                "mcpServers": []
            }),
        );

        let mut user_chunks = Vec::new();
        let mut loaded = false;
        let mut done = false;
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(TransportFrame::Single(frame)) = editor.rx.next().await {
                let wire = serde_json::to_value(frame).unwrap();
                if wire.get("id") == Some(&json!(2)) {
                    assert!(wire.get("result").is_some(), "{wire}");
                    loaded = true;
                    continue;
                }
                if wire.get("method") != Some(&json!("session/update")) {
                    continue;
                }
                let update = &wire["params"]["update"];
                if update["sessionUpdate"] == "user_message_chunk" {
                    user_chunks.push((
                        update["messageId"].as_str().unwrap().to_owned(),
                        update["content"]["text"].as_str().unwrap().to_owned(),
                    ));
                } else if update["sessionUpdate"] == "session_info_update"
                    && update["title"] == "done"
                {
                    done = true;
                    break;
                }
            }
        })
        .await
        .unwrap();

        assert!(loaded);
        assert!(done);
        assert_eq!(
            user_chunks,
            vec![
                ("U1".to_owned(), "first".to_owned()),
                ("U2".to_owned(), "second".to_owned()),
                ("U3".to_owned(), "later".to_owned()),
            ]
        );
        let calls = lock(&order).clone();
        let cmd_pos = calls.iter().position(|&c| c == "commands").unwrap();
        let stream_pos = calls.iter().position(|&c| c == "stream").unwrap();
        assert!(
            cmd_pos < stream_pos,
            "list_session_commands should run before stream_session: {calls:?}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_reattached_turn_completes_its_compaction() {
        let (client, mut peer) = Channel::duplex();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _agent = tokio::spawn(async move {
            agent_client_protocol::Agent
                .v1()
                .name("capture-editor")
                .on_receive_request(
                    async move |_: InitializeRequest, rp, cx| {
                        let _ = tx.send(cx.clone());
                        rp.respond(InitializeResponse::new(ProtocolVersion::V1))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(client)
                .await
        });
        rpc_send(&peer, Some(1), "initialize", json!({"protocolVersion":1}));
        let editor: Editor = rx.recv().await.unwrap();
        let backend = Arc::new(Backend {
            spec: None,
            url: Mutex::new("http://127.0.0.1:1".into()),
            no_follow: AtomicBool::new(true),
        });
        let sdk = Arc::new(Sdk::for_local_daemon("http://127.0.0.1:1", "").unwrap());
        let session = Session {
            backend,
            sdk: Mutex::new(("http://127.0.0.1:1".into(), sdk)),
            id: "S".into(),
            workdir: "/w".into(),
            observed: Mutex::new((
                SessionMirror::default(),
                Updates("/w".into(), HashMap::new(), HashMap::new()),
            )),
            replayed_users: HashSet::new(),
            active: Mutex::default(),
            interrupted: Mutex::default(),
            closed: AtomicBool::default(),
            steer_order: Mutex::default(),
            steer_wake: Notify::new(),
            idle: Arc::default(),
            seen: AtomicU64::default(),
            plan_operations: false,
            stopping: AtomicBool::default(),
            peers: None,
            config: Mutex::default(),
            commands: Vec::new(),
            stop_target: Mutex::default(),
            _watch: CancellationToken::new().drop_guard(),
        };
        let mut out = Output::new(&session, editor, "U1".into(), 0, 2);
        (out.3, out.18) = (Phase::Active, true);
        let progress = |active| {
            P::CompactionProgress(pb::CompactionProgress {
                active,
                ..Default::default()
            })
        };
        let applied = P::CompactionApplied(pb::CompactionApplied {
            message: "C".into(),
            ..Default::default()
        });
        let next = P::MessageStarted(pb::MessageStarted {
            message: "A2".into(),
            role: Role::Assistant as i32,
            ..Default::default()
        });
        for (seq, payload) in [
            (0, progress(true)),
            (5, applied),
            (0, progress(false)),
            (6, next),
        ] {
            let ev = pb::StreamEvent {
                seq,
                session: "S".into(),
                payload: Some(payload),
                ..Default::default()
            };
            out.event(ev).await.unwrap();
        }
        let mut statuses = Vec::new();
        while let Ok(Some(message)) =
            tokio::time::timeout(Duration::from_millis(200), peer.rx.next()).await
        {
            let wire = format!("{message:?}");
            for status in ["in_progress", "completed", "cancelled"] {
                if wire.contains("compaction_update") && wire.contains(status) {
                    statuses.push(status);
                }
            }
        }
        assert_eq!(statuses, ["in_progress", "completed"]);
    }

    async fn spawn_stub_mcp_server() -> (String, Arc<std::sync::atomic::AtomicUsize>, DropGuard) {
        use tonic::codec::ProstCodec;
        use tonic::server::Grpc;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let opens = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stop = CancellationToken::new();
        let shutdown = stop.clone();
        let count = opens.clone();
        let router = axum::Router::new().route(
            "/hya.v2.Mcp/OpenMcpSession",
            axum::routing::post(move |req: axum::extract::Request| {
                let count = count.clone();
                async move {
                    let svc =
                        tower::service_fn(move |req: tonic::Request<pb::OpenMcpSessionRequest>| {
                            let count = count.clone();
                            async move {
                                count.fetch_add(1, Relaxed);
                                let session = req.into_inner().session;
                                let stream = futures::stream::once(async move {
                                    Ok::<_, tonic::Status>(pb::OpenMcpSessionResponse { session })
                                })
                                .chain(futures::stream::pending())
                                .boxed();
                                Ok::<_, tonic::Status>(tonic::Response::new(stream))
                            }
                        });
                    let resp = Grpc::new(ProstCodec::default())
                        .server_streaming(svc, req)
                        .await;
                    resp.map(axum::body::Body::new)
                }
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await;
        });
        (url, opens, stop.drop_guard())
    }

    fn session_with_peers(
        backend_url: &str,
        lease_url: &str,
        old_stop: CancellationToken,
        old_disc: CancellationToken,
    ) -> Session {
        let backend = Arc::new(Backend {
            spec: None,
            url: Mutex::new(backend_url.to_owned()),
            no_follow: AtomicBool::new(true),
        });
        let sdk = Arc::new(Sdk::for_local_daemon(lease_url, "").unwrap());
        Session {
            backend,
            sdk: Mutex::new((lease_url.to_owned(), sdk)),
            id: "S".into(),
            workdir: PathBuf::from("/w"),
            observed: Mutex::new((
                SessionMirror::default(),
                Updates(PathBuf::from("/w"), HashMap::new(), HashMap::new()),
            )),
            replayed_users: HashSet::new(),
            active: Mutex::default(),
            interrupted: Mutex::default(),
            closed: AtomicBool::default(),
            steer_order: Mutex::default(),
            steer_wake: Notify::new(),
            idle: Arc::default(),
            seen: AtomicU64::default(),
            plan_operations: false,
            stopping: AtomicBool::default(),
            peers: Some(Peers {
                cwd: PathBuf::from("/w"),
                model: String::new(),
                servers: Vec::new(),
                temp: false,
                lease: Mutex::new((lease_url.to_owned(), old_stop.drop_guard(), old_disc)),
            }),
            config: Mutex::default(),
            commands: Vec::new(),
            stop_target: Mutex::default(),
            _watch: CancellationToken::new().drop_guard(),
        }
    }

    #[tokio::test]
    async fn rebind_reattaches_peers_when_url_changes_even_if_old_lease_not_closed() {
        let (new_url, opens, _server) = spawn_stub_mcp_server().await;
        let old_stop = CancellationToken::new();
        let old_disc = CancellationToken::new();
        let session =
            session_with_peers(&new_url, "http://127.0.0.1:1", old_stop.clone(), old_disc);

        session.rebind(true, true).await.unwrap();

        assert_eq!(opens.load(Relaxed), 1);
        assert!(
            old_stop.is_cancelled(),
            "old lease guard must be dropped when reattaching to a new daemon"
        );
        assert_eq!(lock(&session.sdk).0, new_url);
        let lease = lock(&session.peers.as_ref().unwrap().lease);
        assert_eq!(lease.0, new_url);
        assert!(!lease.2.is_cancelled());
    }

    #[tokio::test]
    async fn rebind_reattaches_peers_when_url_changes_and_old_lease_closed() {
        let (new_url, opens, _server) = spawn_stub_mcp_server().await;
        let old_stop = CancellationToken::new();
        let old_disc = CancellationToken::new();
        old_disc.cancel();
        let session =
            session_with_peers(&new_url, "http://127.0.0.1:1", old_stop.clone(), old_disc);

        session.rebind(true, true).await.unwrap();

        assert_eq!(opens.load(Relaxed), 1);
        assert!(old_stop.is_cancelled());
        assert_eq!(lock(&session.sdk).0, new_url);
        let lease = lock(&session.peers.as_ref().unwrap().lease);
        assert_eq!(lease.0, new_url);
        assert!(!lease.2.is_cancelled());
    }

    #[tokio::test]
    async fn rebind_skips_reattachment_when_url_unchanged_and_lease_open() {
        let (url, opens, _server) = spawn_stub_mcp_server().await;
        let old_stop = CancellationToken::new();
        let old_disc = CancellationToken::new();
        let session = session_with_peers(&url, &url, old_stop.clone(), old_disc);

        session.rebind(true, true).await.unwrap();

        assert_eq!(opens.load(Relaxed), 0);
        assert!(!old_stop.is_cancelled());
    }

    #[tokio::test]
    async fn rebind_returns_mcp_closed_error_when_url_unchanged_and_lease_closed() {
        let (url, opens, _server) = spawn_stub_mcp_server().await;
        let old_stop = CancellationToken::new();
        let old_disc = CancellationToken::new();
        old_disc.cancel();
        let session = session_with_peers(&url, &url, old_stop.clone(), old_disc);

        let err = session.rebind(true, true).await.unwrap_err();

        assert_eq!(err.code, agent_client_protocol::ErrorCode::from(-32011));
        assert_eq!(opens.load(Relaxed), 0);
        assert!(!old_stop.is_cancelled());
    }
}

#[cfg(test)]
mod question_tests;
