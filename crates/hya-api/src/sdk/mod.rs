//! Typed HTTP/SSE SDK for the hya v2 API (`/v2`).
mod mirror;
use crate::v2::{self as pb, respond_interaction_request::Response as Ir};
use eventsource_stream::Eventsource;
use futures::{Stream, StreamExt};
pub use mirror::SessionMirror;
use reqwest::{Client as Http, Method};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{pin::Pin, time::Duration};

const NB: Option<&()> = None;
type CRes<T> = Result<T, ClientError>;
type SRes<T> = Result<T, SdkError>;
type FrameStream = Pin<Box<dyn Stream<Item = SRes<pb::StreamFrame>> + Send>>;

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("http: {0}")]
    Http(#[from] reqwest::Error),
    #[error("api: {code}: {message}")]
    Api { code: String, message: String },
    #[error("decode: {0}")]
    Decode(#[from] serde_json::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum SdkError {
    #[error("http: {0}")]
    Http(#[from] reqwest::Error),
    #[error("api {code}: {message}")]
    Api { code: String, message: String },
    #[error("stream decode: {0}")]
    StreamDecode(#[from] serde_json::Error),
    #[error("stream: {0}")]
    Stream(String),
}

impl From<ClientError> for SdkError {
    fn from(e: ClientError) -> Self {
        match e {
            ClientError::Http(e) => Self::Http(e),
            ClientError::Api { code, message } => Self::Api { code, message },
            ClientError::Decode(e) => Self::StreamDecode(e),
        }
    }
}

struct Tx(
    String,
    Http,
    Option<Duration>,
    Option<reqwest::header::HeaderValue>,
);

impl Tx {
    async fn send<R: DeserializeOwned>(
        &self,
        m: Method,
        p: &str,
        q: Option<&str>,
        b: Option<&impl Serialize>,
        unb: bool,
    ) -> CRes<R> {
        let u = match q {
            Some(q) => format!("{}{p}?{q}", self.0),
            None => format!("{}{p}", self.0),
        };
        let mut r = self.1.request(m, u);
        if p.starts_with("/v2/remote/")
            && let Some(v) = &self.3
        {
            r = r.header("x-hya-remote-unlock", v);
        }
        if !unb && let Some(t) = self.2 {
            r = r.timeout(t);
        }
        let resp = if let Some(b) = b { r.json(b) } else { r }.send().await?;
        let (st, bytes) = (resp.status(), resp.bytes().await?);
        if !st.is_success() {
            return Err(parse_err(st, &bytes));
        }
        Ok(serde_json::from_slice(if bytes.is_empty() {
            b"null"
        } else {
            &bytes
        })?)
    }

    async fn wait_turn(&self, s: &str, turn: &str, ms: u128) -> CRes<pb::TurnInfo> {
        let p = format!("/v2/sessions/{}/turns/{}/wait", enc(s), enc(turn));
        self.send(
            Method::POST,
            &p,
            Some(&format!("timeoutMs={}", ms.min(600_000))),
            NB,
            true,
        )
        .await
    }

    async fn prompt(&self, s: &str, text: impl Into<String>) -> CRes<pb::TurnInfo> {
        let pt = pb::PromptTurn {
            text: text.into(),
            ..Default::default()
        };
        let kind = Some(pb::create_turn_request::Kind::Prompt(pt));
        let req = pb::CreateTurnRequest {
            session: s.into(),
            kind,
            await_background_work: false,
            client_message_id: None,
        };
        let p = format!("/v2/sessions/{}/turns", enc(s));
        let r: pb::CreateTurnResponse =
            self.send(Method::POST, &p, None, Some(&req), false).await?;
        let id = r.turn.map(|t| t.id).filter(|i| !i.is_empty());
        let id = id
            .ok_or_else(|| api_err("invalid_response", "create turn response missing a turn ID"))?;
        self.wait_turn(s, &id, 120_000).await
    }

    async fn get<R: DeserializeOwned>(&self, p: &str, q: Option<&str>) -> CRes<R> {
        self.send(Method::GET, p, q, NB, false).await
    }

    async fn supports_steering(&self) -> bool {
        self.get::<pb::GetHealthResponse>("/v2/health", None)
            .await
            .is_ok_and(|h| {
                h.capabilities
                    .iter()
                    .any(|c| c == crate::CAPABILITY_STEERING)
            })
    }

    async fn steer_turn_request(&self, r: &pb::SteerTurnRequest) -> CRes<pb::SteerTurnResponse> {
        let p = format!(
            "/v2/sessions/{}/turns/{}/steer",
            enc(&r.session),
            enc(&r.turn)
        );
        // The daemon answers once it applies the input, which can wait for a
        // settling turn; a timeout would report an input as failed and apply it.
        self.send(Method::POST, &p, None, Some(r), true).await
    }

    async fn respond(
        &self,
        id: &str,
        r: &pb::RespondInteractionRequest,
        bad: bool,
        err: (&str, &str),
    ) -> CRes<pb::RespondInteractionResponse> {
        if bad {
            return Err(api_err(err.0, err.1));
        }
        let p = format!("/v2/interactions/{}/respond", enc(id));
        self.send(Method::POST, &p, None, Some(r), false).await
    }

    async fn respond_permission_group(
        &self,
        i: &pb::Interaction,
        r: pb::PermissionGroupResponse,
    ) -> CRes<pb::RespondInteractionResponse> {
        let req = pb::RespondInteractionRequest {
            request: i.id.clone(),
            response: Some(Ir::PermissionGroup(r)),
        };
        let err = (
            "failed_precondition",
            "interaction does not advertise grouped approvals",
        );
        self.respond(&i.id, &req, i.group.is_none(), err).await
    }
}

fn api_err(c: &str, m: &str) -> ClientError {
    ClientError::Api {
        code: c.into(),
        message: m.into(),
    }
}

fn parse_err(st: reqwest::StatusCode, bytes: &[u8]) -> ClientError {
    let parsed = serde_json::from_slice::<Value>(bytes).ok().and_then(|v| {
        Some((
            v["error"]["code"].as_str()?.into(),
            v["error"]["message"].as_str()?.into(),
        ))
    });
    let (code, message) = parsed.unwrap_or_else(|| {
        let m = format!("{st}: {}", String::from_utf8_lossy(bytes));
        (st.as_u16().to_string(), m.trim_end().into())
    });
    ClientError::Api { code, message }
}

fn broute(sess: Option<&str>, b: &str, p: &str) -> String {
    let (rel, b) = (p.trim_start_matches('/'), enc(b));
    match sess {
        Some(s) => format!("/v2/sessions/{}/bundles/{b}/{rel}", enc(s)),
        None => format!("/v2/bundles/{b}/api/{rel}"),
    }
}

fn jq(ps: impl IntoIterator<Item = Option<String>>) -> Option<String> {
    let v: Vec<_> = ps.into_iter().flatten().collect();
    (!v.is_empty()).then(|| v.join("&"))
}

fn pq(p: &pb::PageRequest) -> String {
    format!("page.cursor={}&page.limit={}", enc(&p.cursor), p.limit)
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).into()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

macro_rules! rest {
    (@q) => { None::<String> };
    (@q $q:expr) => { $q };
    (@b) => { NB };
    (@b $b:expr) => { Some($b) };
    (@ret $r:ident) => { $r };
    (@ret $r:ident : $ty:ty, drop) => {{ let _: $ty = $r; }};
    (@ret $r:ident : $ty:ty, field.$f:ident) => {{ let r: $ty = $r; r.$f }};
    (@ret $r:ident : $ty:ty, opt.$f:ident) => {{ let r: $ty = $r; r.$f.unwrap_or_default() }};
    ($tx:tt, $err:ty; $(
        $name:ident($($a:ident: $t:ty),*) -> $ret:ty : $m:ident $path:expr $(, q = $q:expr)? $(, b = $b:expr)? $(=> $ty:ty, $op:ident $(.$f:ident)?)?;
    )*) => {$(
        pub async fn $name(&self, $($a: $t),*) -> Result<$ret, $err> {
            let q: Option<String> = rest!(@q $($q)?);
            let r = self.$tx.send(Method::$m, AsRef::<str>::as_ref(&$path), q.as_deref(), rest!(@b $($b)?), false).await?;
            Ok(rest!(@ret r $(: $ty, $op $(.$f)?)?))
        }
    )*};
}

macro_rules! bundle_api {
    (session $tx:tt, $err:ty; $($name:ident => $unb:literal;)*) => {$(
        pub async fn $name(&self, id: &str, b: &str, m: Method, p: &str, q: Option<&str>, body: Option<&Value>) -> Result<Value, $err> {
            self.$tx.send(m, &broute(Some(id), b, p), q, body, $unb).await.map_err(Into::into)
        }
    )*};
    (global $tx:tt, $err:ty, $use_dq:literal; $($name:ident => $unb:literal;)*) => {$(
        pub async fn $name(&self, b: &str, m: Method, p: &str, q: Option<&str>, body: Option<&Value>) -> Result<Value, $err> {
            let dq = ($use_dq && q.is_none()).then(|| self.dq()).flatten();
            self.$tx.send(m, &broute(None, b, p), q.or(dq.as_deref()), body, $unb).await.map_err(Into::into)
        }
    )*};
}

pub struct Client(Tx);

impl Client {
    #[must_use]
    pub fn new(base: impl Into<String>) -> Self {
        Self::with_http_client(base, Http::new())
    }

    #[must_use]
    pub fn with_http_client(base: impl Into<String>, http: Http) -> Self {
        Self(Tx(base.into(), http, None, None))
    }

    fn dq(&self) -> Option<String> {
        None
    }

    pub async fn prompt_text(&self, s: &str, t: impl Into<String>) -> CRes<pb::TurnInfo> {
        self.0.prompt(s, t).await
    }

    pub async fn wait_turn_request(&self, r: &pb::WaitTurnRequest) -> CRes<pb::TurnInfo> {
        self.0
            .wait_turn(&r.session, &r.turn, u128::from(r.timeout_ms))
            .await
    }

    /// Whether the daemon advertises `Turn.SteerTurn`. Transport failures and
    /// older daemons report `false`.
    pub async fn supports_steering(&self) -> bool {
        self.0.supports_steering().await
    }

    pub async fn respond_interaction(
        &self,
        id: &str,
        r: &pb::RespondInteractionRequest,
    ) -> CRes<pb::RespondInteractionResponse> {
        let bad = matches!(r.response, Some(Ir::PermissionGroup(_)));
        let err = (
            "invalid_argument",
            "use Sdk::respond_permission_group with an Interaction",
        );
        self.0.respond(id, r, bad, err).await
    }

    pub async fn respond_permission_group(
        &self,
        i: &pb::Interaction,
        r: pb::PermissionGroupResponse,
    ) -> CRes<pb::RespondInteractionResponse> {
        self.0.respond_permission_group(i, r).await
    }

    bundle_api! { session 0, ClientError; invoke_session_bundle_api => false; }
    bundle_api! { global 0, ClientError, false; invoke_global_bundle_api => false; }

    rest! { 0, ClientError;
        create_session(r: &pb::CreateSessionRequest) -> pb::CreateSessionResponse : POST "/v2/sessions", b = r;
        list_projects() -> pb::ListProjectsResponse : GET "/v2/projects";
        get_project(p: &str) -> pb::ProjectInfo : GET format!("/v2/projects/{}", enc(p));
        create_project(r: &pb::CreateProjectRequest) -> pb::ProjectInfo : POST "/v2/projects", b = r;
        update_project(r: &pb::UpdateProjectRequest) -> pb::ProjectInfo : PATCH format!("/v2/projects/{}", enc(&r.project)), b = r;
        delete_project(p: &str) -> pb::DeleteProjectResponse : DELETE format!("/v2/projects/{}", enc(p));
        resolve_project(p: &str) -> pb::ResolveProjectResponse : GET "/v2/projects/resolve", q = Some(format!("path={}", enc(p)));
        ensure_project_for_path(p: &str) -> pb::EnsureProjectForPathResponse : POST "/v2/projects/ensure", b = &pb::EnsureProjectForPathRequest { path: p.into() };
        list_sessions() -> pb::ListSessionsResponse : GET "/v2/sessions";
        list_project_sessions(p: &str) -> pb::ListSessionsResponse : GET "/v2/sessions", q = Some(format!("projectId={}", enc(p)));
        get_session(id: &str) -> pb::SessionInfo : GET format!("/v2/sessions/{}", enc(id));
        create_turn_request(r: &pb::CreateTurnRequest) -> pb::CreateTurnResponse : POST format!("/v2/sessions/{}/turns", enc(&r.session)), b = r;
        get_turn(id: &str, turn: &str) -> pb::TurnInfo : GET format!("/v2/sessions/{}/turns/{}", enc(id), enc(turn));
        cancel_turn_request(r: &pb::CancelTurnRequest) -> pb::TurnInfo : POST format!("/v2/sessions/{}/turns/{}/cancel", enc(&r.session), enc(&r.turn)), b = r;
        steer_turn_request(r: &pb::SteerTurnRequest) -> pb::SteerTurnResponse : POST format!("/v2/sessions/{}/turns/{}/steer", enc(&r.session), enc(&r.turn)), b = r;
        list_events_request(r: &pb::ListEventsRequest) -> pb::ListEventsResponse : GET format!("/v2/sessions/{}/events", enc(&r.session)), q = jq([(r.since_seq != 0).then(|| format!("sinceSeq={}", r.since_seq)), (r.limit != 0).then(|| format!("limit={}", r.limit)), r.include_raw.then(|| "includeRaw=true".into())]);
        list_session_grants_request(r: &pb::ListSessionGrantsRequest) -> pb::ListSessionGrantsResponse : GET "/v2/permissions/grants", q = jq([Some(format!("session={}", enc(&r.session))), r.page.as_ref().map(pq)]);
        revoke_session_grant_request(r: &pb::RevokeSessionGrantRequest) -> pb::RevokeSessionGrantResponse : DELETE format!("/v2/permissions/grants/{}", enc(&r.grant)), q = Some(format!("session={}", enc(&r.session)));
        list_interaction_members(r: &pb::ListInteractionMembersRequest) -> pb::ListInteractionMembersResponse : GET format!("/v2/interactions/{}/members", enc(&r.request)), q = r.page.as_ref().map(pq);
        list_interactions_request(r: &pb::ListInteractionsRequest) -> pb::ListInteractionsResponse : GET "/v2/interactions", q = jq([(!r.session.is_empty()).then(|| format!("session={}", enc(&r.session))), (r.r#type != 0).then(|| format!("type={}", r.r#type().as_str_name())), r.page.as_ref().map(pq)]);
        list_interactions(k: Option<pb::InteractionType>) -> Vec<pb::Interaction> : GET "/v2/interactions", q = k.filter(|k| *k != pb::InteractionType::Unspecified).map(|k| format!("type={}", k.as_str_name())) => pb::ListInteractionsResponse, field.interactions;
        list_bundle_apis(sess: Option<&str>, dir: Option<&str>) -> pb::ListBundleApisResponse : GET "/v2/bundle-apis", q = jq([sess.map(|v| format!("session={}", enc(v))), dir.map(|v| format!("directory={}", enc(v)))]);
        list_bus_mounts(sess: Option<&str>, dir: Option<&str>, kind: Option<&str>, conflicts_only: bool) -> pb::ListMountsResponse : GET "/v2/bus/mounts", q = jq([sess.map(|v| format!("session={}", enc(v))), dir.map(|v| format!("directory={}", enc(v))), kind.map(|v| format!("kind={}", enc(v))), conflicts_only.then(|| "conflictsOnly=true".into())]);
        inspect_bus_mount(point: &str, sess: Option<&str>, dir: Option<&str>) -> pb::InspectMountResponse : GET format!("/v2/bus/mounts/{}", enc(point)), q = jq([sess.map(|v| format!("session={}", enc(v))), dir.map(|v| format!("directory={}", enc(v)))]);
        set_tool_priority(r: &pb::SetToolPriorityRequest) -> pb::SetToolPriorityResponse : PUT "/v2/bus/priority", b = r;
        list_bus_conflicts(sess: Option<&str>, dir: Option<&str>) -> pb::ListConflictsResponse : GET "/v2/bus/conflicts", q = jq([sess.map(|v| format!("session={}", enc(v))), dir.map(|v| format!("directory={}", enc(v)))]);
        reload_server(r: &pb::ReloadServerRequest) -> pb::ReloadServerResponse : POST "/v2/server:reload", b = r;
        reload_session(r: &pb::ReloadSessionRequest) -> pb::ReloadSessionResponse : POST format!("/v2/sessions/{}/reload", enc(&r.session)), b = r;
        check_update(r: &pb::CheckUpdateRequest) -> pb::CheckUpdateResponse : GET "/v2/system/update/check", q = jq([(!r.version.is_empty()).then(|| format!("version={}", enc(&r.version))), (!r.bundles_mode.is_empty()).then(|| format!("bundlesMode={}", enc(&r.bundles_mode)))]);
        apply_update(r: &pb::ApplyUpdateRequest) -> pb::ApplyUpdateResponse : POST "/v2/system/update:apply", b = r;
        rollback_update(r: &pb::RollbackUpdateRequest) -> pb::RollbackUpdateResponse : POST "/v2/system/update:rollback", b = r;
    }
}

mod remote;
/// Endpoint returned by a supervised `hya remote bridge --json` child.
/// This type intentionally has no debug or serialization implementation.
pub struct RemoteTarget {
    base: String,
    http: Http,
}

pub struct Sdk(String, Tx);

impl Sdk {
    #[must_use]
    pub fn new(base: impl Into<String>, dir: impl Into<String>) -> Self {
        Self(dir.into(), Tx(base.into(), Http::new(), None, None))
    }

    pub fn for_local_daemon(base: impl Into<String>, dir: impl Into<String>) -> SRes<Self> {
        let http = Http::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .build()?;
        Ok(Self(
            dir.into(),
            Tx(base.into(), http, Some(Duration::from_secs(30)), None),
        ))
    }

    #[must_use]
    pub fn directory(&self) -> &str {
        &self.0
    }

    fn dq(&self) -> Option<String> {
        (!self.0.is_empty()).then(|| format!("directory={}", enc(&self.0)))
    }

    pub async fn prompt(&self, s: &str, t: impl Into<String>) -> SRes<pb::TurnInfo> {
        Ok(self.1.prompt(s, t).await?)
    }

    pub async fn wait_turn(&self, id: &str, turn: &str, to: Duration) -> SRes<pb::TurnInfo> {
        Ok(self.1.wait_turn(id, turn, to.as_millis()).await?)
    }

    /// Whether the bound daemon advertises `Turn.SteerTurn` (capability
    /// `steering` on `GetHealth`). Older daemons and transport failures report
    /// `false`.
    pub async fn supports_steering(&self) -> bool {
        self.1.supports_steering().await
    }

    /// Deliver a user steer into the active target turn. Never creates a turn;
    /// inspect `outcome` (`injected`, `noActiveTurn`, `turnMismatch`,
    /// `notSteerable`) before waiting for updates. While the session is being
    /// deleted or the daemon shuts down this fails with `session_busy`; a
    /// recorded `client_message_id` still replays its receipt.
    pub async fn steer_turn(&self, r: &pb::SteerTurnRequest) -> SRes<pb::SteerTurnResponse> {
        Ok(self.1.steer_turn_request(r).await?)
    }

    pub async fn compact_session(&self, id: &str) -> SRes<pb::CompactSessionResponse> {
        let path = format!("/v2/sessions/{}/compact", enc(id));
        let body = pb::CompactSessionRequest {
            session: id.into(),
            ..Default::default()
        };
        Ok(self
            .1
            .send(Method::POST, &path, None, Some(&body), true)
            .await?)
    }

    /// Refreshes the bundle catalog. Not bounded by the local-daemon request
    /// timeout: preparing a generation starts bundle processes.
    pub async fn refresh_bundles(
        &self,
        r: &pb::RefreshBundlesRequest,
    ) -> SRes<pb::RefreshBundlesResponse> {
        Ok(self
            .1
            .send(Method::POST, "/v2/bundles:refresh", None, Some(r), true)
            .await?)
    }

    /// Installs a `.hyabundle` from a path on the server's machine. Not
    /// bounded by the local-daemon request timeout: the install runs the
    /// bundle's self-check and a catalog refresh.
    pub async fn install_bundle(&self, r: &pb::InstallBundleRequest) -> SRes<pb::BundleChange> {
        Ok(self
            .1
            .send(Method::POST, "/v2/bundles:install", None, Some(r), true)
            .await?)
    }

    /// Each registry has its own request timeout. Wait for the results from
    /// all registries, including partial results when one is unavailable.
    pub async fn search_registry_bundles(
        &self,
        query: &str,
        registry: &str,
    ) -> SRes<pb::SearchRegistryBundlesResponse> {
        let q = jq([
            (!query.is_empty()).then(|| format!("query={}", enc(query))),
            (!registry.is_empty()).then(|| format!("registry={}", enc(registry))),
        ]);
        Ok(self
            .1
            .send(Method::GET, "/v2/registry-bundles", q.as_deref(), NB, true)
            .await?)
    }

    /// Installs a bundle from the bundle registries. Not bounded by the
    /// local-daemon request timeout: it downloads archives and runs the
    /// install's self-checks and a catalog refresh.
    pub async fn install_registry_bundle(
        &self,
        r: &pb::InstallRegistryBundleRequest,
    ) -> SRes<pb::BundleChange> {
        let path = "/v2/bundles:install-from-registry";
        Ok(self.1.send(Method::POST, path, None, Some(r), true).await?)
    }

    /// Installs or updates several bundles from the registries in one
    /// batch and one refresh. Not bounded by the local-daemon request
    /// timeout, for the same reasons as [`Self::install_registry_bundle`].
    pub async fn update_bundles(&self, r: &pb::UpdateBundlesRequest) -> SRes<pb::BundlesUpdate> {
        Ok(self
            .1
            .send(Method::POST, "/v2/bundles:update", None, Some(r), true)
            .await?)
    }

    pub async fn bootstrap(&self) -> SRes<pb::Bootstrap> {
        Ok(self.1.get("/v2/bootstrap", self.dq().as_deref()).await?)
    }

    pub async fn list_bundle_apis(&self, sess: Option<&str>) -> SRes<pb::ListBundleApisResponse> {
        let q = jq([sess.map(|v| format!("session={}", enc(v))), self.dq()]);
        Ok(self.1.get("/v2/bundle-apis", q.as_deref()).await?)
    }

    pub async fn list_bus_mounts(
        &self,
        sess: Option<&str>,
        kind: Option<&str>,
        conflicts_only: bool,
    ) -> SRes<pb::ListMountsResponse> {
        let q = jq([
            sess.map(|v| format!("session={}", enc(v))),
            self.dq(),
            kind.map(|v| format!("kind={}", enc(v))),
            conflicts_only.then(|| "conflictsOnly=true".into()),
        ]);
        Ok(self.1.get("/v2/bus/mounts", q.as_deref()).await?)
    }

    pub async fn inspect_bus_mount(
        &self,
        point: &str,
        sess: Option<&str>,
    ) -> SRes<pb::InspectMountResponse> {
        let q = jq([sess.map(|v| format!("session={}", enc(v))), self.dq()]);
        let path = format!("/v2/bus/mounts/{}", enc(point));
        Ok(self.1.get(&path, q.as_deref()).await?)
    }

    pub async fn list_bus_conflicts(&self, sess: Option<&str>) -> SRes<pb::ListConflictsResponse> {
        let q = jq([sess.map(|v| format!("session={}", enc(v))), self.dq()]);
        Ok(self.1.get("/v2/bus/conflicts", q.as_deref()).await?)
    }

    bundle_api! { session 1, SdkError; invoke_session_bundle_api => false; invoke_session_bundle_api_unbounded => true; }
    bundle_api! { global 1, SdkError, true; invoke_global_bundle_api => false; invoke_global_bundle_api_unbounded => true; }

    /// Check for a pending permission or question in this session, even when
    /// other sessions fill the first page of the daemon's interaction list.
    pub async fn has_pending_interactions(&self, session: &str) -> SRes<bool> {
        let query = format!("session={}&page.limit=1", enc(session));
        let page: pb::ListInteractionsResponse =
            self.1.get("/v2/interactions", Some(&query)).await?;
        Ok(!page.interactions.is_empty())
    }

    pub async fn respond_interaction(&self, id: &str, r: Ir) -> SRes<bool> {
        let bad = matches!(r, Ir::PermissionGroup(_));
        let req = pb::RespondInteractionRequest {
            request: id.into(),
            response: Some(r),
        };
        let err = (
            "invalid_argument",
            "use respond_permission_group with an Interaction",
        );
        Ok(self.1.respond(id, &req, bad, err).await?.applied)
    }

    pub async fn respond_permission_group(
        &self,
        i: &pb::Interaction,
        r: pb::PermissionGroupResponse,
    ) -> SRes<bool> {
        Ok(self.1.respond_permission_group(i, r).await?.applied)
    }

    pub async fn stream_session(&self, id: &str, since: u64) -> SRes<FrameStream> {
        self.stream_session_with_descendants(id, since, false).await
    }

    pub async fn stream_session_with_descendants(
        &self,
        id: &str,
        since: u64,
        include_descendants: bool,
    ) -> SRes<FrameStream> {
        let base = &self.1.0;
        let u = if include_descendants {
            format!(
                "{base}/v2/sessions/{}/events/stream?sinceSeq={since}&includeDescendants=true",
                enc(id)
            )
        } else {
            format!(
                "{base}/v2/sessions/{}/events/stream?sinceSeq={since}",
                enc(id)
            )
        };
        self.stream_url(u).await
    }

    /// Fetch every pending interaction across all pages of `/v2/interactions`.
    pub async fn list_all_interactions(&self) -> SRes<Vec<pb::Interaction>> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut cursor = String::new();
        loop {
            let page = self
                .list_interactions_page(&pb::PageRequest { cursor, limit: 0 })
                .await?;
            out.extend(page.interactions);
            let Some(info) = page.page.filter(|p| p.has_more) else {
                return Ok(out);
            };
            cursor = info.next_cursor;
            if cursor.is_empty() || !seen.insert(cursor.clone()) {
                return Err(
                    api_err("invalid_response", "interaction cursor did not advance").into(),
                );
            }
        }
    }

    /// Subscribe to the same target (and credential) as unary calls.
    pub async fn stream_global(&self, interactions_only: bool) -> SRes<FrameStream> {
        self.stream_url(format!(
            "{}/v2/events/stream?interactionsOnly={interactions_only}",
            self.1.0
        ))
        .await
    }

    async fn stream_url(&self, u: String) -> SRes<FrameStream> {
        let resp = self.1.1.get(u).send().await?.error_for_status()?;
        let s = resp
            .bytes_stream()
            .eventsource()
            .filter_map(|ev| async move {
                match ev {
                    Ok(e) if e.event == "error" || e.data.is_empty() => None,
                    Ok(e) => Some(
                        serde_json::from_slice(e.data.as_bytes()).map_err(SdkError::StreamDecode),
                    ),
                    Err(e) => Some(Err(SdkError::Stream(e.to_string()))),
                }
            });
        Ok(Box::pin(s))
    }

    rest! { 1, SdkError;
        set_model_effort_preference(r: &pb::SetModelEffortPreferenceRequest) -> pb::ModelEffortPreference : PUT format!("/v2/model-effort-preferences/{}/{}",enc(&r.provider_id),enc(&r.model_id)), b = r;
        set_agent_effort(r: &pb::SetAgentEffortRequest) -> pb::AgentEffort : PUT format!("/v2/agent-efforts/{}",enc(&r.agent_id)), b = r;
        create_session(r: pb::CreateSessionRequest) -> pb::SessionInfo : POST "/v2/sessions", b = &r => pb::CreateSessionResponse, opt.session;
        get_session(id: &str) -> pb::SessionInfo : GET format!("/v2/sessions/{}", enc(id));
        list_sessions(p: Option<pb::PageRequest>) -> pb::ListSessionsResponse : GET "/v2/sessions", q = p.as_ref().map(pq);
        list_project_sessions(pr: &str, p: Option<pb::PageRequest>) -> pb::ListSessionsResponse : GET "/v2/sessions", q = jq([Some(format!("projectId={}", enc(pr))), p.as_ref().map(pq)]);
        list_sessions_request(r: &pb::ListSessionsRequest) -> pb::ListSessionsResponse : GET "/v2/sessions", q = jq([(!r.parent.is_empty()).then(|| format!("parent={}", enc(&r.parent))), r.page.as_ref().map(pq), r.include_archived.then(|| "includeArchived=true".into()), r.archived_only.then(|| "archivedOnly=true".into()), (!r.project_id.is_empty()).then(|| format!("projectId={}", enc(&r.project_id)))]);
        list_projects() -> Vec<pb::ProjectInfo> : GET "/v2/projects" => pb::ListProjectsResponse, field.projects;
        get_project(p: &str) -> pb::ProjectInfo : GET format!("/v2/projects/{}", enc(p));
        create_project(name: &str, roots: Vec<String>) -> pb::ProjectInfo : POST "/v2/projects", b = &pb::CreateProjectRequest { name: name.into(), roots };
        update_project(r: pb::UpdateProjectRequest) -> pb::ProjectInfo : PATCH format!("/v2/projects/{}", enc(&r.project)), b = &r;
        delete_project(p: &str) -> () : DELETE format!("/v2/projects/{}", enc(p)) => pb::DeleteProjectResponse, drop;
        resolve_project(p: &str) -> Option<pb::ProjectInfo> : GET "/v2/projects/resolve", q = Some(format!("path={}", enc(p))) => pb::ResolveProjectResponse, field.project;
        ensure_project_for_path(p: &str) -> pb::EnsureProjectForPathResponse : POST "/v2/projects/ensure", b = &pb::EnsureProjectForPathRequest { path: p.into() };
        create_turn(id: &str, kind: pb::create_turn_request::Kind) -> pb::TurnInfo : POST format!("/v2/sessions/{}/turns", enc(id)), b = &pb::CreateTurnRequest { session: id.into(), kind: Some(kind), await_background_work: false, client_message_id: None } => pb::CreateTurnResponse, opt.turn;
        create_turn_request(r: &pb::CreateTurnRequest) -> pb::TurnInfo : POST format!("/v2/sessions/{}/turns", enc(&r.session)), b = r => pb::CreateTurnResponse, opt.turn;
        list_messages(id: &str) -> pb::ListMessagesResponse : GET format!("/v2/sessions/{}/messages", enc(id));
        list_messages_page(id: &str, p: &pb::PageRequest) -> pb::ListMessagesResponse : GET format!("/v2/sessions/{}/messages", enc(id)), q = Some(pq(p));
        list_messages_tail(id: &str, tail: u32, before: Option<&str>) -> pb::ListMessagesResponse : GET format!("/v2/sessions/{}/messages", enc(id)), q = jq([(tail > 0).then(|| format!("tail={tail}")), before.filter(|b| !b.is_empty()).map(|b| format!("before={}", enc(b)))]);
        fork_session(id: &str) -> pb::SessionInfo : POST format!("/v2/sessions/{}/fork", enc(id)), b = &pb::ForkSessionRequest { session: id.into(), ..Default::default() } => pb::ForkSessionResponse, opt.session;
        delete_session(id: &str) -> () : DELETE format!("/v2/sessions/{}", enc(id)) => pb::DeleteSessionResponse, drop;
        list_models(p: &pb::PageRequest) -> pb::ListModelsResponse : GET "/v2/models", q = Some(pq(p));
        list_session_commands(id: &str, p: &pb::PageRequest) -> pb::ListCommandsResponse : GET "/v2/commands", q = Some(format!("session={}&{}", enc(id), pq(p)));
        list_session_permission_modes(id: &str) -> pb::ListPermissionModesResponse : GET "/v2/permission-modes", q = Some(format!("session={}", enc(id)));
        todo(id: &str) -> pb::TodoList : GET format!("/v2/sessions/{}/todo", enc(id));
        list_events(id: &str, since: u64) -> pb::ListEventsResponse : GET format!("/v2/sessions/{}/events", enc(id)), q = Some(format!("sinceSeq={since}"));
        list_raw_events(id: &str, since: u64) -> pb::ListEventsResponse : GET format!("/v2/sessions/{}/events", enc(id)), q = Some(format!("sinceSeq={since}&includeRaw=true"));
        update_session(r: pb::UpdateSessionRequest) -> pb::SessionInfo : PATCH format!("/v2/sessions/{}", enc(&r.session)), b = &r;
        cancel_turn(id: &str, turn: &str) -> pb::TurnInfo : POST format!("/v2/sessions/{}/turns/{}/cancel", enc(id), enc(turn));
        cancel_matching_turn(id: &str, turn: &str) -> pb::TurnInfo : POST format!("/v2/sessions/{}/turns/{}/cancel", enc(id), enc(turn)), b = &serde_json::json!({"onlyIfCurrent": true});
        list_interactions() -> Vec<pb::Interaction> : GET "/v2/interactions" => pb::ListInteractionsResponse, field.interactions;
        list_interactions_page(p: &pb::PageRequest) -> pb::ListInteractionsResponse : GET "/v2/interactions", q = Some(pq(p));
        list_interaction_members(id: &str, p: &pb::PageRequest) -> pb::ListInteractionMembersResponse : GET format!("/v2/interactions/{}/members", enc(id)), q = Some(pq(p));
        list_session_grants(id: &str, p: &pb::PageRequest) -> pb::ListSessionGrantsResponse : GET "/v2/permissions/grants", q = Some(format!("session={}&{}", enc(id), pq(p)));
        revoke_session_grant(id: &str, g: &str) -> bool : DELETE format!("/v2/permissions/grants/{}", enc(g)), q = Some(format!("session={}", enc(id))) => pb::RevokeSessionGrantResponse, field.revoked;
        set_tool_priority(r: &pb::SetToolPriorityRequest) -> pb::SetToolPriorityResponse : PUT "/v2/bus/priority", b = r;
        get_settings() -> pb::SettingsState : GET "/v2/settings";
        update_settings(r: pb::UpdateSettingsRequest) -> pb::SettingsState : PATCH "/v2/settings", b = &r;
        list_providers() -> pb::ListProvidersResponse : GET "/v2/providers";
        get_provider(id: &str) -> pb::ProviderInfo : GET format!("/v2/providers/{}", enc(id));
        upsert_provider(r: pb::UpsertProviderRequest) -> pb::ProviderUpdate : PUT format!("/v2/providers/{}", enc(&r.provider_id)), b = &r;
        refresh_provider(id: &str) -> pb::ProviderUpdate : POST format!("/v2/providers/{}/refresh", enc(id)), b = &pb::RefreshProviderRequest { provider_id: id.into(), ..Default::default() };
        remove_provider(id: &str) -> pb::RemoveProviderResponse : DELETE format!("/v2/providers/{}", enc(id));
        test_provider_model(id: &str, model: &str) -> pb::TestProviderModelResponse : POST format!("/v2/providers/{}/test", enc(id)), b = &pb::TestProviderModelRequest { provider_id: id.into(), model_id: model.into(), ..Default::default() };
        set_provider_api_key(id: &str, key: &str) -> pb::SetProviderAuthResponse : PUT format!("/v2/auth/{}", enc(id)), b = &pb::SetProviderAuthRequest { provider_id: id.into(), secret: Some(pb::set_provider_auth_request::Secret::ApiKey(key.into())), ..Default::default() };
        remove_provider_auth(id: &str) -> pb::RemoveProviderAuthResponse : DELETE format!("/v2/auth/{}", enc(id));
        list_provider_types() -> pb::ListProviderTypesResponse : GET "/v2/auth/provider-types";
        start_provider_login(r: pb::StartProviderLoginRequest) -> pb::ProviderLogin : POST "/v2/auth/logins", b = &r;
        get_provider_login(id: &str, after: u64, wait_ms: u64) -> pb::ProviderLogin : GET format!("/v2/auth/logins/{}", enc(id)), q = Some(format!("after={after}&waitMs={wait_ms}"));
        answer_provider_login(id: &str, values: std::collections::HashMap<String, String>) -> pb::ProviderLogin : POST format!("/v2/auth/logins/{}/answer", enc(id)), b = &pb::AnswerProviderLoginRequest { login_id: id.into(), values };
        cancel_provider_login(id: &str) -> pb::ProviderLogin : POST format!("/v2/auth/logins/{}/cancel", enc(id)), b = &pb::CancelProviderLoginRequest { login_id: id.into() };
        list_bundles(dir: &str) -> pb::ListBundlesResponse : GET "/v2/bundles", q = (!dir.is_empty()).then(|| format!("directory={}", enc(dir)));
        uninstall_bundle(r: pb::UninstallBundleRequest) -> pb::BundleChange : POST "/v2/bundles:uninstall", b = &r;
        set_bundle_enabled(r: pb::SetBundleEnabledRequest) -> pb::BundleChange : POST "/v2/bundles:set-enabled", b = &r;
        list_bundle_registries() -> pb::ListBundleRegistriesResponse : GET "/v2/bundle-registries";
        add_bundle_registry(name: &str, url: &str) -> pb::BundleRegistryInfo : PUT format!("/v2/bundle-registries/{}", enc(name)), b = &pb::AddBundleRegistryRequest { name: name.into(), url: url.into() };
        remove_bundle_registry(name: &str) -> pb::RemoveBundleRegistryResponse : DELETE format!("/v2/bundle-registries/{}", enc(name));
        reload_server(r: &pb::ReloadServerRequest) -> pb::ReloadServerResponse : POST "/v2/server:reload", b = r;
        reload_session(r: &pb::ReloadSessionRequest) -> pb::ReloadSessionResponse : POST format!("/v2/sessions/{}/reload", enc(&r.session)), b = r;
        check_update(r: &pb::CheckUpdateRequest) -> pb::CheckUpdateResponse : GET "/v2/system/update/check", q = jq([(!r.version.is_empty()).then(|| format!("version={}", enc(&r.version))), (!r.bundles_mode.is_empty()).then(|| format!("bundlesMode={}", enc(&r.bundles_mode)))]);
        apply_update(r: &pb::ApplyUpdateRequest) -> pb::ApplyUpdateResponse : POST "/v2/system/update:apply", b = r;
        rollback_update(r: &pb::RollbackUpdateRequest) -> pb::RollbackUpdateResponse : POST "/v2/system/update:rollback", b = r;
    }
}
