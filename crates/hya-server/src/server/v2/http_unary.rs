//! Assemble HTTP and gRPC on the same policy-checked route table.
//! Unary calls use in-process dispatch so no second listener is required.

use axum::{
    Router,
    body::{Body, Bytes},
    http::{self, HeaderValue},
};
use futures::FutureExt as _;
use hya_api::{binding::Route, error::Code};
use serde_json::Value;
use tonic::Status;
use tower::ServiceExt as _;

use super::grpc::{Call, Fields, V2Grpc};
use crate::server::{AppState, admission::percent_encode};

pub(in crate::server) fn endpoints(app: AppState) -> (Router, V2Grpc) {
    let hosts = (*app.hosts).clone();
    let state = app.server_state();
    let http = super::routes::router(app);
    let unary = http.clone();
    let grpc = V2Grpc::bind(
        state,
        hosts,
        Box::new(move |ctx, route, fields| dispatch(unary.clone(), ctx, route, fields).boxed()),
    );
    (http, grpc)
}

impl V2Grpc {
    /// Build the gRPC service with the standard v2 unary request policy.
    #[must_use]
    pub fn new(app: AppState) -> Self {
        endpoints(app).1
    }
}

#[allow(
    clippy::result_large_err,
    reason = "The unary binding returns tonic::Status directly like the other RPC handlers."
)]
async fn dispatch(
    router: Router,
    ctx: Call,
    route: &Route,
    fields: Fields,
) -> Result<Bytes, Status> {
    let enc = |s: &str| {
        percent_encode(s, |b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~')
        })
    };
    let mut path_fields = Vec::new();
    let segs: Vec<_> = route
        .path
        .split('/')
        .map(
            |seg| match seg.strip_prefix('{').and_then(|r| r.strip_suffix('}')) {
                Some(name) => {
                    path_fields.push(name);
                    let val = match fields.get(name) {
                        Some(Value::String(s)) => s.clone(),
                        Some(Value::Number(n)) => n.to_string(),
                        _ => String::new(),
                    };
                    enc(&val)
                }
                None => seg.to_owned(),
            },
        )
        .collect();
    let mut uri = segs.join("/");
    if matches!(route.method, "GET" | "DELETE") {
        let qs = query_of(&fields);
        for (i, (k, v)) in qs
            .iter()
            .filter(|(k, _)| !path_fields.contains(&k.as_str()))
            .enumerate()
        {
            uri.push(if i == 0 { '?' } else { '&' });
            uri.push_str(&format!("{}={}", enc(k), enc(v)));
        }
    }
    let body = serde_json::to_vec(&fields)
        .map_err(|e| Code::InvalidArgument.grpc_status(format!("invalid request fields: {e}")))?;
    let mut hreq = http::Request::builder()
        .method(route.method)
        .uri(uri)
        .header("content-type", "application/json")
        .header("content-length", HeaderValue::from(body.len()))
        .body(Body::from(body))
        .map_err(|e| Status::internal(format!("build request: {e}")))?;
    ctx.apply(&mut hreq);
    let Ok(resp) = router.oneshot(hreq).await;
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024 * 1024)
        .await
        .map_err(|e| Status::internal(format!("read body: {e}")))?;
    if !status.is_success() {
        return Err(status_from_error_body(&bytes));
    }
    Ok(bytes)
}

fn status_from_error_body(body: &[u8]) -> Status {
    let v = serde_json::from_slice::<Value>(body).ok();
    let e = v.as_ref().and_then(|v| v.get("error"));
    let code = e
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .and_then(Code::from_wire)
        .unwrap_or(Code::Internal);
    let msg = e
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .map_or_else(|| String::from_utf8_lossy(body).into_owned(), str::to_owned);
    code.grpc_status(msg)
}

fn query_of(fields: &Fields) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (k, v) in fields {
        match v {
            Value::String(s) if !s.is_empty() => out.push((k.clone(), s.clone())),
            Value::Number(n) if n.as_u64() != Some(0) => out.push((k.clone(), n.to_string())),
            Value::Bool(true) => out.push((k.clone(), "true".into())),
            Value::Array(a) => out.extend(a.iter().filter_map(|x| {
                x.as_str()
                    .filter(|s| !s.is_empty())
                    .map(|s| (k.clone(), s.into()))
            })),
            Value::Object(m) => out.extend(
                query_of(m)
                    .into_iter()
                    .map(|(nk, nv)| (format!("{k}.{nk}"), nv)),
            ),
            _ => {}
        }
    }
    out
}
