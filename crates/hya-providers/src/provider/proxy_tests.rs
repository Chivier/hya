//! End-to-end tests of provider traffic through a loopback proxy.
#![allow(clippy::unwrap_used)]
use crate::provider::{
    AuthPresence, CatalogDiscoveryRequest, CompletionRequest, HttpProvider, OAuthHttpClient,
    OpenAiChatProtocol, Provider, ProviderDiscoveryOutcome, ReqwestOAuthHttpClient,
    discover_models,
};
use futures::StreamExt as _;
use http_body_util::Full;
use hya_domain::domain::{MessageId, ModelRef, SessionId};
use hyper::{Response, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use std::{
    collections::BTreeMap,
    convert::Infallible,
    sync::{Arc, Mutex},
};
use tokio::net::TcpListener;

/// A stand-in HTTP proxy that records each request's target (the
/// absolute URL a real proxy would forward to) and answers every
/// request with `body`.
///
/// * `content_type` - the reply's content type.
/// * `body` - the reply body.
async fn fake_proxy(
    content_type: &'static str,
    body: &'static str,
) -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let task = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let log = Arc::clone(&log);
            tokio::spawn(async move {
                let _ = http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(socket),
                        service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                            let log = Arc::clone(&log);
                            async move {
                                log.lock().unwrap().push(req.uri().to_string());
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .header("content-type", content_type)
                                        .body(Full::new(hyper::body::Bytes::from_static(
                                            body.as_bytes(),
                                        )))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            });
        }
    });
    (url, seen, task)
}

fn request() -> CompletionRequest {
    CompletionRequest {
        model: ModelRef::new("gpt-test"),
        messages: Vec::new(),
        tools: Vec::new(),
        system: None,
        max_output_tokens: None,
        temperature: None,
        reasoning: None,
        headers: BTreeMap::new(),
        account_selector: None,
        skip_transient_retry: false,
    }
}

// `.invalid` never resolves, so a request only completes by going to the proxy.
#[tokio::test]
async fn http_provider_sends_requests_through_its_proxy() {
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let (proxy, seen, task) = fake_proxy("text/event-stream", sse).await;
    let provider = HttpProvider::new_openai_chat(
        "openai",
        "http://upstream.invalid:9/v1",
        None,
        ["gpt-test".to_owned()],
    )
    .unwrap()
    .with_proxy(Some(proxy));
    let mut st = provider
        .stream(request(), SessionId::new(), MessageId::new())
        .await
        .unwrap();
    while let Some(ev) = st.next().await {
        ev.unwrap();
    }
    task.abort();
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(
        seen[0].starts_with("http://upstream.invalid:9/v1/"),
        "the proxy must receive the absolute target URL: {seen:?}"
    );
}

#[tokio::test]
async fn discovery_uses_the_proxy_and_fails_without_it() {
    let (proxy, seen, task) = fake_proxy("application/json", r#"{"data":[{"id":"m1"}]}"#).await;
    let discover = |proxy: Option<String>| {
        discover_models(
            CatalogDiscoveryRequest::new(
                "openai",
                Arc::new(OpenAiChatProtocol),
                "http://upstream.invalid:9/v1",
                None,
            )
            .with_proxy(proxy),
        )
    };
    match discover(Some(proxy)).await {
        ProviderDiscoveryOutcome::Discovered { models, auth } => {
            assert_eq!(auth, AuthPresence::Unauthenticated);
            assert_eq!(
                models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
                ["m1"]
            );
        }
        _ => panic!("discovery did not reach the proxy"),
    }
    task.abort();
    let seen = seen.lock().unwrap().clone();
    assert!(
        seen.iter()
            .all(|u| u.starts_with("http://upstream.invalid:9/v1/models")),
        "{seen:?}"
    );
    assert!(!seen.is_empty());
    // Control: the same request without a proxy cannot resolve the host.
    assert!(matches!(
        discover(None).await,
        ProviderDiscoveryOutcome::Failed { .. }
    ));
}

#[tokio::test]
async fn oauth_client_posts_through_its_proxy() {
    let (proxy, seen, task) = fake_proxy("application/json", "{}").await;
    let client = ReqwestOAuthHttpClient::with_proxy(Some(&proxy)).unwrap();
    assert_eq!(client.proxy(), Some(proxy.as_str()));
    let res = client
        .post_form(
            "http://auth.invalid:9/oauth/token",
            &[("a".into(), "b".into())],
        )
        .await
        .unwrap();
    task.abort();
    assert_eq!(res.status, 200);
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        ["http://auth.invalid:9/oauth/token"]
    );
    assert_eq!(ReqwestOAuthHttpClient::new().unwrap().proxy(), None);
    assert!(ReqwestOAuthHttpClient::with_proxy(Some("socks5://h:1")).is_err());
}
