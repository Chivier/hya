//! Consolidated server runtime: infra, host guard, ephemeral reaper, run registry, busy index, state.

use super::session_cache::{SessionCache, SessionParents};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use arc_swap::ArcSwap;
use axum::extract::ConnectInfo;
use axum::http::{Extensions, HeaderMap, HeaderValue, Uri, header};
use hya_api::error::Code;
use hya_app::app::runs::{BusyUpdate, RunRegistry};
use hya_domain::domain::{Event, FinishCause, ProjectId, Projection, SessionId};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::sync::{RwLock, Semaphore, broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::app::bundle_control::{BundleControl, RegistryControl};
use crate::app::config::user_settings::SettingsContext;
use crate::app::control::UpdateControl;
use crate::app::tasks::{TaskGroup, spawn_cancellable};
use crate::app::{HostControls, PersistentAgentModelControl, ProviderManager};
use crate::core_kernel::CoreError;
use crate::engine::{
    AgentSpec, DRAIN_DEADLINE, SessionActivity, SessionActivityObserver, SessionEngine,
    TurnDrainReport,
};
use crate::server::relay_host::RelayHost;
use crate::server::{
    ApiError, EmptyMcpControl, McpControl, PermissionsControl, lock, str_enum, with_lock,
};
use crate::tool::{AskRequest, QuestionRequest};
use hya_app::app::{
    projects::Projects,
    service_storage::{ServiceStorage, SessionQueries},
};
use hya_session::store::{
    SessionPlacementChange, SessionPlacementObserver, StoreError,
    application::with_interactive_reads,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Local,
    Relay,
}
impl Origin {
    #[must_use]
    pub(crate) fn of(ext: &Extensions) -> Self {
        ext.get::<Self>().copied().unwrap_or(Self::Local)
    }
}

str_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum ShutdownReason {
        Stop => "stop",
        Restart => "restart",
        Signal => "signal",
        Upgrade => "upgrade",
        Handoff => "handoff",
    }
}

/// Live-reload hook implemented by `daemon::reload::ServerReloader`.
pub trait ServerReloadControl: Send + Sync {
    /// Execute a Tier 1 in-process reload (or spawn Tier 2 binary upgrade when `binary == true`).
    fn reload_server(
        &self,
        directory: Option<String>,
        binary: bool,
    ) -> Pin<
        Box<dyn Future<Output = Result<hya_api::v2::ReloadServerResponse, ApiError>> + Send + '_>,
    >;

    /// Pause background filesystem-watch reloads until `ttl` elapses or
    /// [`Self::thaw_updates`] is called. Returns the effective clamped TTL in seconds.
    fn freeze_updates(&self, ttl: Duration) -> u64 {
        let _ = ttl;
        0
    }

    /// Resume background filesystem-watch reloads paused by [`Self::freeze_updates`].
    fn thaw_updates(&self) {}

    /// Whether background filesystem-watch reloads are currently frozen.
    fn is_update_frozen(&self) -> bool {
        false
    }
}

fn hash_asset_files(
    base: &std::path::Path,
    rel_paths: &[&str],
    extra_dirs: &[&str],
) -> Option<String> {
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for &rel in rel_paths {
        let p = base.join(rel);
        if p.is_file() {
            files.push((rel.to_owned(), p));
        }
    }
    for &dir_rel in extra_dirs {
        let dir = base.join(dir_rel);
        if let Ok(entries) = std::fs::read_dir(&dir) {
            let mut names: Vec<_> = entries
                .flatten()
                .filter(|e| e.path().is_file())
                .map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    (format!("{dir_rel}/{name}"), e.path())
                })
                .collect();
            names.sort_by(|a, b| a.0.cmp(&b.0));
            files.extend(names);
        }
    }
    if files.is_empty() {
        return None;
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files.dedup_by(|a, b| a.0 == b.0);
    let mut hasher = Sha256::new();
    let mut hashed_any = false;
    for (label, path) in files {
        if let Ok(bytes) = std::fs::read(&path) {
            hasher.update(label.as_bytes());
            hasher.update(b"\0");
            hasher.update(&bytes);
            hasher.update(b"\0");
            hashed_any = true;
        }
    }
    if !hashed_any {
        return None;
    }
    let hex_full = hex::encode(hasher.finalize());
    Some(format!(
        "{}-{}",
        crate::version::BACKEND_VERSION,
        &hex_full[..12]
    ))
}

fn resolve_frontend_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(release_root) = crate::install_layout::self_release_root() {
        roots.push(release_root);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Ok(canon) = exe.canonicalize()
            && let Some(prefix) = canon.parent().and_then(std::path::Path::parent)
        {
            if !roots.iter().any(|r| r == prefix) {
                roots.push(prefix.to_path_buf());
            }
            if let Some(repo) = prefix.parent()
                && !roots.iter().any(|r| r == repo)
            {
                roots.push(repo.to_path_buf());
            }
        }
        if let Some(prefix) = exe.parent().and_then(std::path::Path::parent)
            && !roots.iter().any(|r| r == prefix)
        {
            roots.push(prefix.to_path_buf());
        }
    }
    roots
}

/// Compute a deterministic content-digest build identifier for the installed TUI
/// bundle rooted at `root`, preferring `release-manifest.json` when present.
#[must_use]
pub(crate) fn compute_tui_build_id_from_root(root: &std::path::Path) -> Option<String> {
    if let Ok(Some(manifest)) = crate::install_layout::read_release_manifest(root)
        && !manifest.frontend.tui_build_id.is_empty()
    {
        return Some(manifest.frontend.tui_build_id);
    }
    for sub in ["lib/hya/tui", "packages/hya-tui"] {
        let dir = root.join(sub);
        if dir.is_dir()
            && let Some(id) = hash_asset_files(
                &dir,
                &[
                    "dist/app.js",
                    "dist/run.js",
                    "dist/grpc_client.js",
                    "src/main.ts",
                    "src/reload.ts",
                    "src/extensions/confine.ts",
                    "package.json",
                    "frontend-version.ts",
                ],
                &[],
            )
        {
            return Some(id);
        }
    }
    None
}

/// Compute a deterministic content-digest build identifier for the installed
/// `hya-tui-web` assets rooted at `root`, preferring `release-manifest.json` when present.
#[must_use]
pub(crate) fn compute_tui_web_build_id_from_root(root: &std::path::Path) -> Option<String> {
    if let Ok(Some(manifest)) = crate::install_layout::read_release_manifest(root)
        && !manifest.frontend.tui_web_build_id.is_empty()
    {
        return Some(manifest.frontend.tui_web_build_id);
    }
    for sub in ["lib/hya/tui-web", "packages/hya-tui-web"] {
        let dir = root.join(sub);
        if dir.is_dir()
            && let Some(id) = hash_asset_files(
                &dir,
                &[
                    "dist/web/index.html",
                    "src/main.ts",
                    "src/protocol.ts",
                    "package.json",
                ],
                &["dist/web"],
            )
        {
            return Some(id);
        }
    }
    None
}

/// Compute a deterministic build/version identifier for the installed TUI bundle so
/// connected TUI clients can detect whether a server upgrade also updated the TUI.
///
/// Prefers `frontend.tui_build_id` from the release's `release-manifest.json` and falls
/// back to a content digest of the installed or source-tree TUI assets.
#[must_use]
pub fn compute_tui_build_id() -> String {
    if let Some(manifest) = crate::install_layout::self_release_manifest()
        && !manifest.frontend.tui_build_id.is_empty()
    {
        return manifest.frontend.tui_build_id;
    }
    for root in resolve_frontend_roots() {
        if let Some(id) = compute_tui_build_id_from_root(&root) {
            return id;
        }
    }
    crate::version::BACKEND_VERSION.to_owned()
}

/// Compute a deterministic build/version identifier for the installed `hya-tui-web`
/// static assets so browser hosts can detect static-asset refreshes on upgrade.
#[must_use]
pub fn compute_tui_web_build_id() -> String {
    if let Some(manifest) = crate::install_layout::self_release_manifest()
        && !manifest.frontend.tui_web_build_id.is_empty()
    {
        return manifest.frontend.tui_web_build_id;
    }
    for root in resolve_frontend_roots() {
        if let Some(id) = compute_tui_web_build_id_from_root(&root) {
            return id;
        }
    }
    crate::version::BACKEND_VERSION.to_owned()
}

#[derive(Clone, Debug)]
pub struct StreamShutdown(Arc<watch::Sender<Option<ShutdownReason>>>);
impl Default for StreamShutdown {
    fn default() -> Self {
        Self(Arc::new(watch::channel(None).0))
    }
}
impl StreamShutdown {
    pub fn close(&self, r: ShutdownReason) {
        self.0.send_if_modified(|c| {
            let u = c.is_none();
            if u {
                *c = Some(r);
            }
            u
        });
    }
    pub(crate) fn is_closing(&self) -> bool {
        self.0.borrow().is_some()
    }
    #[must_use]
    pub fn reason(&self) -> Option<ShutdownReason> {
        *self.0.borrow()
    }
    pub(crate) fn closed(&self) -> impl Future<Output = ()> + Send + use<> {
        let mut rx = self.0.subscribe();
        async move {
            if rx.wait_for(Option::is_some).await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }
}

// --- Host Admission & gRPC Guard ---

const LOOPBACK: [&str; 3] = ["localhost", "127.0.0.1", "[::1]"];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostPolicy {
    extra: BTreeSet<String>,
}
impl HostPolicy {
    #[must_use]
    pub fn loopback() -> Self {
        Self::default()
    }
    pub fn with_hosts<I: IntoIterator<Item = S>, S: AsRef<str>>(names: I) -> Result<Self, String> {
        let mut extra = BTreeSet::new();
        for name in names {
            let n = normalize_host(name.as_ref())?;
            if !LOOPBACK.contains(&n.as_str()) {
                extra.insert(n);
            }
        }
        Ok(Self { extra })
    }
    pub fn extra_hosts(&self) -> Vec<String> {
        self.extra.iter().cloned().collect()
    }
    pub(crate) fn allows(&self, auth: &str) -> bool {
        authority_host(auth)
            .is_some_and(|h| LOOPBACK.contains(&h.as_str()) || self.extra.contains(&h))
    }
    fn describe(&self) -> String {
        LOOPBACK
            .into_iter()
            .chain(self.extra.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn normalize_host(name: &str) -> Result<String, String> {
    let t = name.trim();
    let bad = || format!("--allow-host {t:?}: expected a host name or IP address without a port");
    let bare = t
        .strip_prefix('[')
        .and_then(|r| r.strip_suffix(']'))
        .unwrap_or(t);
    if bare.is_empty() {
        return Err(bad());
    }
    if let Ok(v6) = bare.parse::<std::net::Ipv6Addr>() {
        return Ok(format!("[{v6}]"));
    }
    let low = bare.trim_end_matches('.').to_ascii_lowercase();
    let ok = !low.is_empty()
        && low.len() <= 253
        && low
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'));
    if ok { Ok(low) } else { Err(bad()) }
}

fn authority_host(auth: &str) -> Option<String> {
    let a = auth.trim();
    if a.contains('@') {
        return None;
    }
    let (host, port) = if let Some(r) = a.strip_prefix('[') {
        let (inside, after) = r.split_once(']')?;
        (
            format!("[{inside}]"),
            if after.is_empty() {
                None
            } else {
                Some(after.strip_prefix(':')?)
            },
        )
    } else {
        match a.rsplit_once(':') {
            Some((h, p)) => (h.to_owned(), Some(p)),
            None => (a.to_owned(), None),
        }
    };
    if port.is_some_and(|p| p.is_empty() || p.parse::<u16>().is_err()) {
        return None;
    }
    normalize_host(&host).ok()
}

fn is_browser(h: &HeaderMap, relay: bool) -> bool {
    // Browsers send Sec-Fetch-Site with Sec-Fetch-Mode. Node fetch sends mode alone.
    h.contains_key(header::ORIGIN)
        || h.contains_key("sec-fetch-site")
        || (relay && (h.contains_key("sec-fetch-mode") || h.contains_key("sec-fetch-dest")))
}

fn check_host(
    policy: &HostPolicy,
    h: &HeaderMap,
    uri: &Uri,
    ext: &Extensions,
    grpc: bool,
) -> Result<Option<String>, String> {
    let relay = Origin::of(ext) == Origin::Relay;
    // No browser may drive the daemon (no CORS, no token): any web page can reach loopback.
    if !grpc && is_browser(h, relay) {
        return Err("request refused: browser requests are not accepted".into());
    }
    let mut names = h
        .get_all(header::HOST)
        .iter()
        .map(|v| v.to_str().map(str::to_owned))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "request refused: the Host header is not valid text".to_owned())?;
    if let Some(a) = uri.authority() {
        names.push(a.as_str().to_owned());
    }
    if names.is_empty() {
        return if grpc {
            Err("request refused: it names no :authority / Host".into())
        } else if relay || ext.get::<ConnectInfo<SocketAddr>>().is_some() {
            Err("request refused: it names no Host".into())
        } else {
            Ok(None)
        };
    }
    // Reject browser metadata before dispatching any gRPC handler, including streams.
    if grpc && is_browser(h, relay) {
        return Err(if relay {
            "browser requests are not accepted over the relay".into()
        } else {
            "request refused: browser requests are not accepted".into()
        });
    }
    if let Some(bad) = names.iter().find(|n| !policy.allows(n)) {
        let shown: String = bad.chars().filter(|c| !c.is_control()).take(64).collect();
        let (lbl, tail) = if grpc {
            (":authority", "")
        } else {
            ("Host", " for this server")
        };
        return Err(format!(
            "request refused: {lbl} {shown:?} is not an allowed name{tail} (allowed: {}); start with --allow-host <name>",
            policy.describe()
        ));
    }
    Ok(names.into_iter().next())
}

pub(crate) fn admit(
    policy: &HostPolicy,
    h: &HeaderMap,
    uri: &Uri,
    ext: &Extensions,
) -> Result<(), ApiError> {
    check_host(policy, h, uri, ext, false)
        .map(|_| ())
        .map_err(|m| ApiError::new(Code::PermissionDenied, m))
}
pub(crate) fn percent_encode(text: &str, keep: impl Fn(u8) -> bool) -> String {
    text.bytes()
        .map(|b| {
            if keep(b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

pub(crate) const REMOVED_DIRECTORY_HEADER: &str = "x-hya-directory";
pub(crate) const REMOVED_DIRECTORY_HEADER_MESSAGE: &str =
    "the x-hya-directory header is no longer supported; set the request's directory field";

pub(crate) fn removed_directory_header(headers: &HeaderMap) -> Result<(), ApiError> {
    if headers.contains_key(REMOVED_DIRECTORY_HEADER) {
        return Err(ApiError::invalid_argument(REMOVED_DIRECTORY_HEADER_MESSAGE));
    }
    Ok(())
}

impl ApiError {
    pub(crate) fn grpc_status(&self) -> tonic::Status {
        self.code.grpc_status(self.message.clone())
    }
}

#[derive(Clone, Debug)]
pub(super) struct GrpcHostGuard<S> {
    pub(super) inner: S,
    pub(super) policy: Arc<HostPolicy>,
}
#[derive(Clone, Debug)]
pub(crate) struct GrpcAuthority(pub(crate) HeaderValue);

impl<S, B, RB> tower::Service<axum::http::Request<B>> for GrpcHostGuard<S>
where
    S: tower::Service<axum::http::Request<B>, Response = axum::http::Response<RB>>,
    S::Future: Send + 'static,
    S::Error: Send + 'static,
    RB: Default + Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }
    fn call(&mut self, mut req: axum::http::Request<B>) -> Self::Future {
        let res = check_host(
            &self.policy,
            req.headers(),
            req.uri(),
            req.extensions(),
            true,
        )
        .map_err(|m| ApiError::new(Code::PermissionDenied, m))
        .and_then(|first| removed_directory_header(req.headers()).map(|()| first));
        match res {
            Err(err) => Box::pin(async move { Ok(err.grpc_status().into_http()) }),
            Ok(first) => {
                if let Some(v) = first.and_then(|n| HeaderValue::from_str(&n).ok()) {
                    req.extensions_mut().insert(GrpcAuthority(v));
                }
                Box::pin(self.inner.call(req))
            }
        }
    }
}

// --- Ephemeral Reaper ---

pub(crate) use crate::app::sessions::is_temp_chat;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EphemeralGrace {
    pub unwatched: Duration,
    pub unclaimed: Duration,
    pub startup: Duration,
}
impl Default for EphemeralGrace {
    fn default() -> Self {
        let unwatched = std::env::var("HYA_EPHEMERAL_UNWATCHED_GRACE_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&ms| ms > 0)
            .map_or(Duration::from_secs(5), Duration::from_millis);
        Self {
            unwatched,
            unclaimed: Duration::from_secs(30),
            startup: Duration::from_secs(30),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Wait {
    Unwatched,
    Unclaimed,
    Startup,
}
#[derive(Clone, Copy, Debug)]
struct Check {
    session: SessionId,
    generation: u64,
    wait: Wait,
}
#[derive(Default)]
struct Watch {
    count: usize,
    deleting: bool,
    generation: u64,
}
struct WatchInner {
    watches: Mutex<HashMap<SessionId, Watch>>,
    generations: AtomicU64,
    checks: mpsc::UnboundedSender<Check>,
    receiver: Mutex<Option<mpsc::UnboundedReceiver<Check>>>,
    reaper: AtomicBool,
}
#[derive(Clone)]
pub(crate) struct SessionWatchers(Arc<WatchInner>);
impl Default for SessionWatchers {
    fn default() -> Self {
        let (checks, rx) = mpsc::unbounded_channel();
        Self(Arc::new(WatchInner {
            watches: Mutex::default(),
            generations: AtomicU64::new(0),
            checks,
            receiver: Mutex::new(Some(rx)),
            reaper: AtomicBool::new(false),
        }))
    }
}
pub(crate) struct WatchGuard(SessionWatchers, SessionId);
impl Drop for WatchGuard {
    fn drop(&mut self) {
        self.0.release(self.1);
    }
}
struct ReapGuard(SessionWatchers, SessionId, bool);
impl Drop for ReapGuard {
    fn drop(&mut self) {
        let mut w = lock(&self.0.0.watches);
        if self.2 {
            w.remove(&self.1);
        } else if let Some(e) = w.get_mut(&self.1) {
            e.deleting = false;
            if e.generation == 0 && e.count == 0 {
                w.remove(&self.1);
            }
        }
    }
}
impl SessionWatchers {
    fn matches(w: Option<&Watch>, c: &Check) -> bool {
        w.map_or(c.generation == 0, |w| {
            !w.deleting && w.count == 0 && w.generation == c.generation
        })
    }
    fn claim_receiver(&self) -> Option<mpsc::UnboundedReceiver<Check>> {
        (!self.0.reaper.swap(true, Ordering::AcqRel))
            .then(|| lock(&self.0.receiver).take())
            .flatten()
    }
}
with_lock!(SessionWatchers, |s| &s.0.watches => {
    pub(crate) fn try_watch(&self, sid: SessionId) -> Option<WatchGuard> |w| {
        let e = w.entry(sid).or_default();
        if e.deleting { return None; }
        e.count += 1;
        Some(WatchGuard(self.clone(), sid))
    }
    fn begin_reap(&self, c: &Check) -> Option<ReapGuard> |w| {
        if !Self::matches(w.get(&c.session), c) { return None; }
        w.entry(c.session).or_default().deleting = true;
        Some(ReapGuard(self.clone(), c.session, false))
    }
    pub(crate) fn schedule(&self, session: SessionId, wait: Wait) |w| {
        let _ = self.0.checks.send(Check { session, generation: w.get(&session).map_or(0, |w| w.generation), wait });
    }
    fn release(&self, session: SessionId) |w| {
        let Some(e) = w.get_mut(&session) else { return };
        e.count = e.count.saturating_sub(1);
        if e.count > 0 { return; }
        let generation = self.0.generations.fetch_add(1, Ordering::Relaxed) + 1;
        e.generation = generation;
        drop(w);
        let _ = self.0.checks.send(Check { session, generation, wait: Wait::Unwatched });
    }
    fn current(&self, c: &Check) -> bool |w| { Self::matches(w.get(&c.session), c) }
    fn forget(&self, c: &Check) |w| {
        if w.get(&c.session).is_some_and(|e| Self::matches(Some(e), c)) { w.remove(&c.session); }
    }
});

// Background drivers share the routing state. AppState owns handler cancellation.
pub(super) type SharedState = Arc<ServerState>;

fn spawn_reaper(state: SharedState) {
    let Some(mut checks) = state.watchers.claim_receiver() else {
        return;
    };
    let st = state.clone();
    state.spawn_background(async move {
        let scan = async {
            let Ok(rows) = st.store().list_sessions_in(None).await else { return };
            for r in rows {
                let due = if r.events > 256 {
                    st.store().replay_page(r.session, 0, 16).await.is_ok_and(|h| {
                        h.iter().any(|e| matches!(&e.event, Event::SessionMetadataSet { metadata, .. } if is_temp_chat(Some(metadata))))
                    })
                } else {
                    st.store().read_projection_core(r.session).await.is_ok_and(|p| is_temp_chat(p.session.metadata.as_ref()) || p.session.ephemeral)
                };
                if due { st.watchers.schedule(r.session, Wait::Startup); }
            }
        };
        let drive = async {
            while let Some(c) = checks.recv().await {
                let s = st.clone();
                st.spawn_background(async move {
                    let g = s.ephemeral_grace;
                    let d = match c.wait { Wait::Unwatched => g.unwatched, Wait::Unclaimed => g.unclaimed, Wait::Startup => g.startup };
                    tokio::time::sleep(d).await;
                    reap(&s, c).await;
                });
            }
        };
        tokio::join!(scan, drive);
    });
}

async fn reap(st: &ServerState, c: Check) {
    if !st.watchers.current(&c) {
        return;
    }
    let Ok(p) = st.store().read_projection_core(c.session).await else {
        st.watchers.forget(&c);
        return;
    };
    if is_temp_chat(p.session.metadata.as_ref()) {
        let Some(mut r) = st.watchers.begin_reap(&c) else {
            return;
        };
        if st.delete_session(c.session).await.is_ok() {
            r.2 = true;
        } else {
            drop(r);
            st.watchers.schedule(c.session, Wait::Unwatched);
        }
    } else if p.session.ephemeral {
        let Some(_q) = st.session_runs().reserve_quiet(c.session) else {
            st.watchers.schedule(c.session, Wait::Unwatched);
            return;
        };
        let candidate = match st.engine.prepare_ephemeral_reap(c.session).await {
            Ok(Some(candidate)) => candidate,
            Ok(None) => {
                st.watchers.forget(&c);
                return;
            }
            Err(error) => {
                tracing::warn!(session = %c.session, %error, "ephemeral reap retries after an eligibility check failure");
                st.watchers.schedule(c.session, Wait::Unwatched);
                return;
            }
        };
        let Some(mut r) = st.watchers.begin_reap(&c) else {
            return;
        };
        match candidate.commit().await {
            Ok(true) => {
                r.2 = true;
                st.forget_sessions(&[c.session]);
            }
            Ok(false) => {
                drop(r);
                st.watchers.schedule(c.session, Wait::Unwatched);
            }
            Err(error) => {
                tracing::warn!(session = %c.session, %error, "ephemeral reap retries after a delete failure");
                drop(r);
                st.watchers.schedule(c.session, Wait::Unwatched);
            }
        }
    } else {
        st.watchers.forget(&c);
    }
}

// --- Session List Busy Index ---

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionListNotice {
    Busy {
        session: SessionId,
        busy: bool,
    },
    Deleted {
        session: SessionId,
        project: Option<ProjectId>,
    },
}
#[derive(Default)]
struct Tracked {
    is_root: bool,
    project: Option<ProjectId>,
    archived: bool,
    created: bool,
    archive_seq: u64,
    run: bool,
    turn: bool,
    service: bool,
}
impl Tracked {
    fn busy(&self) -> bool {
        self.run || self.turn || self.service
    }
    fn busy_project(&self) -> Option<ProjectId> {
        self.project.filter(|_| !self.archived && self.busy())
    }
}
#[derive(Default)]
struct BusyIndex {
    sessions: HashMap<SessionId, Tracked>,
    projects: HashMap<ProjectId, usize>,
}
impl BusyIndex {
    fn publish_projects(&self, st: &ServerState) {
        st.busy_projects
            .store(Arc::new(self.projects.keys().copied().collect()));
    }
    fn dec_project(&mut self, p: ProjectId) -> bool {
        if let Some(c) = self.projects.get_mut(&p) {
            *c -= 1;
            if *c == 0 {
                self.projects.remove(&p);
                return true;
            }
        }
        false
    }
    fn transition(&mut self, st: &ServerState, s: SessionId, f: impl FnOnce(&mut Tracked)) {
        let e = self.sessions.entry(s).or_default();
        let (was_root, old_p) = (e.is_root && e.busy(), e.busy_project());
        f(e);
        let (now_root, new_p) = (e.is_root && e.busy(), e.busy_project());
        let forget = !e.created && !e.busy() && e.archive_seq == 0;
        if new_p != old_p {
            let rem = old_p.is_some_and(|id| self.dec_project(id));
            let add = new_p.is_some_and(|id| {
                let c = self.projects.entry(id).or_default();
                *c += 1;
                *c == 1
            });
            if rem || add {
                self.publish_projects(st);
                st.notify_projects_updated();
            }
        }
        if was_root != now_root {
            let _ = st.session_list.send(SessionListNotice::Busy {
                session: s,
                busy: now_root,
            });
        }
        if forget {
            self.sessions.remove(&s);
        }
    }
}

fn spawn_busy_tracker(state: &SharedState, mut updates: mpsc::UnboundedReceiver<BusyUpdate>) {
    let tx = state.busy_updates.clone();
    let parents = state.parents.clone();
    let placement: Arc<SessionPlacementObserver> = Arc::new(move |c| {
        match c {
            SessionPlacementChange::Created(s, par, _) => parents.record_parent(s, par),
            SessionPlacementChange::Deleted(s) => parents.forget_session(s),
            SessionPlacementChange::Archived(_, _, _) => {}
        }
        let _ = tx.send(BusyUpdate::Placement(c));
    });
    state.store().observe_session_placements(&placement);
    let tx = state.busy_updates.clone();
    let activity: Arc<SessionActivityObserver> = Arc::new(move |a| {
        let _ = tx.send(BusyUpdate::Engine(a));
    });
    state.engine.observe_session_activity(&activity);
    state.runs.observe_busy(state.busy_updates.clone());
    let st = state.clone();
    state.spawn_background(async move {
        let _keep = (placement, activity);
        let Ok(rows) = st.store().session_placements().await else {
            return;
        };
        let mut idx = BusyIndex::default();
        for (s, r) in rows {
            idx.sessions.insert(
                s,
                Tracked {
                    is_root: r.is_root,
                    project: r.project,
                    archived: r.archived,
                    created: true,
                    archive_seq: r.archive_seq.0,
                    ..Default::default()
                },
            );
        }
        while let Some(u) = updates.recv().await {
            match u {
                BusyUpdate::Run(s, b) => idx.transition(&st, s, |e| e.run = b),
                BusyUpdate::Engine(SessionActivity::Turn(s, b)) => {
                    idx.transition(&st, s, |e| e.turn = b)
                }
                BusyUpdate::Engine(SessionActivity::ServiceLease(s, b)) => {
                    idx.transition(&st, s, |e| e.service = b)
                }
                BusyUpdate::Placement(SessionPlacementChange::Created(s, par, proj)) => {
                    idx.transition(&st, s, |e| {
                        (e.created, e.is_root, e.project) = (true, par.is_none(), proj)
                    });
                }
                BusyUpdate::Placement(SessionPlacementChange::Archived(s, seq, a)) => {
                    idx.transition(&st, s, |e| {
                        if seq.0 > e.archive_seq {
                            (e.archive_seq, e.archived) = (seq.0, a);
                        }
                    });
                }
                BusyUpdate::Placement(SessionPlacementChange::Deleted(s)) => {
                    if let Some(e) = idx.sessions.remove(&s) {
                        let dec = e.busy_project().is_some_and(|p| idx.dec_project(p));
                        if dec {
                            idx.publish_projects(&st);
                        }
                        if dec || (e.is_root && e.project.is_some()) {
                            st.notify_projects_updated();
                        }
                        if e.is_root {
                            let _ = st.session_list.send(SessionListNotice::Deleted {
                                session: s,
                                project: e.project,
                            });
                        }
                    }
                }
            }
        }
    });
}

fn spawn_background_drivers(
    state: &SharedState,
    busy_updates: mpsc::UnboundedReceiver<BusyUpdate>,
) {
    spawn_busy_tracker(state, busy_updates);
    let mut inv = state.engine.subscribe_catalog_scope_invalidations();
    let catalog = state.controls.catalog().clone();
    state.spawn_background(async move {
        use tokio::sync::broadcast::error::RecvError;
        loop {
            let project = match inv.recv().await {
                Ok(crate::engine::ScopeKey::Project(p)) => Some(p),
                Ok(_) | Err(RecvError::Lagged(_)) => None,
                Err(RecvError::Closed) => break,
            };
            catalog.publish(project, 0, false);
        }
    });
    spawn_reaper(state.clone());
}

/// Resolve the current client when a child starts or a terminal exits.
/// Keeping only this slot alive does not retain the server or engine.
#[derive(Clone, Default)]
pub(super) struct DrainSlot(Arc<Mutex<Option<Arc<crate::daemon_handoff::DrainClient>>>>);

impl DrainSlot {
    pub(super) fn client(&self) -> Option<Arc<crate::daemon_handoff::DrainClient>> {
        lock(&self.0).clone()
    }
}

// --- AppState, AppStateBuilder, ServerState ---

#[derive(Clone)]
pub struct AppState {
    pub(crate) handlers: Arc<TaskGroup>,
    pub(super) state: SharedState,
}
#[must_use]
pub struct AppStateBuilder {
    handlers: Arc<TaskGroup>,
    busy_updates: mpsc::UnboundedReceiver<BusyUpdate>,
    state: ServerState,
}
#[derive(Clone)]
pub struct ServerState {
    pub(super) storage: ServiceStorage,
    pub(super) update_control: Option<Arc<dyn UpdateControl>>,
    pub(crate) tasks: TaskTracker,
    pub(crate) stop: CancellationToken,
    pub(super) parents: SessionParents,
    pub(super) cache: Arc<SessionCache>,
    pub engine: Arc<SessionEngine>,
    pub agent: Arc<AgentSpec>,
    pub(crate) runs: RunRegistry,
    interactive: Arc<Semaphore>,
    pub(crate) controls: Arc<HostControls>,
    pub(crate) config: Arc<RwLock<Value>>,
    pub(crate) user_settings: Arc<OnceLock<SettingsContext>>,
    /// `config.toml` was edited through `/v2/settings` since start.
    pub(crate) settings_edited: Arc<AtomicBool>,
    pub(crate) mcp_control: Arc<dyn McpControl>,
    pub(crate) agent_model_control: Option<Arc<PersistentAgentModelControl>>,
    pub(crate) provider_control: Option<Arc<ProviderManager>>,
    pub(crate) bundle_control: Option<Arc<dyn BundleControl>>,
    pub(crate) registry_control: Option<Arc<dyn RegistryControl>>,
    pub(crate) pty: super::pty::PtyState,
    default_agent: crate::app::sessions::DefaultAgent,
    pub(crate) scratch_root: Option<PathBuf>,
    user_command_root: Option<PathBuf>,
    pub(crate) streams: StreamShutdown,
    pub(crate) pure_guidance: bool,
    pub(crate) session_list: broadcast::Sender<SessionListNotice>,
    pub(crate) busy_updates: mpsc::UnboundedSender<BusyUpdate>,
    pub(crate) busy_projects: Arc<ArcSwap<HashSet<ProjectId>>>,
    pub(crate) relay: RelayHost,
    pub(crate) hosts: Arc<HostPolicy>,
    pub(crate) ephemeral_grace: EphemeralGrace,
    pub(crate) watchers: SessionWatchers,
    pub(crate) instance_id: String,
    pub server_generation: Arc<AtomicU64>,
    pub(crate) draining: Arc<AtomicBool>,
    pub(super) drain: DrainSlot,
    pub(crate) drain_token: CancellationToken,
    pub(crate) drain_url: Arc<Mutex<Option<String>>>,
    pub(crate) replacement_url: Arc<Mutex<Option<String>>>,
    pub tui_build_id: Arc<Mutex<String>>,
    pub tui_web_build_id: Arc<Mutex<String>>,
    pub(crate) draining_peers: Arc<crate::daemon_handoff::DrainingPeers>,
    pub(crate) server_gen_updates: broadcast::Sender<hya_api::v2::ServerGenerationAvailable>,
    pub(crate) session_gen_updates:
        broadcast::Sender<(SessionId, hya_api::v2::SessionGenerationChanged)>,
    pub(crate) session_handoffs: broadcast::Sender<SessionId>,
    pub(crate) update_progress: broadcast::Sender<hya_api::v2::UpdateProgress>,
    pub(crate) reload_control: Arc<std::sync::OnceLock<Arc<dyn ServerReloadControl>>>,
}

impl std::ops::Deref for AppState {
    type Target = ServerState;
    fn deref(&self) -> &ServerState {
        &self.state
    }
}

impl AppState {
    pub async fn stop_for_restart(&self, deadline: Duration) -> Result<TurnDrainReport, CoreError> {
        self.streams.close(ShutdownReason::Restart);
        Ok(self.drain_server(deadline).await)
    }
    pub(crate) fn begin_shutdown(&self) {
        self.streams.close(ShutdownReason::Stop);
        self.runs.begin_drain();
    }
    pub async fn shutdown(&self) {
        self.drain_server(DRAIN_DEADLINE).await;
    }
    async fn drain_server(&self, deadline: Duration) -> TurnDrainReport {
        let until = tokio::time::Instant::now() + deadline;
        self.begin_shutdown();
        self.engine.job_hub().shutdown().await;
        let report = self
            .engine
            .drain_turns(FinishCause::Shutdown, deadline)
            .await;
        if !self.runs.wait_idle(until).await {
            tracing::warn!("server runs did not settle before the drain deadline");
        }
        self.handlers.shutdown().await;
        report
    }
    pub fn builder(
        store: impl Into<ServiceStorage>,
        engine: Arc<SessionEngine>,
        agent: Arc<AgentSpec>,
    ) -> AppStateBuilder {
        let handlers = Arc::<TaskGroup>::default();
        let store = store.into();
        let (busy_updates, busy_rx) = mpsc::unbounded_channel();
        let drain = DrainSlot::default();
        let child_drain = drain.clone();
        AppStateBuilder {
            state: ServerState {
                storage: store.clone(),
                update_control: None,
                tasks: handlers.tracker(),
                stop: handlers.stop_token(),
                parents: SessionParents::default(),
                cache: Arc::default(),
                runs: RunRegistry::default(),
                controls: Arc::new(
                    HostControls::new(store).with_child_session_pin(move |child| {
                        let client = child_drain.client();
                        async move {
                            if let Some(client) = client {
                                client.pin_sessions(vec![child]).await;
                            }
                        }
                    }),
                ),
                drain,
                interactive: Arc::new(Semaphore::new(128)),
                config: Arc::new(RwLock::new(json!({}))),
                user_settings: Arc::default(),
                settings_edited: Arc::new(AtomicBool::new(false)),
                mcp_control: Arc::new(EmptyMcpControl),
                agent_model_control: None,
                provider_control: None,
                bundle_control: None,
                registry_control: None,
                pty: super::pty::PtyState::default(),
                default_agent: Default::default(),
                user_command_root: crate::version::paths::config_dir(),
                scratch_root: crate::version::paths::cache_dir().map(|d| d.join("scratch")),
                streams: StreamShutdown::default(),
                pure_guidance: false,
                session_list: broadcast::channel(4096).0,
                busy_updates,
                busy_projects: Arc::new(ArcSwap::from_pointee(HashSet::new())),
                relay: RelayHost::default(),
                hosts: Arc::new(HostPolicy::loopback()),
                ephemeral_grace: EphemeralGrace::default(),
                watchers: SessionWatchers::default(),
                instance_id: uuid::Uuid::now_v7().to_string(),
                server_generation: Arc::new(AtomicU64::new(1)),
                draining: Arc::new(AtomicBool::new(false)),
                drain_token: CancellationToken::new(),
                drain_url: Arc::new(Mutex::new(None)),
                replacement_url: Arc::new(Mutex::new(None)),
                tui_build_id: Arc::new(Mutex::new(compute_tui_build_id())),
                tui_web_build_id: Arc::new(Mutex::new(compute_tui_web_build_id())),
                draining_peers: Arc::new(crate::daemon_handoff::DrainingPeers::new()),
                server_gen_updates: broadcast::channel(16).0,
                session_gen_updates: broadcast::channel(256).0,
                session_handoffs: broadcast::channel(256).0,
                update_progress: broadcast::channel(64).0,
                reload_control: Arc::new(std::sync::OnceLock::new()),
                engine,
                agent,
            },
            handlers,
            busy_updates: busy_rx,
        }
    }
    pub(crate) fn server_state(&self) -> SharedState {
        self.state.clone()
    }
    pub async fn restore_saved_permissions(&self) -> Result<usize, StoreError> {
        self.controls
            .permissions()
            .restore_saved(
                self.engine.permission_plane(),
                self.controls.rules().is_some(),
            )
            .await
    }
    #[must_use]
    pub fn subscribe_catalog_updates(&self) -> broadcast::Receiver<Value> {
        self.controls.catalog().subscribe()
    }
    #[must_use]
    pub fn streams(&self) -> StreamShutdown {
        self.streams.clone()
    }
}

macro_rules! builder_with {
    ($($vis:vis fn $name:ident($arg:ident: $ty:ty) => $field:ident = $val:expr;)*) => {$(
        $vis fn $name(mut self, $arg: $ty) -> Self { self.state.$field = $val; self }
    )*};
}
impl AppStateBuilder {
    pub fn build(self) -> AppState {
        let state = Arc::new(self.state);
        spawn_background_drivers(&state, self.busy_updates);
        AppState {
            handlers: self.handlers,
            state,
        }
    }
    /// Override the user-level directory shared by command discovery and
    /// execution. Pass None to read only project and bundled commands.
    pub fn with_user_command_root(mut self, root: Option<PathBuf>) -> Self {
        self.state.user_command_root = root;
        self
    }
    builder_with! {
        pub fn with_update_control(c: Arc<dyn UpdateControl>) => update_control = Some(c);
        pub fn with_allowed_hosts(h: HostPolicy) => hosts = Arc::new(h);
        pub fn with_relay_host(r: RelayHost) => relay = r;
        pub fn with_scratch_root(r: impl Into<PathBuf>) => scratch_root = Some(r.into());
        pub fn with_ephemeral_grace(g: EphemeralGrace) => ephemeral_grace = g;
        pub fn with_user_settings(ctx: SettingsContext) => user_settings = Arc::new(OnceLock::from(ctx));
        pub(crate) fn with_pure_guidance(p: bool) => pure_guidance = p;
        pub(crate) fn with_default_agent(a: Option<String>) => default_agent = crate::app::sessions::DefaultAgent::new(a);
        pub fn with_mcp_control(c: Arc<dyn McpControl>) => mcp_control = c;
        pub fn with_agent_model_control(c: PersistentAgentModelControl) => agent_model_control = Some(Arc::new(c));
        pub fn with_provider_control(c: Arc<ProviderManager>) => provider_control = Some(c);
        pub fn with_bundle_control(c: Arc<dyn BundleControl>) => bundle_control = Some(c);
        pub fn with_registry_control(c: Arc<dyn RegistryControl>) => registry_control = Some(c);
        pub fn with_instance_id(id: String) => instance_id = id;
        pub fn with_server_generation(g: u64) => server_generation = Arc::new(AtomicU64::new(g));
        pub fn with_draining_peers(p: Arc<crate::daemon_handoff::DrainingPeers>) => draining_peers = p;
    }
    pub fn with_permission_requests(mut self, rx: mpsc::UnboundedReceiver<AskRequest>) -> Self {
        let s = &mut self.state;
        Arc::make_mut(&mut s.controls).bind_permissions(rx, &s.engine, &self.handlers);
        self
    }
    pub fn with_question_requests(mut self, rx: mpsc::UnboundedReceiver<QuestionRequest>) -> Self {
        Arc::make_mut(&mut self.state.controls).bind_questions(rx, &self.handlers);
        self
    }
    pub fn with_permissions_control(mut self, control: Arc<dyn PermissionsControl>) -> Self {
        Arc::make_mut(&mut self.state.controls).set_rules(control);
        self
    }
}

impl ServerState {
    pub(crate) fn default_agent(&self) -> Option<String> {
        self.default_agent.current()
    }

    /// Set the default for future sessions; existing sessions retain their stored agent.
    pub fn set_default_agent(&self, agent: Option<String>) {
        self.default_agent.set(agent);
    }

    fn forget_sessions(&self, sessions: &[SessionId]) {
        self.parents.forget_sessions(sessions);
        self.cache.forget_sessions(sessions);
    }

    pub(super) fn store(&self) -> &dyn SessionQueries {
        self.storage.sessions()
    }
    pub(super) fn command_catalog(&self) -> crate::app::commands::CommandCatalog<'_> {
        crate::app::commands::CommandCatalog {
            engine: &self.engine,
            trust_configured: self.controls.rules().is_some(),
            user_root: self.user_command_root.as_deref(),
        }
    }
    pub(super) fn turns(&self) -> crate::app::turns::Turns<'_> {
        crate::app::turns::Turns {
            catalog: self.command_catalog(),
            agent: &self.agent,
            queries: self.storage.sessions(),
            runs: &self.runs,
        }
    }
    pub(super) fn sessions(&self) -> crate::app::sessions::Sessions<'_> {
        crate::app::sessions::Sessions {
            engine: &self.engine,
            storage: &self.storage,
            controls: &self.controls,
            runs: &self.runs,
        }
    }
    pub(super) fn session_defaults(&self) -> crate::app::sessions::SessionDefaults<'_> {
        crate::app::sessions::SessionDefaults {
            fallback: &self.agent,
            preferred: &self.default_agent,
            models: self.agent_model_control.as_deref(),
            scratch_root: self.scratch_root.as_deref(),
        }
    }
    pub(super) fn projects(&self) -> Projects<'_> {
        Projects::new(&self.storage, &self.controls, &self.engine)
    }
    pub(crate) async fn proj(&self, s: SessionId) -> Result<Arc<Projection>, ApiError> {
        Ok(self.engine.read_projection_shared(s).await?)
    }
    pub(crate) async fn proj_core(&self, s: SessionId) -> Result<Arc<Projection>, ApiError> {
        Ok(self.store().read_projection_core(s).await?)
    }
    pub(crate) async fn require_session(&self, s: SessionId) -> Result<(), ApiError> {
        Ok(self.sessions().require(s).await?)
    }
    pub(crate) async fn require_proj(&self, s: SessionId) -> Result<Arc<Projection>, ApiError> {
        let p = self.proj(s).await?;
        if p.session.id.is_none() {
            return Err(ApiError::session_not_found(&s.to_string()));
        }
        Ok(p)
    }
    pub(crate) async fn require_proj_core(
        &self,
        s: SessionId,
    ) -> Result<Arc<Projection>, ApiError> {
        let p = self.proj_core(s).await?;
        if p.session.id.is_none() {
            return Err(ApiError::session_not_found(&s.to_string()));
        }
        Ok(p)
    }
    pub(crate) fn is_project_busy(&self, p: ProjectId) -> bool {
        self.busy_projects.load().contains(&p)
    }
    pub(crate) fn metadata_epoch(&self) -> (u64, u64) {
        (
            self.controls.catalog().epoch(),
            self.engine.runtime_registry().binding_revision(),
        )
    }
    pub(crate) fn bump_metadata_epoch(&self) {
        self.controls.catalog().invalidate();
    }
    pub(crate) async fn interactive<T>(
        &self,
        op: impl Future<Output = Result<T, ApiError>>,
    ) -> Result<T, ApiError> {
        let _p = self
            .interactive
            .try_acquire()
            .map_err(|_| ApiError::unavailable("interactive request capacity exhausted"))?;
        with_interactive_reads(op).await
    }
    pub(crate) fn spawn_background(&self, fut: impl Future<Output = ()> + Send + 'static) {
        spawn_cancellable(&self.tasks, &self.stop, fut);
    }
    pub fn notify_catalog_updated(&self) {
        self.controls
            .catalog()
            .publish(None, self.server_generation(), false);
    }
    pub(crate) fn notify_catalog_updated_with_generation(
        &self,
        project: Option<ProjectId>,
        generation: u64,
        bundles_changed: bool,
    ) {
        self.controls
            .catalog()
            .publish(project, generation, bundles_changed);
    }
    #[must_use]
    pub fn server_generation(&self) -> u64 {
        self.server_generation
            .load(Ordering::Acquire)
            .max(self.engine.current_generation_id())
    }
    pub(crate) fn set_server_generation(&self, generation: u64) {
        self.server_generation
            .fetch_max(generation, Ordering::AcqRel);
    }
    #[must_use]
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }
    pub fn mark_draining(
        &self,
        drain_url: String,
        replacement_url: String,
        client: Arc<crate::daemon_handoff::DrainClient>,
    ) {
        *lock(&self.drain_url) = Some(drain_url);
        *lock(&self.replacement_url) = Some(replacement_url);
        *lock(&self.drain.0) = Some(client);
        self.draining.store(true, Ordering::Release);
        // Wake reload-related background work (config file watcher, SIGUSR1
        // listener) so a draining predecessor stops reloading configs.
        self.drain_token.cancel();
    }
    /// Like `spawn_background`, but the task additionally stops once this
    /// process enters draining mode, so draining predecessors do not keep
    /// running reload work (config watcher, SIGUSR1 Tier 1 reloads).
    pub fn spawn_background_until_drained(&self, fut: impl Future<Output = ()> + Send + 'static) {
        let drained = self.drain_token.clone();
        self.spawn_background(async move {
            tokio::select! {
                () = drained.cancelled() => {}
                () = fut => {}
            }
        });
    }
    #[must_use]
    pub(crate) fn drain_client(&self) -> Option<Arc<crate::daemon_handoff::DrainClient>> {
        self.drain.client()
    }
    #[must_use]
    pub(crate) fn drain_url(&self) -> Option<String> {
        lock(&self.drain_url)
            .clone()
            .or_else(|| self.draining_peers.any_drain_url())
    }
    #[must_use]
    pub(crate) fn replacement_url(&self) -> Option<String> {
        lock(&self.replacement_url).clone()
    }
    #[must_use]
    pub fn tui_build_id(&self) -> String {
        lock(&self.tui_build_id).clone()
    }
    pub(crate) fn refresh_tui_build_id(&self) -> String {
        let next = compute_tui_build_id();
        *lock(&self.tui_build_id) = next.clone();
        next
    }
    #[must_use]
    pub fn compute_tui_web_build_id() -> String {
        compute_tui_web_build_id()
    }
    #[must_use]
    pub fn tui_web_build_id(&self) -> String {
        lock(&self.tui_web_build_id).clone()
    }
    pub(crate) fn refresh_tui_web_build_id(&self) -> String {
        let next = compute_tui_web_build_id();
        *lock(&self.tui_web_build_id) = next.clone();
        next
    }
    pub fn notify_server_generation_available(&self, ev: hya_api::v2::ServerGenerationAvailable) {
        let _ = self.server_gen_updates.send(ev);
    }
    pub(crate) fn notify_session_generation_changed(
        &self,
        session: SessionId,
        ev: hya_api::v2::SessionGenerationChanged,
    ) {
        let _ = self.session_gen_updates.send((session, ev));
    }
    pub fn notify_session_handoff(&self, sessions: &[SessionId]) {
        for &sid in sessions {
            let _ = self.session_handoffs.send(sid);
        }
    }
    /// Return whether `session` is a root session (has no parent).
    pub async fn is_root_session(&self, session: SessionId) -> bool {
        matches!(
            self.parents.resolve_parent(self.store(), session).await,
            Some(None)
        )
    }
    pub fn set_reload_control(&self, control: Arc<dyn ServerReloadControl>) {
        let _ = self.reload_control.set(control);
    }
    #[must_use]
    pub(crate) fn reload_control(&self) -> Option<Arc<dyn ServerReloadControl>> {
        self.reload_control.get().cloned()
    }
    pub(crate) fn notify_projects_updated(&self) {
        self.controls.notify_projects_updated();
    }
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }
    pub fn additional_hosts(&self) -> Vec<String> {
        self.hosts.extra_hosts()
    }
    pub fn pinned_session_count(&self) -> usize {
        self.drain_client()
            .map_or(0, |client| client.pinned_count())
    }
    /// The handoff route may outlive this application. Deliver committed
    /// envelopes only while the application is alive.
    pub fn delegated_publisher(&self) -> crate::daemon_handoff::EnvelopePublisher {
        let engine = Arc::downgrade(&self.engine);
        Arc::new(move |envelopes| {
            if let Some(engine) = engine.upgrade() {
                engine.publish_envelopes(envelopes.to_vec());
            }
        })
    }
    pub fn initialize_config(&self, values: &Value) {
        if let Ok(mut config) = self.config.try_write() {
            config.clone_from(values);
        }
    }
    pub async fn publish_config(
        &self,
        update: crate::engine::RuntimeConfigUpdate,
        agent: Option<String>,
        values: Value,
    ) {
        self.engine.publish_config_update(update);
        self.set_default_agent(agent);
        *self.config.write().await = values;
    }
    pub fn complete_reload(
        &self,
        before: u64,
        changed: bool,
        bundles_changed: bool,
    ) -> (u64, String) {
        let generation = self
            .engine
            .current_generation_id()
            .max(before.saturating_add(u64::from(changed)));
        if changed {
            self.set_server_generation(generation);
            self.notify_catalog_updated_with_generation(None, generation, bundles_changed);
        }
        let tui_build_id = self.refresh_tui_build_id();
        let _ = self.refresh_tui_web_build_id();
        (generation, tui_build_id)
    }
    pub async fn active_pty_ids(&self) -> Vec<String> {
        self.pty.active_ids().await
    }

    pub fn session_runs(&self) -> hya_app::app::runs::SessionRuns<'_> {
        self.runs.for_engine(&self.engine)
    }
    pub(crate) async fn delete_session(&self, session: SessionId) -> Result<bool, ApiError> {
        if let Some(peer) = self.draining_peers.peer_for_session(session) {
            let _ = peer.unpin_and_reload_session(session, true).await;
        }
        let Some(removed) = self.session_runs().delete_session(session).await? else {
            return Ok(false);
        };
        self.forget_sessions(&removed);
        Ok(true)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn display_text_host_policy_watchers_and_runs() {
        use super::super::display_text;
        assert_eq!(display_text("ok\tretry\nnext"), "ok\tretry\nnext");
        assert_eq!(display_text("\u{1b}[31mred\u{1b}[0m"), "red");
        assert_eq!(display_text("a\u{1b}]0;x\u{7}b\u{1b}]8;;u\u{1b}\\c"), "abc");
        assert_eq!(display_text("a\u{0}\u{7}\r\u{8}\u{7f}\u{9b}b"), "ab");
        let p = HostPolicy::with_hosts(["Hya.Example.Lan.", "fe80::1"]).unwrap();
        assert!(
            p.allows("localhost:3250") && p.allows("HYA.EXAMPLE.LAN") && p.allows("[fe80::1]:80")
        );
        assert!(
            !p.allows("evil.example") && !p.allows("user@localhost") && !p.allows("localhost:")
        );
        assert!(HostPolicy::with_hosts(["host:80"]).is_err());
        assert_eq!(
            percent_encode("a b%é", |b| (0x20..0x7f).contains(&b) && b != b'%'),
            "a b%25%C3%A9"
        );
        let w = SessionWatchers::default();
        let mut rx = w.claim_receiver().unwrap();
        let s = SessionId::new();
        let (a, b) = (w.try_watch(s).unwrap(), w.try_watch(s).unwrap());
        drop(a);
        assert!(rx.try_recv().is_err());
        drop(b);
        let due = rx.try_recv().unwrap();
        assert!(w.current(&due));
        let r = w.begin_reap(&due).unwrap();
        assert!(w.try_watch(s).is_none());
        drop(r);
        assert!(w.current(&due));
    }

    #[test]
    fn build_ids_prefer_release_manifest_and_hash_assets_deterministically() {
        let dir = tempfile::tempdir().unwrap();
        let tui_dir = dir.path().join("lib/hya/tui");
        let web_dir = dir.path().join("lib/hya/tui-web/dist/web");
        std::fs::create_dir_all(tui_dir.join("dist")).unwrap();
        std::fs::create_dir_all(&web_dir).unwrap();
        std::fs::write(tui_dir.join("dist/app.js"), b"console.log('v1');").unwrap();
        std::fs::write(web_dir.join("index.html"), b"<html>v1</html>").unwrap();

        let id_tui_1 = compute_tui_build_id_from_root(dir.path()).unwrap();
        let id_web_1 = compute_tui_web_build_id_from_root(dir.path()).unwrap();
        assert!(id_tui_1.starts_with(crate::version::BACKEND_VERSION));
        assert!(id_web_1.starts_with(crate::version::BACKEND_VERSION));

        // Changing content changes the content-digest build ID deterministically.
        std::fs::write(tui_dir.join("dist/app.js"), b"console.log('v2');").unwrap();
        std::fs::write(web_dir.join("index.html"), b"<html>v2</html>").unwrap();
        let id_tui_2 = compute_tui_build_id_from_root(dir.path()).unwrap();
        let id_web_2 = compute_tui_web_build_id_from_root(dir.path()).unwrap();
        assert_ne!(id_tui_1, id_tui_2);
        assert_ne!(id_web_1, id_web_2);

        // release-manifest.json overrides the fallback digest.
        std::fs::write(
            dir.path().join("release-manifest.json"),
            r#"{
                "schema_version": 1,
                "version": "0.65.0",
                "frontend": {
                    "tui_build_id": "0.65.0-aaaaaaaaaaaa",
                    "tui_web_build_id": "0.65.0-bbbbbbbbbbbb"
                }
            }"#,
        )
        .unwrap();
        assert_eq!(
            compute_tui_build_id_from_root(dir.path()).as_deref(),
            Some("0.65.0-aaaaaaaaaaaa")
        );
        assert_eq!(
            compute_tui_web_build_id_from_root(dir.path()).as_deref(),
            Some("0.65.0-bbbbbbbbbbbb")
        );
    }
}
