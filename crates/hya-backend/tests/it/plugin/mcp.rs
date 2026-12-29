//! Real MCP servers over HTTP transports (Streamable HTTP + classic HTTP+SSE)
//! and stdio EOF handling.
//!
//! Tests boot stdlib-only Python fixture servers on ephemeral loopback ports
//! and drive them through the same `prepare` path used for stdio servers.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use hya_backend::plugin::mcp::McpServerConfig;
use serde_json::json;

pub(crate) const STREAMABLE_FIXTURE: &str = "tests/fixtures/plugin/mcp_streamable_http.py";
const SSE_FIXTURE: &str = "tests/fixtures/plugin/mcp_http_sse.py";

/// Owns the fixture child process; kill on drop so failed asserts clean up.
pub(crate) struct FixtureServer(Child);

impl Drop for FixtureServer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(name)
}

/// Start a fixture on a port the fixture itself binds (`0`) and reports on its
/// first stdout line, so parallel tests never race for a port.
pub(crate) fn spawn_fixture(script: &str, args: &[&str]) -> (u16, FixtureServer) {
    let mut child = Command::new("python3")
        .arg(fixture_path(script))
        .args(args)
        .arg("0")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn fixture server");
    let stdout = child.stdout.take().expect("fixture stdout");
    let server = FixtureServer(child);
    let mut line = String::new();
    BufReader::new(stdout)
        .read_line(&mut line)
        .expect("read fixture port");
    let port = line.trim().parse().expect("fixture prints its port");
    (port, server)
}

fn url_config(port: u16) -> McpServerConfig {
    McpServerConfig {
        url: Some(format!("http://127.0.0.1:{port}/mcp")),
        timeout_ms: Some(5000),
        ..McpServerConfig::default()
    }
}

fn ctx_allowing_mcp() -> hya_backend::tool::ToolCtx {
    let (permission, _rx) =
        hya_backend::tool::PermissionPlane::new(crate::common::policy(&["Mcp"], &[]));
    hya_backend::tool::ToolCtx::new(
        std::env::temp_dir(),
        permission,
        tokio_util::sync::CancellationToken::new(),
    )
}

async fn call_tool_result(
    server: &hya_backend::plugin::mcp::PreparedMcpServer,
    tool_suffix: &str,
    input: serde_json::Value,
) -> Result<serde_json::Value, hya_backend::tool::ToolError> {
    let tool = server
        .tools()
        .into_iter()
        .find(|tool| tool.name().ends_with(tool_suffix))
        .unwrap_or_else(|| panic!("tool {tool_suffix} not registered"));
    tool.execute(&ctx_allowing_mcp(), input).await
}

async fn call_tool(
    server: &hya_backend::plugin::mcp::PreparedMcpServer,
    tool_suffix: &str,
    input: serde_json::Value,
) -> serde_json::Value {
    call_tool_result(server, tool_suffix, input)
        .await
        .expect("tool call succeeds")
}

async fn streamable_http_json_sse_errors_sessionless_404_and_timeout() {
    let (port, _server) = spawn_fixture(STREAMABLE_FIXTURE, &[]);
    let prepared = hya_backend::plugin::mcp::prepare("http".into(), url_config(port))
        .await
        .expect("streamable http server connects");

    assert!(
        prepared
            .tools()
            .iter()
            .any(|tool| tool.name() == "mcp__http__ping"),
        "ping tool registered"
    );
    assert_eq!(
        call_tool(&prepared, "__ping", json!({ "msg": "hya" })).await["output"],
        "pong:hya"
    );
    // stream_add replies with text/event-stream instead of JSON: demux SSE frame.
    assert_eq!(
        call_tool(&prepared, "__stream_add", json!({ "a": 2, "b": 3 })).await["output"],
        "stream_sum:5"
    );

    let err = call_tool_result(&prepared, "__fail_tool", json!({}))
        .await
        .expect_err("isError result is a tool error");
    assert!(err.to_string().contains("deliberate tool failure"));

    let err = call_tool_result(&prepared, "__rpc_error", json!({}))
        .await
        .expect_err("json-rpc error is a tool error");
    assert!(err.to_string().contains("deliberate failure"));

    // Raw client skipping initialize has no Mcp-Session-Id -> server returns 404.
    let raw = hya_backend::plugin::mcp::McpClient::connect_streamable_http(
        format!("http://127.0.0.1:{port}/mcp"),
        &[],
    )
    .expect("client builds");
    let err = raw
        .call("tools/list", json!({}), Duration::from_secs(5))
        .await
        .expect_err("session-less call must fail");
    assert!(err.to_string().contains("404"), "got: {err}");

    // Slow tool exceeding configured timeout returns a typed timeout error.
    let short_timeout = McpServerConfig {
        timeout_ms: Some(80),
        ..url_config(port)
    };
    let timed = hya_backend::plugin::mcp::prepare("http".into(), short_timeout)
        .await
        .expect("connects");
    let err = call_tool_result(&timed, "__slow", json!({ "seconds": 5 }))
        .await
        .expect_err("5s sleep inside an 80ms budget times out");
    assert!(err.to_string().contains("timed out"), "got: {err}");
}

async fn streamable_http_stateless_server_connects_without_sessions() {
    let (port, _server) = spawn_fixture(STREAMABLE_FIXTURE, &["--stateless"]);
    let prepared = hya_backend::plugin::mcp::prepare("http".into(), url_config(port))
        .await
        .expect("stateless server connects");

    let out = call_tool(&prepared, "__add", json!({ "a": 20, "b": 22 })).await;
    assert_eq!(out["output"], "sum:42");
}

async fn streamable_http_surfaces_http_500_and_malformed_json() {
    for (flag, expected_substrings) in [
        ("--fail5xx", &["500", "deliberate"][..]),
        ("--malformed", &["json"][..]),
    ] {
        let (port, _server) = spawn_fixture(STREAMABLE_FIXTURE, &[flag]);
        let err = match hya_backend::plugin::mcp::prepare("http".into(), url_config(port)).await {
            Err(error) => error,
            Ok(_) => panic!("{flag} must fail prepare"),
        };
        let msg = err.to_string();
        for needle in expected_substrings {
            assert!(
                msg.contains(needle),
                "{flag}: expected `{needle}` in `{msg}`"
            );
        }
    }
}

async fn classic_http_sse_connects_calls_tool_and_surfaces_error_paths() {
    let (port, _server) = spawn_fixture(SSE_FIXTURE, &[]);
    let config = McpServerConfig {
        url: Some(format!("http://127.0.0.1:{port}/sse")),
        transport: Some("sse".into()),
        timeout_ms: Some(5000),
        ..McpServerConfig::default()
    };
    let prepared = hya_backend::plugin::mcp::prepare("sse".into(), config)
        .await
        .expect("classic http+sse server connects");

    assert!(
        prepared
            .tools()
            .iter()
            .any(|tool| tool.name() == "mcp__sse__ping"),
        "ping tool registered"
    );
    assert_eq!(
        call_tool(&prepared, "__ping", json!({ "msg": "sse" })).await["output"],
        "pong:sse"
    );

    let err = call_tool_result(&prepared, "__fail_tool", json!({}))
        .await
        .expect_err("isError becomes a tool error");
    assert!(err.to_string().contains("deliberate tool failure"));

    let err = call_tool_result(&prepared, "__rpc_error", json!({}))
        .await
        .expect_err("json-rpc error becomes a tool error");
    assert!(err.to_string().contains("deliberate failure"));
}

async fn configured_headers_authorize_every_request_on_both_transports() {
    for (script, path, transport) in [
        (STREAMABLE_FIXTURE, "mcp", "http"),
        (SSE_FIXTURE, "sse", "sse"),
    ] {
        let (port, _server) = spawn_fixture(script, &["--authorization", "Bearer s3cret"]);
        let config = |token: Option<&str>| McpServerConfig {
            url: Some(format!("http://127.0.0.1:{port}/{path}")),
            transport: Some(transport.into()),
            headers: token.map(|t| [("Authorization".into(), format!("Bearer {t}"))].into()),
            timeout_ms: Some(5000),
            ..McpServerConfig::default()
        };
        for token in [None, Some("wr0ng")] {
            let error = hya_backend::plugin::mcp::prepare("auth".into(), config(token))
                .await
                .err()
                .expect("the server refuses the request")
                .to_string();
            assert!(
                error.contains("401") && !error.contains("wr0ng"),
                "{transport}: {error}"
            );
        }
        let prepared = hya_backend::plugin::mcp::prepare("auth".into(), config(Some("s3cret")))
            .await
            .expect("the configured header authorizes the connection");
        assert_eq!(
            call_tool(&prepared, "__ping", json!({ "msg": "auth" })).await["output"],
            "pong:auth",
            "{transport}"
        );
    }
}

async fn header_names_that_differ_only_in_case_are_refused() {
    let headers = ["Authorization", "authorization"].map(|name| (name.into(), "s3cret".into()));
    let config = McpServerConfig {
        headers: Some(headers.into()),
        ..url_config(1)
    };
    let error = hya_backend::plugin::mcp::prepare("twice".into(), config)
        .await
        .err()
        .expect("one of the values would be lost")
        .to_string();
    assert!(
        error.contains("more than once") && !error.contains("s3cret"),
        "{error}"
    );
}

async fn http_transports_connection_refused_fail_with_io_error() {
    // Privileged and below the ephemeral range, so no test listener can take it.
    let port = 1;
    let streamable_err =
        match hya_backend::plugin::mcp::prepare("http".into(), url_config(port)).await {
            Err(error) => error,
            Ok(_) => panic!("no listener on port, prepare must fail"),
        };
    assert!(
        streamable_err.to_string().contains("io"),
        "got: {streamable_err}"
    );

    let sse_err = match hya_backend::plugin::mcp::McpClient::connect_classic_sse(
        &format!("http://127.0.0.1:{port}/sse"),
        &[],
    )
    .await
    {
        Err(error) => error,
        Ok(_) => panic!("no listener on port, connect must fail"),
    };
    assert!(sse_err.to_string().contains("io"), "got: {sse_err}");
}

async fn stdio_server_exit_mid_call_surfaces_closed() {
    use hya_backend::plugin::mcp::McpClient;
    use tokio::process::Command as AsyncCommand;

    // The child exits without answering: the reader sees EOF while a request
    // is pending, so the call resolves as Closed rather than hanging.
    let mut child = AsyncCommand::new("python3")
        .arg("-c")
        .arg("import sys; sys.stdin.readline(); sys.exit(0)")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn exiting child");
    let stdout = child.stdout.take().expect("stdout");
    let stdin = child.stdin.take().expect("stdin");
    let client = McpClient::new(stdout, stdin);
    let error = client
        .call("tools/list", json!({}), Duration::from_secs(5))
        .await
        .expect_err("child exits without answering");
    assert!(error.to_string().contains("closed"), "got: {error}");
    let _ = child.kill().await;
    let _ = child.wait().await;
}

async fn read_http_head(socket: &mut tokio::net::TcpStream) -> String {
    use tokio::io::AsyncReadExt;

    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(socket.read_u8().await.unwrap());
    }
    let head = String::from_utf8(head).unwrap();
    for (name, value) in head.lines().filter_map(|line| line.split_once(':')) {
        if name.eq_ignore_ascii_case("content-length") {
            let mut body = vec![0; value.trim().parse().unwrap()];
            socket.read_exact(&mut body).await.unwrap();
            break;
        }
    }
    head
}

async fn classic_sse_uses_the_redirected_url_for_relative_endpoints() {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/old", listener.local_addr().unwrap());
    let server = async {
        let (mut redirect, _) = listener.accept().await.unwrap();
        assert!(read_http_head(&mut redirect).await.starts_with("GET /old "));
        redirect
            .write_all(b"HTTP/1.1 302 Found\r\nLocation: /sub/stream\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        drop(redirect);

        let (mut events, _) = listener.accept().await.unwrap();
        assert!(
            read_http_head(&mut events)
                .await
                .starts_with("GET /sub/stream ")
        );
        events
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\nevent: endpoint\ndata: messages\n\n")
            .await
            .unwrap();

        let (mut messages, _) = listener.accept().await.unwrap();
        let head = read_http_head(&mut messages).await;
        assert!(head.starts_with("POST /sub/messages "));
        assert!(
            head.lines()
                .any(|line| line.eq_ignore_ascii_case("authorization: Bearer fixture"))
        );
        messages
            .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        events
            .write_all(b"data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n\n")
            .await
            .unwrap();
    };
    let client = async {
        let headers = [("Authorization".into(), "Bearer fixture".into())];
        let client = hya_backend::plugin::mcp::McpClient::connect_classic_sse(&url, &headers)
            .await
            .unwrap();
        assert_eq!(
            client.initialize(Duration::from_secs(2)).await.unwrap(),
            json!({"ok": true})
        );
        client.shutdown().await;
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(server, client)
    })
    .await
    .unwrap();
}

async fn classic_sse_rejects_endpoint_at_another_origin() {
    use tokio::io::AsyncWriteExt;

    let source = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/sse", source.local_addr().unwrap());
    let endpoint = format!("http://{}/messages", other.local_addr().unwrap());
    let server = async {
        let (mut socket, _) = source.accept().await.unwrap();
        read_http_head(&mut socket).await;
        socket
            .write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\nevent: endpoint\ndata: {endpoint}\n\n").as_bytes())
            .await
            .unwrap();
    };
    let client = async {
        let headers = [("Authorization".into(), "Bearer fixture".into())];
        let result = hya_backend::plugin::mcp::McpClient::connect_classic_sse(&url, &headers).await;
        assert!(
            matches!(result, Err(hya_backend::plugin::mcp::McpError::Io(message))
            if message == "cross-origin SSE endpoint rejected")
        );
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::select! {
            biased;
            _ = other.accept() => panic!("cross-origin connection"),
            _ = async { tokio::join!(server, client); } => {}
        }
    })
    .await
    .unwrap();
}

async fn streamable_http_rejects_redirect_at_another_origin() {
    use tokio::io::AsyncWriteExt;

    let source = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", source.local_addr().unwrap());
    let redirect = format!("http://{}/mcp", other.local_addr().unwrap());
    let server = async {
        let (mut socket, _) = source.accept().await.unwrap();
        read_http_head(&mut socket).await;
        socket
            .write_all(
                format!("HTTP/1.1 302 Found\r\nLocation: {redirect}\r\nContent-Length: 0\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
    };
    let client = async {
        let headers = [("Authorization".into(), "Bearer fixture".into())];
        let client =
            hya_backend::plugin::mcp::McpClient::connect_streamable_http(url, &headers).unwrap();
        assert!(
            matches!(client.initialize(Duration::from_secs(2)).await, Err(hya_backend::plugin::mcp::McpError::Io(message))
            if message.contains("redirect"))
        );
    };
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::select! {
            biased;
            _ = other.accept() => panic!("cross-origin connection"),
            _ = async { tokio::join!(server, client); } => {}
        }
    })
    .await
    .unwrap();
}

/// Answers one HTTP request with `status_and_headers` and `body`.
async fn respond_once(listener: &tokio::net::TcpListener, status_and_headers: &str, body: &[u8]) {
    respond_and_capture(listener, status_and_headers, body).await;
}

async fn respond_and_capture(
    listener: &tokio::net::TcpListener,
    status_and_headers: &str,
    body: &[u8],
) -> String {
    use tokio::io::AsyncWriteExt;

    let (mut socket, _) = listener.accept().await.unwrap();
    let request = read_http_head(&mut socket).await;
    let head = format!(
        "HTTP/1.1 {status_and_headers}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    // The client may stop reading once it has seen enough.
    let _ = socket.write_all(body).await;
    request.to_ascii_lowercase()
}

#[tokio::test]
async fn streamable_http_uses_negotiated_version_for_notifications_and_calls() {
    for sse in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = async {
            let init = json!({"jsonrpc":"2.0", "id":1, "result":{"protocolVersion":"2025-03-26"}});
            let (mime, body) = if sse {
                ("text/event-stream", format!("data: {init}\n\n"))
            } else {
                ("application/json", init.to_string())
            };
            let headers = format!("200 OK\r\nContent-Type: {mime}\r\nMcp-Session-Id: abc");
            let first = respond_and_capture(&listener, &headers, body.as_bytes()).await;
            let notify = respond_and_capture(&listener, "202 Accepted", b"").await;
            let list = respond_and_capture(
                &listener,
                "200 OK\r\nContent-Type: application/json",
                br#"{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}"#,
            )
            .await;
            assert!(!first.contains("mcp-protocol-version:"));
            for head in [notify, list] {
                assert!(head.contains("mcp-session-id: abc"), "{head}");
                assert!(head.contains("mcp-protocol-version: 2025-03-26"), "{head}");
            }
        };
        let client = async {
            let c = hya_backend::plugin::mcp::McpClient::connect_streamable_http(url, &[]).unwrap();
            c.initialize(Duration::from_secs(3)).await.unwrap();
            c.notify("notifications/initialized", json!({}))
                .await
                .unwrap();
            c.call("tools/list", json!({}), Duration::from_secs(3))
                .await
                .unwrap();
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(client, server);
        })
        .await
        .unwrap();
    }
}

/// Server notifications and requests ahead of the response; the last request
/// reuses the call's id 1.
const INTERLEAVED_SERVER_MESSAGES: &str = concat!(
    "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",\"params\":{\"level\":\"info\",\"data\":\"working\"}}\n\n",
    "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":\"srv-1\",\"method\":\"ping\"}\n\n",
    "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n\n",
    "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n\n",
);

async fn streamable_http_skips_server_messages_before_the_response() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = respond_once(
        &listener,
        "200 OK\r\nContent-Type: text/event-stream",
        INTERLEAVED_SERVER_MESSAGES.as_bytes(),
    );
    let client = hya_backend::plugin::mcp::McpClient::connect_streamable_http(url, &[]).unwrap();
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            client.call("tools/call", json!({}), Duration::from_secs(5)),
            server
        )
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap(), json!({"ok": true}));
}

async fn classic_sse_skips_a_server_request_that_reuses_the_call_id() {
    use tokio::io::AsyncWriteExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/sse", listener.local_addr().unwrap());
    let server = async {
        let (mut events, _) = listener.accept().await.unwrap();
        read_http_head(&mut events).await;
        events
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\nevent: endpoint\ndata: /messages\n\n")
            .await
            .unwrap();
        respond_once(&listener, "202 Accepted", b"").await;
        events
            .write_all(INTERLEAVED_SERVER_MESSAGES.as_bytes())
            .await
            .unwrap();
        events
    };
    let client = async {
        let client = hya_backend::plugin::mcp::McpClient::connect_classic_sse(&url, &[])
            .await
            .unwrap();
        let result = client
            .call("tools/call", json!({}), Duration::from_secs(5))
            .await;
        client.shutdown().await;
        result
    };
    let (_events, result) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(server, client)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap(), json!({"ok": true}));
}

async fn http_error_body_is_cut_inside_a_multibyte_character_without_panicking() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    // 'é' spans bytes 511..513, across the 512-byte cut.
    let body = format!("{}é{}", "a".repeat(511), "服务器错误".repeat(100_000));
    let server = respond_once(
        &listener,
        "500 Internal Server Error\r\nContent-Type: text/plain; charset=utf-8",
        body.as_bytes(),
    );
    let client = hya_backend::plugin::mcp::McpClient::connect_streamable_http(url, &[]).unwrap();
    let call = tokio::spawn(async move {
        client
            .call("tools/call", json!({}), Duration::from_secs(5))
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap();
    let result = call.await.expect("call task must not panic");
    let Err(hya_backend::plugin::mcp::McpError::Http { status, detail }) = result else {
        panic!("expected an HTTP error, got {result:?}");
    };
    assert_eq!(status, 500);
    assert!(
        detail.starts_with(&"a".repeat(511)) && detail.ends_with('…'),
        "{detail}"
    );
}

async fn streamable_http_reply_over_16_mib_is_oversized() {
    let text = "B".repeat(17 << 20);
    let reply = json!({"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":text}]}});
    // The cap counts the whole SSE response across frames; 64 KiB frames cross
    // 16 MiB in ~272 events without spending seconds parsing 290k tiny objects.
    let progress = format!(
        "data: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",\"params\":\"{}\"}}\n\n",
        "P".repeat(65_536)
    );
    for (content_type, body) in [
        ("application/json", reply.to_string()),
        (
            "text/event-stream",
            progress.repeat(((17 << 20) / progress.len()) + 1),
        ),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let head = format!("200 OK\r\nContent-Type: {content_type}");
        // The client stops reading at the cap, so the rest of the write never ends.
        let server =
            tokio::spawn(async move { respond_once(&listener, &head, body.as_bytes()).await });
        let client =
            hya_backend::plugin::mcp::McpClient::connect_streamable_http(url, &[]).unwrap();
        let result = client
            .call("tools/call", json!({}), Duration::from_secs(10))
            .await;
        server.abort();
        assert!(
            matches!(
                result,
                Err(hya_backend::plugin::mcp::McpError::OversizedLine)
            ),
            "{content_type}: {:?}",
            result.map(|v| v.to_string().len())
        );
    }
}

/// Pauses the clock once the server has read the request it never answers,
/// then waits for `task` with a bound far beyond the transport's own deadline.
async fn await_with_paused_clock<T>(
    stalled: tokio::sync::oneshot::Receiver<()>,
    task: tokio::task::JoinHandle<T>,
) -> T {
    stalled.await.unwrap();
    tokio::time::pause();
    let out = tokio::time::timeout(Duration::from_secs(600), task)
        .await
        .expect("the transport must give up on a silent server")
        .unwrap();
    tokio::time::resume();
    out
}

async fn classic_sse_connect_times_out_without_response_headers() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/sse", listener.local_addr().unwrap());
    let (stalled, stalled_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_http_head(&mut socket).await;
        stalled.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    let connect = tokio::spawn(async move {
        hya_backend::plugin::mcp::McpClient::connect_classic_sse(&url, &[])
            .await
            .map(drop)
    });
    let result = await_with_paused_clock(stalled_rx, connect).await;
    server.abort();
    assert!(
        matches!(
            result,
            Err(hya_backend::plugin::mcp::McpError::Timeout { .. })
        ),
        "{result:?}"
    );
}

async fn streamable_http_stalled_initialized_notification_times_out() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (stalled, stalled_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        respond_once(
            &listener,
            "200 OK\r\nContent-Type: application/json",
            br#"{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}"#,
        )
        .await;
        let (mut socket, _) = listener.accept().await.unwrap();
        read_http_head(&mut socket).await;
        stalled.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    let prepare = tokio::spawn(async move {
        hya_backend::plugin::mcp::prepare("stall".into(), url_config(port))
            .await
            .map(drop)
    });
    let result = await_with_paused_clock(stalled_rx, prepare).await;
    server.abort();
    assert!(
        matches!(&result, Err(hya_backend::plugin::mcp::McpError::Timeout { method })
            if method == "notifications/initialized"),
        "{result:?}"
    );
}

#[tokio::test]
async fn mcp_http_connect_and_notify_deadlines() {
    classic_sse_connect_times_out_without_response_headers().await;
    streamable_http_stalled_initialized_notification_times_out().await;
}

#[tokio::test]
async fn mcp_http_interleaved_server_messages() {
    streamable_http_skips_server_messages_before_the_response().await;
    classic_sse_skips_a_server_request_that_reuses_the_call_id().await;
}

#[tokio::test]
async fn mcp_http_bounded_bodies() {
    http_error_body_is_cut_inside_a_multibyte_character_without_panicking().await;
    streamable_http_reply_over_16_mib_is_oversized().await;
}

#[tokio::test]
async fn mcp_streamable_http_lifecycle_and_errors() {
    streamable_http_json_sse_errors_sessionless_404_and_timeout().await;
    streamable_http_stateless_server_connects_without_sessions().await;
    streamable_http_surfaces_http_500_and_malformed_json().await;
}

#[tokio::test]
async fn mcp_classic_sse_and_origin_security() {
    classic_http_sse_connects_calls_tool_and_surfaces_error_paths().await;
    classic_sse_uses_the_redirected_url_for_relative_endpoints().await;
    classic_sse_rejects_endpoint_at_another_origin().await;
    streamable_http_rejects_redirect_at_another_origin().await;
    http_transports_connection_refused_fail_with_io_error().await;
}

#[tokio::test]
async fn mcp_http_configured_headers() {
    configured_headers_authorize_every_request_on_both_transports().await;
    header_names_that_differ_only_in_case_are_refused().await;
}

#[tokio::test]
async fn mcp_stdio_exit_mid_call() {
    stdio_server_exit_mid_call_surfaces_closed().await;
}
