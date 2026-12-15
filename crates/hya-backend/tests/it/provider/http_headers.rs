//! HTTP provider transport, retries, timeouts, auth refresh, in-stream error
//! frames, protocol headers, native compaction, and discovery pagination.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use crate::provider::helpers::{
    captured_request, catalog_headers, credential, fast_retry, json_ok, sse_ok, start_sse_server,
};
use crate::provider_test_support::{request as req, start_scripted_server};
use futures::StreamExt as _;
use hya_backend::provider::{
    CatalogDiscoveryRequest, CompletionRequest, HttpProvider, OpenAiChatProtocol, Protocol,
    Provider as _, ProviderError, ProviderRouter, ReasoningEffort, RetryConfig, discover_models,
};
use hya_native_v3_wire::domain::{
    Event, FinishReason, Message, MessageId, ModelRef, Part, PartId, SessionId, ToolName,
    ToolSchema,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, oneshot};
use tokio::time::timeout;

/// An OpenAI-compatible [`HttpProvider`] with an optional bearer key; `label`
/// names the protocol (only the core `openai` kind lives here).
fn route(
    id: &str,
    label: &str,
    base_url: &str,
    key: Option<String>,
    models: impl IntoIterator<Item = String>,
) -> Result<HttpProvider, ProviderError> {
    assert_eq!(label, "openai");
    HttpProvider::new(
        id,
        Arc::new(OpenAiChatProtocol),
        base_url,
        key.and_then(|key| credential(&key, None)),
        models,
    )
}

#[tokio::test]
async fn catalog_requests_send_the_protocol_auth_headers() {
    let response = "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
    let (base_url, _, requests) = start_scripted_server(vec![response.into(); 2]).await;
    for (auth, expected) in [
        (
            credential("ChatToken", None),
            vec!["authorization: Bearer ChatToken"],
        ),
        (credential("", None), Vec::new()),
    ] {
        discover_models(CatalogDiscoveryRequest::new(
            "test",
            Arc::new(OpenAiChatProtocol),
            &base_url,
            auth.filter(|auth| !auth.token().is_empty()),
        ))
        .await;
        let requests = requests.lock().unwrap();
        assert_eq!(catalog_headers(requests.last().unwrap()), expected);
        assert!(requests.last().unwrap().body.is_empty());
    }
}

#[tokio::test]
async fn http_retry_status_header_timeout_and_budget_contracts() {
    assert_eq!(RetryConfig::default().backoff_base, Duration::from_secs(1));
    let busy = "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 4\r\nretry-after: 0\r\nconnection: close\r\n\r\nbusy";
    let ok = sse_ok(&["data: [DONE]"]);

    // 1. Retries transient 503 before stream establishment.
    let (url1, conns1, _) = start_scripted_server(vec![busy.into(), ok.clone()]).await;
    let p1 = route(
        "openai",
        "openai",
        &url1,
        Some("t".into()),
        ["gpt-5".into()],
    )
    .unwrap()
    .with_retry(fast_retry(3));
    let evs: Vec<_> = p1
        .stream(req("gpt-5"), SessionId::new(), MessageId::new())
        .await
        .unwrap()
        .collect()
        .await;
    assert!(evs.iter().all(Result::is_ok));
    assert_eq!(conns1.load(Ordering::SeqCst), 2);

    // 2. Stalled response headers hit response_header_timeout and retry onto attempt 2.
    let (url2, conns2) = start_stalled_header_server().await;
    let p2 = route(
        "openai",
        "openai",
        &url2,
        Some("t".into()),
        ["gpt-5".into()],
    )
    .unwrap()
    .with_response_header_timeout(Duration::from_millis(50))
    .with_retry(fast_retry(3));
    let evs = timeout(Duration::from_secs(5), async {
        p2.stream(req("gpt-5"), SessionId::new(), MessageId::new())
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await
    })
    .await
    .unwrap();
    assert_eq!(conns2.load(Ordering::SeqCst), 2);
    assert!(evs.iter().all(Result::is_ok));

    // 3. max_attempts=1 fails fast without a second request.
    let (url3, conns3, _) = start_scripted_server(vec![busy.into(), ok]).await;
    let p3 = route(
        "openai",
        "openai",
        &url3,
        Some("t".into()),
        ["gpt-5".into()],
    )
    .unwrap()
    .with_retry(fast_retry(1));
    let err3 = p3
        .stream(req("gpt-5"), SessionId::new(), MessageId::new())
        .await
        .err()
        .unwrap();
    assert!(matches!(
        err3,
        ProviderError::HttpStatus { status: 503, .. }
    ));
    assert_eq!(conns3.load(Ordering::SeqCst), 1);

    // 4. Exhausted retryable 503 reports attempt count and body.
    let busy_no_ra =
        "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 4\r\nconnection: close\r\n\r\nbusy";
    let (url4, conns4, _) = start_scripted_server(vec![busy_no_ra.into(); 3]).await;
    let p4 = route(
        "openai",
        "openai",
        &url4,
        Some("t".into()),
        ["gpt-5".into()],
    )
    .unwrap()
    .with_retry(fast_retry(3));
    let err4 = p4
        .stream(req("gpt-5"), SessionId::new(), MessageId::new())
        .await
        .err()
        .unwrap();
    assert!(matches!(
        &err4,
        ProviderError::HttpStatus { status: 503, .. }
    ));
    assert_eq!(conns4.load(Ordering::SeqCst), 3);
    assert!(err4.to_string().contains("after 3 attempts") && err4.to_string().contains("busy"));
    assert!(err4.is_retryable_before_stream());
}

#[tokio::test]
async fn http_stream_interruption_idle_stall_body_truncation_and_drop_abort() {
    // 1. Post-header idle stall surfaces once without replay.
    let (idle_url, idle_conns) = start_stalled_mid_stream_server().await;
    let p_idle = route(
        "openai",
        "openai",
        &idle_url,
        Some("t".into()),
        ["gpt-5".into()],
    )
    .unwrap()
    .with_idle_timeout(Duration::from_millis(50));
    let idle_evs: Vec<_> = p_idle
        .stream(req("gpt-5"), SessionId::new(), MessageId::new())
        .await
        .unwrap()
        .collect()
        .await;
    assert_eq!(idle_conns.load(Ordering::SeqCst), 1);
    let [Err(err @ ProviderError::StreamInterrupted(_))] = idle_evs.as_slice() else {
        panic!("expected single idle-stall error, got {idle_evs:?}");
    };
    assert_eq!(
        err.to_string(),
        "http: stalled stream: no network read within 50ms"
    );
    assert!(!err.is_retryable_before_stream() && err.retry_after().is_none());

    // 2. Zero-event truncated body surfaces once without replay.
    let truncated = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: 500\r\nconnection: close\r\n\r\n";
    let (z_url, z_conns, _) =
        start_scripted_server(vec![truncated.into(), sse_ok(&["data: [DONE]"])]).await;
    let p_z = route(
        "openai",
        "openai",
        &z_url,
        Some("t".into()),
        ["gpt-5".into()],
    )
    .unwrap();
    let z_evs: Vec<_> = p_z
        .stream(req("gpt-5"), SessionId::new(), MessageId::new())
        .await
        .unwrap()
        .collect()
        .await;
    assert_eq!(z_conns.load(Ordering::SeqCst), 1);
    assert!(matches!(
        z_evs.as_slice(),
        [Err(err @ ProviderError::StreamInterrupted(_))] if err.to_string() == "http: Transport error: error decoding response body"
    ));

    // 3. Post-event truncated body delivers earlier frames then terminal error without replay.
    let chunk = r#"data: {"id":"1","object":"chat.completion.chunk","created":0,"model":"gpt-5","choices":[{"index":0,"delta":{"role":"assistant","content":"Hi"},"finish_reason":null}]}"#;
    let partial = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: 900\r\nconnection: close\r\n\r\n{chunk}\n\n"
    );
    let (p_url, p_conns, _) = start_scripted_server(vec![partial]).await;
    let p_part = route(
        "openai",
        "openai",
        &p_url,
        Some("t".into()),
        ["gpt-5".into()],
    )
    .unwrap();
    let p_evs: Vec<_> = p_part
        .stream(req("gpt-5"), SessionId::new(), MessageId::new())
        .await
        .unwrap()
        .collect()
        .await;
    assert_eq!(p_conns.load(Ordering::SeqCst), 1);
    assert_eq!(p_evs.len(), 3);
    assert!(p_evs[0].is_ok() && p_evs[1].is_ok());
    assert!(matches!(p_evs[2], Err(ProviderError::StreamInterrupted(_))));

    // 4. Dropping EventStream aborts the HTTP body immediately.
    let (ka_url, disconnected) = start_keepalive_sse_server().await;
    let p_ka = route(
        "openai",
        "openai",
        &ka_url,
        Some("t".into()),
        ["gpt-5".into()],
    )
    .unwrap()
    .with_idle_timeout(Duration::from_secs(30));
    let stream = p_ka
        .stream(req("gpt-5"), SessionId::new(), MessageId::new())
        .await
        .unwrap();
    drop(stream);
    timeout(Duration::from_millis(500), disconnected)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn router_preserves_http_batch_dispatch_after_catalog_filtering() {
    let response = sse_ok(&[
        r#"data: {"choices":[{"delta":{"content":"part"}}]}"#,
        "data: [DONE]",
    ]);
    let (url, _, _) = start_scripted_server(vec![response]).await;
    let http = route("p", "openai", &url, None, ["gpt-5".into()]).unwrap();
    let mut router = ProviderRouter::new()
        .with(Arc::new(hya_backend::provider::DevProvider::new()))
        .with_http(Arc::new(http));
    router.retain(|provider| provider.id() == "p");

    let session = SessionId::new();
    let message = MessageId::new();
    let mut batches = router
        .stream_batches(req("gpt-5"), session, message)
        .await
        .unwrap();
    let first = batches.next().await.unwrap().unwrap();
    assert!(matches!(&first[..2], [
        Event::TextStart { session: s, message: m, part },
        Event::TextDelta { session: ds, message: dm, part: dp, delta },
    ] if *s == session && *ds == session && *m == message && *dm == message && part == dp && delta == "part"));
}

#[tokio::test]
async fn in_stream_error_frames_surface_once_without_replay() {
    const CONCURRENCY: &str = "Concurrency limit exceeded for account, please retry later";
    let ok = sse_ok(&[
        r#"data: {"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}"#,
        "data: [DONE]",
    ]);
    let gateway = format!("data: {{\"error\":{{\"message\":\"{CONCURRENCY}\"}}}}");

    // A zero-event in-stream error is not replayed.
    let (url, conns, _) = start_scripted_server(vec![sse_ok(&[&gateway]), ok.clone()]).await;
    let provider = route("p", "openai", &url, Some("t".into()), ["gpt-5".into()])
        .unwrap()
        .with_retry(fast_retry(5));
    let events: Vec<_> = provider
        .stream(req("gpt-5"), SessionId::new(), MessageId::new())
        .await
        .unwrap()
        .collect()
        .await;
    assert_eq!(conns.load(Ordering::SeqCst), 1);
    assert!(matches!(events.as_slice(), [Err(_)]), "{events:?}");

    // An error after a delta keeps the partial text and surfaces one error.
    let partial = [
        r#"data: {"choices":[{"delta":{"content":"partial"},"finish_reason":null}]}"#,
        gateway.as_str(),
    ];
    let (url, conns, _) = start_scripted_server(vec![sse_ok(&partial), ok]).await;
    let provider = route("p", "openai", &url, Some("t".into()), ["gpt-5".into()])
        .unwrap()
        .with_retry(fast_retry(5));
    let events: Vec<_> = provider
        .stream(req("gpt-5"), SessionId::new(), MessageId::new())
        .await
        .unwrap()
        .collect()
        .await;
    assert_eq!(conns.load(Ordering::SeqCst), 1);
    let text: String = events
        .iter()
        .filter_map(|e| match e {
            Ok(Event::TextDelta { delta, .. }) => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "partial");
    assert_eq!(events.iter().filter(|e| e.is_err()).count(), 1);
    assert!(matches!(events.last(), Some(Err(error)) if error.to_string().contains(CONCURRENCY)));
}

#[tokio::test]
async fn http_200_json_content_type_streams_sse_and_classifies_bounded_json_errors() {
    let sse_body = concat!(
        "\u{feff}\r\n: keepalive\r\n\r\n",
        "event: message\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let err_body = r#"{"error":{"message":"quota exceeded","type":"insufficient_quota"}}"#;
    let blank_line_err_body =
        "{\"error\":\n\n{\"message\":\"quota exceeded\",\"type\":\"insufficient_quota\"}}";
    let padding = " ".repeat(512 * 1024);
    let oversized_err_body =
        format!("{{\"error\":{padding}\n\n{padding}{{\"message\":\"quota exceeded\"}}}}");

    let (url, _, _) = start_scripted_server(vec![
        json_ok(sse_body),
        json_ok(err_body),
        json_ok(blank_line_err_body),
        json_ok(&oversized_err_body),
    ])
    .await;
    let provider = route("p", "openai", &url, None, ["gpt-5".into()])
        .unwrap()
        .with_retry(fast_retry(1));

    let ok_events: Vec<_> = provider
        .stream(req("gpt-5"), SessionId::new(), MessageId::new())
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        matches!(
            ok_events.as_slice(),
            [
                Event::TextStart { .. },
                Event::TextDelta { delta, .. },
                Event::TextEnd { .. },
                Event::MessageFinished { finish: FinishReason::Stop, .. },
            ] if delta == "hello"
        ),
        "{ok_events:?}"
    );

    let err1: Vec<_> = provider
        .stream(req("gpt-5"), SessionId::new(), MessageId::new())
        .await
        .unwrap()
        .collect()
        .await;
    assert!(
        matches!(err1.as_slice(), [Err(error)] if error.to_string().contains("quota exceeded")),
        "{err1:?}"
    );

    let err2: Vec<_> = provider
        .stream(req("gpt-5"), SessionId::new(), MessageId::new())
        .await
        .unwrap()
        .collect()
        .await;
    assert!(
        matches!(err2.as_slice(), [Err(ProviderError::Http(message))] if message == "quota exceeded"),
        "{err2:?}"
    );

    let err3: Vec<_> = provider
        .stream(req("gpt-5"), SessionId::new(), MessageId::new())
        .await
        .unwrap()
        .collect()
        .await;
    assert!(
        matches!(err3.as_slice(), [Err(ProviderError::Http(message))] if message == "JSON response body exceeds 1048576 bytes"),
        "{err3:?}"
    );
}

#[tokio::test]
async fn http_401_auth_refresh_single_concurrent_exhausted_and_unconfigured() {
    let unauth = "HTTP/1.1 401 Unauthorized\r\ncontent-length: 12\r\nconnection: close\r\n\r\nstale token.\n";
    let ok = sse_ok(&["data: [DONE]"]);

    // 1. Single 401 triggers one refresh and retries with the rotated bearer token.
    // Cover no transient retries, an exhausted budget, and compaction's single try.
    for (budget, compact) in [(1, false), (2, false), (1, true)] {
        let mut responses = Vec::new();
        if budget == 2 {
            responses
                .push("HTTP/1.1 503 Busy\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".into());
        }
        responses.push(unauth.into());
        responses.push(if compact {
            json_ok(r#"{"kept":[{"x":1}]}"#)
        } else {
            ok.clone()
        });
        let (url, conns, reqs) = start_scripted_server(responses).await;
        let token = Arc::new(std::sync::Mutex::new("expired-token".to_string()));
        let refreshes = Arc::new(AtomicUsize::new(0));
        let (rt, ft, rc) = (
            Arc::clone(&token),
            Arc::clone(&token),
            Arc::clone(&refreshes),
        );
        let provider = HttpProvider::new(
            "wire",
            Arc::new(WireProtocol),
            &url,
            credential("unused", None),
            ["gpt-5".into()],
        )
        .unwrap()
        .with_retry(fast_retry(budget))
        .with_bearer_resolver(Arc::new(move || {
            let rt = Arc::clone(&rt);
            Box::pin(async move {
                Ok(hya_backend::provider::SecretString::new(
                    rt.lock().unwrap().clone(),
                ))
            })
        }))
        .with_auth_refresher(Arc::new(move |_| {
            let ft = Arc::clone(&ft);
            let rc = Arc::clone(&rc);
            Box::pin(async move {
                *ft.lock().unwrap() = "fresh-token".to_string();
                rc.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }));
        if compact {
            let window = provider
                .compact_responses(&ModelRef::new("wire/gpt-5"), &[], None)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(window.items, [json!({"x": 1})]);
        } else {
            let evs: Vec<_> = provider
                .stream(req("gpt-5"), SessionId::new(), MessageId::new())
                .await
                .unwrap()
                .collect()
                .await;
            assert!(evs.iter().all(Result::is_ok));
        }
        assert_eq!(conns.load(Ordering::SeqCst), budget + 1);
        assert_eq!(refreshes.load(Ordering::SeqCst), 1);
        let cap = reqs.lock().unwrap();
        assert!(
            cap[0]
                .headers
                .to_ascii_lowercase()
                .contains("authorization: bearer expired-token")
        );
        assert!(
            cap[budget]
                .headers
                .to_ascii_lowercase()
                .contains("authorization: bearer fresh-token")
        );
    }

    // 2. Concurrent 401s sharing one expired token perform only one network refresh.
    {
        let first_rotation = Arc::new(Notify::new());
        let (url, conns) = start_concurrent_unauthorized_server(Arc::clone(&first_rotation)).await;
        let generation = Arc::new(AtomicUsize::new(0));
        let refreshes = Arc::new(AtomicUsize::new(0));
        let (rg, fg, rc) = (
            Arc::clone(&generation),
            Arc::clone(&generation),
            Arc::clone(&refreshes),
        );
        let provider = Arc::new(
            route(
                "openai",
                "openai",
                &url,
                Some("unused".into()),
                ["gpt-5".into()],
            )
            .unwrap()
            .with_bearer_resolver(Arc::new(move || {
                let rg = Arc::clone(&rg);
                Box::pin(async move {
                    let g = rg.load(Ordering::SeqCst);
                    Ok(hya_backend::provider::SecretString::new(if g == 0 {
                        "expired-token".into()
                    } else {
                        format!("fresh-token-{g}")
                    }))
                })
            }))
            .with_auth_refresher(Arc::new(move |failed| {
                let fg = Arc::clone(&fg);
                let rc = Arc::clone(&rc);
                let first_rotation = Arc::clone(&first_rotation);
                Box::pin(async move {
                    use hya_backend::provider::ExposeSecret as _;
                    let failed = failed.expose_secret();
                    let expected = if failed == "expired-token" {
                        Some(0)
                    } else {
                        failed
                            .strip_prefix("fresh-token-")
                            .and_then(|v| v.parse().ok())
                    };
                    if let Some(exp) = expected
                        && fg
                            .compare_exchange(exp, exp + 1, Ordering::SeqCst, Ordering::SeqCst)
                            .is_ok()
                        && rc.fetch_add(1, Ordering::SeqCst) == 0
                    {
                        first_rotation.notify_one();
                    }
                    Ok(())
                })
            })),
        );
        let (a, b) = tokio::join!(
            provider.stream(req("gpt-5"), SessionId::new(), MessageId::new()),
            provider.stream(req("gpt-5"), SessionId::new(), MessageId::new()),
        );
        assert!(
            a.unwrap()
                .collect::<Vec<_>>()
                .await
                .iter()
                .all(Result::is_ok)
        );
        assert!(
            b.unwrap()
                .collect::<Vec<_>>()
                .await
                .iter()
                .all(Result::is_ok)
        );
        assert_eq!(conns.load(Ordering::SeqCst), 4);
        assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    }

    // 3. Persistent 401 surfaces after one forced refresh; without refresher makes one connection.
    {
        let (url, conns, _) = start_scripted_server(vec![unauth.into(), unauth.into()]).await;
        let token = Arc::new(std::sync::Mutex::new("expired".to_string()));
        let refreshes = Arc::new(AtomicUsize::new(0));
        let (rt, ft, rc) = (
            Arc::clone(&token),
            Arc::clone(&token),
            Arc::clone(&refreshes),
        );
        let provider = route(
            "openai",
            "openai",
            &url,
            Some("unused".into()),
            ["gpt-5".into()],
        )
        .unwrap()
        .with_bearer_resolver(Arc::new(move || {
            let rt = Arc::clone(&rt);
            Box::pin(async move {
                Ok(hya_backend::provider::SecretString::new(
                    rt.lock().unwrap().clone(),
                ))
            })
        }))
        .with_auth_refresher(Arc::new(move |_| {
            let ft = Arc::clone(&ft);
            let rc = Arc::clone(&rc);
            Box::pin(async move {
                *ft.lock().unwrap() = "fresh".to_string();
                rc.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }));
        assert!(matches!(
            provider
                .stream(req("gpt-5"), SessionId::new(), MessageId::new())
                .await,
            Err(ProviderError::HttpStatus { status: 401, .. })
        ));
        assert_eq!(conns.load(Ordering::SeqCst), 2);
        assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    }
    {
        let (url, conns, _) = start_scripted_server(vec![unauth.into()]).await;
        let provider = route("openai", "openai", &url, Some("t".into()), ["gpt-5".into()]).unwrap();
        assert!(matches!(
            provider
                .stream(req("gpt-5"), SessionId::new(), MessageId::new())
                .await,
            Err(ProviderError::HttpStatus { status: 401, .. })
        ));
        assert_eq!(conns.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn http_provider_routes_request_headers_and_chat_body() {
    // 1. OpenAI Compatible forwards custom headers, system, messages, tools, stream_options.
    let (url, rx) = start_sse_server(
        "data: {\"choices\":[{\"delta\":{\"content\":\"mock openai delta\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n".into(),
    )
    .await;
    let provider = route(
        "openai",
        "openai",
        &url,
        Some("test-token".into()),
        ["gpt-5".into()],
    )
    .unwrap();
    let mut headers = BTreeMap::new();
    headers.insert("x-hya-session".into(), "session-headers".into());
    let chat_req = CompletionRequest {
        model: ModelRef::new("openai/gpt-5"),
        system: Some("be terse".into()),
        messages: vec![Message::User {
            id: MessageId::new(),
            parts: vec![Part::Text {
                id: PartId::new(),
                text: "hello provider".into(),
            }],
        }],
        tools: vec![ToolSchema {
            name: ToolName::new("read"),
            description: "read a file".into(),
            input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
            output_schema: None,
        }],
        headers,
        ..req("openai/gpt-5")
    };
    let evs: Vec<_> = provider
        .stream(chat_req, SessionId::new(), MessageId::new())
        .await
        .unwrap()
        .collect()
        .await;
    let captured = captured_request(rx).await;
    let lc = captured.headers.to_ascii_lowercase();
    assert!(
        lc.contains("authorization: bearer test-token")
            && lc.contains("x-hya-session: session-headers")
    );
    assert!(
        captured
            .raw
            .starts_with("POST /chat/completions HTTP/1.1\r\n")
    );
    let body: Value = serde_json::from_str(&captured.body).unwrap();
    assert_eq!(body["model"], "gpt-5");
    assert_eq!(body["stream_options"], json!({"include_usage": true}));
    assert_eq!(body["tools"][0]["function"]["name"], "read");
    assert!(
        evs.iter().any(
            |e| matches!(e, Ok(Event::TextDelta { delta, .. }) if delta == "mock openai delta")
        )
    );

    // 2. A multibyte 429 body is bounded to 500 chars and its retry-after is kept.
    let body_429 = "界".repeat(600);
    let err_429 = format!(
        "HTTP/1.1 429 Too Many Requests\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: {}\r\nretry-after: 2\r\nconnection: close\r\n\r\n{body_429}",
        body_429.len()
    );
    let (url, conns, _) = start_scripted_server(vec![err_429]).await;
    let wire = HttpProvider::new("wire", Arc::new(WireProtocol), &url, None, ["m".into()]).unwrap();
    let error = wire
        .compact_responses(&ModelRef::new("m"), &[], None)
        .await
        .unwrap_err();
    let ProviderError::HttpStatus {
        status,
        message,
        retry_after,
    } = error
    else {
        panic!("expected HttpStatus, got {error:?}");
    };
    assert_eq!(
        (status, message.chars().count(), retry_after),
        (429, 500, Some(Duration::from_secs(2)))
    );
    assert_eq!(conns.load(Ordering::SeqCst), 1);

    // 2. Compaction honors the route's response_header_timeout without retry.
    let (stall_url, stall_conns) = start_stalled_header_server().await;
    let stall_p = HttpProvider::new(
        "wire",
        Arc::new(WireProtocol),
        &stall_url,
        None,
        ["m".into()],
    )
    .unwrap()
    .with_response_header_timeout(Duration::from_millis(50));
    let res = stall_p
        .compact_responses(&ModelRef::new("m"), &[], None)
        .await;
    assert!(matches!(res, Err(ProviderError::Transport(m)) if m.contains("50ms")));
    assert_eq!(stall_conns.load(Ordering::SeqCst), 1);
}

/// A protocol with its own compaction wire and paginated model list.
struct WireProtocol;

struct TestCompactWire;

impl hya_backend::provider::CompactWire for TestCompactWire {
    fn endpoint(&self, base: &str) -> String {
        format!("{base}/compact-it")
    }
    fn encode(
        &self,
        messages: &[Message],
        system: Option<&str>,
        model_id: &str,
        images: bool,
    ) -> Result<Value, ProviderError> {
        Ok(json!({"model": model_id, "count": messages.len(), "system": system, "images": images}))
    }
    fn parse(&self, payload: &Value) -> Result<Vec<Value>, ProviderError> {
        payload["kept"]
            .as_array()
            .cloned()
            .ok_or_else(|| ProviderError::Decode("no kept".into()))
    }
}

impl Protocol for WireProtocol {
    fn kind(&self) -> &str {
        "test-wire"
    }
    fn description(&self) -> &str {
        "test protocol"
    }
    fn compaction(&self) -> Option<&dyn hya_backend::provider::CompactWire> {
        Some(&TestCompactWire)
    }
    fn models_page_url(
        &self,
        endpoint: &str,
        cursor: Option<&str>,
    ) -> Result<String, hya_backend::provider::CatalogFailure> {
        Ok(match cursor {
            Some(cursor) => format!("{endpoint}?page={cursor}"),
            None => endpoint.to_string(),
        })
    }
    fn models_next_cursor(
        &self,
        payload: &Value,
    ) -> Result<Option<String>, hya_backend::provider::CatalogFailure> {
        Ok(payload["next"].as_str().map(str::to_string))
    }
    fn encode(&self, req: &CompletionRequest) -> Result<Value, ProviderError> {
        OpenAiChatProtocol.encode(req)
    }
    fn decoder(
        &self,
        session: SessionId,
        message: MessageId,
        reasoning: Option<ReasoningEffort>,
    ) -> Box<dyn hya_backend::provider::Decoder> {
        OpenAiChatProtocol.decoder(session, message, reasoning)
    }
}

#[tokio::test]
async fn compact_responses_uses_protocol_compact_wire() {
    let (url, _, reqs) = start_scripted_server(vec![json_ok(r#"{"kept":[{"x":1}]}"#)]).await;
    let provider = HttpProvider::new(
        "wire",
        Arc::new(WireProtocol),
        &url,
        credential("tok", None),
        ["m".into()],
    )
    .unwrap();
    let window = provider
        .compact_responses(&ModelRef::new("wire/m"), &[], Some("sys"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(window.items, [json!({"x": 1})]);
    {
        let cap = reqs.lock().unwrap();
        assert!(cap[0].raw.starts_with("POST /compact-it HTTP/1.1\r\n"));
        assert!(
            cap[0]
                .headers
                .lines()
                .any(|l| l == "authorization: Bearer tok")
        );
        // Compaction permits tool-image replay for this model with unknown image support.
        assert_eq!(
            serde_json::from_str::<Value>(&cap[0].body).unwrap(),
            json!({"model": "m", "count": 0, "system": "sys", "images": true})
        );
    }

    // A protocol without a compaction wire has no native compaction.
    let chat = route("chat", "openai", &url, None, ["m".into()]).unwrap();
    assert!(
        chat.compact_responses(&ModelRef::new("chat/m"), &[], None)
            .await
            .unwrap()
            .is_none()
    );

    let pages = vec![
        json_ok(r#"{"data":[{"id":"a"}],"next":"2"}"#),
        json_ok(r#"{"data":[{"id":"b"},{"id":"a"}],"next":"3"}"#),
        json_ok(r#"{"data":[{"id":"c"}]}"#),
    ];
    let (url, _, reqs) = start_scripted_server(pages).await;
    let outcome = discover_models(CatalogDiscoveryRequest::new(
        "wire",
        Arc::new(WireProtocol),
        &url,
        None,
    ))
    .await;
    let hya_backend::provider::ProviderDiscoveryOutcome::Discovered { models, auth } = outcome
    else {
        panic!("expected models");
    };
    assert_eq!(auth, hya_backend::provider::AuthPresence::Unauthenticated);
    assert_eq!(
        models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["a", "b", "c"]
    );
    let paths: Vec<_> = reqs
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.raw.lines().next().unwrap().to_string())
        .collect();
    assert_eq!(
        paths,
        [
            "GET /models HTTP/1.1",
            "GET /models?page=2 HTTP/1.1",
            "GET /models?page=3 HTTP/1.1"
        ]
    );

    // A repeated cursor ends the loop instead of following it forever.
    let looping = vec![json_ok(r#"{"data":[{"id":"a"}],"next":"1"}"#); 2];
    let (url, conns, _) = start_scripted_server(looping).await;
    let outcome = discover_models(CatalogDiscoveryRequest::new(
        "wire",
        Arc::new(WireProtocol),
        &url,
        None,
    ))
    .await;
    assert!(matches!(
        outcome,
        hya_backend::provider::ProviderDiscoveryOutcome::Failed {
            error: hya_backend::provider::CatalogFailure::PaginationLimit
        }
    ));
    assert_eq!(conns.load(Ordering::SeqCst), 2);

    // A body that stalls after its headers ends at the idle timeout.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request_head(&mut socket).await;
        socket
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 1000000\r\n\r\n{\"kept\":[")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(30)).await;
    });
    let provider = HttpProvider::new("wire", Arc::new(WireProtocol), &url, None, ["m".into()])
        .unwrap()
        .with_idle_timeout(Duration::from_millis(100));
    let result = timeout(
        Duration::from_secs(10),
        provider.compact_responses(&ModelRef::new("wire/m"), &[], None),
    )
    .await
    .expect("the stalled body read is bounded");
    assert!(
        matches!(result, Err(ProviderError::Transport(_))),
        "{result:?}"
    );
    server.abort();

    // A body over the size cap fails instead of buffering without bound.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request_head(&mut socket).await;
        let _ = socket
            .write_all(b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n")
            .await;
        let chunk = vec![b' '; 1024 * 1024];
        for _ in 0..=64 {
            if socket.write_all(&chunk).await.is_err() {
                break;
            }
        }
    });
    let provider =
        HttpProvider::new("wire", Arc::new(WireProtocol), &url, None, ["m".into()]).unwrap();
    let result = timeout(
        Duration::from_secs(30),
        provider.compact_responses(&ModelRef::new("wire/m"), &[], None),
    )
    .await
    .unwrap();
    assert!(
        matches!(&result, Err(ProviderError::Http(m)) if m.contains("exceeds")),
        "{result:?}"
    );
    server.abort();
}

// ---- mock HTTP test servers ----

async fn read_request_head(socket: &mut TcpStream) {
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 1024];
    loop {
        let n = socket.read(&mut chunk).await.unwrap();
        assert!(n != 0, "socket closed before request headers");
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
}

async fn start_stalled_header_server() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let server_attempts = Arc::clone(&attempts);
    tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            let seq = server_attempts.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut socket = socket;
                read_request_head(&mut socket).await;
                if seq == 0 {
                    futures::future::pending::<()>().await;
                }
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: [DONE]\n\n")
                    .await;
            });
        }
    });
    (format!("http://{addr}"), attempts)
}

async fn start_keepalive_sse_server() -> (String, oneshot::Receiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request_head(&mut socket).await;
        socket
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\n\r\n")
            .await
            .unwrap();
        let mut buf = [0_u8; 8];
        loop {
            tokio::select! {
                res = socket.read(&mut buf) => {
                    if matches!(res, Ok(0) | Err(_)) {
                        let _ = tx.send(());
                        return;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(10)) => {
                    if socket.write_all(b": ping\n\n").await.is_err() {
                        let _ = tx.send(());
                        return;
                    }
                }
            }
        }
    });
    (format!("http://{addr}"), rx)
}

async fn start_stalled_mid_stream_server() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let sc = Arc::clone(&connections);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            sc.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                read_request_head(&mut socket).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n")
                    .await;
                futures::future::pending::<()>().await;
            });
        }
    });
    (format!("http://{addr}"), connections)
}

async fn start_concurrent_unauthorized_server(
    first_rotation: Arc<Notify>,
) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let sc = Arc::clone(&connections);
    tokio::spawn(async move {
        let (mut first, _) = listener.accept().await.unwrap();
        sc.fetch_add(1, Ordering::SeqCst);
        let (mut second, _) = listener.accept().await.unwrap();
        sc.fetch_add(1, Ordering::SeqCst);
        read_request_head(&mut first).await;
        read_request_head(&mut second).await;
        let unauth = b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
        first.write_all(unauth).await.unwrap();
        first_rotation.notified().await;
        second.write_all(unauth).await.unwrap();
        for _ in 0..2 {
            let (mut retry, _) = listener.accept().await.unwrap();
            sc.fetch_add(1, Ordering::SeqCst);
            read_request_head(&mut retry).await;
            retry
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: [DONE]\n\n")
                .await
                .unwrap();
        }
    });
    (format!("http://{addr}"), connections)
}

#[tokio::test]
async fn custom_openai_kind_uses_its_own_decoder() {
    struct CustomOpenAi;
    impl Protocol for CustomOpenAi {
        fn kind(&self) -> &str {
            "openai"
        }

        fn description(&self) -> &str {
            "custom OpenAI decoder"
        }

        fn encode(&self, req: &CompletionRequest) -> Result<Value, ProviderError> {
            OpenAiChatProtocol.encode(req)
        }

        fn decoder(
            &self,
            session: SessionId,
            message: MessageId,
            _: Option<ReasoningEffort>,
        ) -> Box<dyn hya_backend::provider::Decoder> {
            struct CustomDecoder(hya_backend::provider::OpenAiChatDecoder);
            impl hya_backend::provider::Decoder for CustomDecoder {
                fn push(&mut self, data: &str) -> Result<Vec<Event>, ProviderError> {
                    assert_eq!(data, "custom frame");
                    self.0
                        .push(r#"{"choices":[{"delta":{"content":"custom decoded"}}]}"#)
                }

                fn finish(&mut self) -> Result<Vec<Event>, ProviderError> {
                    self.0.finish()
                }
            }
            Box::new(CustomDecoder(
                hya_backend::provider::OpenAiChatDecoder::new(session, message),
            ))
        }
    }

    let (url, _) = start_sse_server("data: custom frame\n\n".into()).await;
    let provider = HttpProvider::new(
        "custom",
        Arc::new(CustomOpenAi),
        &url,
        None,
        ["gpt-5".into()],
    )
    .unwrap();
    let mut events = provider
        .stream(req("gpt-5"), SessionId::new(), MessageId::new())
        .await
        .unwrap();
    assert!(matches!(
        events.next().await.unwrap().unwrap(),
        Event::TextStart { .. }
    ));
    assert!(
        matches!(events.next().await.unwrap().unwrap(), Event::TextDelta { delta, .. } if delta == "custom decoded")
    );

    let body = "data: {\"\\u0065rror\":{\"code\":429},\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_string();
    let (url, _) = start_sse_server(body).await;
    let provider = route("openai", "openai", &url, None, ["gpt-5".into()]).unwrap();
    let evs: Vec<_> = provider
        .stream(req("openai/gpt-5"), SessionId::new(), MessageId::new())
        .await
        .unwrap()
        .collect()
        .await;
    assert!(
        evs.iter()
            .any(|e| matches!(e, Ok(Event::TextDelta { delta, .. }) if delta == "ok")),
        "expected TextDelta(\"ok\"), got {evs:?}"
    );
    assert!(
        evs.iter().all(|e| e.is_ok()),
        "expected no terminal error, got {evs:?}"
    );
}

#[tokio::test]
async fn borrowed_http_candidates_encode_in_place_and_restore_round_metadata() {
    use hya_backend::provider::router::CompletionRequestView;

    struct Inspect {
        messages: usize,
        tools: usize,
    }

    impl Protocol for Inspect {
        fn kind(&self) -> &str {
            "test-borrowed"
        }

        fn description(&self) -> &str {
            "Records the buffers passed through the v2 encoder"
        }

        fn encode(&self, request: &CompletionRequest) -> Result<Value, ProviderError> {
            assert_eq!(request.messages.as_ptr() as usize, self.messages);
            assert_eq!(request.tools.as_ptr() as usize, self.tools);
            assert_eq!(request.reasoning, Some(ReasoningEffort::High));
            assert_eq!(request.headers["X-Test-Request"], "kept");
            if request.model.as_str() == "reject" {
                return Err(ProviderError::Decode("candidate rejected".into()));
            }
            assert_eq!(request.model.as_str(), "accept");
            assert_eq!(request.max_output_tokens, Some(32));
            OpenAiChatProtocol.encode(request)
        }

        fn decoder(
            &self,
            session: SessionId,
            message: MessageId,
            reasoning: Option<ReasoningEffort>,
        ) -> Box<dyn hya_backend::provider::Decoder> {
            OpenAiChatProtocol.decoder(session, message, reasoning)
        }
    }

    let (url, _, requests) = start_scripted_server(vec![sse_ok(&["data: [DONE]"])]).await;
    let mut request = req("preferred");
    request.tools.push(ToolSchema {
        name: ToolName::new("inspect"),
        description: "inspect data".into(),
        input_schema: json!({"type": "object"}),
        output_schema: None,
    });
    request.max_output_tokens = Some(80);
    request.reasoning = Some(ReasoningEffort::Low);
    request
        .headers
        .insert("X-Test-Request".into(), "kept".into());
    let route = HttpProvider::new(
        "route",
        Arc::new(Inspect {
            messages: request.messages.as_ptr() as usize,
            tools: request.tools.as_ptr() as usize,
        }),
        &url,
        None,
        ["reject".into(), "accept".into()],
    )
    .unwrap()
    .with_model_limits([(
        "accept".into(),
        hya_backend::provider::http::ModelLimitOverride {
            context: 0,
            output: 32,
        },
    )]);
    let router = ProviderRouter::new().with_http(Arc::new(route));

    for candidate in ["route/reject#high", "route/accept#high"] {
        let model = ModelRef::new(candidate);
        let result = router
            .stream_view(
                CompletionRequestView::new(&mut request, &model, Some(ReasoningEffort::High)),
                SessionId::new(),
                MessageId::new(),
            )
            .await;
        if candidate.starts_with("route/reject") {
            assert!(matches!(result, Err(ProviderError::Decode(_))));
        } else {
            assert!(result.is_ok());
        }
        assert_eq!(request.model.as_str(), "preferred");
        assert_eq!(request.reasoning, Some(ReasoningEffort::Low));
        assert_eq!(request.max_output_tokens, Some(80));
        assert_eq!(request.headers["X-Test-Request"], "kept");
    }
    assert_eq!(requests.lock().unwrap().len(), 1);
}
