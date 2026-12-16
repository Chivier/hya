//! Bind the host's optional update service to v2.
use super::{Json, QMap, V2Error, V2Res, body_or_default, query_request};
use crate::app::control::UpdateControl;
use crate::server::{ServerState, SharedState};
use axum::extract::{Query, State};
use hya_api::v2 as pb;

fn updater(st: &ServerState) -> Result<&dyn UpdateControl, V2Error> {
    st.update_control
        .as_deref()
        .ok_or_else(|| V2Error::unavailable("this host does not provide updates"))
}

pub(super) async fn check_update(
    State(st): State<SharedState>,
    Query(q): Query<QMap>,
) -> V2Res<pb::CheckUpdateResponse> {
    let request = query_request(&[], &q)?;
    Ok(Json(updater(&st)?.check(request).await?))
}

pub(super) async fn apply_update(
    State(st): State<SharedState>,
    body: axum::body::Bytes,
) -> V2Res<pb::ApplyUpdateResponse> {
    let request = body_or_default(&body)?;
    Ok(Json(
        updater(&st)?.apply(request, st.update_progress.clone())?,
    ))
}

pub(super) async fn rollback_update(
    State(st): State<SharedState>,
    body: axum::body::Bytes,
) -> V2Res<pb::RollbackUpdateResponse> {
    let request = body_or_default(&body)?;
    Ok(Json(
        updater(&st)?.rollback(request, st.update_progress.clone())?,
    ))
}
