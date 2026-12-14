//! Paired access is an extension of authenticated I/O. A header alone must
//! never manufacture a principal or turn a legacy relay into a local owner.
use super::{Json, V2Error, V2Res, core, extra, parse_project};
pub(super) use crate::server::relay_host::remote::Principal;
use crate::server::{ServerState, relay_host::remote::Manager};
use axum::{
    extract::{Path, Request, State},
    http::{Extensions, HeaderMap, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use hya_api::{error::Code, v2 as pb};
use std::sync::Arc;

fn denied() -> V2Error {
    V2Error::new(Code::PermissionDenied, "remote access denied")
}
fn failure(err: anyhow::Error) -> V2Error {
    V2Error::failed_precondition(err.to_string())
}
fn manager(st: &ServerState) -> Result<Arc<Manager>, V2Error> {
    st.relay.remote().map_err(failure)
}
fn empty() -> V2Res<pb::RemoteEmpty> {
    Ok(Json(pb::RemoteEmpty {}))
}

pub(crate) async fn guard(State(st): State<ServerState>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    let management = path.starts_with("/v2/remote/");
    if let Some(p) = req.extensions().get::<Principal>().cloned() {
        if !p.valid() {
            return denied().into_response();
        }
        if !p.owner() && !management {
            return visitor::dispatch(&st, p, req, next)
                .await
                .unwrap_or_else(IntoResponse::into_response);
        }
    }
    if management
        && let Err(e) = authorize(
            &st,
            req.extensions(),
            req.headers(),
            req.uri().path(),
            req.method().as_str(),
        )
        .await
    {
        return e.into_response();
    }
    let mut resp = next.run(req).await;
    if management {
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
    }
    resp
}
async fn authorize(
    st: &ServerState,
    ext: &Extensions,
    headers: &HeaderMap,
    path: &str,
    method: &str,
) -> Result<(), V2Error> {
    let Some(p) = ext.get::<Principal>() else {
        return extra::require_local_owner(ext, headers);
    };
    if path == "/v2/remote/me"
        || (method == "DELETE" && path.strip_prefix("/v2/remote/grants/") == Some(&p.grant.id))
    {
        return Ok(());
    }
    if !p.owner() {
        return Err(denied());
    }
    if method == "GET"
        || matches!(
            path,
            "/v2/remote/unlock" | "/v2/remote/unlock/challenge" | "/v2/remote/lock"
        )
    {
        return Ok(());
    }
    let t = headers
        .get("x-hya-remote-unlock")
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    if !manager(st)?.unlocked(&p.session, t).await {
        return Err(V2Error::new(Code::PermissionDenied, "REMOTE_LOCKED"));
    }
    Ok(())
}
pub(super) async fn me(ext: Extensions) -> V2Res<pb::RemoteGrant> {
    Ok(Json(
        ext.get::<Principal>()
            .map(|p| p.grant.clone())
            .unwrap_or_else(|| pb::RemoteGrant {
                role: pb::RemoteRole::Owner as i32,
                ..Default::default()
            }),
    ))
}
pub(super) async fn status(State(st): State<ServerState>) -> V2Res<pb::RemoteStatus> {
    Ok(Json(manager(&st)?.status().await))
}
pub(super) async fn diagnose(State(st): State<ServerState>) -> V2Res<pb::RemoteStatus> {
    let m = manager(&st)?;
    m.diagnose().await.map_err(failure)?;
    Ok(Json(m.status().await))
}
pub(super) async fn configure(
    State(st): State<ServerState>,
    ext: Extensions,
    Json(s): Json<pb::RemoteSettings>,
) -> V2Res<pb::RemoteStatus> {
    if ext.get::<Principal>().is_some() && !s.registration_key.is_empty() {
        return Err(denied());
    }
    Ok(Json(
        manager(&st)?
            .configure(s, ext.get::<Principal>())
            .await
            .map_err(failure)?,
    ))
}
fn caller(ext: &Extensions) -> Result<&str, V2Error> {
    ext.get::<Principal>()
        .map(|p| p.session.as_str())
        .ok_or_else(denied)
}
pub(super) async fn challenge(
    State(st): State<ServerState>,
    ext: Extensions,
) -> V2Res<pb::RemoteUnlock> {
    Ok(Json(
        manager(&st)?
            .unlock(caller(&ext)?, None)
            .await
            .map_err(failure)?,
    ))
}
pub(super) async fn unlock(
    State(st): State<ServerState>,
    ext: Extensions,
    Json(r): Json<pb::RemoteUnlock>,
) -> V2Res<pb::RemoteUnlock> {
    Ok(Json(
        manager(&st)?
            .unlock(caller(&ext)?, Some(&r.challenge))
            .await
            .map_err(failure)?,
    ))
}
pub(super) async fn lock(State(st): State<ServerState>, ext: Extensions) -> V2Res<pb::RemoteEmpty> {
    manager(&st)?.lock(caller(&ext)?).await;
    empty()
}
pub(super) async fn pair(
    State(st): State<ServerState>,
    Json(r): Json<pb::CreatePairingRequest>,
) -> V2Res<pb::RemotePairing> {
    if let Some(scope) = r.scope.as_ref().and_then(|s| s.resource.as_ref()) {
        match scope {
            pb::remote_scope::Resource::SessionId(s) => {
                core::get_session_info(&st, s).await?;
            }
            pb::remote_scope::Resource::ProjectId(p) => {
                st.store()
                    .get_project(parse_project(p)?)
                    .await?
                    .ok_or_else(|| V2Error::not_found("unknown project"))?;
            }
        }
    }
    Ok(Json(manager(&st)?.issue(r).await.map_err(failure)?))
}
pub(super) async fn pairing(
    State(st): State<ServerState>,
    Path(id): Path<String>,
) -> V2Res<pb::RemotePairing> {
    Ok(Json(
        manager(&st)?.pairing(&id, None).await.map_err(failure)?,
    ))
}
pub(super) async fn approve(
    State(st): State<ServerState>,
    Path(id): Path<String>,
    Json(r): Json<pb::ApprovePairingRequest>,
) -> V2Res<pb::RemotePairing> {
    Ok(Json(
        manager(&st)?
            .pairing(&id, Some(&r.request_id))
            .await
            .map_err(failure)?,
    ))
}
pub(super) async fn cancel(
    State(st): State<ServerState>,
    Path(id): Path<String>,
) -> V2Res<pb::RemoteEmpty> {
    manager(&st)?.cancel(&id).await;
    empty()
}
pub(super) async fn devices(
    State(st): State<ServerState>,
    axum::extract::Query(q): axum::extract::Query<super::QMap>,
) -> V2Res<pb::RemoteDevices> {
    let req: pb::ListRemoteDevicesRequest = super::query_request(&[], &q)?;
    let (grants, page) = super::paginate(manager(&st)?.devices().await, &req.page)?;
    Ok(Json(pb::RemoteDevices {
        grants,
        page: Some(page),
    }))
}
pub(super) async fn revoke(
    ext: Extensions,
    State(st): State<ServerState>,
    Path(id): Path<String>,
) -> V2Res<pb::RemoteEmpty> {
    manager(&st)?
        .revoke(Some(&id), None, ext.get::<Principal>())
        .await
        .map_err(failure)?;
    empty()
}
pub(super) async fn revoke_device(
    ext: Extensions,
    State(st): State<ServerState>,
    Path(id): Path<String>,
) -> V2Res<pb::RemoteEmpty> {
    manager(&st)?
        .revoke(None, Some(&id), ext.get::<Principal>())
        .await
        .map_err(failure)?;
    empty()
}
pub(super) async fn revoke_all(
    ext: Extensions,
    State(st): State<ServerState>,
) -> V2Res<pb::RemoteEmpty> {
    manager(&st)?
        .revoke(None, None, ext.get::<Principal>())
        .await
        .map_err(failure)?;
    if st.relay.status().state != crate::server::relay_host::RelayState::Disconnected {
        st.relay.rotate().await?;
        st.relay.disconnect().await;
    }
    empty()
}
pub(super) async fn update(
    State(st): State<ServerState>,
    Path(id): Path<String>,
    Json(mut r): Json<pb::UpdateGrantRequest>,
) -> V2Res<pb::RemoteGrant> {
    r.id = id;
    Ok(Json(manager(&st)?.update(r).await.map_err(failure)?))
}

pub(super) mod visitor;
