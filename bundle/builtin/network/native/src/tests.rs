#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use hya_bus::conversion::{decode_body, json as attach_json};
use hya_bus::dispatch::host::{catalog_reader, tool_host};
use hya_bus::test_host::TestHost;
use hya_bus::wire::host as h;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use hook::Handler as _;
use service_rpc::Handler as _;

fn permission_host(decisions: &[bool]) -> TestHost {
    let host = TestHost::new(BUNDLE_ID);
    for &allow in decisions {
        host.script(
            tool_host::APPLY_EFFECTS,
            Ok(Packet::new(h::ApplyEffectsResponse {
                completions: vec![h::EffectCompletion {
                    effect_id: 1,
                    outcome: Some(h::effect_completion::Outcome::Permission(
                        w::PermissionOutcome {
                            decision: if allow {
                                w::PermissionDecision::AllowOnce
                            } else {
                                w::PermissionDecision::Reject
                            } as i32,
                            feedback: None,
                            expires_after: None,
                        },
                    )),
                }],
            })),
        )
        .unwrap();
    }
    host
}

fn configure(host: &TestHost, config: Value) {
    let mut reply = Packet::<h::BundleConfigResponse, AttachmentData>::default();
    reply.message.config = Some(attach_json(&mut reply, &config).unwrap());
    host.script(catalog_reader::BUNDLE_CONFIG, Ok(reply))
        .unwrap();
}

#[tokio::test]
async fn service_configuration_controls_health_visibility_and_execution() {
    let host = TestHost::new(BUNDLE_ID);
    let context = host.context();
    let network = NetworkService::new();
    let describe = network.describe();
    assert_eq!(describe.registrations.len(), 3);
    assert_eq!(describe.exports.len(), 1);
    assert!(
        !network
            .health(&context, Packet::default())
            .await
            .unwrap()
            .message
            .healthy
    );
    configure(
        &host,
        json!({
            "webfetch": { "enabled": false },
            "websearch": { "provider": "parallel" }
        }),
    );
    network.start(&context, Packet::default()).await.unwrap();
    let health = network.health(&context, Packet::default()).await.unwrap();
    assert!(health.message.healthy);
    let details: Value = decode_body(&health, &health.message.details)
        .unwrap()
        .unwrap();
    assert_eq!(details["webfetch"]["enabled"], false);
    assert_eq!(details["websearch"]["provider"], "parallel");

    let request = || {
        Packet::new(b::InterceptRequest {
            input: Some(b::intercept_request::Input::Visibility(
                b::ToolVisibilityInput::default(),
            )),
            ..Default::default()
        })
    };
    let reply = network.intercept(&context, request()).await.unwrap();
    assert!(matches!(reply.message.outcome,
        Some(b::intercept_response::Outcome::Visibility(outcome)) if outcome.tools == ["webfetch"]));
    let fetch = WebFetchTool::new(Arc::clone(&network.plane));
    let call = NetworkCall {
        host: &context,
        session: None,
    };
    let err = fetch
        .execute(&call, json!({"url": "https://example.com"}))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("disabled"));
    configure(&host, json!({}));
    network.start(&context, Packet::default()).await.unwrap();
    assert!(
        network
            .intercept(&context, request())
            .await
            .unwrap()
            .message
            .outcome
            .is_none()
    );
    network.stop(&context, Packet::default()).await.unwrap();
    assert!(
        !network
            .health(&context, Packet::default())
            .await
            .unwrap()
            .message
            .healthy
    );
}
async fn serve_bytes(body: &'static [u8], content_type: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let _ = socket.read(&mut buf).await;
        let header = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        );
        let _ = socket.write_all(header.as_bytes()).await;
        let _ = socket.write_all(body).await;
    });
    format!("http://{addr}/doc")
}

async fn serve_mcp_once(body: &'static str) -> (String, tokio::task::JoinHandle<(Value, String)>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 4096];
        let n = socket.read(&mut buf).await.unwrap();
        let request = String::from_utf8_lossy(&buf[..n]).to_string();
        let json_start = request.find("\r\n\r\n").unwrap() + 4;
        let payload: Value = serde_json::from_str(&request[json_start..]).unwrap();
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        (payload, request)
    });
    (format!("http://{addr}/mcp"), handle)
}

#[test]
fn config_parsing_defaults_yaml_and_validation() {
    let defaults = NetworkConfig::default();
    assert!(defaults.webfetch.enabled);
    assert!(defaults.websearch.enabled);
    assert_eq!(defaults.websearch.provider, WebSearchProvider::Exa);
    assert!(defaults.websearch.endpoint.is_none());
    assert!(defaults.websearch.key.is_none());

    assert_eq!(NetworkConfig::from_json(&Value::Null).unwrap(), defaults);
    assert_eq!(NetworkConfig::from_json(&json!({})).unwrap(), defaults);

    let parsed = NetworkConfig::from_yaml(
        "webfetch:\n  enabled: false\nwebsearch:\n  provider: parallel\n  endpoint: https://search.example.test/mcp\n  key: secret-token\n  enabled: true\n",
    )
    .unwrap();
    assert!(!parsed.webfetch.enabled);
    assert!(parsed.websearch.enabled);
    assert_eq!(parsed.websearch.provider, WebSearchProvider::Parallel);
    assert_eq!(
        parsed.websearch.endpoint.as_deref(),
        Some("https://search.example.test/mcp")
    );
    assert_eq!(parsed.websearch.key.as_deref(), Some("secret-token"));

    assert!(NetworkConfig::from_json(&json!("not-an-object")).is_err());
    assert!(NetworkConfig::from_json(&json!({ "websearch": { "provider": "unknown" } })).is_err());
}

#[tokio::test]
async fn webfetch_text_markdown_images_timeout_and_permissions() {
    let mut cfg = NetworkConfig::default();
    cfg.webfetch.allow_private_networks = true;
    let plane = NetworkPlane::configured(cfg);
    let tool = WebFetchTool::new(plane);

    let ctx_host = permission_host(&[true; 3]);
    let ctx_context = ctx_host.context();
    let ctx = NetworkCall {
        host: &ctx_context,
        session: None,
    };

    let url = serve_bytes(b"plain body", "text/plain").await;
    let out = tool
        .execute(
            &ctx,
            json!({ "url": url, "format": "text", "timeout": 0.5 }),
        )
        .await
        .unwrap();
    assert_eq!(out["output"], "plain body");
    assert_eq!(out["status"], 200);
    assert_eq!(out["content_type"], "text/plain");

    let html_url = serve_bytes(
        b"<html><head><style>.x{}</style></head><body><h1>Title</h1><p>Hello <strong>world</strong>.</p><script>bad()</script></body></html>",
        "text/html; charset=utf-8",
    )
    .await;
    let md = tool
        .execute(&ctx, json!({ "url": html_url, "format": "markdown" }))
        .await
        .unwrap();
    let mtxt = md["output"].as_str().unwrap();
    assert!(mtxt.contains("# Title") && mtxt.contains("Hello world.") && !mtxt.contains("bad()"));

    let img_url = serve_bytes(
        &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a],
        "image/png",
    )
    .await;
    let img = tool
        .execute(&ctx, json!({ "url": img_url, "format": "markdown" }))
        .await
        .unwrap();
    assert_eq!(img["output"], "Image fetched successfully");
    assert_eq!(img["attachments"][0]["mime"], "image/png");
    assert_eq!(
        img["attachments"][0]["url"],
        "data:image/png;base64,iVBORw0KGgo="
    );

    let blocked_url = serve_bytes(b"blocked", "text/plain").await;
    let deny_ctx_host = permission_host(&[false]);
    let deny_ctx_context = deny_ctx_host.context();
    let deny_ctx = NetworkCall {
        host: &deny_ctx_context,
        session: None,
    };
    assert!(
        tool.execute(&deny_ctx, json!({ "url": blocked_url, "format": "text" }))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn webfetch_rejects_oversized_chunked_body_before_eof() {
    const CHUNK_BYTES: usize = 64 * 1024;
    const MAX_RESPONSE_BYTES: usize = 5 * 1024 * 1024;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut req = [0; 1024];
        let _ = socket.read(&mut req).await;
        let _ = socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\n\r\n",
            )
            .await;
        let mut chunk = format!("{CHUNK_BYTES:x}\r\n").into_bytes();
        chunk.extend(std::iter::repeat_n(b'x', CHUNK_BYTES));
        chunk.extend_from_slice(b"\r\n");
        for _ in 0..MAX_RESPONSE_BYTES / CHUNK_BYTES {
            if socket.write_all(&chunk).await.is_err() {
                return;
            }
        }
        let _ = socket.write_all(b"1\r\nx\r\n").await;
        let _ = socket.read(&mut req).await;
    });
    let mut cfg = NetworkConfig::default();
    cfg.webfetch.allow_private_networks = true;
    let tool = WebFetchTool::new(NetworkPlane::configured(cfg));
    let ctx_host = permission_host(&[true; 3]);
    let ctx_context = ctx_host.context();
    let ctx = NetworkCall {
        host: &ctx_context,
        session: None,
    };
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        tool.execute(&ctx, json!({"url": format!("http://{addr}/large")})),
    )
    .await;
    server.abort();
    assert_eq!(
        result
            .expect("rejected before EOF")
            .unwrap_err()
            .to_string(),
        "response too large (exceeds 5MB limit)"
    );
}

#[tokio::test]
async fn websearch_exa_parallel_host_config_and_permission() {
    let host = permission_host(&[true, true, false]);
    let context = host.context();
    let network = NetworkService::new();
    let tool = WebSearchTool::new(Arc::clone(&network.plane));

    let (url, request) =
        serve_mcp_once(r#"{"result":{"content":[{"type":"text","text":"Result A\nResult B"}]}}"#)
            .await;
    configure(
        &host,
        json!({
            "websearch": { "provider": "exa", "endpoint": url, "key": "secret" },
        }),
    );
    network.start(&context, Packet::default()).await.unwrap();
    let call = NetworkCall {
        host: &context,
        session: None,
    };
    let out = tool
        .execute(
            &call,
            json!({
                "query": "rust news 2026", "numResults": 3, "type": "fast",
                "livecrawl": "preferred", "contextMaxCharacters": 4096
            }),
        )
        .await
        .unwrap();
    let (sent, raw) = request.await.unwrap();
    assert_eq!(out["title"], "Exa Web Search: rust news 2026");
    assert_eq!(out["output"], "Result A\nResult B");
    assert_eq!(out["metadata"]["provider"], "exa");
    assert_eq!(sent["params"]["name"], "web_search_exa");
    assert_eq!(sent["params"]["arguments"]["numResults"], 3);
    assert!(raw.starts_with("POST /mcp HTTP/1.1\r\n"));
    assert!(!raw.contains("exaApiKey"));
    assert!(
        raw.to_ascii_lowercase()
            .contains("\r\nx-api-key: secret\r\n")
    );

    let (url, request) =
        serve_mcp_once(r#"{"result":{"content":[{"type":"text","text":"P"}]}}"#).await;
    configure(
        &host,
        json!({
            "websearch": { "provider": "parallel", "endpoint": url, "key": "secret" },
        }),
    );
    network.start(&context, Packet::default()).await.unwrap();
    let call = NetworkCall {
        host: &context,
        session: Some("parallel-session"),
    };
    tool.execute(&call, json!({ "query": "rust" }))
        .await
        .unwrap();
    let (sent, raw) = request.await.unwrap();
    assert_eq!(sent["params"]["name"], "web_search");
    assert_eq!(
        sent["params"]["arguments"]["session_id"],
        "parallel-session"
    );
    assert!(raw.contains("\r\nauthorization: Bearer secret\r\n"));
    assert!(matches!(
        tool.execute(&call, json!({ "query": "blocked" })).await,
        Err(ToolError::Permission(_))
    ));
}

#[tokio::test]
async fn webfetch_blocks_loopback_imds_and_private_ips_by_default() {
    let tool = WebFetchTool::new(NetworkPlane::configured(NetworkConfig::default()));
    let ctx_host = permission_host(&[true; 11]);
    let ctx_context = ctx_host.context();
    let ctx = NetworkCall {
        host: &ctx_context,
        session: None,
    };

    for blocked in [
        "http://127.0.0.1:8080/secret",
        "http://[::1]:8080/secret",
        "http://169.254.169.254/latest/meta-data/",
        "http://10.0.0.1/internal",
        "http://172.16.0.1/internal",
        "http://192.168.1.1/admin",
        "http://[fe80::1]/link-local",
        "http://[fc00::1]/ula",
        "http://[::ffff:127.0.0.1]:8080/mapped",
        "http://localhost:8080/local",
        "http://metadata.google.internal/computeMetadata/v1/",
    ] {
        let err = tool
            .execute(&ctx, json!({ "url": blocked, "format": "text" }))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("blocked"),
            "expected SSRF block for {blocked}, got: {err}"
        );
    }
}

#[tokio::test]
async fn webfetch_blocks_redirect_to_loopback_and_rechecks_permission_on_cross_origin_redirect() {
    use std::sync::atomic::{AtomicBool, Ordering};

    // Target server that must NEVER be contacted.
    let secret_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let secret_addr = secret_listener.local_addr().unwrap();
    let secret_hit = Arc::new(AtomicBool::new(false));
    let hit_flag = Arc::clone(&secret_hit);
    let secret_task = tokio::spawn(async move {
        if secret_listener.accept().await.is_ok() {
            hit_flag.store(true, Ordering::SeqCst);
        }
    });

    // Redirector 1: returns 302 -> secret_addr (loopback not in allowlist).
    let redir1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redir1_addr = redir1.local_addr().unwrap();
    let loc1 = format!("http://{secret_addr}/secret");
    tokio::spawn(async move {
        let (mut socket, _) = redir1.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let _ = socket.read(&mut buf).await;
        let resp = format!(
            "HTTP/1.1 302 Found\r\nLocation: {loc1}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = socket.write_all(resp.as_bytes()).await;
    });

    // Only redir1's port is exempt; redirect target secret_addr must fail SSRF check.
    let tool = WebFetchTool::new(NetworkPlane::configured(NetworkConfig::default()))
        .with_test_policy(ssrf::SsrfPolicy::AllowLoopbackPorts(vec![
            redir1_addr.port(),
        ]));
    let allow_all_host = permission_host(&[true; 3]);
    let allow_all_context = allow_all_host.context();
    let allow_all = NetworkCall {
        host: &allow_all_context,
        session: None,
    };
    let err = tool
        .execute(
            &allow_all,
            json!({ "url": format!("http://{redir1_addr}/start") }),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("blocked"), "{err}");
    assert!(
        !secret_hit.load(Ordering::SeqCst),
        "redirect target must never be contacted"
    );

    // Redirector 2: returns 302 -> secret_addr (cross-origin port), with SSRF allowing both
    // ports so we verify Action::WebFetch permission is re-checked on cross-origin redirect!
    let redir2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redir2_addr = redir2.local_addr().unwrap();
    let loc2 = format!("http://{secret_addr}/cross-origin");
    tokio::spawn(async move {
        let (mut socket, _) = redir2.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        let _ = socket.read(&mut buf).await;
        let resp = format!(
            "HTTP/1.1 302 Found\r\nLocation: {loc2}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = socket.write_all(resp.as_bytes()).await;
    });

    let tool_perm =
        WebFetchTool::new(NetworkPlane::configured(NetworkConfig::default())).with_test_policy(
            ssrf::SsrfPolicy::AllowLoopbackPorts(vec![redir2_addr.port(), secret_addr.port()]),
        );
    let scoped_ctx_host = permission_host(&[true, false]);
    let scoped_ctx_context = scoped_ctx_host.context();
    let scoped_ctx = NetworkCall {
        host: &scoped_ctx_context,
        session: None,
    };
    let perm_err = tool_perm
        .execute(
            &scoped_ctx,
            json!({ "url": format!("http://{redir2_addr}/start") }),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(perm_err, ToolError::Permission(_)),
        "expected Permission error on cross-origin redirect, got: {perm_err}"
    );
    assert!(
        !secret_hit.load(Ordering::SeqCst),
        "denied cross-origin redirect target must never be contacted"
    );
    secret_task.abort();
}

#[tokio::test]
async fn websearch_scrubs_api_key_from_transport_errors_and_caps_oversized_response() {
    // Bind then drop a listener to guarantee a deterministic connection-refused transport error.
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed.local_addr().unwrap();
    drop(closed);

    let secret = "super-secret-exa-token-999";
    let mut cfg = NetworkConfig::default();
    cfg.websearch.provider = WebSearchProvider::Exa;
    cfg.websearch.endpoint = Some(format!("http://{closed_addr}/mcp?debug=1&token={secret}"));
    cfg.websearch.key = Some(secret.to_string());
    let tool = WebSearchTool::new(NetworkPlane::configured(cfg));
    let ctx_host = permission_host(&[true; 3]);
    let ctx_context = ctx_host.context();
    let ctx = NetworkCall {
        host: &ctx_context,
        session: None,
    };

    let err = tool
        .execute(&ctx, json!({ "query": "test" }))
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(!msg.contains(secret), "secret leaked in error: {msg}");
    assert!(
        !msg.contains("exaApiKey"),
        "exaApiKey leaked in error: {msg}"
    );
    assert!(
        !msg.contains("debug=1"),
        "query string leaked in error: {msg}"
    );

    // Oversized chunked response (>5 MiB) is rejected before EOF.
    const CHUNK_BYTES: usize = 64 * 1024;
    const MAX_BYTES: usize = 5 * 1024 * 1024;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut req = [0; 1024];
        let _ = socket.read(&mut req).await;
        let _ = socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n",
            )
            .await;
        let mut chunk = format!("{CHUNK_BYTES:x}\r\n").into_bytes();
        chunk.extend(std::iter::repeat_n(b'x', CHUNK_BYTES));
        chunk.extend_from_slice(b"\r\n");
        for _ in 0..MAX_BYTES / CHUNK_BYTES {
            if socket.write_all(&chunk).await.is_err() {
                return;
            }
        }
        let _ = socket.write_all(b"1\r\nx\r\n").await;
        let _ = socket.read(&mut req).await;
    });

    let mut big_cfg = NetworkConfig::default();
    big_cfg.websearch.endpoint = Some(format!("http://{addr}/mcp"));
    let big_tool = WebSearchTool::new(NetworkPlane::configured(big_cfg));
    let res = tokio::time::timeout(
        Duration::from_secs(5),
        big_tool.execute(&ctx, json!({ "query": "big" })),
    )
    .await;
    server.abort();
    let err = res.expect("rejected before EOF").unwrap_err();
    assert!(err.to_string().contains("exceeds 5MB limit"), "{err}");
}

#[tokio::test]
async fn webfetch_and_websearch_honor_cancellation_during_network_io() {
    let stall = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stall_addr = stall.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = stall.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let _keep_open = socket;
                tokio::time::sleep(Duration::from_secs(30)).await;
            });
        }
    });

    // webfetch cancellation
    let mut cfg = NetworkConfig::default();
    cfg.webfetch.allow_private_networks = true;
    cfg.websearch.endpoint = Some(format!("http://{stall_addr}/mcp"));
    let plane = NetworkPlane::configured(cfg);
    let fetch_tool = WebFetchTool::new(Arc::clone(&plane));
    let search_tool = WebSearchTool::new(plane);

    let fetch_ctx_host = permission_host(&[true; 3]);
    let fetch_ctx_context = fetch_ctx_host.context();
    let fetch_ctx = NetworkCall {
        host: &fetch_ctx_context,
        session: None,
    };
    let cancel_fetch = fetch_ctx_context.cancellation().clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel_fetch.cancel();
    });
    let res = tokio::time::timeout(
        Duration::from_secs(2),
        fetch_tool.execute(
            &fetch_ctx,
            json!({ "url": format!("http://{stall_addr}/slow") }),
        ),
    )
    .await
    .expect("webfetch cancelled promptly");
    assert!(matches!(res, Err(ToolError::Cancelled)), "{res:?}");

    // websearch cancellation
    let search_ctx_host = permission_host(&[true; 3]);
    let search_ctx_context = search_ctx_host.context();
    let search_ctx = NetworkCall {
        host: &search_ctx_context,
        session: None,
    };
    let cancel_search = search_ctx_context.cancellation().clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel_search.cancel();
    });
    let res = tokio::time::timeout(
        Duration::from_secs(2),
        search_tool.execute(&search_ctx, json!({ "query": "slow" })),
    )
    .await
    .expect("websearch cancelled promptly");
    assert!(matches!(res, Err(ToolError::Cancelled)), "{res:?}");

    server.abort();
}
