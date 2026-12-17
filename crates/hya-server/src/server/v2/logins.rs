//! Provider types and interactive sign-in endpoints (`hya.v2.Auth`).

use std::time::Duration;

use hya_api::error::Code;
use hya_api::v2 as pb;

use super::catalog::provider_control as manager;
use crate::app::provider_forms;
use crate::app::provider_login::{LoginError, LoginSnapshot, LoginStart};
use crate::server::ServerState;
use crate::server::v2::{V2Error, ep};

/// Longest long poll `GetProviderLogin` allows.
const MAX_WAIT: Duration = Duration::from_secs(30);

/// Maps a sign-in error onto the API's error codes.
fn api_error(e: LoginError) -> V2Error {
    match e {
        LoginError::Invalid(m) => V2Error::invalid_argument(m),
        LoginError::NotFound(_) => V2Error::not_found(e.to_string()),
        LoginError::Conflict(m) => V2Error::new(Code::FailedPrecondition, m),
    }
}

fn to_pb(st: &ServerState, snapshot: LoginSnapshot) -> pb::ProviderLogin {
    provider_forms::login(snapshot, |pid| super::catalog::provider_info(st, pid))
}

ep!(list_provider_types(st) -> pb::ListProviderTypesResponse {
    let kinds = manager(&st)?.shared_kinds().load_full();
    pb::ListProviderTypesResponse {
        types: provider_forms::provider_types(&kinds),
    }
});

ep!(start_provider_login(st, json req: pb::StartProviderLoginRequest) -> pb::ProviderLogin {
    let m = manager(&st)?;
    let notify = std::sync::Arc::downgrade(&st);
    let snap = m
        .start_login(
            LoginStart::from(req),
            move || {
                if let Some(st) = notify.upgrade() {
                    st.notify_catalog_updated();
                }
            },
        )
        .map_err(api_error)?;
    to_pb(&st, snap)
});

ep!(get_provider_login(st, path id as "loginId", query req: pb::GetProviderLoginRequest) -> pb::ProviderLogin {
    let wait = Duration::from_millis(req.wait_ms).min(MAX_WAIT);
    let snap = manager(&st)?
        .logins()
        .get(&req.login_id, req.after, wait)
        .await
        .map_err(api_error)?;
    to_pb(&st, snap)
});

ep!(answer_provider_login(st, path id, json req: pb::AnswerProviderLoginRequest) -> pb::ProviderLogin {
    let snap = manager(&st)?
        .logins()
        .answer(&id, req.values.into_iter().collect())
        .map_err(api_error)?;
    to_pb(&st, snap)
});

ep!(cancel_provider_login(st, path id) -> pb::ProviderLogin {
    let snap = manager(&st)?.logins().cancel(&id).map_err(api_error)?;
    to_pb(&st, snap)
});
