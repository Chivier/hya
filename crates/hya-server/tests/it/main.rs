//! Embed the service without a CLI, installed registry, or database driver.
#[path = "../../../../tests/fixtures/memory_application.rs"]
mod application;
#[allow(clippy::unwrap_used)]
#[path = "../../../../tests/fixtures/memory_journal.rs"]
pub mod journal;
#[path = "../../../../tests/fixtures/offline_catalogs.rs"]
mod offline_catalogs;
#[path = "../../../../tests/fixtures/private_home.rs"]
mod private_home;

use std::sync::Arc;

use async_trait::async_trait;
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use hya_api::v2 as pb;
use hya_app::app::{
    PreparedServer, RuntimeFlags,
    bundle_control::{BundleControlError, RegistryControl},
    offline_runtime,
    provider_kinds::ProviderKinds,
};
use hya_server::server::{AppState, ServerRuntime, ShutdownReason, V2Grpc, router};
use journal::Journal;
use tower::ServiceExt as _;

struct Catalog;

#[async_trait]
impl RegistryControl for Catalog {
    async fn registries(&self) -> Result<Vec<pb::BundleRegistryInfo>, BundleControlError> {
        Ok(vec![pb::BundleRegistryInfo {
            name: "standalone".into(),
            url: "https://registry.invalid".into(),
            official: false,
        }])
    }
    async fn add_registry(
        &self,
        _: String,
        _: String,
    ) -> Result<pb::BundleRegistryInfo, BundleControlError> {
        Err(BundleControlError::new("read_only", "read-only catalog"))
    }
    async fn remove_registry(
        &self,
        _: String,
    ) -> Result<Vec<pb::BundleRegistryInfo>, BundleControlError> {
        Err(BundleControlError::new("read_only", "read-only catalog"))
    }
    async fn search_registries(
        &self,
        _: &str,
        _: Option<&str>,
    ) -> Result<pb::SearchRegistryBundlesResponse, BundleControlError> {
        Ok(Default::default())
    }
}

async fn get(state: &AppState, path: &str) -> anyhow::Result<(StatusCode, serde_json::Value)> {
    let req = Request::get(path)
        .header("host", "localhost")
        .body(Body::empty())?;
    let res = router(state.clone()).oneshot(req).await?;
    Ok((
        res.status(),
        serde_json::from_slice(&to_bytes(res.into_body(), 65536).await?)?,
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_settings_use_the_application_files_unless_overridden() -> anyhow::Result<()> {
    use anyhow::Context as _;
    use hya_app::app::{config::user_settings::SettingsContext, resolve_runtime_at};
    use serde_json::json;
    use std::fs;

    let Some(home) = private_home::run(
        embedded_settings_use_the_application_files_unless_overridden,
        |cmd, home| {
            cmd.env("HYA_CONFIG", home.join("global.toml"))
                .env_remove("HYA_MODEL")
                .env_remove("HYA_BUILTIN_BUNDLES");
            Ok(())
        },
    )?
    else {
        return Ok(());
    };
    let global = home.join("global.toml");
    let config = home.join("app/config.toml");
    let profiles = home.join("app/profiles");
    fs::create_dir_all(&profiles)?;
    fs::write(&global, "schema_version = 3\n")?;
    fs::write(&config, "schema_version = 3\nprofile = 'red'\n")?;
    fs::write(
        profiles.join("red.toml"),
        "permissions_file = 'rules.toml'\n",
    )?;
    let prepare = || async {
        let flags = RuntimeFlags {
            pure: true,
            bare: true,
            ..Default::default()
        };
        let runtime = resolve_runtime_at(&config, None, flags, Default::default()).await?;
        PreparedServer::build(Journal::default(), runtime).await
    };
    let app = prepare().await?;
    // A profile change on disk applies to the next launch, even before the first request.
    fs::write(&config, "schema_version = 3\n")?;
    let mut service = ServerRuntime::assemble(app, |b| b)?;
    let state = service.app_state();
    let (status, settings) = get(state, "/v2/settings").await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(settings["config"]["path"], json!(config));
    assert_eq!(settings["profile"], "red");
    assert_eq!(
        settings["permissions"]["path"],
        json!(profiles.join("rules.toml"))
    );
    let overrides = settings["overrides"]
        .as_array()
        .context("missing launch overrides")?;
    assert!(overrides.iter().any(|item| item["source"] == "profile:red"));
    assert!(
        !overrides
            .iter()
            .any(|item| item["source"] == "cli:--profile")
    );

    for (file, key, value) in [
        ("SETTINGS_FILE_CONFIG", "reasoning", "high"),
        ("SETTINGS_FILE_PERMISSIONS", "default_mode", "plan"),
    ] {
        let body = json!({"file": file, "edits": [{"path": [key], "value": value}]});
        let req = Request::patch("/v2/settings")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))?;
        let res = router(state.clone()).oneshot(req).await?;
        assert_eq!(res.status(), StatusCode::OK);
    }
    assert!(fs::read_to_string(&config)?.contains("high"));
    assert!(fs::read_to_string(profiles.join("rules.toml"))?.contains("plan"));
    assert_eq!(fs::read_to_string(&global)?, "schema_version = 3\n");
    assert!(!home.join("permissions.toml").exists());
    service.drain(ShutdownReason::Stop, || {}).await;
    service.finish_shutdown().await?;

    let mut service = ServerRuntime::assemble(prepare().await?, |b| {
        b.with_user_settings(SettingsContext::capture(None, &Default::default()))
    })?;
    let (status, settings) = get(service.app_state(), "/v2/settings").await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(settings["config"]["path"], json!(global));
    assert_eq!(settings["profile"], "default");
    service.drain(ShutdownReason::Stop, || {}).await;
    service.finish_shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn embedded_bus_policy_updates_keep_administrator_locks() -> anyhow::Result<()> {
    use hya_app::app::resolve_runtime_at;
    use serde_json::json;

    let Some(home) = private_home::run(
        embedded_bus_policy_updates_keep_administrator_locks,
        |cmd, home| {
            let locks = json!({"mounts": {"hya.tool/grep": {"disable": ["builtin"]}}});
            std::fs::write(home.join("policy.json"), locks.to_string())?;
            cmd.env("HYA_BUS_POLICY", home.join("policy.json"))
                .env("HYA_CONFIG", home.join("config.toml"))
                .env_remove("HYA_MODEL")
                .env_remove("HYA_BUILTIN_BUNDLES");
            Ok(())
        },
    )?
    else {
        return Ok(());
    };
    let config = home.join("config.toml");
    std::fs::write(&config, "schema_version = 3\n")?;
    let flags = RuntimeFlags {
        bare: true,
        ..Default::default()
    };
    let runtime = resolve_runtime_at(&config, None, flags, Default::default()).await?;
    let app = PreparedServer::build(Journal::default(), runtime).await?;
    // No reload control: the server applies the update itself.
    let mut service = ServerRuntime::assemble(app, |b| b)?;
    let state = service.app_state();
    let grep = async || -> anyhow::Result<serde_json::Value> {
        let (status, found) = get(state, "/v2/bus/mounts/hya.tool%2Fgrep").await?;
        assert_eq!(status, StatusCode::OK, "{found}");
        Ok(found)
    };
    assert!(grep().await?["mount"]["activeOwner"].is_null());
    let update = json!({"upsertRoute": {
        "caller": "acme/a", "target": "hya.tool/grep", "action": "BUS_ROUTE_ACTION_DENY",
    }});
    let req = Request::post("/v2/bus/policy")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(update.to_string()))?;
    let res = router(state.clone()).oneshot(req).await?;
    assert_eq!(res.status(), StatusCode::OK);
    let after = grep().await?;
    assert!(after["mount"]["activeOwner"].is_null(), "{after}");
    // The new route is in force too.
    assert_eq!(after["routes"][0]["caller"], "acme/a", "{after}");
    service.drain(ShutdownReason::Stop, || {}).await;
    service.finish_shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn independent_transports_share_only_the_supplied_application() -> anyhow::Result<()> {
    let runtime = offline_runtime(None, Arc::new(ProviderKinds::core()), Default::default())
        .with_flags(RuntimeFlags {
            pure: true,
            bare: true,
            ..Default::default()
        });
    let app = PreparedServer::build(Journal::default(), runtime).await?;
    let engine = Arc::downgrade(&app.built.engine());
    let mut service = ServerRuntime::assemble(app, |builder| {
        builder
            .with_instance_id("standalone-host".into())
            .with_registry_control(Arc::new(Catalog))
    })?;
    let publish = service.app_state().delegated_publisher();
    {
        let state = service.app_state();
        let (status, json) = get(state, "/v2/health").await?;
        assert_eq!(status, StatusCode::OK);
        let mut grpc = pb::process_client::ProcessClient::new(V2Grpc::new(state.clone()));
        let health = grpc
            .get_health(pb::GetHealthRequest::default())
            .await?
            .into_inner();
        assert!(health.ok);
        assert_eq!(health.instance_id, "standalone-host");
        assert_eq!(json["capabilities"][0], hya_api::CAPABILITY_STEERING);
        assert_eq!(serde_json::to_value(&health)?, json);

        // The path is authoritative; a conflicting body target is rejected
        // before any session lookup. gRPC reaches the same handler.
        let sid = hya_domain::domain::SessionId::new();
        let bad = Request::post(format!("/v2/sessions/{sid}/turns/msg_x/steer"))
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({"session": "other", "turn": "msg_x", "prompt": {"text": "x"}})
                    .to_string(),
            ))?;
        let res = router(state.clone()).oneshot(bad).await?;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let mut turns = pb::turn_client::TurnClient::new(V2Grpc::new(state.clone()));
        let err = turns
            .steer_turn(pb::SteerTurnRequest {
                session: sid.to_string(),
                turn: hya_domain::domain::MessageId::new().to_string(),
                prompt: Some(pb::PromptTurn {
                    text: "x".into(),
                    ..Default::default()
                }),
                client_message_id: None,
            })
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("unknown steer target was accepted"))?;
        assert_eq!(err.code(), tonic::Code::NotFound);

        #[cfg(not(feature = "relay"))]
        check_local_only_transport(state).await?;

        let (status, json) = get(state, "/v2/bundle-registries").await?;
        assert_eq!(status, StatusCode::OK);
        let mut catalog = pb::catalog_client::CatalogClient::new(V2Grpc::new(state.clone()));
        let listed = catalog
            .list_bundle_registries(pb::ListBundleRegistriesRequest::default())
            .await?
            .into_inner();
        assert_eq!(listed.registries.len(), 1);
        assert_eq!(listed.registries[0].name, "standalone");
        assert_eq!(serde_json::to_value(&listed)?, json);

        // Neither capability follows implicitly from installing the registry service.
        for path in ["/v2/bundles", "/v2/system/update/check"] {
            let (status, error) = get(state, path).await?;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {error}");
        }
    }
    service.drain(ShutdownReason::Stop, || {}).await;
    service.finish_shutdown().await?;
    drop(service);
    assert!(engine.upgrade().is_none());
    publish(&[]);
    Ok(())
}

/// Exercise both sides of a generation change without starting a daemon.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_uses_only_the_injected_peer_and_pins() -> anyhow::Result<()> {
    use hya_domain::domain::SessionId;
    use hya_session::handoff::{DrainPins, DrainingPeer, PeerDirectory, ReloadUnpinResult};
    use std::sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    };

    #[derive(Default)]
    struct Peer {
        session: OnceLock<SessionId>,
        released: AtomicBool,
        cancelled: AtomicBool,
    }

    #[async_trait]
    impl DrainingPeer for Peer {
        fn instance_id(&self) -> &str {
            "previous"
        }
        fn drain_url(&self) -> &str {
            "unused"
        }
        async fn cancel_session(&self, s: SessionId) -> anyhow::Result<bool> {
            assert_eq!(self.session.get(), Some(&s));
            self.cancelled.store(true, Ordering::Release);
            Ok(true)
        }
        async fn unpin_and_reload_session(
            &self,
            s: SessionId,
            force: bool,
        ) -> anyhow::Result<ReloadUnpinResult> {
            assert_eq!(self.session.get(), Some(&s));
            self.released.store(force, Ordering::Release);
            Ok(ReloadUnpinResult {
                busy: !force,
                unpinned: force,
                unpinned_sessions: if force { vec![s] } else { vec![] },
            })
        }
    }

    struct Directory(Arc<Peer>);
    impl PeerDirectory for Directory {
        fn peer_for_session(&self, s: SessionId) -> Option<Arc<dyn DrainingPeer>> {
            if self.0.session.get() == Some(&s) && self.pinned_session_count() > 0 {
                Some(self.0.clone())
            } else {
                None
            }
        }
        fn all_drain_urls(&self) -> Vec<String> {
            Vec::new()
        }
        fn pinned_session_count(&self) -> usize {
            usize::from(self.0.session.get().is_some() && !self.0.released.load(Ordering::Acquire))
        }
    }

    #[derive(Default)]
    struct Pins(OnceLock<Vec<SessionId>>);
    #[async_trait]
    impl DrainPins for Pins {
        async fn pin_sessions(&self, _: Vec<SessionId>) {
            unreachable!()
        }
        async fn unpin_sessions(&self, ids: Vec<SessionId>) {
            assert!(self.0.set(ids).is_ok());
        }
        async fn unpin_pty(&self, _: String) {
            unreachable!()
        }
        fn is_pinned(&self, id: SessionId) -> bool {
            self.0.get().is_none_or(|ids| !ids.contains(&id))
        }
        fn pinned_count(&self) -> usize {
            usize::from(self.0.get().is_none())
        }
    }
    let scratch = tempfile::tempdir()?;
    let runtime = offline_runtime(None, Arc::new(ProviderKinds::core()), Default::default())
        .with_flags(RuntimeFlags {
            pure: true,
            bare: true,
            ..Default::default()
        });
    let app = PreparedServer::build(Journal::default(), runtime).await?;
    let peer = Arc::new(Peer::default());
    let mut service = ServerRuntime::assemble(app, |b| {
        b.with_scratch_root(scratch.path())
            .with_server_generation(9)
            .with_draining_peers(Arc::new(Directory(peer.clone())))
    })?;
    {
        let state = service.app_state();
        let mut sessions = pb::session_client::SessionClient::new(V2Grpc::new(state.clone()));
        let info = sessions
            .create_session(pb::CreateSessionRequest {
                kind: pb::SessionKind::Temporary as i32,
                ..Default::default()
            })
            .await?
            .into_inner()
            .session
            .ok_or_else(|| anyhow::anyhow!("missing session"))?;
        let s: SessionId = info.id.parse()?;
        assert!(peer.session.set(s).is_ok());
        let reload = |force_cancel| pb::ReloadSessionRequest {
            session: info.id.clone(),
            force_cancel,
            ..Default::default()
        };
        let Err(error) = sessions.reload_session(reload(false)).await else {
            anyhow::bail!("busy owner must reject a non-forced reload")
        };
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        let mut turns = pb::turn_client::TurnClient::new(V2Grpc::new(state.clone()));
        let result = turns
            .cancel_turn(pb::CancelTurnRequest {
                session: info.id.clone(),
                turn: "active".into(),
                only_if_current: false,
            })
            .await?
            .into_inner();
        assert!(peer.cancelled.load(Ordering::Acquire));
        assert_eq!(result.state, pb::TurnState::Cancelled as i32);
        let r = sessions.reload_session(reload(true)).await?.into_inner();
        assert!(peer.released.load(Ordering::Acquire));
        assert_eq!((r.previous_generation, r.new_generation), (8, 9));
        let pins = Arc::new(Pins::default());
        state.mark_draining("current".into(), "replacement".into(), pins.clone());
        assert_eq!(state.pinned_session_count(), 1);
        let r = sessions.reload_session(reload(false)).await?.into_inner();
        assert!(r.handoff_required);
        assert_eq!(r.target_url, "replacement");
        assert_eq!(pins.0.get(), Some(&vec![s]));
        assert_eq!(state.pinned_session_count(), 0);
    }
    service.drain(ShutdownReason::Stop, || {}).await;
    service.finish_shutdown().await?;
    Ok(())
}

/// A steer, or a keyed prompt, for a session whose turn runs on a predecessor
/// from before steering was not recorded: it is answered as on a daemon that
/// shuts down. The predecessor's own answers pass through.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_a_predecessor_without_steering_cannot_take_is_session_busy() -> anyhow::Result<()> {
    use hya_domain::domain::SessionId;
    use hya_session::handoff::{DrainingPeer, PeerDirectory, ReloadUnpinResult};
    use std::sync::OnceLock;

    struct Peer {
        url: String,
        session: OnceLock<SessionId>,
    }

    #[async_trait]
    impl DrainingPeer for Peer {
        fn instance_id(&self) -> &str {
            "previous"
        }
        fn drain_url(&self) -> &str {
            &self.url
        }
        async fn cancel_session(&self, _: SessionId) -> anyhow::Result<bool> {
            unreachable!()
        }
        // Its session tree is busy.
        async fn unpin_and_reload_session(
            &self,
            _: SessionId,
            _: bool,
        ) -> anyhow::Result<ReloadUnpinResult> {
            Ok(ReloadUnpinResult {
                unpinned: false,
                busy: true,
                unpinned_sessions: Vec::new(),
            })
        }
    }

    struct Directory(Arc<Peer>);
    impl PeerDirectory for Directory {
        fn peer_for_session(&self, s: SessionId) -> Option<Arc<dyn DrainingPeer>> {
            (self.0.session.get() == Some(&s)).then(|| self.0.clone() as Arc<dyn DrainingPeer>)
        }
        fn all_drain_urls(&self) -> Vec<String> {
            Vec::new()
        }
        fn pinned_session_count(&self) -> usize {
            usize::from(self.0.session.get().is_some())
        }
    }

    // The predecessor has no steer route; one turn's route stands for an
    // answer that carries a hya error code.
    let coded = axum::routing::post(|| async {
        (
            StatusCode::NOT_FOUND,
            axum::Json(serde_json::json!({"error": {"code": "not_found", "message": "no turn"}})),
        )
    });
    // Its CreateTurn rejects the first field it does not know, as serde does,
    // and otherwise answers for the busy tree. The key `recorded` stands for
    // a peer that knows keys and has recorded this one.
    const FIELDS: &[&str] = &[
        "session",
        "await_background_work",
        "awaitBackgroundWork",
        "prompt",
        "command",
        "shell",
    ];
    let turns = axum::routing::post(
        |axum::Json(body): axum::Json<serde_json::Map<String, serde_json::Value>>| async move {
            let (status, code, message) =
                if body.get("clientMessageId") == Some(&serde_json::json!("recorded")) {
                    (
                        StatusCode::BAD_REQUEST,
                        "invalid_argument",
                        "clientMessageId already identifies another input".to_owned(),
                    )
                } else if let Some(f) = body.keys().find(|k| !FIELDS.contains(&k.as_str())) {
                    let e = <serde_json::Error as serde::de::Error>::unknown_field(f, FIELDS);
                    (
                        StatusCode::BAD_REQUEST,
                        "invalid_argument",
                        format!("invalid request body: {e}"),
                    )
                } else {
                    (StatusCode::CONFLICT, "session_busy", "busy".to_owned())
                };
            (
                status,
                axum::Json(serde_json::json!({"error": {"code": code, "message": message}})),
            )
        },
    );
    let previous = axum::Router::new()
        .route("/v2/sessions/{id}/turns/coded/steer", coded)
        .route("/v2/sessions/{id}/turns", turns);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, previous).await });
    let runtime = offline_runtime(None, Arc::new(ProviderKinds::core()), Default::default())
        .with_flags(RuntimeFlags {
            pure: true,
            bare: true,
            ..Default::default()
        });
    let app = PreparedServer::build(Journal::default(), runtime).await?;
    let peer = Arc::new(Peer {
        url,
        session: OnceLock::new(),
    });
    let mut service = ServerRuntime::assemble(app, |b| {
        b.with_draining_peers(Arc::new(Directory(peer.clone())))
    })?;
    {
        let state = service.app_state();
        let mut sessions = pb::session_client::SessionClient::new(V2Grpc::new(state.clone()));
        let s = sessions
            .create_session(pb::CreateSessionRequest {
                kind: pb::SessionKind::Temporary as i32,
                ..Default::default()
            })
            .await?
            .into_inner()
            .session
            .ok_or_else(|| anyhow::anyhow!("missing session"))?
            .id;
        assert!(peer.session.set(s.parse()?).is_ok());
        let (_, health) = get(state, "/v2/health").await?;
        assert_eq!(health["capabilities"][0], hya_api::CAPABILITY_STEERING);
        let key = serde_json::json!({"prompt": {"text": "x"}, "clientMessageId": "k"});
        for (path, body, status, code) in [
            (
                "turns/T1/steer",
                key.clone(),
                StatusCode::CONFLICT,
                "session_busy",
            ),
            (
                "turns/coded/steer",
                key.clone(),
                StatusCode::NOT_FOUND,
                "not_found",
            ),
            ("turns", key, StatusCode::CONFLICT, "session_busy"),
            (
                "turns",
                serde_json::json!({"prompt": {"text": "x"}, "awaitBackgroundWork": true, "clientMessageId": "k"}),
                StatusCode::CONFLICT,
                "session_busy",
            ),
            (
                "turns",
                serde_json::json!({"prompt": {"text": "x"}, "awaitBackgroundWork": true}),
                StatusCode::CONFLICT,
                "session_busy",
            ),
            (
                "turns",
                serde_json::json!({"prompt": {"text": "x"}, "clientMessageId": "recorded"}),
                StatusCode::BAD_REQUEST,
                "invalid_argument",
            ),
        ] {
            let req = Request::post(format!("/v2/sessions/{s}/{path}"))
                .header("host", "localhost")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))?;
            let res = router(state.clone()).oneshot(req).await?;
            let answer = (
                res.status(),
                serde_json::from_slice::<serde_json::Value>(
                    &to_bytes(res.into_body(), 65536).await?,
                )?,
            );
            assert_eq!(
                (answer.0, &answer.1["error"]["code"]),
                (status, &serde_json::Value::from(code)),
                "{path} {body}: {answer:?}"
            );
            if code == "invalid_argument" {
                assert_eq!(
                    answer.1["error"]["message"],
                    "clientMessageId already identifies another input"
                );
            }
        }
    }
    service.drain(ShutdownReason::Stop, || {}).await;
    service.finish_shutdown().await?;
    server.abort();
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_only_version_control_is_shared_by_http_and_grpc() -> anyhow::Result<()> {
    use hya_app::app::{
        control::ApiError,
        vcs::{Change, FileChange, Status, VersionControl},
    };
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct ReadOnly(AtomicUsize);
    impl VersionControl for ReadOnly {
        fn status(&self, _: &Path) -> Result<Status, ApiError> {
            Ok(Status {
                branch: "external".into(),
                head: String::new(),
                files: vec![FileChange {
                    path: "file".into(),
                    status: Change::Added,
                }],
            })
        }
        fn diff(&self, _: &Path, paths: &[String]) -> Result<String, ApiError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(paths.join(" + "))
        }
    }

    let vcs = Arc::new(ReadOnly::default());
    let runtime = offline_runtime(None, Arc::new(ProviderKinds::core()), Default::default())
        .with_flags(RuntimeFlags {
            pure: true,
            bare: true,
            ..Default::default()
        });
    let app = PreparedServer::build(Journal::default(), runtime).await?;
    let mut service = ServerRuntime::assemble(app, |b| b.with_version_control(vcs.clone()))?;
    {
        let state = service.app_state();
        let (status, json) = get(state, "/v2/vcs?directory=/virtual").await?;
        assert_eq!(status, StatusCode::OK);
        let mut grpc = pb::project_client::ProjectClient::new(V2Grpc::new(state.clone()));
        let worktree = grpc
            .get_vcs_status(pb::GetVcsStatusRequest {
                directory: "/virtual".into(),
            })
            .await?
            .into_inner();
        assert_eq!(worktree.branch, "external");
        assert_eq!(worktree.dirty, 1);
        assert_eq!(worktree.files[0].status, pb::VcsFileStatus::Added as i32);
        assert_eq!(serde_json::to_value(worktree)?, json);

        let (status, json) = get(state, "/v2/vcs/diff?directory=/virtual&paths=a&paths=b").await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["diff"], "a + b");
        let diff = grpc
            .get_vcs_diff(pb::GetVcsDiffRequest {
                directory: "/virtual".into(),
                paths: vec![" a ".into(), "".into(), "b".into()],
                raw: false,
            })
            .await?
            .into_inner();
        assert_eq!(serde_json::to_value(diff)?, json);
        assert_eq!(
            get(state, "/v2/vcs/diff?directory=/virtual&paths=../x")
                .await?
                .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(vcs.0.load(Ordering::Relaxed), 2);
        let error = grpc
            .apply_patch(pb::ApplyPatchRequest {
                directory: "/virtual".into(),
                patch: "refuse".into(),
            })
            .await
            .err()
            .ok_or_else(|| {
                anyhow::anyhow!("an omitted write must not use the local git adapter")
            })?;
        assert_eq!(error.code(), tonic::Code::Unavailable);
    }
    service.drain(ShutdownReason::Stop, || {}).await;
    service.finish_shutdown().await?;
    Ok(())
}

/// A local build still serves the management paths. A client can distinguish
/// a missing adapter from a route typo. Local-owner checks still run first.
#[cfg(not(feature = "relay"))]
async fn check_local_only_transport(state: &AppState) -> anyhow::Result<()> {
    use axum::extract::ConnectInfo;
    use hya_server::server::Origin;
    use std::net::SocketAddr;

    let peer = ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345)));
    for path in ["/v2/relay/status", "/v2/remote/status"] {
        let (status, _) = get(state, path).await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let request = Request::get(path)
            .extension(peer)
            .header("host", "localhost")
            .body(Body::empty())?;
        let response = router(state.clone()).oneshot(request).await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let error: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 65536).await?)?;
        assert_eq!(error["error"]["code"], "failed_precondition");
        assert_eq!(error["error"]["message"], "relay transport is disabled");
    }
    let mut relay = pb::relay_control_client::RelayControlClient::new(V2Grpc::new(state.clone()));
    let mut request = tonic::Request::new(pb::GetRelayStatusRequest::default());
    request.extensions_mut().insert(peer);
    request.metadata_mut().insert("host", "localhost".parse()?);
    let error = relay
        .get_relay_status(request)
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("local-only server accepted a relay request"))?;
    assert_eq!(error.code(), tonic::Code::FailedPrecondition, "{error}");

    // Even a valid host and loopback address cannot turn an explicitly
    // remote stream into a local session when the adapter is missing.
    let request = Request::get("/v2/health")
        .extension(peer)
        .extension(Origin::Relay)
        .header("host", "localhost")
        .body(Body::empty())?;
    let response = router(state.clone()).oneshot(request).await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let mut client = pb::process_client::ProcessClient::new(V2Grpc::new(state.clone()));
    let mut request = tonic::Request::new(pb::GetHealthRequest::default());
    request.extensions_mut().insert(Origin::Relay);
    let error = client
        .get_health(request)
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("local-only server accepted a relay request"))?;
    assert_eq!(error.code(), tonic::Code::PermissionDenied);
    Ok(())
}
