//! HTTP and gRPC adapters keep an admitted session lease until stream closure.
use super::{Json, V2Error, V2Res, access::require_local_owner, ep};
use crate::app::mcp::{self, McpServers};
use crate::server::{SharedState, watchers::Wait};
use axum::extract::{Path as AxumPath, State};
use axum::http::{Extensions, HeaderMap};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use futures::{Stream, StreamExt, stream};
use hya_api::v2 as pb;
use serde_json::json;
use std::convert::Infallible;

ep!(mcp_status(st) -> pb::GetMcpStatusResponse {
    McpServers(st.mcp_control.as_ref()).status().await
});
ep!(mcp_add(st, json req: pb::AddMcpServerRequest) -> pb::McpServerStatus {
    McpServers(st.mcp_control.as_ref()).add(req).await?
});
macro_rules! mcp_eps {
    (toggle: { $($f:ident = $en:expr;)* } stub: { $($sf:ident -> pb::$R:ident = $msg:expr;)* }) => {
        $(pub(super) async fn $f(State(st): State<SharedState>, AxumPath(n): AxumPath<String>) -> V2Res<pb::McpServerStatus> { Ok(Json(McpServers(st.mcp_control.as_ref()).set_enabled(n, $en).await?)) })*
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
pub(super) async fn open_mcp_session(
    st: SharedState,
    req: pb::OpenMcpSessionRequest,
) -> Result<impl Stream<Item = pb::OpenMcpSessionResponse> + Send + use<>, V2Error> {
    let lease = mcp::open_session(&st.sessions(), &st.session_defaults(), req, |id| {
        st.watchers.schedule(id, Wait::Unclaimed)
    })
    .await?;
    let session = lease.session.to_string();
    let closed = st.streams.closed();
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
