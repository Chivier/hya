use std::os::fd::AsRawFd as _;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::atomic::AtomicUsize;

use hya_domain::domain::{MessageId, OwnerRunId, Role, SessionKind};
use hya_session::store::MigrationCompat;
use hya_store::store::SessionStore;
use tokio::io::AsyncWriteExt as _;
use tokio::net::{TcpListener, TcpStream};

use super::*;

struct TestHandler {
    cancelled: Arc<AtomicUsize>,
}

impl DrainControlHandler for TestHandler {
    fn cancel_session(&self, _session: SessionId) -> BoxFuture<'_, bool> {
        self.cancelled.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { true })
    }

    fn unpin_and_reload_session(
        &self,
        session: SessionId,
        _force_cancel: bool,
    ) -> BoxFuture<'_, ReloadUnpinResult> {
        Box::pin(async move {
            ReloadUnpinResult {
                unpinned: true,
                busy: false,
                unpinned_sessions: vec![session],
            }
        })
    }
}

#[tokio::test]
async fn delegated_writes_distinguish_store_errors_from_unexpected_responses() {
    let (old, new) = UnixStream::pair().unwrap();
    let client = DrainClient::start(
        old,
        HashSet::new(),
        HashSet::new(),
        Arc::new(TestHandler {
            cancelled: Arc::default(),
        }),
    );
    let (mut reader, mut writer) = new.into_split();
    let peer = async {
        let conflict = StoreError::BundleStateConflict {
            bundle: "b".into(),
            scope: "s".into(),
            key: "k".into(),
        };
        for resp in [
            OldToNewResp::StoreErr(conflict.into()),
            OldToNewResp::Unit,
            OldToNewResp::Deleted(true),
        ] {
            let DrainFrame::OldReq {
                id,
                req: OldToNewReq::DeleteBundleState { bundle, scope, key },
            } = read_frame(&mut reader).await.unwrap()
            else {
                panic!("expected DeleteBundleState")
            };
            assert_eq!(
                (bundle.as_str(), scope.as_str(), key.as_str()),
                ("b", "s", "k")
            );
            write_frame(&mut writer, &DrainFrame::OldResp { id, resp })
                .await
                .unwrap();
        }
    };
    let delete = || client.delete_scoped_bundle_state("b".into(), "s".into(), "k".into());
    let calls = async {
        assert!(matches!(
            delete().await,
            Err(StoreError::BundleStateConflict { bundle, scope, key })
                if bundle == "b" && scope == "s" && key == "k"
        ));
        assert!(matches!(
            delete().await,
            Err(StoreError::StoreDegraded { reason })
                if reason == "unexpected DeleteBundleState reply: Unit"
        ));
        assert!(delete().await.unwrap());
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(peer, calls);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn control_socket_binds_at_the_unix_address_limit() {
    let dir = tempfile::tempdir().unwrap();
    // Exercise the longest legal hashed address on this platform. A
    // temporary name made by appending a suffix would fail to bind.
    let path = (1..)
        .map(|n| dir.path().join("x".repeat(n)).join("0123456789abcdef.sock"))
        .take_while(|p| std::os::unix::net::SocketAddr::from_pathname(p).is_ok())
        .last()
        .unwrap();
    let _listener = bind_control_socket(&path).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let _client = UnixStream::connect(&path).await.unwrap();
}

#[tokio::test]
async fn scm_rights_transfers_live_tcp_listener_fd() {
    let dir = tempfile::tempdir().unwrap();
    let sock_path = dir.path().join("ctl.sock");
    let ctl = bind_control_socket(&sock_path).unwrap();

    let tcp_lis = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp_lis.local_addr().unwrap();

    let server_task = tokio::spawn(async move {
        let (mut s, _) = ctl.accept().await.unwrap();
        verify_peer_uid(&s).unwrap();
        let (req, fds): (ControlRequest, _) = recv_json_with_fds(&mut s, 0).await.unwrap();
        assert!(matches!(req, ControlRequest::Status));
        assert!(fds.is_empty());
        let resp = ControlResponse::Committed;
        send_json_with_fds(&mut s, &resp, &[tcp_lis.as_raw_fd()])
            .await
            .unwrap();
        // As in HandoffCommit, retain the sender's listener until the receiver
        // owns its copy. Closing it in transit can cause early EOF on macOS.
        tcp_lis
    });

    let mut client = UnixStream::connect(&sock_path).await.unwrap();
    send_json_with_fds(&mut client, &ControlRequest::Status, &[])
        .await
        .unwrap();
    let (resp, mut fds): (ControlResponse, _) = recv_json_with_fds(&mut client, 4).await.unwrap();
    assert!(matches!(resp, ControlResponse::Committed));
    assert_eq!(fds.len(), 1);

    // Drop the original after adoption, before any client connects.
    let adopted = owned_fd_to_tcp_listener(fds.pop().unwrap()).unwrap();
    drop(server_task.await.unwrap());
    assert_eq!(adopted.local_addr().unwrap(), addr);

    let connect_task = tokio::spawn(async move {
        let mut conn = TcpStream::connect(addr).await.unwrap();
        conn.write_all(b"ping").await.unwrap();
    });
    let (mut accepted, _) = adopted.accept().await.unwrap();
    let mut buf = [0u8; 4];
    accepted.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"ping");
    connect_task.await.unwrap();
}

#[tokio::test]
async fn drain_client_wakes_on_successor_eof_with_pins() {
    let (server, stream) = UnixStream::pair().unwrap();
    let client = DrainClient::start(
        stream,
        HashSet::from([SessionId::new()]),
        HashSet::new(),
        Arc::new(TestHandler {
            cancelled: Arc::default(),
        }),
    );
    drop(server);
    tokio::time::timeout(Duration::from_secs(2), client.wait_until_drained())
        .await
        .unwrap();
}

#[tokio::test]
async fn drain_ipc_delegates_writes_routes_control_and_recovers_on_crash() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("drain.db");
    let db_str = db.to_str().unwrap();

    let old_owner = OwnerRunId::new();
    let old_store = SessionStore::connect_runtime(db_str).await.unwrap();
    old_store.claim_runtime_owner(old_owner).unwrap();

    let pinned = SessionId::new();
    let orphan = SessionId::new();
    for sid in [pinned, orphan] {
        old_store
            .append_events(
                sid,
                vec![
                    Event::SessionCreated {
                        session: sid,
                        parent: None,
                        project: None,
                        kind: SessionKind::Project,
                        agent: "build".into(),
                        model: "fake".into(),
                        workdir: "/tmp".into(),
                    },
                    Event::MessageStarted {
                        session: sid,
                        message: MessageId::new(),
                        role: Role::Assistant,
                        agent: None,
                        model: None,
                    },
                ],
            )
            .await
            .unwrap();
    }

    // Quiesce old writer and hand off to new_store.
    let guard = old_store.quiesce_for_handoff(old_owner).await.unwrap();
    let new_owner = OwnerRunId::new();
    let new_store = SessionStore::connect_runtime_handoff(db_str).await.unwrap();
    new_store.claim_runtime_owner(new_owner).unwrap();

    let (s_new, s_old) = UnixStream::pair().unwrap();
    let published = Arc::new(AtomicUsize::new(0));
    let pub_clone = Arc::clone(&published);
    let publisher: EnvelopePublisher = Arc::new(move |envs| {
        pub_clone.fetch_add(envs.len(), Ordering::SeqCst);
    });

    let peers = Arc::new(DrainingPeers::new());
    assert!(peers.peer_for_session(pinned).is_none());
    assert_eq!(peers.pinned_session_count(), 0);
    peers.attach_peer(
        s_new,
        "inst-old".into(),
        "http://127.0.0.1:45555".into(),
        vec![pinned, orphan],
        Vec::new(),
        new_store.clone(),
        Arc::clone(&publisher),
    );

    let cancelled = Arc::new(AtomicUsize::new(0));
    let drain_client = DrainClient::start(
        s_old,
        HashSet::from([pinned, orphan]),
        HashSet::new(),
        Arc::new(TestHandler {
            cancelled: Arc::clone(&cancelled),
        }),
    );
    guard
        .commit(Arc::clone(&drain_client) as Arc<dyn DelegatedWriteTransport>)
        .await;

    // Abort while a delegated request is buffered on the suspended socket.
    let suspended = peers.suspend_for_handoff().await;
    assert_eq!(suspended.len(), 1);
    let rollback = new_store.quiesce_for_handoff(new_owner).await.unwrap();
    {
        let title = Event::SessionTitled {
            session: pinned,
            title: "during abort".into(),
        };
        let write = old_store.append_event(pinned, &title);
        tokio::pin!(write);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut write)
                .await
                .is_err()
        );
        rollback.abort().unwrap();

        peers.attach_inherited(suspended, &new_store, &publisher);
        tokio::time::timeout(Duration::from_secs(2), write)
            .await
            .unwrap()
            .unwrap();
    }
    let handle = peers.peer_for_session(pinned).unwrap();

    // Delegated write from old_store commits in new_store and publishes to EventBus hook.
    let (seq, _) = old_store
        .append_event(
            pinned,
            &Event::SessionTitled {
                session: pinned,
                title: "delegated over uds".into(),
            },
        )
        .await
        .unwrap();
    assert!(seq.0 > 0);
    assert!(published.load(Ordering::SeqCst) >= 1);

    // Control RPC from new -> old works.
    assert!(handle.cancel_session(pinned).await.unwrap());
    assert_eq!(cancelled.load(Ordering::SeqCst), 1);

    // Subagent pin propagation works.
    let child = SessionId::new();
    assert!(!drain_client.is_pinned(child));
    drain_client.pin_sessions(vec![child]).await;
    assert!(drain_client.is_pinned(child));
    assert!(peers.peer_for_session(child).is_some());
    assert_eq!(peers.pinned_session_count(), 3);

    // Unpin pinned & child, then drop drain_client WITHOUT DrainComplete to simulate crash of old!
    drain_client.unpin_sessions(vec![pinned, child]).await;
    assert!(!drain_client.is_pinned(pinned) && drain_client.is_pinned(orphan));
    assert!(peers.peer_for_session(pinned).is_none());
    assert!(peers.peer_for_session(orphan).is_some());

    drop(old_store);
    drop(drain_client);

    // Wait briefly for new's drain reader to detect EOF and close open turn on `orphan`.
    for _ in 0..50 {
        if peers.peer_for_session(orphan).is_none() {
            let proj = new_store.read_projection(orphan).await.unwrap();
            if proj.session.messages.iter().all(|m| m.finish.is_some()) {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(peers.peer_for_session(orphan).is_none());
    assert_eq!(peers.pinned_session_count(), 0);
    let orphan_proj = new_store.read_projection(orphan).await.unwrap();
    assert!(
        orphan_proj
            .session
            .messages
            .iter()
            .all(|m| m.finish.is_some())
    );
}

#[test]
fn protocol_and_capability_negotiation_matrix() {
    // Legacy v1 peer (no min/max) negotiates v1.
    assert_eq!(negotiate_protocol_version(1, None, None), Some(1));
    // Modern v1..=2 peer negotiates highest common (2).
    assert_eq!(negotiate_protocol_version(1, Some(1), Some(2)), Some(2));
    // Future v2..=5 peer still overlaps at 2.
    assert_eq!(negotiate_protocol_version(2, Some(2), Some(5)), Some(2));
    // Future v3..=4 peer has no overlap -> None.
    assert_eq!(negotiate_protocol_version(3, Some(3), Some(4)), None);
    // Legacy v0 peer has no overlap -> None.
    assert_eq!(negotiate_protocol_version(0, None, None), None);

    let caps = negotiate_capabilities(&[
        "update_freeze".into(),
        "future_unknown_cap".into(),
        "tui_web_build_id".into(),
        "update_freeze".into(),
    ]);
    assert_eq!(caps, vec!["update_freeze", "tui_web_build_id"]);
}

#[test]
fn wire_types_tolerate_legacy_and_future_fields() {
    // Legacy v1 HandoffPrepare without new negotiation/migration/web-build fields.
    let legacy_prepare = r#"{
            "type": "handoff_prepare",
            "protocol_version": 1,
            "schema_version": 8,
            "successor_pid": 42,
            "successor_version": "0.64.0",
            "successor_instance_id": "inst-legacy",
            "successor_generation": 2,
            "successor_tui_build_id": "0.64.0-123"
        }"#;
    let parsed: ControlRequest = serde_json::from_str(legacy_prepare).unwrap();
    match parsed {
        ControlRequest::HandoffPrepare {
            protocol_version,
            min_protocol_version,
            max_protocol_version,
            event_codec_version,
            migration_class,
            successor_tui_web_build_id,
            capabilities,
            ..
        } => {
            assert_eq!(protocol_version, 1);
            assert_eq!(min_protocol_version, None);
            assert_eq!(max_protocol_version, None);
            assert_eq!(event_codec_version, 1);
            assert_eq!(migration_class, MigrationCompat::OnlineAdditive);
            assert!(successor_tui_web_build_id.is_empty());
            assert!(capabilities.is_empty());
        }
        other => panic!("unexpected parsed request: {other:?}"),
    }

    // Future peer sending extra unknown fields on HandoffPayload, InheritedDrainPeer,
    // RelayHandoffState, and ControlResponse::Status / HandoffAccepted.
    let future_accepted = r#"{
            "type": "handoff_accepted",
            "fd_kinds": [{"kind": "main_listener"}],
            "payload": {
                "db": "/tmp/a.db",
                "mainUrl": "http://127.0.0.1:1234",
                "oldInstanceId": "inst-1",
                "oldGeneration": 1,
                "drainUrl": "http://127.0.0.1:5678",
                "allowHosts": [],
                "pinnedSessions": [],
                "pinnedPtys": [],
                "relay": {
                    "proxyUrl": "https://relay.example",
                    "transport": "ws",
                    "ephemeral": true,
                    "futureRelayField": 123
                },
                "inheritedPeers": [{
                    "instanceId": "inst-0",
                    "drainUrl": "http://127.0.0.1:5000",
                    "futurePeerField": "ok"
                }],
                "futurePayloadField": true
            },
            "futureAcceptedField": "ignored"
        }"#;
    let accepted: ControlResponse = serde_json::from_str(future_accepted).unwrap();
    match accepted {
        ControlResponse::HandoffAccepted {
            negotiated_protocol_version,
            negotiated_capabilities,
            payload,
            ..
        } => {
            assert_eq!(negotiated_protocol_version, 1);
            assert!(negotiated_capabilities.is_empty());
            assert_eq!(payload.old_event_codec_version, 1);
            assert_eq!(payload.inherited_peers.len(), 1);
            assert!(payload.relay.as_ref().is_some_and(|r| r.ephemeral));
        }
        other => panic!("unexpected response: {other:?}"),
    }

    let legacy_status = r#"{
            "type": "status",
            "pid": 100,
            "instance_id": "inst-s",
            "version": "0.64.0",
            "generation": 3,
            "draining": false,
            "pinned_sessions": 0
        }"#;
    let status: ControlResponse = serde_json::from_str(legacy_status).unwrap();
    match status {
        ControlResponse::Status {
            update_frozen,
            event_codec_version,
            schema_version,
            tui_web_build_id,
            capabilities,
            ..
        } => {
            assert!(!update_frozen);
            assert_eq!(event_codec_version, 1);
            assert_eq!(schema_version, 0);
            assert!(tui_web_build_id.is_empty());
            assert!(capabilities.is_empty());
        }
        other => panic!("unexpected status: {other:?}"),
    }

    // UpdateFreeze default TTL.
    let freeze: ControlRequest = serde_json::from_str(r#"{"type":"update_freeze"}"#).unwrap();
    assert!(matches!(
        freeze,
        ControlRequest::UpdateFreeze {
            ttl_secs: DEFAULT_UPDATE_FREEZE_TTL_SECS
        }
    ));
}

struct UnpinningCancelHandler {
    client: std::sync::OnceLock<Arc<DrainClient>>,
}

impl DrainControlHandler for UnpinningCancelHandler {
    fn cancel_session(&self, session: SessionId) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            if let Some(c) = self.client.get() {
                c.unpin_sessions(vec![session]).await;
            }
            // Deliberately yield/sleep AFTER unpinning the last session so `wait_until_drained`
            // would race ahead and send `DrainComplete` if in-flight control RPCs weren't gated.
            tokio::time::sleep(Duration::from_millis(25)).await;
            true
        })
    }

    fn unpin_and_reload_session(
        &self,
        session: SessionId,
        _force_cancel: bool,
    ) -> BoxFuture<'_, ReloadUnpinResult> {
        Box::pin(async move {
            if let Some(c) = self.client.get() {
                c.unpin_sessions(vec![session]).await;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            ReloadUnpinResult {
                unpinned: true,
                busy: false,
                unpinned_sessions: vec![session],
            }
        })
    }
}

#[tokio::test]
async fn drain_client_flushes_in_flight_cancel_before_drain_complete_and_clean_drain_falls_back() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("drain-race.db");
    let store = SessionStore::connect_runtime(db.to_str().unwrap())
        .await
        .unwrap();
    let publisher: EnvelopePublisher = Arc::new(|_| {});

    // Case 1: cancel_session unpins the last pinned session and pauses before returning.
    // Predecessor MUST flush NewToOldResp(Bool(true)) BEFORE sending DrainComplete.
    let sid = SessionId::new();
    let (s_new, s_old) = UnixStream::pair().unwrap();
    let peers = Arc::new(DrainingPeers::new());
    let handle = peers.attach_peer(
        s_new,
        "inst-race-1".into(),
        "http://127.0.0.1:45556".into(),
        vec![sid],
        Vec::new(),
        store.clone(),
        Arc::clone(&publisher),
    );
    let handler = Arc::new(UnpinningCancelHandler {
        client: std::sync::OnceLock::new(),
    });
    let drain_client = DrainClient::start(
        s_old,
        HashSet::from([sid]),
        HashSet::new(),
        Arc::clone(&handler) as Arc<dyn DrainControlHandler>,
    );
    let _ = handler.client.set(Arc::clone(&drain_client));

    let drain_task = {
        let c = Arc::clone(&drain_client);
        tokio::spawn(async move { c.wait_until_drained().await })
    };

    let cancelled = handle.cancel_session(sid).await.unwrap();
    assert!(
        cancelled,
        "in-flight CancelSession must receive true before DrainComplete"
    );
    tokio::time::timeout(Duration::from_secs(2), drain_task)
        .await
        .unwrap()
        .unwrap();

    // Case 2: Once a peer has cleanly drained, a racing late cancel/reload call on the handle
    // resolves cleanly (Ok(false) / Ok(unpinned=true)) instead of returning an unavailable error.
    let late_cancel = handle.cancel_session(sid).await.unwrap();
    assert!(!late_cancel);
    let late_reload = handle.unpin_and_reload_session(sid, false).await.unwrap();
    assert!(late_reload.unpinned && !late_reload.busy);
}
