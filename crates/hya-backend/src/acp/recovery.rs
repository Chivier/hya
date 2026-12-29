//! A waiting editor owns no daemon turn. Only a separate, targeted command
//! can stop the turn the editor saw when it cancelled its wait.
use super::*;

pub(super) const COMMAND: &str = "hya-stop-turn";

pub(super) fn command() -> AvailableCommand {
    AvailableCommand::new(
        COMMAND,
        "Stop the running turn identified when you cancelled a wait",
    )
    .input(AvailableCommandInput::Unstructured(
        UnstructuredCommandInput::new("turn ID"),
    ))
}

const TAIL_PAGE_SIZE: u32 = 50;

async fn latest_user_message(sdk: &Sdk, session_id: &str) -> Option<String> {
    let mut before: Option<String> = None;
    loop {
        let resp = sdk
            .list_messages_tail(session_id, TAIL_PAGE_SIZE, before.as_deref())
            .await
            .ok()?;
        if let Some(msg) = resp
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User as i32)
        {
            return Some(msg.id.clone());
        }
        let page = resp.page?;
        if !page.has_more || page.next_cursor.is_empty() {
            return None;
        }
        if before.as_deref() == Some(page.next_cursor.as_str()) {
            return None;
        }
        before = Some(page.next_cursor);
    }
}

async fn running_turn(s: &Session) -> Option<String> {
    // Load and idle streaming keep just the latest user message in the mirror.
    // It can be a steer. WaitTurn resolves it to the admitted ID and, unlike
    // session busy or GetTurn, checks that turn's own pending completion.
    let observed = lock(&s.observed)
        .0
        .messages()
        .into_iter()
        .rev()
        .find(|m| m.role == Role::User as i32)
        .map(|m| m.id.clone());
    let sdk = s.sdk();
    let message = match observed {
        Some(id) => id,
        None => latest_user_message(&sdk, &s.id).await?,
    };
    let info = sdk
        .wait_turn(&s.id, &message, Duration::from_millis(1))
        .await
        .ok()?;
    (info.session == s.id && info.state() == TurnState::Running && !info.id.is_empty())
        .then_some(info.id)
}

pub(super) async fn cancelled_wait(s: &Session, client: &Editor, wants: u8) {
    // Feedback is best effort. An unresponsive daemon must not hold up Stop.
    let target = tokio::time::timeout(Duration::from_secs(1), running_turn(s))
        .await
        .ok()
        .flatten();
    if s.is_closed() {
        return;
    }
    let detail = match &target {
        Some(id) => format!(
            "Turn {id} is still running. It may belong to another client. \
             To stop it and its background work, send `/{COMMAND} {id}` here, \
             then resend your message."
        ),
        None => "Other work may still be running. Reload the session to check it \
                 before retrying your message."
            .to_owned(),
    };
    *lock(&s.stop_target) = target;
    let title = "Cancelled only the wait. Your message was not submitted.";
    let update = if wants & 4 != 0 {
        SessionUpdate::Notice(Notice::new(NoticeSeverity::Warning, title).description(detail))
    } else {
        SessionUpdate::AgentMessageChunk(ContentChunk::new(format!("{title} {detail}").into()))
    };
    let _ = s.send(client, update);
}

pub(super) async fn stop(
    s: &Session,
    client: &Editor,
    id: &str,
    cancel: &CancellationToken,
) -> Result<PromptResponse> {
    if lock(&s.stop_target).as_deref() != Some(id) {
        return Err(inv(format!(
            "Use /{COMMAND} with the exact turn ID offered after cancelling a wait in this session."
        )));
    }
    tokio::select! {
        biased;
        () = cancel.cancelled() => return Ok(PromptResponse::new(StopReason::Cancelled)),
        r = s.rebind(false, false) => r?,
    }
    // The owner checks the ID atomically, including during daemon handoff.
    // Never retry the write or fall back to a session-wide cancellation.
    let info = ok(s.sdk().cancel_matching_turn(&s.id, id).await)?;
    let _ = lock(&s.stop_target).take_if(|offered| offered == id);
    let text = if info.state() == TurnState::Cancelled {
        format!("Cancellation requested for turn {id}. Resend your message to continue.")
    } else {
        format!("Turn {id} is no longer current. No other turn was stopped.")
    };
    s.send(
        client,
        SessionUpdate::AgentMessageChunk(ContentChunk::new(text.into())),
    )?;
    Ok(PromptResponse::new(StopReason::EndTurn))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        extract::{Path as RoutePath, Query, State},
        http::StatusCode,
        response::IntoResponse,
        routing::{get, post},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn mock_session(url: &str) -> Session {
        let backend = Arc::new(Backend {
            spec: None,
            url: Mutex::new(url.into()),
            no_follow: AtomicBool::new(true),
        });
        let sdk = Arc::new(Sdk::for_local_daemon(url, "").unwrap());
        Session {
            backend,
            sdk: Mutex::new((url.into(), sdk)),
            id: "S1".into(),
            workdir: "/w".into(),
            observed: Mutex::new((
                SessionMirror::default(),
                Updates("/w".into(), HashMap::new(), HashMap::new()),
            )),
            replayed_users: HashSet::new(),
            active: Mutex::default(),
            interrupted: Mutex::default(),
            closed: AtomicBool::default(),
            steer_order: Mutex::default(),
            steer_wake: Notify::new(),
            idle: Arc::default(),
            seen: AtomicU64::default(),
            plan_operations: false,
            stopping: AtomicBool::default(),
            peers: None,
            config: Mutex::default(),
            commands: Vec::new(),
            stop_target: Mutex::default(),
            _watch: CancellationToken::new().drop_guard(),
        }
    }

    async fn mock_editor() -> (
        Editor,
        tokio::task::JoinHandle<Result<(), agent_client_protocol::Error>>,
    ) {
        let (client, peer) = agent_client_protocol::Channel::duplex();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let handle = tokio::spawn(async move {
            agent_client_protocol::Agent
                .v1()
                .name("recovery-test-editor")
                .on_receive_request(
                    async move |_: InitializeRequest, rp, cx| {
                        let _ = tx.send(cx.clone());
                        rp.respond(InitializeResponse::new(ProtocolVersion::V1))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_to(client)
                .await
        });
        let init = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"protocolVersion": 1}
        });
        peer.tx
            .unbounded_send(agent_client_protocol::TransportFrame::Single(
                serde_json::from_value(init).unwrap(),
            ))
            .unwrap();
        let editor = rx.recv().await.unwrap();
        tokio::spawn(async move {
            let mut peer = peer;
            while peer.rx.next().await.is_some() {}
        });
        (editor, handle)
    }

    async fn serve(app: Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (url, handle)
    }

    #[tokio::test]
    async fn running_turn_falls_back_to_tail_messages_and_walks_before_pages() {
        let app =
            Router::new()
                .route(
                    "/v2/sessions/{id}/messages",
                    get(
                        |RoutePath(id): RoutePath<String>,
                         Query(q): Query<HashMap<String, String>>| async move {
                            assert_eq!(id, "S1");
                            assert_eq!(q.get("tail").map(String::as_str), Some("50"));
                            match q.get("before").map(String::as_str) {
                                None => Json(pb::ListMessagesResponse {
                                    messages: vec![pb::MessageInfo {
                                        id: "A2".into(),
                                        role: Role::Assistant as i32,
                                        ..Default::default()
                                    }],
                                    page: Some(pb::PageInfo {
                                        next_cursor: "cur_older".into(),
                                        has_more: true,
                                    }),
                                }),
                                Some("cur_older") => Json(pb::ListMessagesResponse {
                                    messages: vec![
                                        pb::MessageInfo {
                                            id: "U1".into(),
                                            role: Role::User as i32,
                                            ..Default::default()
                                        },
                                        pb::MessageInfo {
                                            id: "U2".into(),
                                            role: Role::User as i32,
                                            ..Default::default()
                                        },
                                        pb::MessageInfo {
                                            id: "A1".into(),
                                            role: Role::Assistant as i32,
                                            ..Default::default()
                                        },
                                    ],
                                    page: Some(pb::PageInfo {
                                        next_cursor: String::new(),
                                        has_more: false,
                                    }),
                                }),
                                other => panic!("unexpected before cursor: {other:?}"),
                            }
                        },
                    ),
                )
                .route(
                    "/v2/sessions/{id}/turns/{turn}/wait",
                    post(
                        |RoutePath((id, turn)): RoutePath<(String, String)>| async move {
                            assert_eq!(id, "S1");
                            assert_eq!(turn, "U2");
                            Json(pb::TurnInfo {
                                id: "T_RUNNING".into(),
                                session: "S1".into(),
                                state: TurnState::Running as i32,
                                ..Default::default()
                            })
                        },
                    ),
                );
        let (url, server) = serve(app).await;
        let session = mock_session(&url).await;
        assert_eq!(running_turn(&session).await.as_deref(), Some("T_RUNNING"));
        server.abort();
    }

    #[tokio::test]
    async fn running_turn_returns_none_when_tail_has_no_user_message() {
        let app = Router::new().route(
            "/v2/sessions/{id}/messages",
            get(|| async {
                Json(pb::ListMessagesResponse {
                    messages: vec![pb::MessageInfo {
                        id: "A1".into(),
                        role: Role::Assistant as i32,
                        ..Default::default()
                    }],
                    page: Some(pb::PageInfo {
                        next_cursor: String::new(),
                        has_more: false,
                    }),
                })
            }),
        );
        let (url, server) = serve(app).await;
        let session = mock_session(&url).await;
        assert_eq!(running_turn(&session).await, None);
        server.abort();
    }

    #[tokio::test]
    async fn stop_preserves_target_on_cancel_and_transient_error_then_clears_on_ok() {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                "/v2/sessions/{id}/turns/{turn}/cancel",
                post(
                    |State(calls): State<Arc<AtomicUsize>>,
                     RoutePath((id, turn)): RoutePath<(String, String)>| async move {
                        assert_eq!(id, "S1");
                        assert_eq!(turn, "T1");
                        let n = calls.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            (
                                StatusCode::SERVICE_UNAVAILABLE,
                                Json(serde_json::json!({
                                    "error": {"code": "unavailable", "message": "daemon restarting"}
                                })),
                            )
                                .into_response()
                        } else {
                            Json(pb::TurnInfo {
                                id: "T1".into(),
                                session: "S1".into(),
                                state: TurnState::Cancelled as i32,
                                ..Default::default()
                            })
                            .into_response()
                        }
                    },
                ),
            )
            .with_state(calls.clone());

        let (url, server) = serve(app).await;
        let session = mock_session(&url).await;
        *lock(&session.stop_target) = Some("T1".into());
        let (editor, agent_handle) = mock_editor().await;

        // 1. Cancellation before rebind completes preserves stop_target.
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let res = stop(&session, &editor, "T1", &cancelled).await.unwrap();
        assert_eq!(res.stop_reason, StopReason::Cancelled);
        assert_eq!(lock(&session.stop_target).as_deref(), Some("T1"));
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // 2. Transient daemon error from cancel_matching_turn preserves stop_target.
        let active = CancellationToken::new();
        let err = stop(&session, &editor, "T1", &active).await.unwrap_err();
        assert_ne!(err.code, Error::invalid_params().code);
        assert_eq!(lock(&session.stop_target).as_deref(), Some("T1"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // 3. Retry succeeds and clears stop_target.
        let ok_res = stop(&session, &editor, "T1", &active).await.unwrap();
        assert_eq!(ok_res.stop_reason, StopReason::EndTurn);
        assert_eq!(lock(&session.stop_target).as_deref(), None);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // 4. Duplicate stop now fails with -32602 (InvalidParams).
        let dup = stop(&session, &editor, "T1", &active).await.unwrap_err();
        assert_eq!(dup.code, Error::invalid_params().code);

        server.abort();
        agent_handle.abort();
    }
}
