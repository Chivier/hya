//! Resolve directory and session scope only for requests that need application state.
use crate::app::{commands::CatalogPlace, control::parse_session};
use crate::core_kernel::CoreError;
use crate::server::{ApiError, ServerState};
use hya_domain::domain::SessionId;
use std::path::PathBuf;

pub(crate) fn request_scope(requested: &str) -> Result<Option<PathBuf>, ApiError> {
    let named = requested.trim();
    if named.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(named);
    if !path.is_absolute() {
        return Err(ApiError::invalid_argument(format!(
            "the directory scope must be an absolute path, got `{named}`"
        )));
    }
    Ok(Some(path))
}
pub(crate) async fn catalog_scope(st: &ServerState, req: &str) -> Result<CatalogPlace, ApiError> {
    Ok(CatalogPlace::for_directory(st.command_catalog(), request_scope(req)?).await?)
}
impl ServerState {
    pub async fn refresh_directory_bundles(&self, directory: &str) -> Result<bool, ApiError> {
        let place = catalog_scope(self, directory).await?;
        Ok(place.refresh_bundles(self.command_catalog()).await?.changed)
    }
}

pub(crate) async fn session_workdir(
    st: &ServerState,
    session: SessionId,
) -> Result<PathBuf, CoreError> {
    st.store()
        .read_projection_core(session)
        .await?
        .session
        .workdir
        .as_ref()
        .map(PathBuf::from)
        .ok_or_else(|| CoreError::Invalid(format!("session not found: {session}")))
}

pub(crate) async fn scope_session(
    st: &ServerState,
    session: &str,
) -> Result<Option<SessionId>, ApiError> {
    let s = session.trim();
    if s.is_empty() {
        return Ok(None);
    }
    let id = parse_session(s)?;
    st.require_session(id).await?;
    Ok(Some(id))
}
pub(crate) fn scope_directory(requested: &str) -> Result<PathBuf, ApiError> {
    request_scope(requested)?.ok_or_else(|| {
        ApiError::invalid_argument(
            "this rpc needs a directory scope: set the request's `directory` field (hya server has no working directory)",
        )
    })
}
