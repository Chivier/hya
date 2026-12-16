#![allow(clippy::unwrap_used)]

use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use futures::{
    future::{BoxFuture, try_join_all},
    poll,
};
use http_body_util::{BodyExt as _, Full, StreamBody};
use hyper::body::Frame;
use hyper::{
    Response,
    server::conn::{http1, http2},
    service::service_fn,
};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::pki_types::PrivatePkcs8KeyDer;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;

use super::*;

fn tls_fixture(protocol: &[u8]) -> (TlsAcceptor, reqwest::Certificate) {
    static CERT: std::sync::OnceLock<(rustls::pki_types::CertificateDer<'static>, Vec<u8>)> =
        std::sync::OnceLock::new();
    let (cert_der, key_der) = CERT.get_or_init(|| {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        (cert.cert.der().clone(), cert.key_pair.serialize_der())
    });
    let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![cert_der.clone()],
        PrivatePkcs8KeyDer::from(key_der.clone()).into(),
    )
    .unwrap();
    tls.alpn_protocols = vec![protocol.to_vec()];
    (
        TlsAcceptor::from(Arc::new(tls)),
        reqwest::Certificate::from_der(cert_der).unwrap(),
    )
}

fn trust_fixture(route: &HttpProvider, root: reqwest::Certificate, addr: std::net::SocketAddr) {
    for shard in &route.clients {
        assert!(
            shard
                .client
                .set(Ok(ClientShard::builder()
                    .no_proxy()
                    .add_root_certificate(root.clone())
                    .resolve("localhost", addr)
                    .build()
                    .unwrap()))
                .is_ok()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn thousand_sse_streams_fit_the_peer_http2_slots() {
    const STREAMS: usize = 100;
    let (tls, root) = tls_fixture(b"h2");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("https://localhost:{}/v1", addr.port());
    let served = Arc::new(AtomicUsize::new(0));
    let serving_connections = Arc::new(AtomicUsize::new(0));
    let established = Arc::new(AtomicUsize::new(0));
    let server = tokio::spawn({
        let served = served.clone();
        let established = established.clone();
        let serving_connections = serving_connections.clone();
        async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    result = listener.accept() => {
                        let (socket, _) = result.unwrap();
                        let (tls, served, serving_connections) =
                            (tls.clone(), served.clone(), serving_connections.clone());
                        let established = established.clone();
                        connections.spawn(async move {
                            let Ok(socket) = tls.accept(socket).await else { return };
                            established.fetch_add(1, Relaxed);
                            let requests = Arc::new(AtomicUsize::new(0));
                            let service = service_fn(move |request: hyper::Request<hyper::body::Incoming>| {
                                let (requests, serving_connections, served) =
                                    (requests.clone(), serving_connections.clone(), served.clone());
                                async move {
                                    request.into_body().collect().await.unwrap();
                                    if requests.fetch_add(1, Relaxed) == 0 {
                                        serving_connections.fetch_add(1, Relaxed);
                                    }
                                    served.fetch_add(1, Relaxed);
                                    let body = StreamBody::new(futures::stream::pending::<
                                        Result<Frame<hyper::body::Bytes>, Infallible>,
                                    >());
                                    Ok::<_, Infallible>(Response::new(body))
                                }
                            });
                            let _ = http2::Builder::new(TokioExecutor::new())
                                .max_concurrent_streams(10)
                                .serve_connection(TokioIo::new(socket), service).await;
                            established.fetch_sub(1, Relaxed);
                        });
                    }
                    _ = connections.join_next(), if !connections.is_empty() => {}
                }
            }
        }
    });

    let route = HttpProvider::new_openai_chat("test", &base, None, ["model".to_owned()])
        .unwrap()
        .with_response_header_timeout(Duration::from_secs(10));
    trust_fixture(&route, root, addr);

    let result = timeout(
        Duration::from_secs(12),
        try_join_all((0..STREAMS).map(|_| {
            route.open_encoded(
                PreparedRequest {
                    model: ModelRef::new("model"),
                    reasoning: None,
                    headers: BTreeMap::new(),
                    body: Bytes::from_static(br#"{"model":"model","stream":true}"#),
                },
                None,
                false,
                SessionId::new(),
                MessageId::new(),
            )
        })),
    )
    .await;
    let opened = served.load(Relaxed);
    let sockets = serving_connections.load(Relaxed);
    eprintln!(
        "streams={opened} HTTP/2 sockets={sockets} unadmitted={}",
        STREAMS - opened
    );
    // The peer keeps every response open. Every request must reach headers
    // without any earlier request freeing a stream slot.
    let streams = result.unwrap().unwrap();
    assert_eq!(opened, STREAMS);
    assert!((10..=16).contains(&sockets));
    // All bodies remain open, so an extra cold connection would stay visible.
    timeout(Duration::from_secs(1), async {
        while established.load(Relaxed) != sockets {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        route
            .clients
            .iter()
            .map(|s| s.slots.available_permits())
            .sum::<usize>(),
        ROUTE_REQUESTS - STREAMS
    );
    drop(streams);
    timeout(Duration::from_secs(2), async {
        while route
            .clients
            .iter()
            .any(|s| s.slots.available_permits() != STREAMS_PER_SHARD)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    server.abort();
    let _ = server.await;
}

#[tokio::test(start_paused = true)]
async fn saturated_route_waits_for_a_slot_or_returns_a_transient_timeout() {
    let route = HttpProvider::new_openai_chat("test", "https://localhost", None, ["model".into()])
        .unwrap()
        .with_response_header_timeout(Duration::from_secs(10));
    let core = &route;
    // Reserve the route capacity without competing for the process budget
    // with the thousand-stream test running in another Tokio runtime.
    let mut active = core
        .route_slots
        .acquire_many(ROUTE_REQUESTS as u32)
        .await
        .unwrap();

    let mut waiting = std::pin::pin!(core.request_slot());
    assert!(poll!(waiting.as_mut()).is_pending());
    tokio::time::advance(Duration::from_secs(9)).await;
    assert!(poll!(waiting.as_mut()).is_pending());
    drop(active.split(1).unwrap());
    let admitted = waiting.await.unwrap().1;

    let mut waiting = std::pin::pin!(core.request_slot());
    assert!(poll!(waiting.as_mut()).is_pending());
    tokio::time::advance(Duration::from_secs(10)).await;
    match waiting.await {
        Err(error) => {
            assert!(error.is_retryable_before_stream());
            assert!(error.to_string().contains("slot wait exceeded"));
        }
        Ok(_) => panic!("a full route admitted an extra request"),
    }
    drop((active, admitted));
    assert_eq!(core.route_slots.available_permits(), ROUTE_REQUESTS);
}

#[tokio::test]
async fn concurrent_http1_requests_dial_in_parallel() {
    let (tls, root) = tls_fixture(b"http/1.1");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("https://localhost:{}/v1", addr.port());
    let route = HttpProvider::new_openai_chat("test", &url, None, ["model".into()]).unwrap();
    trust_fixture(&route, root, addr);

    let server = tokio::spawn(async move {
        // Wait for both TCP dials before accepting either TLS handshake.
        // A single dial lane can never advance through this barrier.
        let (first, _) = listener.accept().await.unwrap();
        let (second, _) = listener.accept().await.unwrap();
        let mut connections = JoinSet::new();
        for socket in [first, second] {
            let tls = tls.clone();
            connections.spawn(async move {
                let socket = tls.accept(socket).await.unwrap();
                http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(socket),
                        service_fn(|req: hyper::Request<hyper::body::Incoming>| async {
                            req.into_body().collect().await.unwrap();
                            Ok::<_, Infallible>(Response::new(Full::new(
                                hyper::body::Bytes::from_static(b"ok"),
                            )))
                        }),
                    )
                    .await
                    .unwrap();
            });
        }
        while let Some(result) = connections.join_next().await {
            result.unwrap();
        }
    });

    let body = Bytes::from_static(b"{}");
    let headers = BTreeMap::new();
    timeout(
        Duration::from_secs(5),
        try_join_all((0..2).map(|_| async {
            let resolved = route.resolve_account(None).await?;
            let (response, _slot) = route
                .send_request(
                    &url,
                    HttpBody::Bytes(&body),
                    &headers,
                    None,
                    1,
                    false,
                    &resolved,
                )
                .await?;
            assert_eq!(response.version(), reqwest::Version::HTTP_11);
            assert_eq!(response.text().await.unwrap(), "ok");
            Ok::<_, ProviderError>(())
        })),
    )
    .await
    .unwrap()
    .unwrap();
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn account_resolution_switches_base_url_bearer_and_extra_headers() {
    async fn spawn_capture_server() -> (
        String,
        Arc<Mutex<Vec<(Option<String>, Option<String>)>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_task = seen.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let seen = seen_task.clone();
                tokio::spawn(async move {
                    let _ = http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(socket),
                            service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                                let seen = seen.clone();
                                async move {
                                    let auth = req
                                        .headers()
                                        .get("authorization")
                                        .and_then(|v| v.to_str().ok())
                                        .map(str::to_owned);
                                    let tenant = req
                                        .headers()
                                        .get("x-tenant")
                                        .and_then(|v| v.to_str().ok())
                                        .map(str::to_owned);
                                    seen.lock().unwrap().push((auth, tenant));
                                    req.into_body().collect().await.unwrap();
                                    Ok::<_, Infallible>(Response::new(Full::new(
                                        hyper::body::Bytes::from_static(b"data: [DONE]\n\n"),
                                    )))
                                }
                            }),
                        )
                        .await;
                });
            }
        });
        (format!("http://127.0.0.1:{}/v1", addr.port()), seen, handle)
    }

    let (url_a, seen_a, srv_a) = spawn_capture_server().await;
    let (url_b, seen_b, srv_b) = spawn_capture_server().await;
    let url_a_clone = url_a.clone();
    let url_b_clone = url_b.clone();

    let route = HttpProvider::new_openai_chat("test", &url_a, None, ["model".to_owned()])
        .unwrap()
        .with_account_resolver(Arc::new(move |selector| {
            let url_a = url_a_clone.clone();
            let url_b = url_b_clone.clone();
            Box::pin(async move {
                match selector.as_deref() {
                    Some("acct-a") => Ok(ResolvedAccount {
                        account_key: "acct-a".into(),
                        credential: Some(RouteCredential {
                            token: SecretString::from("token-a".to_owned()),
                            account_id: None,
                            oauth_type: None,
                        }),
                        session_headers: true,
                        base_url_override: Some(url_a),
                        extra_headers: [("X-Tenant".into(), "tenant-a".into())].into(),
                    }),
                    Some("acct-b") => Ok(ResolvedAccount {
                        account_key: "acct-b".into(),
                        credential: Some(RouteCredential {
                            token: SecretString::from("token-b".to_owned()),
                            account_id: None,
                            oauth_type: None,
                        }),
                        session_headers: true,
                        base_url_override: Some(url_b),
                        extra_headers: [("X-Tenant".into(), "tenant-b".into())].into(),
                    }),
                    other => Err(ProviderError::Http(format!("unknown account {other:?}"))),
                }
            })
        }));

    let prep = PreparedRequest {
        model: ModelRef::new("model"),
        reasoning: None,
        headers: [("x-tenant".into(), "default".into())].into(),
        body: Bytes::from_static(br#"{"model":"model","stream":true}"#),
    };
    let _s1 = route
        .open_encoded(
            prep.clone(),
            Some("acct-a"),
            false,
            SessionId::new(),
            MessageId::new(),
        )
        .await
        .unwrap();
    let _s2 = route
        .open_encoded(
            prep,
            Some("acct-b"),
            false,
            SessionId::new(),
            MessageId::new(),
        )
        .await
        .unwrap();

    assert_eq!(
        *seen_a.lock().unwrap(),
        vec![(Some("Bearer token-a".into()), Some("tenant-a".into()))]
    );
    assert_eq!(
        *seen_b.lock().unwrap(),
        vec![(Some("Bearer token-b".into()), Some("tenant-b".into()))]
    );
    srv_a.abort();
    srv_b.abort();
}

#[tokio::test]
async fn skip_transient_retry_returns_429_immediately_and_still_refreshes_401() {
    // 1. 429 with Retry-After: 60 hits upstream once when skip_transient_retry = true.
    let listener_429 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_429 = listener_429.local_addr().unwrap();
    let hits_429 = Arc::new(AtomicUsize::new(0));
    let hits_429_task = hits_429.clone();
    let srv_429 = tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener_429.accept().await else {
                break;
            };
            let hits = hits_429_task.clone();
            tokio::spawn(async move {
                let _ = http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(socket),
                        service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                            let hits = hits.clone();
                            async move {
                                hits.fetch_add(1, Relaxed);
                                req.into_body().collect().await.unwrap();
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(429)
                                        .header("retry-after", "60")
                                        .body(Full::new(hyper::body::Bytes::from_static(
                                            b"rate limited",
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
    let url_429 = format!("http://127.0.0.1:{}/v1", addr_429.port());
    let route_429 =
        HttpProvider::new_openai_chat("test", &url_429, None, ["model".to_owned()]).unwrap();
    let body = Bytes::from_static(b"{}");
    let resolved_429 = route_429.resolve_account(Some("acct-1")).await.unwrap();
    let err = route_429
        .send_request(
            &url_429,
            HttpBody::Bytes(&body),
            &BTreeMap::new(),
            None,
            1,
            true,
            &resolved_429,
        )
        .await
        .err()
        .unwrap();
    assert_eq!(hits_429.load(Relaxed), 1);
    match err {
        ProviderError::HttpStatus {
            status,
            retry_after,
            ..
        } => {
            assert_eq!(status, 429);
            assert_eq!(retry_after, Some(Duration::from_secs(60)));
        }
        other => panic!("expected HttpStatus 429, got {other:?}"),
    }
    srv_429.abort();

    // 2. 401 with skip_transient_retry = true still runs one OAuth refresh for that account.
    let listener_401 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_401 = listener_401.local_addr().unwrap();
    let srv_401 = tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener_401.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let _ = http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(socket),
                        service_fn(
                            move |req: hyper::Request<hyper::body::Incoming>| async move {
                                let auth = req
                                    .headers()
                                    .get("authorization")
                                    .and_then(|v| v.to_str().ok())
                                    .map(str::to_owned);
                                req.into_body().collect().await.unwrap();
                                if auth.as_deref() == Some("Bearer fresh-token") {
                                    Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(200)
                                            .body(Full::new(hyper::body::Bytes::from_static(b"ok")))
                                            .unwrap(),
                                    )
                                } else {
                                    Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(401)
                                            .body(Full::new(hyper::body::Bytes::from_static(
                                                b"expired",
                                            )))
                                            .unwrap(),
                                    )
                                }
                            },
                        ),
                    )
                    .await;
            });
        }
    });
    let url_401 = format!("http://127.0.0.1:{}/v1", addr_401.port());
    let current_token = Arc::new(Mutex::new("stale-token".to_owned()));
    let current_token_resolve = current_token.clone();
    let current_token_refresh = current_token.clone();
    let refreshed_selectors = Arc::new(Mutex::new(Vec::new()));
    let refreshed_clone = refreshed_selectors.clone();
    let route_401 = HttpProvider::new_openai_chat("test", &url_401, None, ["model".to_owned()])
        .unwrap()
        .with_account_resolver(Arc::new(move |selector| {
            let token = current_token_resolve.lock().unwrap().clone();
            Box::pin(async move {
                Ok(ResolvedAccount {
                    account_key: selector.unwrap_or_else(|| "default".into()),
                    credential: Some(RouteCredential {
                        token: SecretString::from(token),
                        account_id: None,
                        oauth_type: None,
                    }),
                    session_headers: true,
                    base_url_override: None,
                    extra_headers: BTreeMap::new(),
                })
            })
        }))
        .with_account_refresher(Arc::new(move |selector, _stale| {
            let refreshed_clone = refreshed_clone.clone();
            let current_token_refresh = current_token_refresh.clone();
            Box::pin(async move {
                refreshed_clone.lock().unwrap().push(selector);
                *current_token_refresh.lock().unwrap() = "fresh-token".to_owned();
                Ok(())
            })
        }));
    let resolved_401 = route_401.resolve_account(Some("acct-oauth")).await.unwrap();
    let (resp, _slot) = route_401
        .send_request(
            &url_401,
            HttpBody::Bytes(&body),
            &BTreeMap::new(),
            None,
            1,
            true,
            &resolved_401,
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        *refreshed_selectors.lock().unwrap(),
        vec![Some("acct-oauth".to_owned())]
    );
    srv_401.abort();
}

#[tokio::test]
async fn host_encoder_cache_isolates_entries_per_account_and_base_url() {
    async fn spawn_ok_server() -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_task = hits.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let hits = hits_task.clone();
                tokio::spawn(async move {
                    let _ = http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(socket),
                            service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                                let hits = hits.clone();
                                async move {
                                    assert_eq!(req.headers()["x-tenant"], "account");
                                    hits.fetch_add(1, Relaxed);
                                    req.into_body().collect().await.unwrap();
                                    Ok::<_, Infallible>(Response::new(Full::new(
                                        hyper::body::Bytes::from_static(b""),
                                    )))
                                }
                            }),
                        )
                        .await;
                });
            }
        });
        (format!("http://127.0.0.1:{}/v1", addr.port()), hits, handle)
    }

    struct CountingProtocol {
        created: Arc<AtomicUsize>,
    }

    struct DummyEncoder;
    impl host_codec::HostEncoder for DummyEncoder {
        fn encode<'a>(
            &'a mut self,
            input: host_codec::EncodeInput<'a>,
        ) -> BoxFuture<'a, Result<host_codec::Encoded, ProviderError>> {
            let url = format!("{}/responses", input.base_url);
            Box::pin(async move {
                Ok(host_codec::Encoded {
                    url,
                    headers: Vec::new(),
                    slices: vec![Bytes::from_static(b"{}")],
                    bindings: Vec::new(),
                })
            })
        }
    }

    struct DummyDecoder;
    impl host_codec::HostDecoder for DummyDecoder {
        fn read<'a>(
            &'a mut self,
            _read: host_codec::SseRead,
            _eof: bool,
            _events: &'a mut Vec<Event>,
        ) -> BoxFuture<'a, Result<(), ProviderError>> {
            Box::pin(async { Ok(()) })
        }
    }

    impl host_codec::HostProtocol for CountingProtocol {
        fn reasoning_variant_labels(&self) -> &[String] {
            &[]
        }

        fn encoder(&self) -> Box<dyn host_codec::HostEncoder> {
            self.created.fetch_add(1, Relaxed);
            Box::new(DummyEncoder)
        }

        fn decoder<'a>(
            &'a self,
            _session: SessionId,
            _message: MessageId,
            _reasoning: Option<ReasoningEffort>,
        ) -> BoxFuture<'a, Result<Box<dyn host_codec::HostDecoder>, ProviderError>> {
            Box::pin(async { Ok(Box::new(DummyDecoder) as Box<dyn host_codec::HostDecoder>) })
        }

        fn compact_request<'a>(
            &'a self,
            _input: host_codec::EncodeInput<'a>,
        ) -> BoxFuture<'a, Result<Option<host_codec::Encoded>, ProviderError>> {
            Box::pin(async { Ok(None) })
        }

        fn compact_reply<'a>(
            &'a self,
            _payload: Vec<u8>,
        ) -> BoxFuture<'a, Result<Vec<serde_json::Value>, ProviderError>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn catalog_request<'a>(
            &'a self,
            base_url: &'a str,
            _endpoint: Option<&'a str>,
            _cursor: Option<&'a str>,
            _authority: host_codec::Authority<'a>,
        ) -> BoxFuture<'a, Result<host_codec::Encoded, ProviderError>> {
            let url = format!("{base_url}/models");
            Box::pin(async move {
                Ok(host_codec::Encoded {
                    url,
                    headers: Vec::new(),
                    slices: Vec::new(),
                    bindings: Vec::new(),
                })
            })
        }

        fn catalog_parse<'a>(
            &'a self,
            _payload: Vec<u8>,
        ) -> BoxFuture<'a, Result<host_codec::CatalogPage, ProviderError>> {
            Box::pin(async { Ok((Vec::new(), None)) })
        }
    }

    let (url_a, hits_a, srv_a) = spawn_ok_server().await;
    let (url_b, hits_b, srv_b) = spawn_ok_server().await;
    let url_a_c = url_a.clone();
    let url_b_c = url_b.clone();
    let created = Arc::new(AtomicUsize::new(0));
    let codec = Arc::new(CountingProtocol {
        created: created.clone(),
    });

    let route = HttpProvider::new_openai_chat("test", &url_a, None, ["m".into()])
        .unwrap()
        .with_account_resolver(Arc::new(move |selector| {
            let url_a = url_a_c.clone();
            let url_b = url_b_c.clone();
            Box::pin(async move {
                match selector.as_deref() {
                    Some("acct-a") => Ok(ResolvedAccount {
                        account_key: "acct-a".into(),
                        credential: None,
                        session_headers: true,
                        base_url_override: Some(url_a),
                        extra_headers: [("X-Tenant".into(), "account".into())].into(),
                    }),
                    Some("acct-b") => Ok(ResolvedAccount {
                        account_key: "acct-b".into(),
                        credential: None,
                        session_headers: true,
                        base_url_override: Some(url_b),
                        extra_headers: [("X-Tenant".into(), "account".into())].into(),
                    }),
                    other => Err(ProviderError::Http(format!("unknown {other:?}"))),
                }
            })
        }));

    let mut cache = RequestBodyCache::default();
    let model = ModelRef::new("m");
    let base_req = CompletionRequest {
        model: model.clone(),
        system: None,
        messages: Vec::new(),
        tools: Vec::new(),
        temperature: None,
        max_output_tokens: None,
        reasoning: None,
        headers: [("x-tenant".into(), "default".into())].into(),
        account_selector: Some("acct-a".into()),
        skip_transient_retry: false,
    };

    let _ = route
        .open_host_encoded(
            codec.as_ref(),
            &base_req,
            &model,
            None,
            Some(&mut cache),
            Some("acct-a"),
            false,
            SessionId::new(),
            MessageId::new(),
        )
        .await
        .unwrap();
    assert_eq!(created.load(Relaxed), 1);
    assert_eq!(hits_a.load(Relaxed), 1);
    assert_eq!(hits_b.load(Relaxed), 0);

    // Same account + base_url reuses cached encoder.
    let _ = route
        .open_host_encoded(
            codec.as_ref(),
            &base_req,
            &model,
            None,
            Some(&mut cache),
            Some("acct-a"),
            false,
            SessionId::new(),
            MessageId::new(),
        )
        .await
        .unwrap();
    assert_eq!(created.load(Relaxed), 1);
    assert_eq!(hits_a.load(Relaxed), 2);

    // Different account + base_url creates a separate cached encoder and hits server B.
    let mut req_b = base_req;
    req_b.account_selector = Some("acct-b".into());
    let _ = route
        .open_host_encoded(
            codec.as_ref(),
            &req_b,
            &model,
            None,
            Some(&mut cache),
            Some("acct-b"),
            false,
            SessionId::new(),
            MessageId::new(),
        )
        .await
        .unwrap();
    assert_eq!(created.load(Relaxed), 2);
    assert_eq!(hits_b.load(Relaxed), 1);

    srv_a.abort();
    srv_b.abort();
}
