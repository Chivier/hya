//! In-process HTTP requests shared by the server, provider, and cwd tests.

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

pub(crate) async fn request_bytes(
    app: &Router,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: Value,
) -> (StatusCode, Bytes) {
    let body = if body.is_null() {
        Body::empty()
    } else {
        Body::from(body.to_string())
    };
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let resp = app
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, bytes)
}

pub async fn send_raw(
    app: &Router,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: Value,
) -> (StatusCode, Value) {
    let (status, bytes) = request_bytes(app, method, uri, headers, body).await;
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    (status, json)
}

pub async fn send(app: &Router, method: Method, uri: &str, body: Value) -> (StatusCode, Value) {
    send_raw(app, method, uri, &[], body).await
}

pub async fn get_json(app: &Router, uri: &str) -> (StatusCode, Value) {
    send(app, Method::GET, uri, Value::Null).await
}
pub async fn post(app: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
    send(app, Method::POST, uri, body).await
}
pub async fn patch(app: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
    send(app, Method::PATCH, uri, body).await
}
pub async fn put(app: &Router, uri: &str, body: Value) -> (StatusCode, Value) {
    send(app, Method::PUT, uri, body).await
}
pub async fn del(app: &Router, uri: &str) -> (StatusCode, Value) {
    send(app, Method::DELETE, uri, Value::Null).await
}

pub async fn ok_get(app: &Router, uri: &str) -> Value {
    expect_ok(get_json(app, uri).await)
}
pub async fn ok_post(app: &Router, uri: &str, body: Value) -> Value {
    expect_ok(post(app, uri, body).await)
}
pub async fn ok_patch(app: &Router, uri: &str, body: Value) -> Value {
    expect_ok(patch(app, uri, body).await)
}
pub async fn ok_put(app: &Router, uri: &str, body: Value) -> Value {
    expect_ok(put(app, uri, body).await)
}
pub async fn ok_del(app: &Router, uri: &str) -> Value {
    expect_ok(del(app, uri).await)
}

#[track_caller]
pub fn expect_ok((status, body): (StatusCode, Value)) -> Value {
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

pub fn assert_error(status: StatusCode, body: &Value, expected: StatusCode, code: &str) {
    assert_eq!(status, expected, "{body}");
    assert_eq!(body["error"]["code"], json!(code), "{body}");
}

pub fn assert_err((status, body): (StatusCode, Value), expected: StatusCode, code: &str) {
    assert_error(status, &body, expected, code);
}

pub fn assert_bad(resp: (StatusCode, Value)) {
    assert_err(resp, StatusCode::BAD_REQUEST, "invalid_argument");
}
