//! `/v2` interactions, messages, MCP, MCP session leases, bundle APIs, PTY runtime+WS, and relay control.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::convert::Infallible;
use std::hash::{Hash as _, Hasher as _};
use std::net::SocketAddr;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::extract::ws::{
    Message, WebSocket, WebSocketUpgrade, rejection::WebSocketUpgradeRejection,
};
use axum::extract::{ConnectInfo, Path as AxumPath, Query, State};
use axum::http::{Extensions, HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures::{SinkExt, Stream, StreamExt, stream};
use hashlink::LinkedHashMap;
use hya_api::error::Code;
use hya_api::v2::{self as pb, pty_client_frame::Frame as CF, pty_server_frame::Frame as SF};
use hya_native_v3_wire::domain::{
    MessageId, MessageProjection, PartId, Projection, Role, SessionId, TodoItem, TodoStatus,
};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{RwLock, broadcast, oneshot};

use crate::app::pending::{PermissionReply, PermissionRequestView, QuestionRequestView};
use crate::engine::{
    ApiMethod, BundleApiCall, BundleApiError, CatalogScope, MAX_BUNDLE_API_BODY_BYTES,
    RuntimeSource, RuntimeSourceExport, RuntimeSourceId, RuntimeSourceKind, SessionEngine,
};
use crate::plugin::mcp::{
    McpClient, McpServerConfig, McpStatus, PreparedMcpServer, bridge, manager,
};
use crate::server::relay_host::{RelaySettings, RelayState, RelayStatus};
use crate::server::{Origin, ServerState, lock};
use crate::tool::ToolPermission;
use crate::tool::permission_batch::{ApprovalScope, GrantId, ScopedGrant};

use super::convert::{message as msg_info, to_pb_value, to_struct};
use super::{
    Json, QMap, V2Error, V2Res, drain, enum_i32, ep, paginate, parse_session, scope_directory,
};

// --- Interactions & Grants ---

pub(crate) async fn all_interactions(st: &ServerState) -> Vec<pb::Interaction> {
    let (p, q) = (
        st.permission_requests.list().await,
        st.question_requests.list().await,
    );
    let mut items: Vec<_> = p
        .into_iter()
        .map(pb::Interaction::from)
        .chain(q.into_iter().map(pb::Interaction::from))
        .collect();
    items.extend(drain::pending_interactions(st, None).await);
    items
}
pub(super) async fn list_interactions(
    State(st): State<ServerState>,
    Query(q): Query<QMap>,
) -> V2Res<pb::ListInteractionsResponse> {
    let req: pb::ListInteractionsRequest = super::query_request(&[], &q)?;
    let want_s = (!req.session.is_empty())
        .then(|| parse_session(&req.session))
        .transpose()?;
    if let Some(peer) = want_s.and_then(|s| st.draining_peers.peer_for_session(s)) {
        return drain::client(&peer.drain_url)?
            .list_interactions_request(&req)
            .await
            .map(Json)
            .map_err(drain::error);
    }
    let want_t = pb::InteractionType::try_from(req.r#type)
        .ok()
        .filter(|k| *k != pb::InteractionType::Unspecified);
    let mut items = Vec::new();
    if want_t.is_none_or(|k| k == pb::InteractionType::Permission) {
        items.extend(
            st.permission_requests
                .list()
                .await
                .into_iter()
                .filter(|v| want_s.is_none_or(|w| v.session == Some(w)))
                .map(pb::Interaction::from),
        );
    }
    if want_t.is_none_or(|k| k == pb::InteractionType::Question) {
        items.extend(
            st.question_requests
                .list()
                .await
                .into_iter()
                .filter(|v| want_s.is_none_or(|w| v.session == w))
                .map(pb::Interaction::from),
        );
    }
    if want_s.is_none() {
        items.extend(drain::pending_interactions(&st, want_t).await);
    }
    let (interactions, page) = paginate(items, &req.page)?;
    Ok(Json(pb::ListInteractionsResponse {
        interactions,
        page: Some(page),
    }))
}
pub(super) async fn respond_interaction(
    State(st): State<ServerState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<pb::RespondInteractionRequest>,
) -> V2Res<pb::RespondInteractionResponse> {
    use pb::respond_interaction_request::Response as R;
    let local = respond_local_interaction(&st, id.clone(), &req).await;
    // A missing group produces applied=false, while single requests return
    // not_found. Neither is a reason to drop an answer to a pinned request.
    match &local {
        Ok(Json(r)) if !r.applied && matches!(req.response, Some(R::PermissionGroup(_))) => {}
        Err(e) if e.code == Code::NotFound => {}
        _ => return local,
    }
    let Some((client, interaction)) = drain::interaction_owner(&st, &id).await? else {
        return local;
    };
    match req.response {
        Some(R::PermissionGroup(group)) => drain::respond_group(&client, &interaction, group).await,
        _ => client.respond_interaction(&id, &req).await,
    }
    .map(Json)
    .map_err(drain::error)
}

// Visitor answers must stay on the server that checked the session.
// Never forward a disappearing question to a draining predecessor.
pub(super) async fn respond_local_interaction(
    st: &ServerState,
    id: String,
    req: &pb::RespondInteractionRequest,
) -> V2Res<pb::RespondInteractionResponse> {
    use pb::respond_interaction_request::Response as R;
    st.interactive(async {
        let nf = || V2Error::not_found(format!("interaction not found: {id}"));
        let (applied, notify) = match req.response.clone() {
            Some(R::Permission(p)) => {
                let s = st
                    .permission_requests
                    .session_for(&id)
                    .await
                    .ok_or_else(nf)?;
                let r = match (p.allowed, p.persist) {
                    (true, true) => PermissionReply::Always,
                    (true, false) => PermissionReply::Once,
                    (false, true) => PermissionReply::RejectGroup,
                    (false, false) => PermissionReply::Reject,
                };
                (
                    st.permission_requests
                        .reply(s, &id, r, None, st.permissions_control.as_deref())
                        .await?,
                    p.allowed && p.persist,
                )
            }
            Some(R::PermissionGroup(g)) => {
                let persists = g.scope == pb::ApprovalScope::Always as i32;
                (
                    st.permission_requests
                        .reply_group(&st.engine, &id, g, st.permissions_control.as_deref())
                        .await?,
                    persists,
                )
            }
            Some(R::Question(q)) => {
                let s = st.question_requests.session_for(&id).await.ok_or_else(nf)?;
                let ok = if q.rejected {
                    if !q.answer.is_empty() {
                        return Err(V2Error::invalid_argument(
                            "cannot combine `rejected` with `answer`",
                        ));
                    }
                    if q.unsupported_reason.is_empty() {
                        st.question_requests.reject(s, &id).await?
                    } else {
                        st.question_requests
                            .fail_unsupported(s, &id, q.unsupported_reason)
                            .await?
                    }
                } else {
                    if !q.unsupported_reason.is_empty() {
                        return Err(V2Error::invalid_argument(
                            "`unsupportedReason` requires `rejected`",
                        ));
                    }
                    st.question_requests
                        .reply(s, &id, vec![vec![q.answer]])
                        .await?
                };
                (ok, false)
            }
            Some(R::QuestionBatch(batch)) => {
                let s = st.question_requests.session_for(&id).await.ok_or_else(nf)?;
                let answers = batch.answers.into_iter().map(|a| a.labels).collect();
                (st.question_requests.reply(s, &id, answers).await?, false)
            }
            None => return Err(V2Error::invalid_argument("missing interaction response")),
        };
        if applied && notify && st.permissions_control.is_some() {
            st.notify_catalog_updated();
        }
        Ok(Json(pb::RespondInteractionResponse { applied }))
    })
    .await
}

impl From<PermissionRequestView> for pb::Interaction {
    fn from(v: PermissionRequestView) -> Self {
        let title = format!("{} {}", v.action, v.resource).trim().to_owned();
        let mut p = serde_json::Map::from_iter([
            ("action".into(), Value::String(v.action)),
            ("resource".into(), Value::String(v.resource)),
            ("always".into(), json!(v.always)),
        ]);
        if let Some(m) = v.message_id {
            p.insert("messageId".into(), m.to_string().into());
        }
        if let Some(c) = v.call_id {
            p.insert("callId".into(), c.to_string().into());
        }
        if let Some(t) = v.tool {
            if !t.name.is_empty() {
                p.insert("tool".into(), t.name.into());
            }
            p.insert("input".into(), t.input);
        }
        Self {
            id: v.id,
            session: v.session.map(|s| s.to_string()).unwrap_or_default(),
            r#type: pb::InteractionType::Permission as i32,
            title,
            payload: Some(to_struct(Value::Object(p))),
            group: v.group,
            ..Default::default()
        }
    }
}
impl From<QuestionRequestView> for pb::Interaction {
    fn from(v: QuestionRequestView) -> Self {
        let (title, detail, options) = v
            .questions
            .first()
            .map(|f| {
                (
                    f.question.clone(),
                    f.header.clone(),
                    f.options.iter().map(|o| o.label.clone()).collect(),
                )
            })
            .unwrap_or_default();
        Self {
            id: v.id,
            session: v.session.to_string(),
            r#type: pb::InteractionType::Question as i32,
            title,
            detail,
            options,
            payload: Some(to_struct(json!({"questions": v.questions}))),
            ..Default::default()
        }
    }
}

ep!(path_q list_interaction_members(st, id, "request" => req: pb::ListInteractionMembersRequest) -> pb::ListInteractionMembersResponse {
    match st.permission_requests.list_members(&id, &req.page).await {
        Err(e) if e.code == Code::NotFound => {
            let Some((client, _)) = drain::interaction_owner(&st, &id).await? else {
                return Err(e);
            };
            client.list_interaction_members(&req).await.map_err(drain::error)?
        }
        other => other?,
    }
});
pub(crate) fn session_grant(session: SessionId, id: GrantId, g: ScopedGrant) -> pb::SessionGrant {
    use {ApprovalScope as A, pb::ApprovalScope as P};
    pb::SessionGrant {
        id: id.0.to_string(),
        session: session.to_string(),
        tool_or_effect: g.tool_or_effect,
        pattern: g.pattern,
        remaining_budget: g.remaining_budget,
        scope: enum_i32!(g.scope; A::Call => P::Call, A::Step => P::Step, A::Turn => P::Turn, A::Session => P::Session),
    }
}
ep!(get_q list_session_grants(st, req: pb::ListSessionGrantsRequest) -> pb::ListSessionGrantsResponse {
    let s = parse_session(&req.session)?;
    if let Some(peer) = st.draining_peers.peer_for_session(s) {
        return drain::client(&peer.drain_url)?
            .list_session_grants_request(&req).await.map(Json).map_err(drain::error);
    }
    let (grants, page) = paginate(st.engine.list_session_grants(s).await?, &req.page)?;
    pb::ListSessionGrantsResponse { grants: grants.into_iter().map(|(id, g)| session_grant(s, id, g)).collect(), page: Some(page) }
});
ep!(path_q revoke_session_grant(st, id, "grant" => req: pb::RevokeSessionGrantRequest) -> pb::RevokeSessionGrantResponse {
    let s = parse_session(&req.session)?;
    // Revocation must update the ledger that authorizes the next tool call.
    if let Some(peer) = st.draining_peers.peer_for_session(s) {
        return drain::client(&peer.drain_url)?
            .revoke_session_grant_request(&req).await.map(Json).map_err(drain::error);
    }
    let gid = id.parse().map_err(|_| V2Error::invalid_argument("invalid grant id"))?;
    pb::RevokeSessionGrantResponse { revoked: st.engine.revoke_session_grant(s, GrantId(gid)).await? }
});

// --- Messages & Todos ---

const MAX_CACHED_MESSAGE_RESPONSES: usize = 64;
const MAX_CACHED_MESSAGE_JSONS: usize = 1024;
const MAX_CACHED_SINGLE_MESSAGE_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct MessagesQueryKey {
    session: SessionId,
    tail: u32,
    before: String,
    cursor: String,
    limit: u32,
}

struct CachedResponse {
    proj: Weak<Projection>,
    last_seq: u64,
    etag: String,
    body: Bytes,
}

struct CachedMessage {
    /// Exact projected message snapshot used to produce `json`. Comparing the
    /// full `MessageProjection` prevents stale HTTP cache hits on same-ms
    /// equal-length `TextReplace` or any other in-place part/metadata mutation.
    message: MessageProjection,
    json: Bytes,
}

#[derive(Default)]
struct MessageCacheInner {
    responses: LinkedHashMap<MessagesQueryKey, CachedResponse>,
    messages: LinkedHashMap<(SessionId, MessageId), CachedMessage>,
}

#[derive(Clone, Default)]
pub(crate) struct MessageResponseCache {
    inner: Arc<std::sync::Mutex<MessageCacheInner>>,
}

impl MessageResponseCache {
    pub(crate) fn forget_sessions(&self, sessions: &[SessionId]) {
        if sessions.is_empty() {
            return;
        }
        let mut g = lock(&self.inner);
        g.responses.retain(|k, _| !sessions.contains(&k.session));
        g.messages.retain(|(s, _), _| !sessions.contains(s));
    }

    fn get_response(
        &self,
        key: &MessagesQueryKey,
        proj: &Arc<Projection>,
    ) -> Option<(Bytes, String)> {
        let mut g = lock(&self.inner);
        let entry = g.responses.to_back(key)?;
        if entry.last_seq == proj.last_seq && Weak::ptr_eq(&entry.proj, &Arc::downgrade(proj)) {
            Some((entry.body.clone(), entry.etag.clone()))
        } else {
            None
        }
    }

    fn get_messages_batch(
        &self,
        session: SessionId,
        slice: &[MessageProjection],
        cacheable: &[bool],
    ) -> Vec<Option<Bytes>> {
        let mut g = lock(&self.inner);
        slice
            .iter()
            .zip(cacheable)
            .map(|(m, &can_cache)| {
                if !can_cache {
                    return None;
                }
                let entry = g.messages.to_back(&(session, m.id))?;
                (entry.message == *m).then(|| entry.json.clone())
            })
            .collect()
    }

    fn put_response_and_messages(
        &self,
        session: SessionId,
        new_messages: Vec<(MessageId, MessageProjection, Bytes)>,
        key: MessagesQueryKey,
        proj: &Arc<Projection>,
        etag: String,
        body: Bytes,
    ) {
        let mut g = lock(&self.inner);
        for (id, message, json) in new_messages {
            g.messages
                .insert((session, id), CachedMessage { message, json });
        }
        while g.messages.len() > MAX_CACHED_MESSAGE_JSONS {
            g.messages.pop_front();
        }
        g.responses.insert(
            key,
            CachedResponse {
                proj: Arc::downgrade(proj),
                last_seq: proj.last_seq,
                etag,
                body,
            },
        );
        while g.responses.len() > MAX_CACHED_MESSAGE_RESPONSES {
            g.responses.pop_front();
        }
    }
}

fn with_sid(sid: &str, m: &MessageProjection) -> pb::MessageInfo {
    let mut i = msg_info(m);
    i.session = sid.to_owned();
    i
}
pub(crate) fn tail_messages(
    session: SessionId,
    all: &[MessageProjection],
    limit: u32,
) -> (Vec<pb::MessageInfo>, bool, String) {
    let lim = if limit == 0 {
        50
    } else {
        limit.min(500) as usize
    };
    let (start, sid) = (all.len().saturating_sub(lim), session.to_string());
    let msgs = all[start..].iter().map(|m| with_sid(&sid, m)).collect();
    let cur = if start > 0 {
        hya_api::cursor::encode_offset(start as u64)
    } else {
        String::new()
    };
    (msgs, start > 0, cur)
}

fn message_slice<'a>(
    all: &'a [MessageProjection],
    req: &pb::ListMessagesRequest,
) -> Result<(&'a [MessageProjection], pb::PageInfo), V2Error> {
    if !req.before.is_empty() || req.tail > 0 {
        let total = all.len();
        let end = if req.before.is_empty() {
            total
        } else {
            let off = hya_api::cursor::decode_offset(&req.before)
                .map_err(|_| V2Error::invalid_argument("invalid pagination cursor"))?;
            usize::try_from(off).unwrap_or(usize::MAX).min(total)
        };
        let rl = if req.tail > 0 {
            req.tail
        } else {
            req.page.as_ref().map_or(0, |pg| pg.limit)
        };
        let lim = if rl == 0 { 50 } else { rl.min(500) as usize };
        let start = end.saturating_sub(lim);
        let next_cursor = if start > 0 {
            hya_api::cursor::encode_offset(start as u64)
        } else {
            String::new()
        };
        Ok((
            &all[start..end],
            pb::PageInfo {
                next_cursor,
                has_more: start > 0,
            },
        ))
    } else {
        let off =
            hya_api::cursor::decode_offset(req.page.as_ref().map_or("", |p| p.cursor.as_str()))
                .map_err(|_| V2Error::invalid_argument("invalid pagination cursor"))?;
        let lim = req.page.as_ref().map_or(50, |p| {
            if p.limit == 0 {
                50
            } else {
                p.limit.min(500) as usize
            }
        });
        let total = all.len();
        let start = usize::try_from(off).unwrap_or(usize::MAX).min(total);
        let end = start.saturating_add(lim).min(total);
        let has_more = end < total;
        let next_cursor = if has_more {
            hya_api::cursor::encode_offset(end as u64)
        } else {
            String::new()
        };
        Ok((
            &all[start..end],
            pb::PageInfo {
                next_cursor,
                has_more,
            },
        ))
    }
}

pub(crate) async fn list_messages_resp(
    st: &ServerState,
    req: pb::ListMessagesRequest,
) -> Result<pb::ListMessagesResponse, V2Error> {
    let s = parse_session(&req.session)?;
    let p = st
        .store()
        .with_interactive_reads(st.require_proj_core(s))
        .await?;
    let sid = s.to_string();
    let (slice, page) = message_slice(&p.session.messages, &req)?;
    let messages = slice.iter().map(|m| with_sid(&sid, m)).collect();
    Ok(pb::ListMessagesResponse {
        messages,
        page: Some(page),
    })
}

pub(super) async fn list_messages(
    State(st): State<ServerState>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<QMap>,
    headers: HeaderMap,
) -> Result<Response, V2Error> {
    let req: pb::ListMessagesRequest = super::query_request(&[("session", &id)], &q)?;
    let s = parse_session(&req.session)?;
    let p = st
        .store()
        .with_interactive_reads(st.require_proj_core(s))
        .await?;
    let key = MessagesQueryKey {
        session: s,
        tail: req.tail,
        before: req.before.clone(),
        cursor: req
            .page
            .as_ref()
            .map_or_else(String::new, |pg| pg.cursor.clone()),
        limit: req.page.as_ref().map_or(0, |pg| pg.limit),
    };
    if let Some((body, etag)) = st.msg_cache.get_response(&key, &p) {
        return Ok(super::json_etag_response(&headers, &etag, body));
    }
    let (slice, page) = message_slice(&p.session.messages, &req)?;

    let mut new_messages = Vec::new();
    let out = if slice.is_empty() {
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(b"{\"page\":");
        serde_json::to_writer(&mut buf, &page)
            .map_err(|e| V2Error::internal(format!("encode page: {e}")))?;
        buf.push(b'}');
        buf
    } else {
        let cacheable: Vec<bool> = slice
            .iter()
            .map(|m| m.finish.is_some() || m.role != Role::Assistant)
            .collect();
        let cached = st.msg_cache.get_messages_batch(s, slice, &cacheable);
        let mut cap = 64usize;
        for hit in &cached {
            cap = cap.saturating_add(match hit {
                Some(b) => b.len() + 1,
                None => 1024,
            });
        }
        let sid = s.to_string();
        let mut buf = Vec::with_capacity(cap);
        buf.extend_from_slice(b"{\"messages\":[");
        for (idx, ((m, &can_cache), hit)) in slice.iter().zip(&cacheable).zip(cached).enumerate() {
            if idx > 0 {
                buf.push(b',');
            }
            if let Some(bytes) = hit {
                buf.extend_from_slice(&bytes);
            } else if can_cache {
                let info = with_sid(&sid, m);
                let encoded = Bytes::from(
                    serde_json::to_vec(&info)
                        .map_err(|e| V2Error::internal(format!("encode message: {e}")))?,
                );
                buf.extend_from_slice(&encoded);
                if encoded.len() <= MAX_CACHED_SINGLE_MESSAGE_BYTES {
                    new_messages.push((m.id, m.clone(), encoded));
                }
            } else {
                let info = with_sid(&sid, m);
                serde_json::to_writer(&mut buf, &info)
                    .map_err(|e| V2Error::internal(format!("encode message: {e}")))?;
            }
        }
        buf.extend_from_slice(b"],\"page\":");
        serde_json::to_writer(&mut buf, &page)
            .map_err(|e| V2Error::internal(format!("encode page: {e}")))?;
        buf.push(b'}');
        buf
    };
    let mut etag_hasher = std::collections::hash_map::DefaultHasher::new();
    p.last_seq.hash(&mut etag_hasher);
    out.hash(&mut etag_hasher);
    let etag = format!("\"m-{}-{:016x}\"", p.last_seq, etag_hasher.finish());
    let body = Bytes::from(out);
    st.msg_cache
        .put_response_and_messages(s, new_messages, key, &p, etag.clone(), body.clone());
    Ok(super::json_etag_response(&headers, &etag, body))
}
pub(super) async fn get_message(
    State(st): State<ServerState>,
    AxumPath((id, msg)): AxumPath<(String, String)>,
) -> V2Res<pb::MessageInfo> {
    let s = parse_session(&id)?;
    let p = st.proj_core(s).await?;
    let row = p
        .session
        .messages
        .iter()
        .find(|m| m.id.to_string() == msg)
        .ok_or_else(|| V2Error::not_found(format!("message not found: {msg}")))?;
    Ok(Json(with_sid(&s.to_string(), row)))
}
pub(super) async fn delete_message_part(
    State(st): State<ServerState>,
    AxumPath((id, msg, part)): AxumPath<(String, String, String)>,
) -> V2Res<pb::DeleteMessagePartResponse> {
    let s = parse_session(&id)?;
    let m = msg
        .parse::<MessageId>()
        .map_err(|_| V2Error::invalid_argument(format!("invalid message id: {msg}")))?;
    let p = part
        .parse::<PartId>()
        .map_err(|_| V2Error::invalid_argument(format!("invalid part id: {part}")))?;
    st.engine.delete_part(s, m, p).await?;
    Ok(Json(pb::DeleteMessagePartResponse {}))
}
ep!(path get_session_todo(st, id) -> pb::TodoList {
    let p = st.require_proj_core(parse_session(&id)?).await?;
    todo_list(p.session.todos.as_deref().unwrap_or_default())
});
pub(crate) fn todo_list(items: &[TodoItem]) -> pb::TodoList {
    use {TodoStatus as S, pb::TodoStatus as P};
    pb::TodoList {
        items: items
            .iter()
            .map(|i| pb::TodoItem {
                id: i.id.clone(),
                content: i.content.clone(),
                status: enum_i32!(i.status; S::Pending => P::Pending, S::InProgress => P::InProgress, S::Blocked => P::Blocked, S::Completed => P::Completed),
            })
            .collect(),
    }
}

// --- MCP & MCP Session Leases ---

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
ep!(get mcp_status(st) -> pb::GetMcpStatusResponse {
    let (s, t) = (st.mcp_control.status().await, st.mcp_control.tools().await);
    pb::GetMcpStatusResponse { servers: s.iter().map(|(n, st)| mcp_server_pb(n, st, t.get(n))).collect() }
});
ep!(json mcp_add(st, req: pb::AddMcpServerRequest) -> pb::McpServerStatus {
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
        $(pub(super) async fn $f(State(st): State<ServerState>, AxumPath(n): AxumPath<String>) -> V2Res<pb::McpServerStatus> { mcp_toggle(&st, n, $en).await })*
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
    State(st): State<ServerState>,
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
    st: ServerState,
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

// --- Bundle API ---

pub(super) fn decode_bundle_body(bytes: &[u8]) -> Result<Value, BundleApiError> {
    if bytes.len() > MAX_BUNDLE_API_BODY_BYTES {
        return Err(BundleApiError::BadRequest(format!(
            "request body must be at most {MAX_BUNDLE_API_BODY_BYTES} bytes"
        )));
    }
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Null);
    }
    serde_json::from_slice(bytes)
        .map_err(|e| BundleApiError::BadRequest(format!("request body must be JSON: {e}")))
}
fn bundle_err_resp(e: BundleApiError) -> Response {
    let allow = match &e {
        BundleApiError::MethodNotAllowed { allow, .. } => Some(
            allow
                .iter()
                .map(|m| m.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        ),
        _ => None,
    };
    let mut r = V2Error::from(e).into_response();
    if let Some(v) = allow.and_then(|a| HeaderValue::from_str(&a).ok()) {
        r.headers_mut().insert(header::ALLOW, v);
    }
    r
}
pub(super) async fn list_bundle_apis(
    State(st): State<ServerState>,
    Query(q): Query<QMap>,
) -> V2Res<pb::ListBundleApisResponse> {
    let req: pb::ListBundleApisRequest = super::query_request(&[], &q)?;
    let pub_apis = match super::scope_session(&st, &req.session).await? {
        Some(s) => st.engine.session_bundle_apis(s).await?,
        None => {
            let p = super::catalog_scope(&st, &req.directory).await?;
            if matches!(p.scope(), CatalogScope::Global) {
                st.engine.bundle_apis().await
            } else {
                p.bind(&st).await?.published_bundle_apis()
            }
        }
    };
    let mut apis: Vec<_> = pub_apis
        .into_iter()
        .flat_map(|b| {
            b.apis.into_iter().map(move |a| pb::BundleApiInfo {
                bundle: b.bundle.clone(),
                api: a.id,
                method: a.method.as_str().into(),
                scope: a.scope.as_str().into(),
                path: a.path.as_str().into(),
                description: a.description,
                request_schema: a.request_schema.map(to_pb_value),
                response_schema: a.response_schema.map(to_pb_value),
            })
        })
        .collect();
    apis.sort_unstable_by(|a, b| a.bundle.cmp(&b.bundle).then_with(|| a.api.cmp(&b.api)));
    Ok(Json(pb::ListBundleApisResponse { apis }))
}
pub(super) async fn invoke_session_bundle(
    State(st): State<ServerState>,
    AxumPath((id, b, _)): AxumPath<(String, String, String)>,
    m: Method,
    u: Uri,
    body: Body,
) -> Response {
    match parse_session(&id) {
        Ok(s) => serve_bundle_http(&st, b, Some(s), m, &u, 6, body).await,
        Err(e) => e.into_response(),
    }
}
pub(super) async fn invoke_global_bundle(
    State(st): State<ServerState>,
    AxumPath((b, _)): AxumPath<(String, String)>,
    m: Method,
    u: Uri,
    body: Body,
) -> Response {
    serve_bundle_http(&st, b, None, m, &u, 5, body).await
}
async fn serve_bundle_http(
    st: &ServerState,
    bundle: String,
    session: Option<SessionId>,
    method: Method,
    uri: &Uri,
    tail_idx: usize,
    body: Body,
) -> Response {
    let Some(method) = ApiMethod::parse(method.as_str()) else {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    };
    let query = match Query::<QMap>::try_from_uri(uri) {
        Ok(Query(q)) => q,
        Err(e) => {
            return bundle_err_resp(BundleApiError::BadRequest(format!(
                "invalid query string: {e}"
            )));
        }
    };
    let Ok(bytes) = axum::body::to_bytes(body, MAX_BUNDLE_API_BODY_BYTES).await else {
        return bundle_err_resp(BundleApiError::BadRequest(format!(
            "request body must be at most {MAX_BUNDLE_API_BODY_BYTES} bytes"
        )));
    };
    let body = match decode_bundle_body(&bytes) {
        Ok(b) => b,
        Err(e) => return bundle_err_resp(e),
    };
    let tail = uri
        .path()
        .splitn(tail_idx + 1, '/')
        .nth(tail_idx)
        .unwrap_or_default();
    match st
        .engine
        .invoke_bundle_api(BundleApiCall {
            bundle,
            method,
            session,
            path: format!("/{tail}"),
            query,
            body,
        })
        .await
    {
        Ok(out) => {
            let status = StatusCode::from_u16(out.status).unwrap_or(StatusCode::BAD_GATEWAY);
            if out.body.is_null() {
                return status.into_response();
            }
            match serde_json::to_vec(&out.body) {
                Ok(b) => (
                    status,
                    [(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    )],
                    b,
                )
                    .into_response(),
                Err(e) => V2Error::internal(format!("encode bundle API body: {e}")).into_response(),
            }
        }
        Err(e) => bundle_err_resp(e),
    }
}

// --- PTY Runtime & Routes ---

#[derive(Clone)]
pub(crate) enum PtyEvent {
    Data(String),
    End,
}
#[derive(Clone, Default)]
pub(crate) struct PtyState(Arc<RwLock<PtyRuntime>>);
impl PtyState {
    pub(crate) async fn active_ids(&self) -> Vec<String> {
        self.0
            .read()
            .await
            .sessions
            .values()
            .filter(|s| s.running)
            .map(|s| s.id.clone())
            .collect()
    }
}
#[derive(Default)]
struct PtyRuntime {
    next: u64,
    sessions: BTreeMap<String, PtySession>,
    exited: VecDeque<String>,
    tickets: BTreeMap<String, (String, Instant)>,
}
struct VisitorPty {
    grant: String,
    revision: u64,
    session: String,
    revoked: tokio_util::sync::CancellationToken,
    sandbox: super::remote::visitor::sandbox::Sandbox,
}
struct PtySession {
    owner: Option<(String, u64, String)>,
    id: String,
    command: String,
    cwd: String,
    running: bool,
    delete: oneshot::Sender<()>,
    stdin: Arc<tokio::sync::Mutex<ChildStdin>>,
    buf: String,
    buf_cursor: u64,
    cursor: u64,
    output: broadcast::Sender<PtyEvent>,
}

struct PtyChild(Child);

impl PtyChild {
    fn signal_group(&self, signal: libc::c_int) {
        // Only the wait task owns the child, and id() is None after it is reaped.
        if let Some(pgid) = self.0.id().and_then(|id| libc::pid_t::try_from(id).ok()) {
            // SAFETY: the unreaped child leads its own process group.
            unsafe { libc::killpg(pgid, signal) };
        }
    }
}

impl Drop for PtyChild {
    fn drop(&mut self) {
        self.signal_group(libc::SIGKILL);
    }
}

impl PtySession {
    fn pb(&self) -> pb::PtySession {
        pb::PtySession {
            id: self.id.clone(),
            shell: self.command.clone(),
            cols: 80,
            rows: 24,
            cwd: self.cwd.clone(),
        }
    }
}
impl PtyState {
    pub(super) async fn visitor_session(
        &self,
        id: &str,
        p: &super::remote::Principal,
        ticket: Option<&str>,
    ) -> Option<String> {
        if !p.valid() || !p.grant.allow_shell {
            return None;
        }
        let mut rt = self.0.write().await;
        let (grant, revision, session) = rt.sessions.get(id)?.owner.as_ref()?;
        if *grant != p.grant.id || *revision != p.grant.revision {
            return None;
        }
        let out = session.clone();
        if let Some(token) = ticket
            && !rt
                .tickets
                .remove(token)
                .is_some_and(|(tid, exp)| tid == id && exp > Instant::now())
        {
            return None;
        }
        Some(out)
    }
    pub(super) async fn attach(
        &self,
        id: &str,
        cursor: Option<i64>,
    ) -> Option<(String, broadcast::Receiver<PtyEvent>)> {
        let rt = self.0.read().await;
        let s = rt.sessions.get(id).filter(|s| s.running)?;
        let from = match cursor {
            Some(-1) => s.cursor,
            Some(v) if v >= 0 => u64::try_from(v).unwrap_or(0),
            _ => 0,
        };
        let replay = if s.buf.is_empty() || from >= s.cursor {
            String::new()
        } else {
            usize::try_from(from.saturating_sub(s.buf_cursor))
                .ok()
                .filter(|&o| o < s.buf.len())
                .map_or_else(String::new, |o| {
                    s.buf[s.buf.ceil_char_boundary(o)..].to_owned()
                })
        };
        Some((replay, s.output.subscribe()))
    }
    pub(super) async fn write(&self, id: &str, data: &str) -> bool {
        let stdin = {
            let rt = self.0.read().await;
            let Some(s) = rt.sessions.get(id) else {
                return false;
            };
            s.stdin.clone()
        };
        stdin.lock().await.write_all(data.as_bytes()).await.is_ok()
    }
}
fn spawn_pty_reader<R: AsyncRead + Unpin + Send + 'static>(
    rt: Weak<RwLock<PtyRuntime>>,
    id: String,
    mut r: R,
) {
    tokio::spawn(async move {
        let mut buf = [0u8; 8192];
        while let Ok(n) = r.read(&mut buf).await
            && n > 0
        {
            let Some(rt) = rt.upgrade() else {
                break;
            };
            let chunk = String::from_utf8_lossy(&buf[..n]).into_owned();
            let mut st = rt.write().await;
            if let Some(s) = st.sessions.get_mut(&id) {
                s.cursor = s.cursor.saturating_add(chunk.len() as u64);
                s.buf.push_str(&chunk);
                if s.buf.len() > 2 * 1024 * 1024 {
                    let ex = s.buf.ceil_char_boundary(s.buf.len() - 2 * 1024 * 1024);
                    s.buf.drain(..ex);
                    s.buf_cursor = s.buf_cursor.saturating_add(ex as u64);
                }
                let _ = s.output.send(PtyEvent::Data(chunk));
            }
        }
    });
}
pub(super) async fn list_shells() -> V2Res<pb::ListShellsResponse> {
    let mut cands: BTreeSet<String> = [
        "/bin/bash",
        "/usr/bin/bash",
        "/bin/zsh",
        "/usr/bin/zsh",
        "/bin/sh",
        "/usr/bin/sh",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    if let Some(s) = std::env::var_os("SHELL").and_then(|v| v.into_string().ok()) {
        cands.insert(s);
    }
    let shells = cands
        .into_iter()
        .filter(|p| {
            std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .collect();
    Ok(Json(pb::ListShellsResponse { shells }))
}
pub(super) async fn create_pty(
    State(st): State<ServerState>,
    Json(req): Json<pb::CreatePtyRequest>,
) -> V2Res<pb::PtySession> {
    let cwd = if req.cwd.trim().is_empty() {
        scope_directory(&req.directory)?
            .to_string_lossy()
            .into_owned()
    } else if Path::new(req.cwd.trim()).is_absolute() {
        req.cwd.trim().to_owned()
    } else {
        return Err(V2Error::invalid_argument(format!(
            "the pty cwd must be an absolute path, got `{}`",
            req.cwd
        )));
    };
    let command = if req.shell.is_empty() {
        std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into())
    } else {
        req.shell
    };
    std::fs::create_dir_all(&cwd).map_err(|e| V2Error::internal(e.to_string()))?;
    start_pty(st, command, cwd, None).await
}
pub(super) async fn visitor_pty(
    st: ServerState,
    session: String,
    cwd: std::path::PathBuf,
    p: &super::remote::Principal,
) -> V2Res<pb::PtySession> {
    let sandbox = super::remote::visitor::sandbox::Sandbox::prepare(cwd.clone())
        .await
        .map_err(|_| V2Error::failed_precondition("visitor sandbox unavailable"))?;
    if !p.valid() || !p.grant.allow_shell {
        return Err(V2Error::new(Code::PermissionDenied, "remote access denied"));
    }
    let owner = VisitorPty {
        grant: p.grant.id.clone(),
        revision: p.grant.revision,
        session,
        revoked: p.cancel.clone(),
        sandbox,
    };
    start_pty(
        st,
        "/bin/bash".into(),
        cwd.to_string_lossy().into_owned(),
        Some(owner),
    )
    .await
}
async fn start_pty(
    st: ServerState,
    command: String,
    cwd: String,
    mut visitor: Option<VisitorPty>,
) -> V2Res<pb::PtySession> {
    let result = if let Some(v) = visitor.as_mut() {
        v.sandbox.command.spawn()
    } else {
        Command::new(&command)
            .current_dir(&cwd)
            .env("TERM", "xterm-256color")
            .env("HYA_TERMINAL", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
    };
    let mut child = PtyChild(result.map_err(|e| V2Error::internal(e.to_string()))?);
    let (Some(stdin), Some(stdout), Some(stderr)) = (
        child.0.stdin.take(),
        child.0.stdout.take(),
        child.0.stderr.take(),
    ) else {
        return Err(V2Error::internal("pty pipes unavailable"));
    };
    let (delete, deleted) = oneshot::channel();
    let mut rt = st.pty.0.write().await;
    rt.next += 1;
    let id = format!("pty_{:x}", rt.next);
    let sess = PtySession {
        owner: visitor
            .as_ref()
            .map(|v| (v.grant.clone(), v.revision, v.session.clone())),
        id: id.clone(),
        command,
        cwd,
        running: true,
        delete,
        stdin: Arc::new(tokio::sync::Mutex::new(stdin)),
        buf: String::new(),
        buf_cursor: 0,
        cursor: 0,
        output: broadcast::channel(256).0,
    };
    let pb_sess = sess.pb();
    rt.sessions.insert(id.clone(), sess);
    drop(rt);
    let rt = Arc::downgrade(&st.pty.0);
    let drain_state = st.clone();
    spawn_pty_reader(rt.clone(), id.clone(), stdout);
    spawn_pty_reader(rt.clone(), id.clone(), stderr);
    let closed = st.streams.closed();
    tokio::spawn(async move {
        // Keep the private working copy alive until the whole process group exits.
        let revoked = async {
            match visitor.as_ref() {
                Some(v) => v.revoked.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        let wait = async {
            tokio::select! {
                biased;
                result = deleted => {
                    // Explicit DELETE is graceful. Dropping the runtime must stop the group.
                    child.signal_group(if result.is_ok() && visitor.is_none() { libc::SIGTERM } else { libc::SIGKILL });
                },
                _ = child.0.wait() => return,
            }
            let _ = child.0.wait().await;
        };
        tokio::select! {
            biased;
            () = closed => {
                child.signal_group(libc::SIGKILL);
                let _ = child.0.wait().await;
            }
            () = revoked => {
                child.signal_group(libc::SIGKILL);
                let _ = child.0.wait().await;
            }
            () = wait => {}
        }
        drop(visitor);
        if let Some(dc) = drain_state.drain_client() {
            dc.unpin_pty(id.clone()).await;
        }
        let Some(rt) = rt.upgrade() else {
            return;
        };
        let mut st = rt.write().await;
        let Some(s) = st.sessions.get_mut(&id) else {
            return;
        };
        s.running = false;
        let _ = s.output.send(PtyEvent::End);
        st.exited.push_back(id);
        while st.exited.len() > 25 {
            if let Some(old) = st.exited.pop_front() {
                st.tickets.retain(|_, (pid, _)| pid != &old);
                if let Some(s) = st.sessions.remove(&old) {
                    let _ = s.output.send(PtyEvent::End);
                }
            }
        }
    });
    Ok(Json(pb_sess))
}
fn pty_nf(id: &str) -> V2Error {
    V2Error::not_found(format!("pty session not found: {id}"))
}
ep!(path get_pty(st, id) -> pb::PtySession {
    st.pty.0.read().await.sessions.get(&id).map(PtySession::pb).ok_or_else(|| pty_nf(&id))?
});
pub(super) async fn update_pty(
    st: State<ServerState>,
    id: AxumPath<String>,
    _: Json<pb::UpdatePtyRequest>,
) -> V2Res<pb::PtySession> {
    get_pty(st, id).await
}
ep!(path delete_pty(st, id) -> pb::DeletePtyResponse {
    let mut rt = st.pty.0.write().await;
    rt.tickets.retain(|_, (p, _)| p != &id);
    rt.exited.retain(|e| e != &id);
    let s = rt.sessions.remove(&id).ok_or_else(|| pty_nf(&id))?;
    let _ = s.output.send(PtyEvent::End);
    let _ = s.delete.send(());
    pb::DeletePtyResponse {}
});
ep!(path pty_connect_token(st, id) -> pb::CreateConnectTokenResponse {
    let mut rt = st.pty.0.write().await;
    if !rt.sessions.get(&id).is_some_and(|s| s.running) { return Err(pty_nf(&id)); }
    let now = Instant::now();
    rt.tickets.retain(|_, (_, exp)| *exp > now);
    let token = uuid::Uuid::new_v4().to_string();
    rt.tickets.insert(token.clone(), (id.clone(), now + Duration::from_secs(60)));
    pb::CreateConnectTokenResponse { url: format!("/v2/pty/{id}/connect?ticket={token}"), token }
});
pub(super) async fn pty_handle_frame(st: &ServerState, id: &str, frame: CF) -> Option<SF> {
    match frame {
        CF::Input(b) => {
            let _ = st.pty.write(id, &String::from_utf8_lossy(&b)).await;
            None
        }
        CF::Upload(u) => Some(SF::UploadFailed(pb::PtyUploadFailed {
            id: u.id,
            reason: "uploads are not supported by hya server PTY sessions".into(),
        })),
        _ => None,
    }
}
pub(super) async fn pty_connect_ws(
    State(st): State<ServerState>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<QMap>,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    {
        let mut rt = st.pty.0.write().await;
        if !rt.sessions.get(&id).is_some_and(|s| s.running) {
            return pty_nf(&id).into_response();
        }
        let Some(ticket) = q.get("ticket") else {
            return StatusCode::FORBIDDEN.into_response();
        };
        if !rt
            .tickets
            .remove(ticket)
            .is_some_and(|(p, exp)| p == id && exp > Instant::now())
        {
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    let Ok(ws) = ws else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let cursor = q.get("cursor").and_then(|v| v.parse::<i64>().ok());
    ws.on_upgrade(move |sock| pty_ws_loop(st, id, cursor, sock))
}
async fn pty_ws_loop(st: ServerState, id: String, cursor: Option<i64>, sock: WebSocket) {
    let Some((replay, mut evs)) = st.pty.attach(&id, cursor).await else {
        return;
    };
    let (mut tx, mut rx) = sock.split();
    let send = |f| {
        Message::Text(
            serde_json::to_string(&pb::PtyServerFrame { frame: Some(f) })
                .unwrap_or_default()
                .into(),
        )
    };
    if tx
        .send(send(SF::Output(replay.into_bytes())))
        .await
        .is_err()
    {
        return;
    }
    loop {
        tokio::select! {
            m = rx.next() => match m {
                Some(Ok(Message::Text(t))) => {
                    if let Ok(pb::PtyClientFrame { frame: Some(f) }) =
                        serde_json::from_slice::<pb::PtyClientFrame>(t.as_bytes())
                        && let Some(reply) = pty_handle_frame(&st, &id, f).await
                        && tx.send(send(reply)).await.is_err() { break; }
                }
                Some(Ok(Message::Binary(b))) => { let _ = st.pty.write(&id, &String::from_utf8_lossy(&b)).await; }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                _ => break,
            },
            ev = evs.recv() => match ev {
                Ok(PtyEvent::Data(c)) => if tx.send(send(SF::Output(c.into_bytes()))).await.is_err() { break; },
                Ok(PtyEvent::End) => { let _ = tx.send(send(SF::Exit(0))).await; break; }
                Err(broadcast::error::RecvError::Closed) => break,
                Err(broadcast::error::RecvError::Lagged(_)) => {}
            }
        }
    }
    let _ = tx.send(Message::Close(None)).await;
}

// --- Relay Control ---

#[derive(Clone, Copy, Debug)]
pub(crate) struct GrpcPeer(pub(crate) SocketAddr);
pub(super) fn check_loopback(
    relay: bool,
    peer: Option<SocketAddr>,
    headers: Option<&HeaderMap>,
) -> Result<(), &'static str> {
    if relay {
        Err("relay control is loopback-only: refused for relay request")
    } else if peer.is_none() {
        Err("relay control is loopback-only: unknown client address")
    } else if !peer.is_some_and(|p| p.ip().is_loopback()) {
        Err("relay control is loopback-only: non-loopback client")
    } else if headers.is_some_and(|h| h.contains_key("origin") || h.contains_key("sec-fetch-site"))
    {
        Err("relay control is refused for browser requests")
    } else {
        Ok(())
    }
}
pub(super) fn require_local_owner(ext: &Extensions, h: &HeaderMap) -> Result<(), V2Error> {
    let peer = ext
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0)
        .or_else(|| ext.get::<GrpcPeer>().map(|p| p.0));
    check_loopback(Origin::of(ext) == Origin::Relay, peer, Some(h))
        .map_err(|m| V2Error::new(Code::PermissionDenied, m))
}
fn relay_status_pb(s: RelayStatus) -> pb::RelayStatus {
    use {RelayState as R, pb::RelayState as P};
    let since = s.connected_since.and_then(|t| {
        t.duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_millis()).ok())
            .and_then(super::convert::timestamp)
    });
    pb::RelayStatus {
        state: enum_i32!(s.state; R::Disconnected => P::Disconnected, R::Connecting => P::Connecting, R::Connected => P::Connected, R::Backoff => P::Backoff),
        proxy: s.proxy.unwrap_or_default(),
        room_id: s.room_id.unwrap_or_default(),
        redacted_link: s.redacted_link.unwrap_or_default(),
        transport: s.transport.map(|t| t.as_str().into()).unwrap_or_default(),
        binding: s
            .binding
            .as_ref()
            .map(|b| b.binding.as_str().into())
            .unwrap_or_default(),
        binding_reason: s
            .binding
            .as_ref()
            .map(|b| b.reason.to_string())
            .unwrap_or_default(),
        last_error: s.last_error.unwrap_or_default(),
        connected_since: since,
        active_streams: u32::try_from(s.active_streams).unwrap_or(u32::MAX),
        ephemeral: s.ephemeral,
    }
}
macro_rules! relay_ep {
    ($fn:ident($st:ident) -> pb::$Resp:ident $body:block) => {
        pub(super) async fn $fn(
            State($st): State<ServerState>,
            ext: Extensions,
            h: HeaderMap,
        ) -> V2Res<pb::$Resp> {
            require_local_owner(&ext, &h)?;
            Ok(Json($body))
        }
    };
    ($fn:ident($st:ident, $req:ident: pb::$Req:ident) -> pb::$Resp:ident $body:block) => {
        pub(super) async fn $fn(
            State($st): State<ServerState>,
            ext: Extensions,
            h: HeaderMap,
            Json($req): Json<pb::$Req>,
        ) -> V2Res<pb::$Resp> {
            require_local_owner(&ext, &h)?;
            Ok(Json($body))
        }
    };
}
relay_ep!(relay_status(st) -> pb::RelayStatus { relay_status_pb(st.relay.status()) });
relay_ep!(relay_disconnect(st, _r: pb::DisconnectRelayRequest) -> pb::RelayStatus {
    st.relay.disconnect().await;
    relay_status_pb(st.relay.status())
});
relay_ep!(relay_link(st) -> pb::RelayLinkResponse {
    let link = st.relay.link().ok_or_else(|| V2Error::new(Code::FailedPrecondition, "not connected to a relay (hya relay connect <url>)"))?;
    pb::RelayLinkResponse { link: link.to_secret_string(), status: Some(relay_status_pb(st.relay.status())) }
});
relay_ep!(relay_rotate(st, _r: pb::RotateRelayKeyRequest) -> pb::RelayLinkResponse {
    pb::RelayLinkResponse {
        link: st.relay.rotate().await?.map(|l| l.to_secret_string()).unwrap_or_default(),
        status: Some(relay_status_pb(st.relay.status())),
    }
});
relay_ep!(relay_connect(st, req: pb::ConnectRelayRequest) -> pb::ConnectRelayResponse {
    if req.proxy_url.trim().is_empty() { return Err(V2Error::invalid_argument("proxy_url is required")); }
    let transport = match req.transport.trim() {
        "" => crate::relay_net::link::Transport::Auto,
        other => other.parse().map_err(|_| V2Error::invalid_argument(format!("unknown relay transport `{other}`")))?,
    };
    let extra_ca = Some(req.extra_ca_path.trim()).filter(|p| !p.is_empty()).map(PathBuf::from);
    if extra_ca.as_ref().is_some_and(|p| !p.is_absolute()) {
        return Err(V2Error::invalid_argument("the relay CA path must be absolute"));
    }
    let link = st.relay.connect(RelaySettings { proxy_url: req.proxy_url.trim().into(), transport, extra_ca, ephemeral: req.ephemeral }).await?;
    pb::ConnectRelayResponse { status: Some(relay_status_pb(st.relay.status())), link: link.to_secret_string() }
});
