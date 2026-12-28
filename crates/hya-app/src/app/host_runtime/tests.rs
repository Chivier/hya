use super::AppHostRuntime;
use crate::engine::{AgentCatalog, CategoryRegistry, EventBus, RuntimeRegistry, SessionEngine};
use crate::provider::ProviderRouter;
use crate::provider_test_support::{FakeProvider, FakeStep};
use crate::tool::host_runtime::{
    HookPoint, HostError, HostProcessKind, HostRuntime, HostRuntimeContext, ModelCallRequest,
    ModelRouteEntry, ModelStreamChunk, NativeHook, ports,
};
use crate::tool::{PermissionPlane, PermissionPolicy, ToolRegistry};
use hya_domain::domain::{
    Envelope, Event, EventSeq, FinishReason, MessageId, OwnerRunId, SessionId,
};
use hya_store::store::SessionStore;
use ports::{AgentCatalog as _, ModelCalls as _, OfflineCatalogRead as _, ProviderAccounts as _};
use serde_json::Value;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn host_polls_and_drops_on_its_runtime_unless_in_an_observer() {
    use tokio::runtime::{Handle, Id};

    struct Record<'a> {
        log: &'a Mutex<Vec<(Id, &'static str)>>,
        ready: bool,
    }
    impl Future for Record<'_> {
        type Output = ();
        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
            let id = Handle::current().id();
            self.log.lock().unwrap().push((id, "poll"));
            if self.ready {
                self.log.lock().unwrap().push((id, "complete"));
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        }
    }
    impl Drop for Record<'_> {
        fn drop(&mut self) {
            self.log
                .lock()
                .unwrap()
                .push((Handle::current().id(), "drop"));
        }
    }
    fn probe(host: &AppHostRuntime, expected: Id) {
        let before = Handle::current().id();
        let log = Mutex::new(Vec::new());
        for ready in [true, false] {
            let mut fut = Box::pin(host.on_host(Record { log: &log, ready }));
            let mut cx = Context::from_waker(std::task::Waker::noop());
            assert_eq!(fut.as_mut().poll(&mut cx).is_ready(), ready);
            drop(fut);
            assert_eq!(Handle::current().id(), before);
        }
        assert_eq!(
            log.into_inner().unwrap(),
            [
                (expected, "poll"),
                (expected, "complete"),
                (expected, "drop"),
                (expected, "poll"),
                (expected, "drop"),
            ]
        );
    }
    struct Observer(Weak<AppHostRuntime>, Mutex<Vec<Id>>);
    impl NativeHook for Observer {
        fn id(&self) -> &'static str {
            "runtime-observer"
        }
        fn hook_points(&self) -> &[HookPoint] {
            &[HookPoint::EventObserve]
        }
        fn on_event(&self, _: &Envelope) {
            let host = self.0.upgrade().unwrap();
            let here = Handle::current().id();
            assert_ne!(here, host.tokio_handle.id());
            probe(&host, here);
            self.1.lock().unwrap().push(here);
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let store = SessionStore::connect_memory().await.unwrap();
    let host = Arc::new(AppHostRuntime::new(
        store.clone(),
        OwnerRunId::new(),
        dir.path().join("config.toml"),
        #[cfg(all(unix, feature = "native-v3"))]
        Default::default(),
        crate::fixtures::agent(crate::engine::BARE_AGENT_ID, "fake", dir.path().into()),
        Arc::new(CategoryRegistry::default()),
    ));
    let ports = host.ports();
    assert!(matches!(
        ports.feed.subscribe(),
        Err(HostError::Unavailable(_))
    ));
    let observer = Arc::new(Observer(Arc::downgrade(&host), Mutex::new(Vec::new())));
    let catalog = crate::bundle::BundleCatalog::from_verified_catalogs(&[]).unwrap();
    let engine = Arc::new(
        SessionEngine::new(
            store,
            FakeProvider::scripted(vec![]).router(),
            Arc::new(RuntimeRegistry::from_snapshot(
                ToolRegistry::default().snapshot(),
                Arc::new(AgentCatalog::new(Arc::new(catalog)).unwrap()),
            )),
            PermissionPlane::new(PermissionPolicy::default()).0,
            EventBus::default(),
        )
        .with_hooks(observer.clone()),
    );
    let engine_weak = Arc::downgrade(&engine);
    let count = Arc::strong_count(&engine);
    host.attach_engine(&engine);
    let facade: Arc<dyn HostRuntime> = Arc::new(host.ports());
    assert_eq!(Arc::strong_count(&engine), count);
    assert!(facade.subscribe().is_ok());
    let here = Handle::current().id();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let other = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let _entered = other.enter();
            assert_ne!(Handle::current().id(), here);
            probe(&host, here);
        });
    });
    engine.publish_envelopes(vec![Envelope {
        seq: EventSeq(1),
        ts_millis: 1,
        event: Event::SessionTitled {
            session: SessionId::new(),
            title: "probe".into(),
        },
    }]);
    engine.flush_event_observers().await;
    assert_eq!(observer.1.lock().unwrap().len(), 1);
    drop(engine);
    assert!(engine_weak.upgrade().is_none());
    assert!(matches!(facade.subscribe(), Err(HostError::Unavailable(_))));
}

#[tokio::test]
async fn host_runtime_config_catalog_and_model_handoff() {
    let dir = std::env::temp_dir().join(format!("hya-app-host-runtime-{}", SessionId::new()));
    tokio::fs::create_dir_all(&dir).await.unwrap();
    let config_file = dir.join("config.toml");
    tokio::fs::write(
        &config_file,
        "schema_version = 3\n[references.docs]\npath = \"./docs\"\n",
    )
    .await
    .unwrap();
    let prepared = crate::bundle::prepare::prepare_package(crate::bundle::BundleSource::new(
            "native",
            vec![
                crate::bundle::SourceFile::new(
                    "bundle.yaml",
                    "kind: Bundle\nschema_version: 2\nidentity: { id: test/native, version: 1.0.0, publisher: test }\nruntime: { kind: native, abi_version: 3, library: native/library.so }\n",
                ),
                crate::bundle::SourceFile::new("native/library.so", vec![0x7f, b'E', b'L', b'F']),
            ],
        ))
        .unwrap();
    let mut expected = prepared.bundles()[0].clone();
    for r in &mut expected.extensions {
        r.binary_base64 = None;
    }
    let store = SessionStore::connect_memory().await.unwrap();
    let steps = vec![
        FakeStep::Reasoning("brief".into()),
        FakeStep::Text("hand".into()),
        FakeStep::Text("off".into()),
        FakeStep::Usage(hya_domain::domain::TokenUsage {
            output: 17,
            ..Default::default()
        }),
        FakeStep::Finish(FinishReason::Stop),
    ];
    let router = FakeProvider::scripted_turns(vec![
        steps.clone(),
        steps,
        vec![FakeStep::Text("pending".into()); 128],
    ])
    .router();
    let build = |pure: bool| {
        let agent = crate::fixtures::agent(crate::engine::BARE_AGENT_ID, "fake", dir.clone());
        let host = Arc::new(
            AppHostRuntime::new(
                store.clone(),
                OwnerRunId::new(),
                config_file.clone(),
                #[cfg(all(unix, feature = "native-v3"))]
                Default::default(),
                agent,
                Arc::new(CategoryRegistry::default()),
            )
            .with_runtime_context(HostRuntimeContext {
                profile: "default".into(),
                config_file: config_file.clone(),
                permissions_file: dir.join("permissions.toml"),
                models_file: dir.join("models.toml"),
                additional_config_files: vec![dir.join("tool-priority.toml")],
                config_dir: dir.clone(),
                state_dir: dir.join("state"),
                profile_state_dir: dir.join("state"),
                process_kind: HostProcessKind::Cli,
            }),
        );
        let cat = crate::bundle::BundleCatalog::from_verified_catalogs(&[&prepared]).unwrap();
        let engine = Arc::new(
            SessionEngine::new(
                store.clone(),
                router.clone(),
                Arc::new(RuntimeRegistry::from_snapshot(
                    ToolRegistry::default().snapshot(),
                    Arc::new(AgentCatalog::new(Arc::new(cat)).unwrap()),
                )),
                PermissionPlane::new(PermissionPolicy::default()).0,
                EventBus::default(),
            )
            .with_pure_context(pure),
        );
        host.attach_engine(&engine);
        (host, engine)
    };
    let (host, engine) = build(false);
    assert_eq!(
        host.global_config().await.unwrap()["references"]["docs"]["path"],
        "./docs"
    );
    // Raw TOML can contain a section unknown to the configuration schema.
    // Do not return stale paths when live resolution fails. The same host
    // should recover as soon as the user repairs the file.
    assert!(matches!(
        host.runtime_context().await,
        Err(HostError::Unavailable(_))
    ));
    tokio::fs::write(
        &config_file,
        "schema_version = 3\n[bundles.\"test/native\"]\npath = \"./docs\"\n",
    )
    .await
    .unwrap();
    assert!(host.runtime_context().await.unwrap().is_some());
    assert_eq!(
        host.get_bundle("test/native").await.unwrap(),
        Some(expected.clone())
    );
    assert_eq!(
        host.resolve_scope_catalog(None, Some(&dir))
            .await
            .unwrap()
            .bundles,
        [expected]
    );
    let req = ModelCallRequest {
        model: None,
        system: None,
        messages: Vec::new(),
        tools: Vec::new(),
        temperature: None,
        max_tokens: None,
        reasoning_effort: None,
        json_schema: None,
        purpose: None,
    };
    let ports = host.ports();
    let response = ports
        .complete(req.clone(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(response.text, "handoff");
    assert_eq!(response.reasoning.as_deref(), Some("brief"));
    assert_eq!(response.usage.unwrap().output, 17);
    let mut stream = ports
        .models
        .stream(req.clone(), CancellationToken::new())
        .await
        .unwrap();
    let (mut text, mut reasoning, mut usage, mut finish) =
        (String::new(), String::new(), None, None);
    while let Some(c) = stream.recv().await {
        match c.unwrap() {
            ModelStreamChunk::TextDelta(t) => text.push_str(&t),
            ModelStreamChunk::ReasoningDelta(t) => reasoning.push_str(&t),
            ModelStreamChunk::Usage(u) => usage = Some(u),
            ModelStreamChunk::Finished(f) => finish = Some(f),
            ModelStreamChunk::ToolCall(_) => unreachable!(),
        }
    }
    assert_eq!(
        (text, Some(reasoning), usage, finish),
        (
            response.text,
            response.reasoning,
            response.usage,
            Some(response.finish_reason)
        )
    );
    assert_eq!(
        engine.stream_governor_metrics().map(|t| t.streams.admitted),
        [0, 2, 0]
    );
    let model = ports.models.model_catalog().await.unwrap().default_model;
    assert_eq!(model, response.model);
    assert!(
        ports
            .models
            .compact_window(&model, &[])
            .await
            .unwrap()
            .is_none()
    );
    let entry = ModelRouteEntry {
        model,
        reasoning: None,
    };
    let route = ports
        .models
        .resolve_model_route(std::slice::from_ref(&entry))
        .await
        .unwrap();
    assert_eq!(route.candidates[route.selected_index].model, entry.model);
    // The turn lowers or omits an effort the model lacks. Only an unknown one is refused.
    for (effort, known) in [("ultra", true), ("bogus", false)] {
        let entry = ModelRouteEntry {
            reasoning: Some(effort.into()),
            ..entry.clone()
        };
        let route = ports.models.resolve_model_route(&[entry]).await;
        let resolved = route.ok().map(|r| r.candidates[0].reasoning.clone());
        assert_eq!(resolved, known.then(|| effort.to_owned()));
    }
    assert!(matches!(
        ports
            .models
            .resolve_model_route(&[entry.clone(), entry])
            .await,
        Err(HostError::InvalidInput(_))
    ));

    // Let the producer reach the channel's backpressure limit, then cancel.
    let cancel = CancellationToken::new();
    let mut rx = ports
        .models
        .stream(req.clone(), cancel.clone())
        .await
        .unwrap();
    let deadline = std::time::Duration::from_secs(2);
    tokio::time::timeout(deadline, async {
        while rx.capacity() > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(engine.stream_governor_metrics()[1].streams.active, 1);
    cancel.cancel();
    tokio::time::timeout(deadline, async {
        while engine.stream_governor_metrics()[1].streams.active != 0 {
            tokio::task::yield_now().await;
        }
        loop {
            match rx.recv().await.unwrap() {
                Ok(ModelStreamChunk::TextDelta(_)) => continue,
                Err(HostError::Cancelled) => break,
                unexpected => panic!("unexpected stream terminal item: {unexpected:?}"),
            }
        }
        assert!(rx.recv().await.is_none());
    })
    .await
    .unwrap();
    assert_eq!(
        ports.models.complete(req, cancel).await,
        Err(HostError::Cancelled)
    );
    assert_eq!(engine.stream_governor_metrics()[1].streams.admitted, 3);
    let (pure_host, _pe) = build(true);
    assert_eq!(pure_host.global_config().await.unwrap(), Value::Null);
    assert!(pure_host.runtime_context().await.unwrap().is_none());
    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn model_call_steps_an_unsupported_effort_down() {
    use crate::provider::{
        Capabilities, CompletionRequest, EventStream, Provider, ProviderError, ReasoningEffort as E,
    };
    use hya_domain::domain::ModelRef;

    struct UpToHigh {
        in_stream: bool,
        seen: Mutex<Vec<Option<E>>>,
    }
    #[async_trait::async_trait]
    impl Provider for UpToHigh {
        fn id(&self) -> &str {
            "p"
        }
        fn capabilities(&self, _: &ModelRef) -> Option<Capabilities> {
            Some(Capabilities {
                reasoning_request: true,
                ..Default::default()
            })
        }
        async fn stream(
            &self,
            req: CompletionRequest,
            session: SessionId,
            message: MessageId,
        ) -> Result<EventStream, ProviderError> {
            self.seen.lock().unwrap().push(req.reasoning);
            let Some(effort) = req.reasoning.filter(|e| *e > E::High) else {
                let steps = [
                    FakeStep::Text("ok".into()),
                    FakeStep::Finish(FinishReason::Stop),
                ];
                let events = FakeProvider::materialize(&steps, session, message);
                return Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))));
            };
            let error = ProviderError::HttpStatus {
                status: 400,
                message: format!(
                    "Invalid value: '{}'. Supported values are: 'low', 'medium', and 'high'.",
                    effort.as_str()
                ),
                retry_after: None,
            };
            if self.in_stream {
                return Ok(Box::pin(futures::stream::iter([Err(error)])));
            }
            Err(error)
        }
    }

    for in_stream in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::connect_memory().await.unwrap();
        let agent = crate::fixtures::agent(crate::engine::BARE_AGENT_ID, "m", dir.path().into());
        let host = AppHostRuntime::new(
            store.clone(),
            OwnerRunId::new(),
            dir.path().join("config.toml"),
            #[cfg(all(unix, feature = "native-v3"))]
            Default::default(),
            agent,
            Arc::new(CategoryRegistry::default()),
        );
        let provider = Arc::new(UpToHigh {
            in_stream,
            seen: Mutex::default(),
        });
        let cat = crate::bundle::BundleCatalog::from_verified_catalogs(&[]).unwrap();
        let engine = Arc::new(SessionEngine::new(
            store,
            Arc::new(ProviderRouter::new().with(provider.clone())),
            Arc::new(RuntimeRegistry::from_snapshot(
                ToolRegistry::default().snapshot(),
                Arc::new(AgentCatalog::new(Arc::new(cat)).unwrap()),
            )),
            PermissionPlane::new(PermissionPolicy::default()).0,
            EventBus::default(),
        ));
        host.attach_engine(&engine);
        let call = |effort: &str| ModelCallRequest {
            model: None,
            system: None,
            messages: Vec::new(),
            tools: Vec::new(),
            temperature: None,
            max_tokens: None,
            reasoning_effort: Some(effort.into()),
            json_schema: None,
            purpose: None,
        };
        let reply = host.complete(call("max"), CancellationToken::new()).await;
        assert_eq!(reply.unwrap().text, "ok");
        let reply = host.complete(call("none"), CancellationToken::new()).await;
        assert_eq!(reply.unwrap().text, "ok");
        assert_eq!(
            *provider.seen.lock().unwrap(),
            [Some(E::Max), Some(E::XHigh), Some(E::High), Some(E::Off)]
        );
    }
}

#[tokio::test]
async fn model_call_rejects_json_schema_and_unknown_reasoning_effort() {
    let dir = std::env::temp_dir().join(format!("hya-model-call-{}", SessionId::new()));
    tokio::fs::create_dir_all(&dir).await.unwrap();
    let store = SessionStore::connect_memory().await.unwrap();
    let fake = Arc::new(FakeProvider::scripted(vec![FakeStep::Text("ok".into())]));
    let router = Arc::new(ProviderRouter::new().with(fake.clone()));
    let agent = crate::fixtures::agent(crate::engine::BARE_AGENT_ID, "fake", dir.clone());
    let host = Arc::new(AppHostRuntime::new(
        store.clone(),
        OwnerRunId::new(),
        dir.join("config.toml"),
        #[cfg(all(unix, feature = "native-v3"))]
        Default::default(),
        agent,
        Arc::new(CategoryRegistry::default()),
    ));
    let cat = crate::bundle::BundleCatalog::from_verified_catalogs(&[]).unwrap();
    let engine = Arc::new(SessionEngine::new(
        store.clone(),
        router.clone(),
        Arc::new(RuntimeRegistry::from_snapshot(
            ToolRegistry::default().snapshot(),
            Arc::new(AgentCatalog::new(Arc::new(cat)).unwrap()),
        )),
        PermissionPlane::new(PermissionPolicy::default()).0,
        EventBus::default(),
    ));
    host.attach_engine(&engine);
    let req = ModelCallRequest {
        model: None,
        system: None,
        messages: Vec::new(),
        tools: Vec::new(),
        temperature: None,
        max_tokens: None,
        reasoning_effort: None,
        json_schema: None,
        purpose: Some(hya_domain::domain::UsagePurpose::Title),
    };
    let schema = ModelCallRequest {
        json_schema: Some(serde_json::json!({"type": "object"})),
        ..req.clone()
    };
    let bogus = ModelCallRequest {
        reasoning_effort: Some("bogus".into()),
        ..req.clone()
    };
    for bad in [schema, bogus] {
        let res = host.complete(bad, CancellationToken::new()).await;
        assert!(
            matches!(res, Err(HostError::InvalidInput(_))),
            "{:?}",
            res.map(|r| r.text)
        );
    }
    assert!(fake.requests().is_empty());
    let res = host.complete(req, CancellationToken::new()).await.unwrap();
    assert_eq!(res.text, "ok");
    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn probe_account_uses_real_provider_protocol_auth_headers_not_generic_bearer() {
    use crate::app::auth::{
        AuthCredential, JsonFileCredentialStore, SaveAccountMode, SaveAccountOptions,
    };
    use crate::provider::{
        CatalogFailure, CompletionRequest, Decoder, Protocol, ProviderError, ProviderKindEntry,
        ReasoningEffort, RequestHeader, RequestPurpose, RouteCredential,
    };
    use http_body_util::Full;
    use hyper::{Response, server::conn::http1, service::service_fn};
    use hyper_util::rt::TokioIo;
    use std::collections::BTreeMap;
    use std::convert::Infallible;
    use tokio::net::TcpListener;

    struct AnthropicLikeProtocol;
    impl Protocol for AnthropicLikeProtocol {
        fn kind(&self) -> &'static str {
            "anthropic-probe-test"
        }
        fn description(&self) -> &'static str {
            "Anthropic-style x-api-key protocol"
        }
        fn models_url(&self, base: &str) -> Result<String, CatalogFailure> {
            Ok(format!("{}/models", base.trim_end_matches('/')))
        }
        fn auth_headers(
            &self,
            cred: Option<&RouteCredential>,
            _purpose: RequestPurpose,
            _model: Option<&str>,
        ) -> Vec<RequestHeader> {
            let mut h = vec![RequestHeader::new("anthropic-version", "2023-06-01", false)];
            if let Some(c) = cred {
                h.push(RequestHeader::new("x-api-key", c.token(), true));
            }
            h
        }
        fn encode(&self, _: &CompletionRequest) -> Result<Value, ProviderError> {
            Err(ProviderError::Http("unused".into()))
        }
        fn decoder(
            &self,
            _: SessionId,
            _: MessageId,
            _: Option<ReasoningEffort>,
        ) -> Box<dyn Decoder> {
            unreachable!()
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::<(
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    )>::new()));
    let seen_srv = seen.clone();
    let srv = tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                break;
            };
            let seen = seen_srv.clone();
            tokio::spawn(async move {
                let _ = http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(socket),
                        service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                            let seen = seen.clone();
                            async move {
                                let hdr = |name: &str| {
                                    req.headers()
                                        .get(name)
                                        .and_then(|v| v.to_str().ok())
                                        .map(str::to_owned)
                                };
                                seen.lock().unwrap().push((
                                    req.uri().path().to_owned(),
                                    hdr("authorization"),
                                    hdr("x-api-key"),
                                    hdr("anthropic-version"),
                                ));
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(200)
                                        .body(Full::new(hyper::body::Bytes::from_static(
                                            br#"{"data":[]}"#,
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

    let dir = tempfile::tempdir().unwrap();
    let auth_path = dir.path().join("auth.json");
    let models_path = dir.path().join("models.toml");
    let base_url = format!("http://127.0.0.1:{}/v1", addr.port());
    std::fs::write(
            &models_path,
            format!(
                "schema_version = 1\n[providers.anthropic-custom]\nkind = \"anthropic-probe-test\"\nbase_url = \"{base_url}\"\n"
            ),
        )
        .unwrap();
    JsonFileCredentialStore::new(auth_path.clone())
        .save_account(
            "anthropic-custom",
            &AuthCredential::Api {
                token: "sk-ant-key-123".into(),
            },
            SaveAccountOptions {
                mode: SaveAccountMode::InsertNew,
                label: Some("main".into()),
                base_url: None,
                headers: BTreeMap::new(),
            },
        )
        .unwrap();

    let mut kinds = crate::app::provider_registry::ProviderKinds::core();
    kinds
        .register(
            "test",
            ProviderKindEntry {
                protocol: Arc::new(AnthropicLikeProtocol),
                auth_flow: None,
            },
        )
        .unwrap();

    let store = SessionStore::connect_memory().await.unwrap();
    let agent = crate::fixtures::agent("build", "fake", dir.path().to_path_buf());
    let host = AppHostRuntime::new(
        store,
        OwnerRunId::new(),
        dir.path().join("config.toml"),
        #[cfg(all(unix, feature = "native-v3"))]
        Default::default(),
        agent,
        Arc::new(CategoryRegistry::default()),
    )
    .with_account_files(auth_path, models_path);
    let live = Arc::new(arc_swap::ArcSwap::from_pointee(
        crate::app::provider_registry::ProviderKinds::core(),
    ));
    host.attach_provider_kinds(Arc::clone(&live));
    // A kind installed after the host was assembled must become available
    // without rebuilding the host or retrying a request on a different generation.
    let missing = host
        .probe_provider_account("anthropic-custom", "main")
        .await;
    assert!(matches!(missing, Err(HostError::Unavailable(_))));
    assert!(seen.lock().unwrap().is_empty());
    live.store(Arc::new(kinds));

    let res = host
        .probe_provider_account("anthropic-custom", "main")
        .await
        .unwrap();
    srv.abort();
    assert!(res.ok, "probe failed: {:?}", res.error);
    assert_eq!(res.http_status, Some(200));
    assert_eq!(
        *seen.lock().unwrap(),
        vec![(
            "/v1/models".into(),
            None, // MUST NOT send Authorization: Bearer
            Some("sk-ant-key-123".into()),
            Some("2023-06-01".into()),
        )]
    );
}

// Root cause behind "prepared bundle … is unavailable in this scope" on a
// server whose bundles changed under it: a session's catalog follows the
// bundle selection pinned for its tree, while `get_bundle` reads the current
// root binding. The native loader reconciles the two by answering `get_bundle`
// from the catalog snapshot served on the same call context.
#[tokio::test]
async fn session_catalog_keeps_pinned_bundle_digest_after_publication() {
    let dir = std::env::temp_dir().join(format!("hya-app-host-pinned-{}", SessionId::new()));
    tokio::fs::create_dir_all(&dir).await.unwrap();
    let prepare = |version: &str| {
        crate::bundle::prepare::prepare_package(crate::bundle::BundleSource::new(
            "native",
            vec![
                crate::bundle::SourceFile::new(
                    "bundle.yaml",
                    format!("kind: Bundle\nschema_version: 2\nidentity: {{ id: test/native, version: {version}, publisher: test }}\nruntime: {{ kind: native, abi_version: 3, library: native/library.so }}\n"),
                ),
                crate::bundle::SourceFile::new("native/library.so", vec![0x7f, b'E', b'L', b'F']),
            ],
        ))
        .unwrap()
    };
    let catalog = |p: &crate::bundle::PreparedCatalog| {
        let cat = crate::bundle::BundleCatalog::from_verified_catalogs(&[p]).unwrap();
        Arc::new(AgentCatalog::new(Arc::new(cat)).unwrap())
    };
    let (old, new) = (prepare("1.0.0"), prepare("1.0.1"));
    assert_ne!(old.bundles()[0].digest(), new.bundles()[0].digest());
    let store = SessionStore::connect_memory().await.unwrap();
    let agent = crate::fixtures::agent(crate::engine::BARE_AGENT_ID, "fake/model", dir.clone());
    let host = Arc::new(AppHostRuntime::new(
        store.clone(),
        OwnerRunId::new(),
        dir.join("config.toml"),
        #[cfg(all(unix, feature = "native-v3"))]
        Default::default(),
        agent,
        Arc::new(CategoryRegistry::default()),
    ));
    let engine = Arc::new(SessionEngine::new(
        store,
        FakeProvider::scripted_turns(Vec::new()).router(),
        Arc::new(RuntimeRegistry::from_snapshot(
            ToolRegistry::default().snapshot(),
            catalog(&old),
        )),
        PermissionPlane::new(PermissionPolicy::default()).0,
        EventBus::default(),
    ));
    host.attach_engine(&engine);
    let session = engine
        .create(crate::fixtures::project(
            None,
            crate::engine::BARE_AGENT_ID,
            "fake/model",
            dir.to_string_lossy().into_owned(),
        ))
        .await
        .unwrap();
    // Admitted work pins the tree's bundle selection, as a running turn does.
    let work = engine.admit_session_scope_work(session).await.unwrap();
    engine
        .runtime_registry()
        .publish_catalog(catalog(&new))
        .unwrap();
    let digest = |b: &crate::bundle::Bundle| b.digest().to_owned();
    let pinned = host
        .resolve_scope_catalog(Some(session), None)
        .await
        .unwrap();
    assert_eq!(
        pinned.bundles.iter().map(digest).collect::<Vec<_>>(),
        [old.bundles()[0].digest()]
    );
    assert_eq!(
        host.get_bundle("test/native")
            .await
            .unwrap()
            .as_ref()
            .map(digest)
            .as_deref(),
        Some(new.bundles()[0].digest())
    );
    drop(work);
    let _ = tokio::fs::remove_dir_all(&dir).await;
}
