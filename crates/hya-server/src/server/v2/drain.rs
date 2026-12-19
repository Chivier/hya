//! Route live session state to its owning Tier 2 predecessor. Delegated
//! writes replicate durable events, but not in-flight turns or interactions.

use std::sync::LazyLock;
use std::time::Duration;

use axum::body::Body;
use axum::http::header;
use axum::response::{IntoResponse as _, Response};
use futures::StreamExt as _;
use hya_api::error::Code;
use hya_api::sdk::{Client, ClientError};
use hya_api::v2 as pb;
use hya_domain::domain::SessionId;

use super::V2Error;
use crate::server::ServerState;
use crate::server::watchers::WatchGuard;

// Marks a request one process forwarded to another. Ownership can change
// while a pin release is in flight, so the receiver serves it locally rather
// than forwarding it back.
const HOP: &str = "x-hya-drain-hop";

pub(super) fn forwarded(headers: &axum::http::HeaderMap) -> bool {
    headers.contains_key(HOP)
}

// Use the existing v2 binding so a newer server can serve an older ACP
// process without requiring a new handoff protocol on the predecessor.
fn http() -> Result<&'static reqwest::Client, V2Error> {
    static HTTP: LazyLock<reqwest::Result<reqwest::Client>> = LazyLock::new(|| {
        let mut hop = reqwest::header::HeaderMap::new();
        hop.insert(HOP, reqwest::header::HeaderValue::from_static("1"));
        reqwest::Client::builder()
            .default_headers(hop)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .build()
    });
    HTTP.as_ref()
        .map_err(|e| V2Error::internal(format!("build drain client: {e}")))
}

pub(super) fn client(url: &str) -> Result<Client, V2Error> {
    Ok(Client::with_http_client(
        url.trim_end_matches('/'),
        http()?.clone(),
    ))
}

pub(super) fn error(error: ClientError) -> V2Error {
    match error {
        // In particular, ACP retries session_busy but fails on unavailable.
        ClientError::Api { code, message } => {
            V2Error::new(Code::from_wire(&code).unwrap_or(Code::Unavailable), message)
        }
        other => V2Error::unavailable(format!("draining server request failed: {other}")),
    }
}

// A peer from before SteerTurn has no such route: its 404 without a hya code
// means nothing was recorded, so answer as a daemon that shuts down does.
pub(super) fn steer_error(e: ClientError) -> V2Error {
    match e {
        ClientError::Api { code, .. } if code == "404" => V2Error::new(
            Code::SessionBusy,
            "the daemon that owns this session during the handoff predates steering",
        ),
        e => error(e),
    }
}

// A peer from before steering rejects a turn's `clientMessageId` as an unknown
// field, so it recorded nothing: answer as for a steer it cannot take. A peer
// that knows the key answers `invalid_argument` for a recorded one, which
// passes through.
pub(super) fn create_turn_error(e: ClientError) -> V2Error {
    match e {
        ClientError::Api { code, message }
            if code == "invalid_argument"
                && ["clientMessageId", "client_message_id"]
                    .iter()
                    .any(|f| message.contains(&format!("unknown field `{f}`"))) =>
        {
            V2Error::new(
                Code::SessionBusy,
                "the daemon that runs this session during the handoff predates steering",
            )
        }
        e => error(e),
    }
}

// A predecessor only finishes the turns it already admitted. It shares the
// bundle registry, which the upgrade may have rewritten for this binary, so a
// new turn there can fail to resolve its catalog. Take an idle session back
// before admitting a new turn. Returns the owner that must still serve it,
// which is only the case while its tree is busy (the owner then answers 409).
pub(super) async fn reclaim_idle(
    st: &ServerState,
    session: SessionId,
) -> Option<std::sync::Arc<dyn hya_session::handoff::DrainingPeer>> {
    let peer = st.draining_peers.peer_for_session(session)?;
    match peer.unpin_and_reload_session(session, false).await {
        Ok(r) if r.busy => return Some(peer),
        Ok(_) => {}
        Err(e) => tracing::warn!(%session, %e, "could not reclaim session from draining server"),
    }
    // The owner unpins through the ordered handoff stream before it replies.
    if let Some(owner) = st.draining_peers.peer_for_session(session) {
        return Some(owner);
    }
    let latest = st.server_generation();
    st.bump_metadata_epoch();
    st.notify_session_generation_changed(
        session,
        pb::SessionGenerationChanged {
            runtime_generation: latest,
            latest_generation: latest,
            reload_pending: false,
        },
    );
    None
}

// The same rule on the predecessor, for clients that reuse a connection
// opened before the handoff: release the idle tree and let the successor
// admit the turn. Close an HTTP/1 connection so later polls reach the owner.
pub(super) async fn hand_off_turn(
    st: &ServerState,
    session: SessionId,
    req: &pb::CreateTurnRequest,
    version: axum::http::Version,
) -> Result<Response, V2Error> {
    let url = st
        .replacement_url()
        .ok_or_else(|| V2Error::unavailable("this hya server is handing off to its successor"))?;
    let tree = st
        .session_runs()
        .prepare_reload_tree(session, false)
        .await
        .ok_or_else(crate::app::control::ApiError::session_busy)?;
    st.notify_session_handoff(&tree);
    tokio::task::yield_now().await;
    if let Some(dc) = st.drain_client() {
        dc.unpin_sessions(tree).await;
    }
    let turn = client(&url)?
        .create_turn_request(req)
        .await
        .map_err(create_turn_error)?;
    let mut res = axum::Json(turn).into_response();
    if version < axum::http::Version::HTTP_2 {
        res.headers_mut().insert(
            header::CONNECTION,
            axum::http::HeaderValue::from_static("close"),
        );
    }
    Ok(res)
}

// Only the owning process has the run registry and completion receiver.
// A projected user message may already be finished before the first assistant
// event is committed. Never use that as the outcome of a still-pinned turn.
// A draining server that handed a session off (or never owned it) has neither
// the run nor a current projection: read the turn from its successor.
pub(super) async fn read_turn(
    st: &ServerState,
    session: SessionId,
    turn: &str,
    timeout_ms: Option<u64>,
    forwarded: bool,
) -> Result<Option<pb::TurnInfo>, V2Error> {
    if forwarded {
        return Ok(None);
    }
    let Some(peer) = st.draining_peers.peer_for_session(session) else {
        let Some(url) = st.successor_for(session) else {
            return Ok(None);
        };
        return turn_on(&client(&url)?, session, turn, timeout_ms)
            .await
            .map(Some)
            .map_err(error);
    };
    // A concurrent reload or cancel can release the last pin and close the
    // connection. Only reads may fall back to the now-local session.
    match turn_on(&client(peer.drain_url())?, session, turn, timeout_ms).await {
        Ok(info) => Ok(Some(info)),
        Err(_) if st.draining_peers.peer_for_session(session).is_none() => Ok(None),
        Err(e) => Err(error(e)),
    }
}

async fn turn_on(
    client: &Client,
    session: SessionId,
    turn: &str,
    timeout_ms: Option<u64>,
) -> Result<pb::TurnInfo, ClientError> {
    match timeout_ms {
        Some(timeout_ms) => {
            client
                .wait_turn_request(&pb::WaitTurnRequest {
                    session: session.to_string(),
                    turn: turn.to_owned(),
                    timeout_ms,
                })
                .await
        }
        None => client.get_turn(&session.to_string(), turn).await,
    }
}

// Keep the watch alive on both processes. The predecessor tracks editor
// attendance for permissions and emits the handoff notice when the pin ends.
pub(super) async fn session_sse(
    st: &ServerState,
    base: &str,
    session: SessionId,
    req: &pb::StreamSessionEventsRequest,
    watch: WatchGuard,
) -> Result<Response, V2Error> {
    let base = base.trim_end_matches('/');
    let url = format!(
        "{base}/v2/sessions/{session}/events/stream?sinceSeq={}&includeDescendants={}",
        req.since_seq, req.include_descendants
    );
    let response = http()?
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| V2Error::unavailable(format!("open draining session stream: {e}")))?;
    let closed = st.streams.closed();
    let bytes = response.bytes_stream().take_until(async move {
        let _watch = watch;
        closed.await;
    });
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(bytes))
        .map_err(|e| V2Error::internal(e.to_string()))
}

// Fetch all pages before paginating the merged, global snapshot. A stopped
// predecessor must not block pending requests on the other generations.
async fn pending_on(
    url: &str,
    kind: Option<pb::InteractionType>,
) -> Result<Vec<pb::Interaction>, V2Error> {
    let client = client(url)?;
    let mut items = Vec::new();
    let mut req = pb::ListInteractionsRequest {
        r#type: kind.unwrap_or_default() as i32,
        ..Default::default()
    };
    let mut cursor = String::new();
    loop {
        req.page = Some(pb::PageRequest { limit: 500, cursor });
        let page = client
            .list_interactions_request(&req)
            .await
            .map_err(error)?;
        items.extend(page.interactions);
        let Some(next) = page
            .page
            .filter(|p| p.has_more && !p.next_cursor.is_empty())
        else {
            return Ok(items);
        };
        cursor = next.next_cursor;
    }
}

pub(super) async fn pending_interactions(
    st: &ServerState,
    kind: Option<pb::InteractionType>,
) -> Vec<pb::Interaction> {
    let mut urls = st.draining_peers.all_drain_urls();
    if urls.is_empty() {
        return Vec::new();
    }
    urls.sort_unstable();
    let mut replies = futures::stream::iter(urls)
        .map(|url| async move {
            let reply = tokio::time::timeout(Duration::from_secs(2), pending_on(&url, kind)).await;
            (url, reply)
        })
        .buffered(8);
    let mut items = Vec::new();
    while let Some((url, reply)) = replies.next().await {
        let Ok(Ok(pending)) = reply else { continue };
        // Older generations may know about each other during a chained upgrade.
        items.extend(pending.into_iter().filter(|item| {
            item.session
                .parse()
                .ok()
                .and_then(|s| st.draining_peers.peer_for_session(s))
                .is_some_and(|owner| owner.drain_url() == url)
        }));
    }
    items
}

// Interaction requests carry only an id. Resolve it against the pending
// snapshot before sending a response to exactly one owning generation.
pub(super) async fn interaction_owner(
    st: &ServerState,
    id: &str,
) -> Result<Option<(Client, pb::Interaction)>, V2Error> {
    let pending = pending_interactions(st, None).await;
    let Some(item) = pending.into_iter().find(|i| i.id == id) else {
        return Ok(None);
    };
    let Some(peer) = st
        .draining_peers
        .peer_for_session(super::parse_session(&item.session)?)
    else {
        return Ok(None);
    };
    Ok(Some((client(peer.drain_url())?, item)))
}

// Pre-fix binaries begin a raw SQLite transaction for a scoped grant.
// After handoff that writer is closed. Its exact pre-commit failure leaves
// the request pending. Honor only the current call in that case. Never
// retry an ambiguous transport error or create a more permissive grant.
pub(super) async fn respond_group(
    client: &Client,
    interaction: &pb::Interaction,
    group: pb::PermissionGroupResponse,
) -> Result<pb::RespondInteractionResponse, ClientError> {
    use pb::ApprovalScope as Scope;
    let temporary = group.decision() == pb::PermissionGroupDecision::Allow
        && matches!(group.scope(), Scope::Step | Scope::Turn | Scope::Session)
        && group.budget != Some(0)
        && interaction
            .group
            .as_ref()
            .is_some_and(|info| info.available_scopes.contains(&(Scope::Call as i32)));
    let result = client.respond_permission_group(interaction, group).await;
    if temporary
        && let Err(ClientError::Api { code, message }) = &result
        && code == Code::Internal.as_str()
        && message == "sqlite: attempted to acquire a connection on a closed pool"
    {
        tracing::warn!(
            "old daemon cannot store a temporary grant after handoff, approving this call only"
        );
        return client
            .respond_permission_group(
                interaction,
                pb::PermissionGroupResponse {
                    decision: pb::PermissionGroupDecision::Allow as i32,
                    scope: Scope::Call as i32,
                    budget: None,
                },
            )
            .await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, http::StatusCode, routing::post};
    use pb::{ApprovalScope as Scope, PermissionGroupDecision as Decision};
    use serde_json::json;

    #[tokio::test]
    async fn only_a_known_pre_commit_failure_can_narrow_a_temporary_approval()
    -> Result<(), Box<dyn std::error::Error>> {
        let app = Router::new().route(
            "/v2/interactions/{id}/respond",
            post(
                |Json(req): Json<pb::RespondInteractionRequest>| async move {
                    let Some(pb::respond_interaction_request::Response::PermissionGroup(g)) =
                        req.response
                    else {
                        panic!("expected a group response")
                    };
                    if g.scope() == Scope::Call {
                        assert_eq!(g.decision(), Decision::Allow);
                        return (StatusCode::OK, Json(json!({"applied": true})));
                    }
                    let msg = if req.request == "legacy" {
                        "sqlite: attempted to acquire a connection on a closed pool"
                    } else {
                        "sqlite: ambiguous commit error"
                    };
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"error":{"code":"internal","message":msg}})),
                    )
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let client =
            client(&format!("http://{}", listener.local_addr()?)).map_err(|e| e.message)?;
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        for (id, decision, scope, applied) in [
            ("legacy", Decision::Allow, Scope::Step, true),
            ("legacy", Decision::Allow, Scope::Always, false),
            ("legacy", Decision::DenyGroup, Scope::Unspecified, false),
            ("unknown", Decision::Allow, Scope::Turn, false),
        ] {
            let ask = pb::Interaction {
                id: id.into(),
                group: Some(pb::PermissionGroupInfo {
                    available_scopes: vec![Scope::Call as i32, scope as i32],
                    ..Default::default()
                }),
                ..Default::default()
            };
            let group = pb::PermissionGroupResponse {
                decision: decision as i32,
                scope: scope as i32,
                budget: None,
            };
            let result = respond_group(&client, &ask, group).await;
            assert_eq!(
                matches!(&result, Ok(r) if r.applied),
                applied,
                "{id} {decision:?} {scope:?}: {result:?}"
            );
        }
        server.abort();
        Ok(())
    }
}
