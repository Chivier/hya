//! MCP configuration and session leases shared by HTTP and gRPC.
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use axum::extract::{Path as AxumPath, State};
use axum::http::{Extensions, HeaderMap};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use futures::{Stream, StreamExt, stream};
use hya_api::v2 as pb;
use hya_native_v3_wire::domain::SessionId;
use serde_json::json;
use tokio::net::UnixStream;

use crate::engine::{
    RuntimeSource, RuntimeSourceExport, RuntimeSourceId, RuntimeSourceKind, SessionEngine,
};
use crate::plugin::mcp::{
    McpClient, McpServerConfig, McpStatus, PreparedMcpServer, bridge, manager,
};
use crate::server::{ServerState, SharedState, lock};
use crate::tool::ToolPermission;

use super::{Json, V2Error, V2Res, access::require_local_owner, ep, parse_session};

fn mcp_server_pb(
    name: &str,
    status: &McpStatus,
    tools: Option<&Vec<String>>,
) -> pb::McpServerStatus {
    use pb::McpServerState as S;
    let (state, error, auth_required) = match status {
        McpStatus::Connecting => (S::Desired, String::new(), false),
        McpStatus::Connected => (S::Connected, String::new(), false),
        McpStatus::Disabled => (S::Disconnected, String::new(), false),
        McpStatus::Failed { error } => (S::Failed, error.clone(), false),
        McpStatus::NeedsAuth => (S::Desired, String::new(), true),
        McpStatus::NeedsClientRegistration { error } => (S::Failed, error.clone(), true),
    };
    let tools = if matches!(status, McpStatus::Connected) {
        tools.cloned().unwrap_or_default()
    } else {
        Vec::new()
    };
    pb::McpServerStatus {
        name: name.into(),
        state: state as i32,
        error,
        auth_required,
        tools,
    }
}
async fn mcp_one(st: &ServerState, name: &str) -> pb::McpServerStatus {
    let (s, t) = (st.mcp_control.status().await, st.mcp_control.tools().await);
    mcp_server_pb(
        name,
        s.get(name).unwrap_or(&McpStatus::Disabled),
        t.get(name),
    )
}
ep!(mcp_status(st) -> pb::GetMcpStatusResponse {
    let (s, t) = (st.mcp_control.status().await, st.mcp_control.tools().await);
    pb::GetMcpStatusResponse { servers: s.iter().map(|(n, st)| mcp_server_pb(n, st, t.get(n))).collect() }
});
ep!(mcp_add(st, json req: pb::AddMcpServerRequest) -> pb::McpServerStatus {
    let cfg = match req.transport {
        Some(pb::add_mcp_server_request::Transport::Command(c)) => McpServerConfig {
            command: std::iter::once(c.command).chain(c.args).collect(),
            env: (!c.env.is_empty()).then(|| c.env.into_iter().collect()),
            enabled: req.enabled,
            ..McpServerConfig::default()
        },
        Some(pb::add_mcp_server_request::Transport::Url(u)) => McpServerConfig { url: Some(u.url), enabled: req.enabled, ..McpServerConfig::default() },
        None => return Err(V2Error::invalid_argument("missing mcp transport")),
    };
    st.mcp_control
        .upsert(req.name.clone(), cfg)
        .await
        .map_err(|e| if e.starts_with("duplicate tool name") { V2Error::unavailable(e) } else { V2Error::internal(e) })?;
    mcp_one(&st, &req.name).await
});
async fn mcp_toggle(st: &ServerState, name: String, enable: bool) -> V2Res<pb::McpServerStatus> {
    if !st
        .mcp_control
        .set_enabled(name.clone(), enable)
        .await
        .map_err(V2Error::unavailable)?
    {
        return Err(V2Error::not_found(format!("unknown mcp server: {name}")));
    }
    Ok(Json(mcp_one(st, &name).await))
}
macro_rules! mcp_eps {
    (toggle: { $($f:ident = $en:expr;)* } stub: { $($sf:ident -> pb::$R:ident = $msg:expr;)* }) => {
        $(pub(super) async fn $f(State(st): State<SharedState>, AxumPath(n): AxumPath<String>) -> V2Res<pb::McpServerStatus> { mcp_toggle(&st, n, $en).await })*
        $(pub(super) async fn $sf(AxumPath(n): AxumPath<String>) -> V2Res<pb::$R> { let _ = &n; Err(V2Error::unavailable($msg(&n))) })*
    };
}
mcp_eps! {
    toggle: { mcp_connect = true; mcp_disconnect = false; }
    stub: {
        mcp_start_auth -> pb::StartMcpAuthResponse = |n: &str| format!("mcp oauth start is not wired for {n}");
        mcp_complete_auth -> pb::McpServerStatus = |n: &str| format!("mcp oauth completion is not wired for {n}");
        mcp_remove_auth -> pb::RemoveMcpAuthResponse = |_: &str| "mcp credential removal is not wired".to_owned();
    }
}

static MCP_LEASES: LazyLock<Mutex<HashMap<SessionId, u64>>> = LazyLock::new(Default::default);
static NEXT_MCP_LEASE: AtomicU64 = AtomicU64::new(0);
struct McpLease {
    engine: Arc<SessionEngine>,
    id: SessionId,
    seq: u64,
    _peers: Vec<PreparedMcpServer>,
}
impl Drop for McpLease {
    fn drop(&mut self) {
        let mut l = lock(&MCP_LEASES);
        if l.get(&self.id) == Some(&self.seq) {
            l.remove(&self.id);
            self.engine.set_session_mcp_sources(self.id, Vec::new());
        }
    }
}
pub(super) async fn http_open_mcp_session(
    State(st): State<SharedState>,
    ext: Extensions,
    headers: HeaderMap,
    Json(req): Json<pb::OpenMcpSessionRequest>,
) -> Result<Sse<impl Stream<Item = Result<SseEvent, Infallible>>>, V2Error> {
    require_local_owner(&ext, &headers)?;
    let s = open_mcp_session(st, req)
        .await?
        .map(|f| Ok(SseEvent::default().data(json!({"session": f.session}).to_string())));
    Ok(Sse::new(s).keep_alive(KeepAlive::default()))
}
async fn connect_mcp_peer(peer: &pb::SessionMcpPeer) -> Result<McpClient, V2Error> {
    if peer.url.is_empty() {
        let bad = || {
            V2Error::invalid_argument("expected a private hya ACP socket owned by the daemon user")
        };
        let p = Path::new(&peer.socket);
        let dir = p.parent().ok_or_else(bad)?;
        let starts = |path: &Path, pfx| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(pfx))
        };
        if dir.parent() != Some(Path::new("/tmp"))
            || !starts(dir, "hya-acp-")
            || !starts(p, "peer-")
        {
            return Err(bad());
        }
        // SAFETY: geteuid takes no arguments and cannot fail.
        let uid = unsafe { libc::geteuid() };
        let (dm, sm) = (
            tokio::fs::symlink_metadata(dir).await.map_err(|_| bad())?,
            tokio::fs::symlink_metadata(p).await.map_err(|_| bad())?,
        );
        if !dm.is_dir()
            || dm.mode() & 0o077 != 0
            || dm.uid() != uid
            || !sm.file_type().is_socket()
            || sm.uid() != uid
        {
            return Err(bad());
        }
        let stream = UnixStream::connect(p).await.map_err(|_| bad())?;
        if stream.peer_cred().map_err(|_| bad())?.uid() != uid {
            return Err(bad());
        }
        let (r, w) = stream.into_split();
        return Ok(McpClient::new(r, w));
    }
    if !peer.socket.is_empty()
        || !(peer.url.starts_with("http://") || peer.url.starts_with("https://"))
    {
        return Err(V2Error::invalid_argument(format!(
            "MCP server `{}` needs either a socket or an http(s) url",
            peer.name
        )));
    }
    let hdrs: Vec<_> = peer
        .headers
        .iter()
        .map(|h| (h.name.clone(), h.value.clone()))
        .collect();
    let invalid = |e| V2Error::invalid_argument(format!("MCP server `{}`: {e}", peer.name));
    match peer.transport.as_str() {
        "" | "http" => McpClient::connect_streamable_http(peer.url.clone(), &hdrs).map_err(invalid),
        "sse" => {
            // A streamable client checks the url and headers without connecting,
            // so a failed SSE connect below is a startup failure, not bad input.
            McpClient::connect_streamable_http(peer.url.clone(), &hdrs).map_err(invalid)?;
            McpClient::connect_classic_sse(&peer.url, &hdrs)
                .await
                .map_err(|e| mcp_startup_failed(&peer.name, "connect", &e))
        }
        other => Err(V2Error::invalid_argument(format!(
            "unknown MCP transport `{other}`"
        ))),
    }
}

/// A valid MCP peer that could not start. Clients may show only this message,
/// so it names the server and the failing phase. It never includes the url or
/// header values, which can carry credentials.
fn mcp_startup_failed(name: &str, phase: &str, e: &dyn std::fmt::Display) -> V2Error {
    V2Error::unavailable(format!("MCP server `{name}` failed during {phase}: {e}"))
}
pub(super) async fn open_mcp_session(
    st: SharedState,
    req: pb::OpenMcpSessionRequest,
) -> Result<impl Stream<Item = pb::OpenMcpSessionResponse> + Send + use<>, V2Error> {
    if req.session.is_empty() && req.peers.is_empty() {
        return Err(V2Error::invalid_argument("MCP peers required"));
    }
    if req.session.is_empty()
        && (!Path::new(&req.workdir).is_absolute()
            || !tokio::fs::metadata(&req.workdir)
                .await
                .is_ok_and(|m| m.is_dir()))
    {
        return Err(V2Error::invalid_argument(
            "absolute workdir or an existing session required",
        ));
    }
    let (mut names, mut peers, mut sources) = (HashSet::new(), Vec::new(), Vec::new());
    for peer in req.peers {
        if !bridge::valid_server_name(&peer.name) || !names.insert(peer.name.clone()) {
            return Err(V2Error::invalid_argument(
                "MCP names must be distinct namespace segments",
            ));
        }
        let client = connect_mcp_peer(&peer).await?;
        let prep = manager::prepare_peer(peer.name.clone(), client)
            .await
            .map_err(|e| mcp_startup_failed(&peer.name, e.phase, &e.error))?;
        let exports = prep
            .tools_with_effects()
            .iter()
            .map(|(tool, effects)| {
                let name = tool.name();
                RuntimeSourceExport::tool(name, name, Vec::new(), tool.clone(), ToolPermission::Mcp)
                    .with_effect_selector(effects.clone())
            })
            .collect();
        sources.push(
            RuntimeSource::new(
                RuntimeSourceId::new(RuntimeSourceKind::Mcp, peer.name),
                [0; 32],
                Arc::new(()),
                exports,
            )
            .with_resources(prep.resources()),
        );
        peers.push(prep);
    }
    let session = if req.session.is_empty() {
        let creq = pb::CreateSessionRequest {
            workdir: Some(req.workdir),
            model: req.model,
            ephemeral: req.ephemeral,
            temp_chat: req.temp_chat,
            ..Default::default()
        };
        let Json(c) = super::core::create_session(State(st.clone()), Json(creq)).await?;
        c.session
            .ok_or_else(|| V2Error::invalid_argument("missing created session"))?
            .id
    } else {
        st.require_proj(parse_session(&req.session)?).await?;
        req.session
    };
    let (id, seq) = (
        parse_session(&session)?,
        NEXT_MCP_LEASE.fetch_add(1, Ordering::Relaxed),
    );
    {
        let mut l = lock(&MCP_LEASES);
        st.engine.set_session_mcp_sources(id, sources);
        l.insert(id, seq);
    }
    let (lease, closed) = (
        McpLease {
            engine: st.engine.clone(),
            id,
            seq,
            _peers: peers,
        },
        st.streams.closed(),
    );
    Ok(
        stream::once(async move { pb::OpenMcpSessionResponse { session } }).chain(
            stream::once(async move {
                closed.await;
                drop(lease);
                None
            })
            .filter_map(futures::future::ready),
        ),
    )
}
