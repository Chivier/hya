//! Providers & auth control routes, model catalog metadata (limits & reasoning
//! variants), `AgentModels` preferences/config/scope, reasoning-effort wire
//! reporting, per-message attribution, team-member turn/mutation guards, and
//! mail steering authorization over HTTP & gRPC.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::{Body, Bytes};
use axum::http::{Method, StatusCode};

use crate::provider_test_support::{FakeProvider, FakeStep};
use hya_api::v2 as pb;
use hya_backend::app::PersistentAgentModelControl;
use hya_backend::app::agent_model_config::AgentModelConfigFiles;
use hya_backend::engine::{AgentModelConfiguration, AgentSpec, EventBus, SessionEngine};
use hya_backend::provider::{
    Capabilities, CompletionRequest, EventStream, ModelCatalogSource, Provider, ProviderAuthState,
    ProviderCatalogResult, ProviderCatalogSnapshot, ProviderCatalogSource, ProviderCatalogState,
    ProviderError, ProviderModel, ProviderRouter, ReasoningEffort,
};
use hya_backend::server::{AppState, router};
use hya_backend::store::{OwnerRunId, SessionStore};
use hya_backend::tool::{PermissionPlane, PermissionPolicy};
use hya_native_v3_wire::domain::{
    AgentName, Event, FinishReason, MessageId, ModelRef, PartId, Role, SessionId, TokenUsage,
};
use serde_json::{Value, json};

use crate::server::harness::{
    assert_bad, assert_err, collect_sse, default_caps, engine_on, get_json, grpc_channel,
    grpc_code, grpc_json, id_str, ok_get, ok_patch, ok_post, ok_put, post, put, run_prompt, send,
    state_of, state_with_provider,
};
use crate::server::support;

// ---- Providers & Models API ----

fn catalog_row(
    model: &str,
    source: ModelCatalogSource,
    display: Option<&str>,
    context: u32,
    output: u32,
) -> ProviderModel {
    ProviderModel {
        provider_id: "acme".into(),
        model_id: model.into(),
        capabilities: Capabilities {
            max_context: context,
            max_output: output,
            ..Capabilities::default()
        },
        reasoning_variants: vec!["low".into()],
        reasoning_default: Some(ReasoningEffort::Low),
        reasoning: Some(true),
        display_name: display.map(str::to_string),
        source,
    }
}

/// A server without a provider manager over a fixed two-provider catalog.
async fn provider_state() -> AppState {
    let provider = FakeProvider::scripted_turns(vec![vec![
        FakeStep::Text("h".into()),
        FakeStep::Finish(FinishReason::Length),
    ]]);
    let store = SessionStore::connect_memory().await.unwrap();
    let (engine, _) = engine_on(store.clone(), provider, PermissionPolicy::default());
    engine.publish_provider_catalog(
        engine.provider_router(),
        Arc::new(ProviderCatalogSnapshot::build(
            vec![
                catalog_row(
                    "vendor/m-1",
                    ModelCatalogSource::Overridden,
                    Some("Vendor M1"),
                    64_000,
                    4_096,
                ),
                catalog_row(
                    "local",
                    ModelCatalogSource::Configured,
                    None,
                    400_000,
                    128_000,
                ),
                catalog_row(
                    "remote-only",
                    ModelCatalogSource::Discovered,
                    None,
                    32_000,
                    0,
                ),
            ],
            vec![
                ProviderCatalogState {
                    provider_id: "acme".into(),
                    kind: "openai".into(),
                    supports_oauth: false,
                    min_output_tokens: 1,
                    source: ProviderCatalogSource::Discovered,
                    auth: ProviderAuthState::Unauthenticated,
                    result: ProviderCatalogResult::Models,
                },
                ProviderCatalogState {
                    provider_id: "empty".into(),
                    kind: "anthropic".into(),
                    supports_oauth: false,
                    min_output_tokens: 1,
                    source: ProviderCatalogSource::None,
                    auth: ProviderAuthState::Unauthenticated,
                    result: ProviderCatalogResult::Unavailable,
                },
            ],
            None,
        )),
    );
    AppState::builder(
        store.clone(),
        engine,
        Arc::new(AgentSpec {
            name: AgentName::new("build"),
            model: ModelRef::new("acme/local"),
            system_prompt: "x".into(),
            workdir: std::env::temp_dir(),
            reasoning: None,
        }),
    )
    .build()
}

/// Catalog reads, validation, and the model probe; the mutations against a
/// real provider manager are in `tests/app/provider_control.rs`.
async fn providers_models_validation_and_test_probe() {
    let app = router(provider_state().await);

    // Provider list/detail + model limits & reasoning variants.
    let list = ok_get(&app, "/v2/providers").await;
    let acme = list["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "acme")
        .unwrap();
    assert_eq!(
        (
            &acme["kind"],
            &acme["keySource"],
            &acme["auth"],
            &acme["modelCount"]
        ),
        (
            &json!("openai"),
            &json!("none"),
            &json!("AUTH_STATUS_UNAUTHENTICATED"),
            &json!(3)
        )
    );
    let page = ok_get(&app, "/v2/providers?page.limit=1").await;
    assert_eq!(page["providers"].as_array().map(Vec::len), Some(1));
    let detail = ok_get(&app, "/v2/providers/acme").await;
    let vendor = detail["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["modelId"] == "vendor/m-1")
        .unwrap();
    assert_eq!(
        (
            &vendor["source"],
            &vendor["displayName"],
            &vendor["contextLimit"]
        ),
        (&json!("override"), &json!("Vendor M1"), &json!("64000"))
    );
    let _ = ok_get(&app, "/v2/providers/empty").await;
    assert_eq!(
        get_json(&app, "/v2/providers/nope").await.0,
        StatusCode::NOT_FOUND
    );

    let rows = ok_get(&app, "/v2/models").await["models"]
        .as_array()
        .cloned()
        .unwrap();
    let m_vendor = rows.iter().find(|m| m["modelId"] == "vendor/m-1").unwrap();
    assert_eq!(
        (
            &m_vendor["reasoningVariants"],
            &m_vendor["reasoningDefault"],
            &m_vendor["reasoning"]
        ),
        (&json!(["low"]), &json!("low"), &json!(true))
    );
    let m_big = rows.iter().find(|m| m["id"] == "acme/local").unwrap();
    assert_eq!(
        (&m_big["contextLimit"], &m_big["outputLimit"]),
        (&json!("400000"), &json!("128000"))
    );
    assert!(
        rows.iter()
            .find(|m| m["id"] == "acme/remote-only")
            .unwrap()
            .get("outputLimit")
            .is_none()
    );

    // Model test probe: length finish is ok, unknown model is 404.
    let probe = ok_post(&app, "/v2/providers/acme/test", json!({"modelId": "local"})).await;
    assert_eq!(
        (&probe["ok"], &probe["text"], &probe["finishReason"]),
        (&json!(true), &json!("h"), &json!("length"))
    );
    assert_eq!(
        post(
            &app,
            "/v2/providers/acme/test",
            json!({"modelId": "absent"})
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    // Invalid inputs are rejected before the manager is needed: 400
    // invalid_argument; valid ones without a manager are 503.
    for (method, uri, body) in [
        (
            Method::PUT,
            "/v2/providers/bad.id",
            json!({"kind": "openai", "baseUrl": "https://x"}),
        ),
        (
            Method::PUT,
            "/v2/providers/hya",
            json!({"kind": "openai", "baseUrl": "https://x"}),
        ),
        (
            Method::PUT,
            "/v2/providers/acme/models",
            json!({"modelId": "  "}),
        ),
        (
            Method::PUT,
            "/v2/providers/acme/models",
            json!({"modelId": "m", "contextLimit": 10, "outputLimit": 20}),
        ),
        (
            Method::PUT,
            "/v2/providers/acme/models",
            json!({"modelId": "m", "contextLimit": -1}),
        ),
        (
            Method::PUT,
            "/v2/providers/acme/models",
            json!({"modelId": "m", "outputLimit": 5_000_000_000_u64}),
        ),
        (
            Method::PUT,
            "/v2/providers/acme/models",
            json!({"modelId": "m", "contextLimit": "lots"}),
        ),
        (Method::POST, "/v2/sessions", json!({"title": 7})),
        (Method::PUT, "/v2/auth/bad..id", json!({"apiKey": "x"})),
        (Method::PUT, "/v2/auth/acme", json!({"apiKey": "  "})),
    ] {
        assert_bad(send(&app, method, uri, body).await);
    }
    for (method, uri, body) in [
        (Method::PUT, "/v2/auth/acme", json!({"apiKey": "k"})),
        (Method::DELETE, "/v2/auth/acme", Value::Null),
        (Method::GET, "/v2/auth", Value::Null),
        (
            Method::PUT,
            "/v2/providers/acme",
            json!({"kind": "openai", "baseUrl": "https://x"}),
        ),
        (Method::POST, "/v2/providers/acme/refresh", Value::Null),
        (
            Method::PUT,
            "/v2/providers/acme/models",
            json!({"modelId": "m"}),
        ),
        (
            Method::DELETE,
            "/v2/providers/acme/models?modelId=m",
            Value::Null,
        ),
    ] {
        assert_err(
            send(&app, method, uri, body).await,
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
        );
    }
}

async fn provider_rpcs_match_between_http_and_grpc() {
    let state = provider_state().await;
    let app = router(state.clone());
    let ch = grpc_channel(state).await;
    let mut catalog = pb::catalog_client::CatalogClient::new(ch.clone());
    let mut auth = pb::auth_client::AuthClient::new(ch);

    assert_eq!(
        grpc_json(
            catalog
                .get_provider(pb::GetProviderRequest {
                    provider_id: "acme".into(),
                    ..Default::default()
                })
                .await
        ),
        ok_get(&app, "/v2/providers/acme").await
    );
    assert_eq!(
        grpc_code(
            catalog
                .upsert_provider(pb::UpsertProviderRequest {
                    provider_id: "acme".into(),
                    kind: "openai".into(),
                    base_url: "https://acme.example/v2".into(),
                    ..Default::default()
                })
                .await
        ),
        tonic::Code::Unavailable
    );
    assert_eq!(
        grpc_code(
            auth.set_provider_auth(pb::SetProviderAuthRequest {
                provider_id: "acme".into(),
                secret: Some(pb::set_provider_auth_request::Secret::ApiKey("sk".into())),
                ..Default::default()
            })
            .await
        ),
        tonic::Code::Unavailable
    );
    assert_eq!(
        grpc_code(
            catalog
                .test_provider_model(pb::TestProviderModelRequest {
                    provider_id: "acme".into(),
                    model_id: "absent".into(),
                    ..Default::default()
                })
                .await
        ),
        tonic::Code::NotFound
    );
}

// ---- AgentModels API ----

/// A router over the real Agent model control, with `plan` pinned in the
/// config file; an unclaimed owner makes every store mutation fail.
async fn agent_models_app(claimed: bool, config: &std::path::Path) -> axum::Router {
    std::fs::write(
        config,
        "schema_version = 3\n[agents.plan]\nmodel = 'hya/offline'\n",
    )
    .unwrap();
    let store = SessionStore::connect_memory().await.unwrap();
    let owner = OwnerRunId::new();
    store.claim_runtime_owner(owner).unwrap();
    let runtime = support::test_runtime(Arc::new(hya_backend::tool::ToolRegistry::default()));
    let (perm, _) = PermissionPlane::new(PermissionPolicy::default());
    let engine = Arc::new(SessionEngine::new(
        store.clone(),
        Arc::new(ProviderRouter::new().with(Arc::new(hya_backend::provider::DevProvider::new()))),
        runtime.clone(),
        perm,
        EventBus::default(),
    ));
    let owner = if claimed { owner } else { OwnerRunId::new() };
    let control = PersistentAgentModelControl::load(store.clone(), owner, runtime, engine.clone())
        .await
        .unwrap()
        .with_configuration(AgentModelConfigFiles::new(config.to_path_buf()))
        .await
        .unwrap();
    router(
        state_of(store.clone(), engine, std::env::temp_dir())
            .with_agent_model_control(control)
            .build(),
    )
}

async fn agent_models_crud_config_body_scope_and_error_codes() {
    let dir = support::tempdir("agent-models");
    let config = dir.join("config.toml");
    let app = agent_models_app(true, &config).await;
    let offline = json!({"providerId": "hya", "modelId": "offline"});

    let list = ok_get(&app, "/v2/agent-models").await;
    let general = list["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["agentId"] == "general")
        .unwrap();
    assert_eq!(general["source"], json!("AGENT_MODEL_SOURCE_DEFAULT"));
    assert_eq!(general["effortSource"], json!("AGENT_EFFORT_SOURCE_NONE"));
    let set = ok_put(
        &app,
        "/v2/agent-models/general",
        json!({ "preference": offline }),
    )
    .await;
    assert_eq!(
        (&set["preference"]["modelId"], &set["source"]),
        (&json!("offline"), &json!("AGENT_MODEL_SOURCE_REMEMBERED"))
    );
    let cleared = ok_put(
        &app,
        "/v2/agent-models/general",
        json!({"preference": null}),
    )
    .await;
    assert_eq!(cleared["source"], json!("AGENT_MODEL_SOURCE_DEFAULT"));
    assert!(cleared.get("preference").is_none());

    let cfg = ok_put(
        &app,
        "/v2/agent-models/general/configuration",
        json!({ "model": offline }),
    )
    .await;
    assert_eq!(
        (&cfg["configurationPath"], &cfg["configuration"]["modelId"]),
        (&json!(config.to_string_lossy()), &json!("offline"))
    );
    assert!(
        std::fs::read_to_string(&config)
            .unwrap()
            .contains("hya/offline")
    );
    assert!(
        ok_put(&app, "/v2/agent-models/general/configuration", json!({}))
            .await
            .get("configuration")
            .is_none()
    );

    // Scope read from PUT body, not query string.
    assert_bad(
        put(
            &app,
            "/v2/agent-models/general",
            json!({"directory": "relative/dir", "preference": offline}),
        )
        .await,
    );
    assert_bad(
        put(
            &app,
            "/v2/agent-models/general",
            json!({"session": "not-a-session", "preference": offline}),
        )
        .await,
    );
    let _ = ok_put(
        &app,
        "/v2/agent-models/general?directory=relative",
        json!({ "preference": offline }),
    )
    .await;

    let dummy = json!({ "preference": offline });
    for (path, body, status, code) in [
        (
            "/v2/agent-models/missing",
            dummy.clone(),
            StatusCode::NOT_FOUND,
            "not_found",
        ),
        (
            "/v2/agent-models/plan",
            dummy.clone(),
            StatusCode::CONFLICT,
            "conflict",
        ),
        (
            "/v2/agent-models/general",
            json!({"preference": {"providerId": "missing", "modelId": "model"}}),
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
        ),
        (
            "/v2/agent-models/general",
            json!({"preference": {"providerId": "", "modelId": ""}}),
            StatusCode::BAD_REQUEST,
            "invalid_argument",
        ),
    ] {
        assert_err(put(&app, path, body).await, status, code);
    }
    let stale = agent_models_app(false, &config).await;
    assert_err(
        put(&stale, "/v2/agent-models/general", dummy).await,
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
    );
    let bare = router(
        state_with_provider(FakeProvider::scripted(vec![]))
            .await
            .build(),
    );
    assert_err(
        get_json(&bare, "/v2/agent-models").await,
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

async fn raw_put(
    app: &axum::Router,
    uri: &str,
    content_type: Option<&str>,
    body: impl Into<Body>,
) -> StatusCode {
    use tower::ServiceExt as _;
    let mut req = axum::http::Request::builder().method(Method::PUT).uri(uri);
    if let Some(ct) = content_type {
        req = req.header(axum::http::header::CONTENT_TYPE, ct);
    }
    let req = req.body(body.into()).unwrap();
    app.clone().oneshot(req).await.unwrap().status()
}

async fn optional_bodies_reject_malformed_json_instead_of_clearing() {
    let dir = support::tempdir("agent-models-bodies");
    let app = agent_models_app(true, &dir.join("config.toml")).await;
    let general = "/v2/agent-models/general";
    let remembered = async |app: &axum::Router| {
        let list = ok_get(app, "/v2/agent-models").await;
        list["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["agentId"] == "general")
            .unwrap()["source"]
            == json!("AGENT_MODEL_SOURCE_REMEMBERED")
    };
    let offline = json!({"preference": {"providerId": "hya", "modelId": "offline"}});
    let _ = ok_put(&app, general, offline.clone()).await;
    for (ct, body) in [
        (
            Some("application/json"),
            r#"{"preference": {"providerId": "hya", "modelId": "#,
        ),
        (Some("text/plain"), r#"{"preference": null}"#),
        (None, r#"{"preference": null}"#),
    ] {
        assert_eq!(
            raw_put(&app, general, ct, body).await,
            StatusCode::BAD_REQUEST,
            "{ct:?} {body}"
        );
        assert!(
            remembered(&app).await,
            "{ct:?} {body} cleared the preference"
        );
    }
    // An absent body and `{}` still clear it.
    assert_eq!(raw_put(&app, general, None, "").await, StatusCode::OK);
    assert!(!remembered(&app).await);
    let _ = ok_put(&app, general, offline).await;
    let _ = ok_put(&app, general, json!({})).await;
    assert!(!remembered(&app).await);

    let effort = "/v2/model-effort-preferences/hya/offline";
    let _ = ok_put(&app, effort, json!({"effort": "high"})).await;
    assert_bad(put(&app, effort, json!({"effort": 5})).await);
    assert_eq!(
        ok_get(&app, "/v2/model-effort-preferences").await["preferences"][0]["effort"],
        json!("high")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn optional_json_accepts_empty_streams_and_preserves_the_body_limit() {
    let dir = tempfile::tempdir().unwrap();
    let app = agent_models_app(true, &dir.path().join("config.toml")).await;
    let uri = "/v2/model-effort-preferences/hya/offline";
    for content_type in [None, Some("application/json")] {
        let _ = ok_put(&app, uri, json!({"effort": "high"})).await;
        // Like an empty chunked request, the body has no exact size hint.
        let empty = Body::from_stream(futures::stream::empty::<Result<Bytes, std::io::Error>>());
        assert_eq!(
            raw_put(&app, uri, content_type, empty).await,
            StatusCode::OK
        );
        let list = ok_get(&app, "/v2/model-effort-preferences").await;
        assert!(list["preferences"][0].is_null());
    }

    let oversized = Body::from_stream(futures::stream::iter([Ok::<_, std::io::Error>(
        Bytes::from(vec![b' '; 2 * 1024 * 1024 + 1]),
    )]));
    assert_eq!(
        raw_put(&app, uri, Some("application/json"), oversized).await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
}

#[tokio::test]
async fn catalog_puts_reject_non_object_json_without_clearing_state() {
    let dir = tempfile::tempdir().unwrap();
    let app = agent_models_app(true, &dir.path().join("config.toml")).await;
    let model = json!({"providerId": "hya", "modelId": "offline"});
    let settings = [
        ("/v2/agent-models/general", json!({"preference": model})),
        (
            "/v2/agent-models/plan/configuration",
            json!({"model": model}),
        ),
        (
            "/v2/model-effort-preferences/hya/offline",
            json!({"effort": "high"}),
        ),
        ("/v2/agent-efforts/general", json!({"effort": "low"})),
    ];
    let read = async || {
        let agents = ok_get(&app, "/v2/agent-models").await;
        let agent = |id| {
            agents["agents"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["agentId"] == id)
                .unwrap()
                .clone()
        };
        let efforts = ok_get(&app, "/v2/model-effort-preferences").await;
        (agent("general"), agent("plan"), efforts)
    };
    for (uri, value) in &settings {
        let _ = ok_put(&app, uri, value.clone()).await;
    }
    // The response carries the label that was stored, not the alias that was sent.
    for (sent, stored) in [("Presist", "persistent"), ("med", "medium"), ("low", "low")] {
        let put = ok_put(&app, "/v2/agent-efforts/general", json!({"effort": sent})).await;
        assert_eq!(put["effort"], stored);
        assert_eq!(read().await.0["effort"], stored);
    }
    let before = read().await;
    assert_eq!(before.0["preference"]["modelId"], "offline");
    assert_eq!(before.1["configuration"]["modelId"], "offline");
    assert_eq!(before.0["effort"], "low");
    assert_eq!(before.2["preferences"][0]["effort"], "high");

    for (uri, _) in &settings {
        for body in [json!(["high"]), json!("high"), json!(5), json!(true)] {
            assert_bad(put(&app, uri, body).await);
            assert_eq!(read().await, before, "invalid PUT {uri} changed state");
        }
        // The harness sends Value::Null as an absent body, so send literal null.
        assert_eq!(
            raw_put(&app, uri, Some("application/json"), "null").await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(read().await, before, "PUT {uri} null changed state");
    }
}

// ---- Reasoning Effort Wire Contract ----

struct EffortProvider(Arc<Mutex<Vec<CompletionRequest>>>);

#[async_trait]
impl Provider for EffortProvider {
    crate::doubles::provider!("effort", streaming_tool_calls: true, reasoning_request: true);
    fn reasoning_default(&self, model: &ModelRef) -> Option<ReasoningEffort> {
        let base = model
            .as_str()
            .split_once('#')
            .map_or(model.as_str(), |(b, _)| b);
        match base.strip_prefix("effort/").unwrap_or(base) {
            "third" => Some(ReasoningEffort::Low),
            _ => None,
        }
    }
    async fn stream(
        &self,
        req: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        self.0.lock().unwrap().push(req);
        Ok(Box::pin(futures::stream::iter([Ok(
            crate::events::finished(session, message, Role::Assistant, FinishReason::Stop),
        )])))
    }
}

async fn reasoning_effort_variants_and_session_info_effort_sources() {
    let dir = support::tempdir("effort").canonicalize().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let store = SessionStore::connect_memory().await.unwrap();
    let owner = OwnerRunId::new();
    store.claim_runtime_owner(owner).unwrap();
    let (perm, _) = PermissionPlane::new(PermissionPolicy::default());
    let engine = Arc::new(
        SessionEngine::new(
            store.clone(),
            Arc::new(ProviderRouter::new().with(Arc::new(EffortProvider(Arc::clone(&requests))))),
            support::test_runtime(Arc::new(hya_backend::tool::ToolRegistry::default())),
            perm,
            EventBus::default(),
        )
        .with_global_reasoning(Some(ReasoningEffort::High)),
    );
    let app = router(state_of(store.clone(), Arc::clone(&engine), dir.clone()).build());
    let session = id_str(
        &ok_post(
            &app,
            "/v2/sessions",
            json!({"agent": "build", "model": "effort/third", "workdir": dir.to_string_lossy()}),
        )
        .await["session"]["id"],
    );
    let uri = format!("/v2/sessions/{session}");

    // Model default -> preference -> `#none` suffix -> invalid `#bogus`.
    run_prompt(&app, &session, "go").await;
    let info = ok_get(&app, &uri).await;
    assert_eq!(
        (&info["effectiveEffort"], &info["effortSource"]),
        (&json!("low"), &json!("EFFORT_SOURCE_MODEL_DEFAULT"))
    );

    store
        .upsert_model_effort_preference(owner, "effort", "other", "medium", 1)
        .await
        .unwrap();
    let _ = ok_patch(&app, &uri, json!({"model": "effort/other"})).await;
    run_prompt(&app, &session, "go").await;
    let info = ok_get(&app, &uri).await;
    assert_eq!(
        (&info["effectiveEffort"], &info["effortSource"]),
        (&json!("medium"), &json!("EFFORT_SOURCE_PREFERENCE"))
    );

    let _ = ok_patch(&app, &uri, json!({"model": "effort/other#none"})).await;
    run_prompt(&app, &session, "go").await;
    let info = ok_get(&app, &uri).await;
    assert_eq!(
        (&info["effectiveEffort"], &info["effortSource"]),
        (&json!("none"), &json!("EFFORT_SOURCE_SUFFIX"))
    );

    let _ = ok_patch(&app, &uri, json!({"model": "effort/fake#bogus"})).await;
    run_prompt(&app, &session, "go").await;
    assert_eq!(requests.lock().unwrap().last().unwrap().reasoning, None);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- Message Attribution ----

struct EchoAttributionProvider;
#[async_trait]
impl Provider for EchoAttributionProvider {
    crate::doubles::provider!("fake", default_caps());
    async fn stream(
        &self,
        req: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        let part = PartId::new();
        Ok(Box::pin(futures::stream::iter(
            [
                crate::events::text_start(session, message, part),
                Event::TextDelta {
                    session,
                    message,
                    part,
                    delta: format!("answered by {}", req.model),
                },
                crate::events::text_end(session, message, part),
                Event::MessageFinished {
                    session,
                    message,
                    role: Role::Assistant,
                    finish: FinishReason::Stop,
                    tokens: Some(TokenUsage {
                        input: 3,
                        output: 2,
                        ..TokenUsage::default()
                    }),
                    cause: None,
                },
            ]
            .into_iter()
            .map(Ok),
        )))
    }
}

async fn message_attribution_reports_per_turn_agent_model_times_and_explicit_override() {
    let runtime = support::test_runtime(Arc::new(hya_backend::tool::ToolRegistry::default()));
    runtime.publish_agent_model_configuration(AgentModelConfiguration {
        bundles: [(
            "hya/server-tests-build".into(),
            [("build".into(), ModelRef::new("fake/pinned"))].into(),
        )]
        .into(),
        ..AgentModelConfiguration::default()
    });
    let (perm, _) = PermissionPlane::new(PermissionPolicy::default());
    let store = SessionStore::connect_memory().await.unwrap();
    let engine = Arc::new(SessionEngine::new(
        store.clone(),
        Arc::new(ProviderRouter::new().with(Arc::new(EchoAttributionProvider))),
        runtime,
        perm,
        EventBus::default(),
    ));
    let app = router(
        AppState::builder(
            store.clone(),
            engine,
            Arc::new(AgentSpec {
                name: AgentName::new("build"),
                model: ModelRef::new("fake/alpha"),
                system_prompt: "x".into(),
                workdir: std::env::temp_dir(),
                reasoning: None,
            }),
        )
        .build(),
    );

    let session = id_str(
        &ok_post(
            &app,
            "/v2/sessions",
            json!({"agent": "build", "workdir": std::env::temp_dir().to_string_lossy()}),
        )
        .await["session"]["id"],
    );
    run_prompt(&app, &session, "first").await;

    let _ = ok_patch(
        &app,
        &format!("/v2/sessions/{session}"),
        json!({"model": "fake/beta", "agent": "plan"}),
    )
    .await;
    let collector = collect_sse(
        &app,
        &format!("/v2/sessions/{session}/events/stream"),
        |f| f["event"]["messageStarted"]["role"] == json!("ROLE_ASSISTANT"),
    )
    .await;
    run_prompt(&app, &session, "second").await;

    let listed = ok_get(&app, &format!("/v2/sessions/{session}/messages")).await;
    let assistants: Vec<&Value> = listed["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == json!("ROLE_ASSISTANT"))
        .collect();
    assert_eq!(
        assistants
            .iter()
            .map(|m| (&m["agent"], &m["model"]))
            .collect::<Vec<_>>(),
        vec![
            (&json!("build"), &json!("fake/pinned")),
            (&json!("plan"), &json!("fake/beta"))
        ]
    );
    let millis = |ts: &Value| {
        let p: hya_api::protobuf::Timestamp = serde_json::from_value(ts.clone()).unwrap();
        p.seconds * 1000 + i64::from(p.nanos) / 1_000_000
    };
    assert!(
        millis(&assistants[0]["timeCreated"]) > 0
            && millis(&assistants[0]["timeUpdated"]) <= millis(&assistants[1]["timeCreated"])
    );

    let frames = collector.await.unwrap();
    let started = frames
        .iter()
        .find_map(|f| {
            (f["event"]["messageStarted"]["role"] == json!("ROLE_ASSISTANT"))
                .then_some(&f["event"]["messageStarted"])
        })
        .unwrap();
    assert_eq!(
        (&started["message"], &started["agent"], &started["model"]),
        (&assistants[1]["id"], &json!("plan"), &json!("fake/beta"))
    );
}

// Consolidated scenario suites.
#[tokio::test]
async fn v2_providers_and_agents_suite_1() {
    providers_models_validation_and_test_probe().await;
    provider_rpcs_match_between_http_and_grpc().await;
    agent_models_crud_config_body_scope_and_error_codes().await;
    optional_bodies_reject_malformed_json_instead_of_clearing().await;
}

#[tokio::test]
async fn v2_providers_and_agents_suite_2() {
    reasoning_effort_variants_and_session_info_effort_sources().await;
    chatgpt_oauth_max_ultra_persistent_and_unsupported_effort_errors().await;
    message_attribution_reports_per_turn_agent_model_times_and_explicit_override().await;
}

async fn chatgpt_oauth_max_ultra_persistent_and_unsupported_effort_errors() {
    let dir = support::tempdir("chatgpt-effort").canonicalize().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let store = SessionStore::connect_memory().await.unwrap();
    let owner = OwnerRunId::new();
    store.claim_runtime_owner(owner).unwrap();
    let (perm, _) = PermissionPlane::new(PermissionPolicy::default());
    let runtime = support::test_runtime(Arc::new(hya_backend::tool::ToolRegistry::default()));
    let engine = Arc::new(SessionEngine::new(
        store.clone(),
        Arc::new(ProviderRouter::new().with(Arc::new(EffortProvider(Arc::clone(&requests))))),
        Arc::clone(&runtime),
        perm,
        EventBus::default(),
    ));
    let chatgpt_row = |model: &str, variants: &[&str], reasoning_ok: bool| ProviderModel {
        provider_id: "chatgpt".into(),
        model_id: model.into(),
        capabilities: Capabilities {
            reasoning_request: reasoning_ok,
            ..Capabilities::default()
        },
        reasoning_variants: variants.iter().map(|s| (*s).to_owned()).collect(),
        reasoning_default: reasoning_ok.then_some(ReasoningEffort::Medium),
        reasoning: Some(reasoning_ok),
        display_name: None,
        source: ModelCatalogSource::Discovered,
    };
    engine.publish_provider_catalog(
        engine.provider_router(),
        Arc::new(ProviderCatalogSnapshot::build(
            vec![
                chatgpt_row(
                    "gpt-6.3-astra",
                    &[
                        "low",
                        "medium",
                        "high",
                        "xhigh",
                        "max",
                        "ultra",
                        "persistent",
                    ],
                    true,
                ),
                chatgpt_row("gpt-5.2", &["none", "low", "medium", "high", "xhigh"], true),
                chatgpt_row("gpt-4o", &[], false),
                ProviderModel {
                    provider_id: "grok".into(),
                    ..chatgpt_row("grok-4.5", &["low", "medium", "high"], true)
                },
                catalog_row(
                    "gpt-5",
                    ModelCatalogSource::Discovered,
                    None,
                    128_000,
                    16_000,
                ),
            ],
            vec![
                ProviderCatalogState {
                    provider_id: "chatgpt".into(),
                    kind: "openai-chatgpt".into(),
                    supports_oauth: true,
                    min_output_tokens: 16,
                    source: ProviderCatalogSource::Discovered,
                    auth: ProviderAuthState::Credentialed,
                    result: ProviderCatalogResult::Models,
                },
                ProviderCatalogState {
                    provider_id: "grok".into(),
                    kind: "grok-build".into(),
                    supports_oauth: true,
                    min_output_tokens: 16,
                    source: ProviderCatalogSource::Discovered,
                    auth: ProviderAuthState::Credentialed,
                    result: ProviderCatalogResult::Models,
                },
                ProviderCatalogState {
                    provider_id: "acme".into(),
                    kind: "openai".into(),
                    supports_oauth: false,
                    min_output_tokens: 1,
                    source: ProviderCatalogSource::Discovered,
                    auth: ProviderAuthState::Credentialed,
                    result: ProviderCatalogResult::Models,
                },
            ],
            None,
        )),
    );
    let control =
        PersistentAgentModelControl::load(store.clone(), owner, runtime, Arc::clone(&engine))
            .await
            .unwrap();
    let app = router(
        state_of(store.clone(), Arc::clone(&engine), dir.clone())
            .with_agent_model_control(control)
            .build(),
    );

    // Supported `max`, `ultra`, and `presist` -> `persistent` succeed on `chatgpt/gpt-6.3-astra`.
    let created = ok_post(
        &app,
        "/v2/sessions",
        json!({
            "agent": "build",
            "model": "chatgpt/gpt-6.3-astra#presist",
            "workdir": dir.to_string_lossy()
        }),
    )
    .await;
    let session = id_str(&created["session"]["id"]);
    assert_eq!(created["session"]["model"]["variant"], json!("persistent"));
    assert_eq!(created["session"]["effectiveEffort"], json!("persistent"));

    let uri = format!("/v2/sessions/{session}");
    for (suffix, expected) in [
        ("max", "max"),
        ("ultra", "ultra"),
        ("persist", "persistent"),
    ] {
        let updated = ok_patch(
            &app,
            &uri,
            json!({"model": format!("chatgpt/gpt-6.3-astra#{suffix}")}),
        )
        .await;
        assert_eq!(updated["model"]["variant"], json!(expected));
    }

    let pref = ok_put(
        &app,
        "/v2/model-effort-preferences/chatgpt/gpt-6.3-astra",
        json!({"effort": "presist"}),
    )
    .await;
    assert_eq!(pref["effort"], json!("persistent"));

    // Unsupported model × effort combinations on `openai-chatgpt` and `ultra`/`persistent` on non-ChatGPT return 400.
    for bad_model in [
        "chatgpt/gpt-5.2#max",
        "chatgpt/gpt-5.2#ultra",
        "chatgpt/gpt-5.2#presist",
        "chatgpt/gpt-6.3-astra#none",
        "chatgpt/gpt-4o#high",
        "grok/grok-4.5#none",
        "grok/grok-4.5#xhigh",
        "grok/grok-4.5#max",
        "grok/grok-4.5#minimal",
        "acme/gpt-5#ultra",
        "acme/gpt-5#presist",
    ] {
        assert_bad(
            send(
                &app,
                Method::POST,
                "/v2/sessions",
                json!({"agent": "build", "model": bad_model, "workdir": dir.to_string_lossy()}),
            )
            .await,
        );
        assert_bad(send(&app, Method::PATCH, &uri, json!({"model": bad_model})).await);
    }

    for (pid, mid, bad_effort) in [
        ("chatgpt", "gpt-5.2", "max"),
        ("chatgpt", "gpt-5.2", "ultra"),
        ("chatgpt", "gpt-5.2", "presist"),
        ("chatgpt", "gpt-6.3-astra", "none"),
        ("chatgpt", "gpt-4o", "low"),
        ("grok", "grok-4.5", "none"),
        ("grok", "grok-4.5", "xhigh"),
        ("grok", "grok-4.5", "max"),
        ("grok", "grok-4.5", "minimal"),
        ("acme", "gpt-5", "ultra"),
        ("acme", "gpt-5", "presist"),
    ] {
        assert_bad(
            send(
                &app,
                Method::PUT,
                &format!("/v2/model-effort-preferences/{pid}/{mid}"),
                json!({"effort": bad_effort}),
            )
            .await,
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}
