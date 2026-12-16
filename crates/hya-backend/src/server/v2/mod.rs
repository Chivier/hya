//! `hya.v2` HTTP/SSE/WS and gRPC bindings.

mod access;
pub(crate) mod catalog;
pub(crate) mod convert;
pub(crate) mod core;
mod drain;
pub(crate) mod extra;
mod grpc;
mod logins;
mod mcp;
pub(crate) mod remote;
mod routes;
mod settings;
mod updates;
mod visitor_sandbox;

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::app::control::ApiError;
use crate::core_kernel::CoreError;
use axum::body::{Body, Bytes};
use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, OptionalFromRequest, Request};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
pub(crate) use hya_api::cursor::paginate;
use hya_api::error::Code;
use hya_native_v3_wire::domain::{MessageId, ProjectId, SessionId};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::server::ServerState;
use crate::server::support::CatalogPlace;

pub use grpc::V2Grpc;
pub use routes::router;

pub(crate) type V2Res<T> = Result<Json<T>, V2Error>;
pub(crate) type QMap = BTreeMap<String, String>;

macro_rules! enum_i32 {
    ($v:expr; $($pat:pat => $out:expr),* $(,)?) => { (match $v { $($pat => $out,)* }) as i32 };
}
macro_rules! err_from {
    ($ty:ty as $E:ident => { $($pat:pat => $code:expr),* $(,)? }) => {
        impl From<$ty> for V2Error {
            fn from(err: $ty) -> Self {
                use $ty as $E;
                let code = match &err { $($pat => $code,)* };
                Self::new(code, err.to_string())
            }
        }
    };
}
// The route table determines the method. Endpoint arguments declare their
// extractors in order. For queries a path can supply a named request field.
macro_rules! ep {
    ($fn:ident($st:ident $(, extensions $ext:ident)? $(, path $id:ident)? $(, json $req:ident: $Req:ty)?) -> $R:ty $body:block) => {
        pub(super) async fn $fn(
            axum::extract::State($st): axum::extract::State<crate::server::SharedState>,
            $($ext: axum::http::Extensions,)?
            $(axum::extract::Path($id): axum::extract::Path<String>,)?
            $(crate::server::v2::Json($req): crate::server::v2::Json<$Req>,)?
        ) -> crate::server::v2::V2Res<$R> {
            Ok(crate::server::v2::Json($body))
        }
    };
    ($fn:ident($st:ident $(, path $id:ident as $key:literal)?, query $req:ident: $Req:ty) -> $R:ty $body:block) => {
        pub(super) async fn $fn(
            axum::extract::State($st): axum::extract::State<crate::server::SharedState>,
            $(axum::extract::Path($id): axum::extract::Path<String>,)?
            axum::extract::Query(q): axum::extract::Query<crate::server::v2::QMap>,
        ) -> crate::server::v2::V2Res<$R> {
            let $req: $Req = crate::server::v2::query_request(&[$(($key, &$id))?], &q)?;
            Ok(crate::server::v2::Json($body))
        }
    };
}
pub(crate) use {enum_i32, ep};

pub(crate) struct Json<T>(pub(crate) T);

fn json_body_rejection(rejection: JsonRejection) -> Response {
    if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return rejection.into_response();
    }
    V2Error::invalid_argument(format!("invalid request body: {}", rejection.body_text()))
        .into_response()
}

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for Json<T> {
    type Rejection = Response;
    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        <axum::Json<T> as FromRequest<S>>::from_request(req, state)
            .await
            .map(|axum::Json(value)| Self(value))
            .map_err(json_body_rejection)
    }
}
/// Only an empty body is absent; any other body must be valid JSON, so a
/// malformed PUT is rejected instead of read as a clear.
impl<T: DeserializeOwned, S: Send + Sync> OptionalFromRequest<S> for Json<T> {
    type Rejection = Response;
    async fn from_request(req: Request, state: &S) -> Result<Option<Self>, Self::Rejection> {
        let (parts, body) = req.into_parts();
        let mut body_req = Request::new(body);
        // The Bytes extractor reads the route's body limit from extensions.
        *body_req.extensions_mut() = parts.extensions.clone();
        let bytes = Bytes::from_request(body_req, state)
            .await
            .map_err(|rejection| json_body_rejection(rejection.into()))?;
        if bytes.is_empty() {
            return Ok(None);
        }
        <Self as FromRequest<S>>::from_request(Request::from_parts(parts, Body::from(bytes)), state)
            .await
            .map(Some)
    }
}
impl<T: Serialize> IntoResponse for Json<T> {
    fn into_response(self) -> Response {
        axum::Json(self.0).into_response()
    }
}

fn strip_weak_etag(tag: &str) -> &str {
    let t = tag.trim();
    t.strip_prefix("W/")
        .or_else(|| t.strip_prefix("w/"))
        .unwrap_or(t)
}

pub(crate) fn etag_matches(headers: &HeaderMap, etag: &str) -> bool {
    let target = strip_weak_etag(etag);
    headers
        .get_all(axum::http::header::IF_NONE_MATCH)
        .iter()
        .any(|val| {
            val.to_str().is_ok_and(|raw| {
                raw.split(',').any(|part| {
                    let p = part.trim();
                    p == "*" || strip_weak_etag(p) == target
                })
            })
        })
}

pub(crate) fn json_etag_response(
    headers: &HeaderMap,
    etag: &str,
    body: axum::body::Bytes,
) -> Response {
    let etag_hdr = axum::http::HeaderValue::from_str(etag).ok();
    if etag_matches(headers, etag) {
        let mut resp = StatusCode::NOT_MODIFIED.into_response();
        if let Some(val) = etag_hdr {
            resp.headers_mut().insert(axum::http::header::ETAG, val);
        }
        return resp;
    }
    let mut resp = (
        StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        )],
        body,
    )
        .into_response();
    if let Some(val) = etag_hdr {
        resp.headers_mut().insert(axum::http::header::ETAG, val);
    }
    resp
}

pub(crate) fn json_bytes_etag<T: Serialize>(
    value: &T,
    prefix: &str,
    rev: u64,
) -> Result<(axum::body::Bytes, String), V2Error> {
    use std::hash::{Hash as _, Hasher as _};
    let bytes = serde_json::to_vec(value)
        .map_err(|e| V2Error::internal(format!("encode response: {e}")))?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    let etag = format!("\"{prefix}-{rev}-{:016x}\"", h.finish());
    Ok((axum::body::Bytes::from(bytes), etag))
}

pub(crate) type V2Error = ApiError;

impl From<crate::core_kernel::CoreError> for V2Error {
    fn from(error: crate::core_kernel::CoreError) -> Self {
        use crate::core_kernel::CoreError as E;
        if let E::Store(e) = error {
            return e.into();
        }
        let code = match &error {
            E::TurnAlreadyActive { .. } => Code::SessionBusy,
            E::Invalid(_) => Code::InvalidArgument,
            E::ProjectUntrusted(_) => Code::ProjectUntrusted,
            E::Cancelled => Code::Unavailable,
            E::Tool(e) if matches!(&**e, crate::tool::ToolError::Overloaded(_)) => Code::Overloaded,
            _ => Code::Internal,
        };
        Self::new(code, error.to_string())
    }
}
err_from!(crate::store::StoreError as E => {
    E::ProjectNameEmpty | E::ProjectRootsEmpty | E::ProjectRootNotAbsolute { .. } | E::ProjectRootInvalid { .. } => Code::InvalidArgument,
    E::ProjectNotFound { .. } => Code::NotFound,
    E::ProjectInUse { .. } => Code::FailedPrecondition,
    _ => Code::Internal,
});
err_from!(crate::engine::BundleApiError as E => {
    E::SessionNotFound(_) => Code::SessionNotFound,
    E::NotFound { .. } => Code::BundleApiNotFound,
    E::MethodNotAllowed { .. } => Code::BundleApiMethodNotAllowed,
    E::BadRequest(_) => Code::BundleApiBadRequest,
    E::Failed { .. } => Code::BundleApiFailed,
    E::Core(_) => Code::Internal,
});
err_from!(crate::server::relay_host::RelayHostError as E => {
    E::InvalidArgument(_) => Code::InvalidArgument,
    E::FailedPrecondition(_) => Code::FailedPrecondition,
    E::Identity(_) => Code::Internal,
    E::Stopping => Code::Unavailable,
});

impl IntoResponse for V2Error {
    fn into_response(self) -> Response {
        let st = StatusCode::from_u16(self.code.http_status())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (
            st,
            Json(json!({"error": {"code": self.code.as_str(), "message": self.message}})),
        )
            .into_response()
    }
}

pub(crate) fn parse_session(id: &str) -> Result<SessionId, V2Error> {
    id.parse()
        .map_err(|_| V2Error::invalid_argument(format!("invalid session id: {id}")))
}
pub(crate) fn parse_project(id: &str) -> Result<ProjectId, V2Error> {
    id.parse()
        .map_err(|_| V2Error::invalid_argument(format!("invalid project id: {id}")))
}
pub(crate) fn parse_msg(id: &str) -> Result<MessageId, V2Error> {
    id.parse()
        .map_err(|_| V2Error::invalid_argument(format!("invalid message id: {id}")))
}

pub(crate) fn request_scope(requested: &str) -> Result<Option<PathBuf>, V2Error> {
    let named = requested.trim();
    if named.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(named);
    if !path.is_absolute() {
        return Err(V2Error::invalid_argument(format!(
            "the directory scope must be an absolute path, got `{named}`"
        )));
    }
    Ok(Some(path))
}
pub(crate) async fn catalog_scope(st: &ServerState, req: &str) -> Result<CatalogPlace, V2Error> {
    Ok(CatalogPlace::for_directory(st, request_scope(req)?).await?)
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
) -> Result<Option<SessionId>, V2Error> {
    let s = session.trim();
    if s.is_empty() {
        return Ok(None);
    }
    let id = parse_session(s)?;
    st.require_session(id).await?;
    Ok(Some(id))
}
pub(crate) fn scope_directory(requested: &str) -> Result<PathBuf, V2Error> {
    request_scope(requested)?.ok_or_else(|| {
        V2Error::invalid_argument(
            "this rpc needs a directory scope: set the request's `directory` field (hya server has no working directory)",
        )
    })
}

// Reload and update accept missing bodies and JSON without a content type.
fn body_or_default<T: DeserializeOwned + Default>(body: &[u8]) -> Result<T, V2Error> {
    if body.is_empty() {
        Ok(T::default())
    } else {
        serde_json::from_slice(body).map_err(|e| V2Error::invalid_argument(e.to_string()))
    }
}

pub(crate) fn query_request<T: DeserializeOwned>(
    path_vars: &[(&str, &str)],
    query: &QMap,
) -> Result<T, V2Error> {
    query_request_pairs(path_vars, query.iter(), &[])
}
pub(crate) fn query_request_pairs<'a, T: DeserializeOwned>(
    path_vars: &[(&str, &str)],
    query: impl IntoIterator<Item = (&'a String, &'a String)>,
    repeated: &[&str],
) -> Result<T, V2Error> {
    let (mut map, mut page) = (serde_json::Map::new(), serde_json::Map::new());
    for (k, v) in query {
        if v.is_empty() {
            continue;
        }
        if repeated.contains(&k.as_str()) {
            if let Value::Array(items) = map
                .entry(k.clone())
                .or_insert_with(|| Value::Array(Vec::new()))
            {
                items.push(Value::String(v.clone()));
            }
            continue;
        }
        let val = match v.as_str() {
            "true" | "false" if !matches!(k.as_str(), "query" | "registry") => {
                Value::Bool(v == "true")
            }
            _ => Value::String(v.clone()),
        };
        if let Some(f @ ("cursor" | "limit")) = k.strip_prefix("page.") {
            page.insert(f.to_owned(), val);
        } else {
            map.insert(k.clone(), val);
        }
    }
    if !page.is_empty() {
        map.insert("page".into(), Value::Object(page));
    }
    for (k, v) in path_vars {
        map.insert((*k).into(), Value::String((*v).into()));
    }
    serde_json::from_value(Value::Object(map))
        .map_err(|e| V2Error::invalid_argument(format!("invalid request fields: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hya_api::v2 as pb;

    #[test]
    fn query_request_paginate_and_grpc_error_metadata() {
        let q = BTreeMap::from([
            ("page.cursor".into(), "next".into()),
            ("page.limit".into(), "2".into()),
        ]);
        let r: pb::ListSessionsRequest = query_request(&[], &q).unwrap_or_default();
        assert_eq!(
            r.page.as_ref().map(|p| (p.cursor.as_str(), p.limit)),
            Some(("next", 2))
        );
        let st = ApiError::new(Code::SessionBusy, "busy").grpc_status();
        assert_eq!(st.code(), tonic::Code::FailedPrecondition);
        assert_eq!(
            st.metadata()
                .get(Code::GRPC_ERROR_CODE_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("session_busy")
        );
        for (off, exp, more) in [
            (0, vec![0, 1], true),
            (2, vec![2, 3], true),
            (4, vec![4], false),
            (u64::MAX, vec![], false),
        ] {
            let req = Some(pb::PageRequest {
                cursor: hya_api::cursor::encode_offset(off),
                limit: 2,
            });
            let (rows, page) = paginate((0..5).collect(), &req).unwrap_or_else(|e| panic!("{e:?}"));
            assert_eq!((rows, page.has_more), (exp, more));
        }
    }

    #[test]
    fn etag_matching_and_304_response() {
        let mut h = HeaderMap::new();
        assert!(!etag_matches(&h, "\"m-1-abc\""));
        if let Ok(v) = axum::http::HeaderValue::from_str("\"other\", W/\"m-1-abc\"") {
            h.insert(axum::http::header::IF_NONE_MATCH, v);
        }
        assert!(etag_matches(&h, "\"m-1-abc\""));
        assert!(!etag_matches(&h, "\"m-2-def\""));
        let resp = json_etag_response(&h, "\"m-1-abc\"", axum::body::Bytes::from_static(b"{}"));
        assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::ETAG)
                .and_then(|v| v.to_str().ok()),
            Some("\"m-1-abc\"")
        );
        let resp2 = json_etag_response(&h, "\"m-2-def\"", axum::body::Bytes::from_static(b"{}"));
        assert_eq!(resp2.status(), StatusCode::OK);
    }
}
