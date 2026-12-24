//! Managed MCP servers and session-local sources. Only a trusted owner may
//! supply peer addresses. The transport authorizes requests before admission.
use super::{
    control::{ApiError, McpControl, parse_session},
    sessions::{SessionDefaults, Sessions},
};
use crate::{
    engine::{
        RuntimeSource, RuntimeSourceExport, RuntimeSourceId, RuntimeSourceKind,
        runtime_registry::SessionSourceLease,
    },
    plugin::mcp::{
        McpClient, McpError, McpServerConfig, McpStatus, PreparedMcpServer, manager,
        valid_server_name,
    },
    tool::ToolPermission,
};
use hya_api::error::Code;
use hya_api::v2 as pb;
use hya_domain::domain::SessionId;
use std::{
    collections::HashSet,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::Path,
    sync::Arc,
};
use tokio::net::UnixStream;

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
pub struct McpServers<'a>(pub &'a dyn McpControl);
impl McpServers<'_> {
    async fn one(&self, name: &str) -> pb::McpServerStatus {
        let (s, t) = (self.0.status().await, self.0.tools().await);
        mcp_server_pb(
            name,
            s.get(name).unwrap_or(&McpStatus::Disabled),
            t.get(name),
        )
    }

    pub async fn status(&self) -> pb::GetMcpStatusResponse {
        let (s, t) = (self.0.status().await, self.0.tools().await);
        pb::GetMcpStatusResponse {
            servers: s
                .iter()
                .map(|(n, st)| mcp_server_pb(n, st, t.get(n)))
                .collect(),
        }
    }
    pub async fn add(&self, req: pb::AddMcpServerRequest) -> Result<pb::McpServerStatus, ApiError> {
        let cfg = match req.transport {
            Some(pb::add_mcp_server_request::Transport::Command(c)) => McpServerConfig {
                command: std::iter::once(c.command).chain(c.args).collect(),
                env: (!c.env.is_empty()).then(|| c.env.into_iter().collect()),
                enabled: req.enabled,
                ..McpServerConfig::default()
            },
            Some(pb::add_mcp_server_request::Transport::Url(u)) => McpServerConfig {
                url: Some(u.url),
                enabled: req.enabled,
                ..McpServerConfig::default()
            },
            None => return Err(ApiError::invalid_argument("missing mcp transport")),
        };
        self.0.upsert(req.name.clone(), cfg).await.map_err(|e| {
            if e.starts_with("duplicate tool name") {
                ApiError::unavailable(e)
            } else {
                ApiError::internal(e)
            }
        })?;
        Ok(self.one(&req.name).await)
    }
    pub async fn set_enabled(
        &self,
        name: String,
        enable: bool,
    ) -> Result<pb::McpServerStatus, ApiError> {
        if !self
            .0
            .set_enabled(name.clone(), enable)
            .await
            .map_err(ApiError::unavailable)?
        {
            return Err(ApiError::not_found(format!("unknown mcp server: {name}")));
        }
        Ok(self.one(&name).await)
    }
}
async fn connect_mcp_peer(peer: &pb::SessionMcpPeer) -> Result<McpClient, ApiError> {
    if peer.url.is_empty() {
        let bad = || {
            ApiError::invalid_argument("expected a private hya ACP socket owned by the daemon user")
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
        return Err(ApiError::invalid_argument(format!(
            "MCP server `{}` needs either a socket or an http(s) url",
            peer.name
        )));
    }
    let hdrs: Vec<_> = peer
        .headers
        .iter()
        .map(|h| (h.name.clone(), h.value.clone()))
        .collect();
    let invalid = |e| ApiError::invalid_argument(format!("MCP server `{}`: {e}", peer.name));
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
        other => Err(ApiError::invalid_argument(format!(
            "unknown MCP transport `{other}`"
        ))),
    }
}

/// A valid MCP peer that could not start. Clients may show only this message,
/// so it names the server and the failing phase. It never includes the url or
/// header values, which can carry credentials.
fn mcp_startup_failed(name: &str, phase: &str, e: &dyn std::fmt::Display) -> ApiError {
    ApiError::unavailable(format!("MCP server `{name}` failed during {phase}: {e}"))
}

/// Failures that leave the session usable without the peer: it is rate limited,
/// or it is reachable but the user has not signed in to it yet (401/403).
fn can_continue_without_peer(error: &manager::McpStartupError) -> bool {
    match &error.error {
        McpError::Rpc { code, .. } => *code == -32010,
        McpError::Http { status, .. } => matches!(status, 401 | 403 | 429),
        _ => false,
    }
}

/// Keeping this value live owns the registered peer connections. Dropping
/// it unregisters only this lease, even when the session is shared.
#[must_use = "dropping the lease closes the session's MCP peers"]
pub struct McpSession {
    pub session: SessionId,
    _lease: SessionSourceLease,
    _peers: Vec<PreparedMcpServer>,
}

/// Prepare all peers before creating a session or changing its registry.
/// The caller must have authorized the local owner, as for other host controls.
pub async fn open_session(
    sessions: &Sessions<'_>,
    defaults: &SessionDefaults<'_>,
    req: pb::OpenMcpSessionRequest,
    schedule: impl FnOnce(SessionId),
) -> Result<McpSession, ApiError> {
    if req.session.is_empty() && req.peers.is_empty() {
        return Err(ApiError::invalid_argument("MCP peers required"));
    }
    if req.session.is_empty()
        && (!Path::new(&req.workdir).is_absolute()
            || !tokio::fs::metadata(&req.workdir)
                .await
                .is_ok_and(|m| m.is_dir()))
    {
        return Err(ApiError::invalid_argument(
            "absolute workdir or an existing session required",
        ));
    }
    let (mut names, mut peers, mut sources) = (HashSet::new(), Vec::new(), Vec::new());
    for peer in req.peers {
        if !valid_server_name(&peer.name) || !names.insert(peer.name.clone()) {
            return Err(ApiError::invalid_argument(
                "MCP names must be distinct namespace segments",
            ));
        }
        let client = match connect_mcp_peer(&peer).await {
            Ok(client) => client,
            Err(error) if error.code() == Code::Unavailable => {
                tracing::warn!(
                    server = %peer.name,
                    error = %error.message,
                    "MCP server unavailable during session startup; continuing without it"
                );
                continue;
            }
            Err(error) => return Err(error),
        };
        let prep = match manager::prepare_peer(peer.name.clone(), client).await {
            Ok(prep) => prep,
            Err(error) if can_continue_without_peer(&error) => {
                tracing::warn!(
                    server = %peer.name,
                    phase = error.phase,
                    error = %error.error,
                    "MCP server unavailable during session startup; continuing without it"
                );
                continue;
            }
            Err(error) => return Err(mcp_startup_failed(&peer.name, error.phase, &error.error)),
        };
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
        sessions.create(creq, defaults, schedule).await?
    } else {
        let id = parse_session(&req.session)?;
        sessions.require(id).await?;
        id
    };
    Ok(McpSession {
        session,
        _lease: sessions.engine.lease_session_mcp_sources(session, sources),
        _peers: peers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_rate_limit_and_auth_startup_failures_are_degraded() {
        let rate_limited = manager::McpStartupError {
            phase: "tools/list",
            error: McpError::Rpc {
                code: -32010,
                message: "Rate limit exceeded".into(),
            },
        };
        let malformed = manager::McpStartupError {
            phase: "tools/list",
            error: McpError::Json("invalid page".into()),
        };
        let http_rate_limited = manager::McpStartupError {
            phase: "tools/list",
            error: McpError::Http {
                status: 429,
                detail: "too many requests".into(),
            },
        };

        assert!(can_continue_without_peer(&rate_limited));
        assert!(can_continue_without_peer(&http_rate_limited));
        for (status, degraded) in [(401, true), (403, true), (404, false), (500, false)] {
            let failed = manager::McpStartupError {
                phase: "initialize",
                error: McpError::Http {
                    status,
                    detail: String::new(),
                },
            };
            assert_eq!(can_continue_without_peer(&failed), degraded, "{status}");
        }
        assert!(!can_continue_without_peer(&malformed));
    }
}
