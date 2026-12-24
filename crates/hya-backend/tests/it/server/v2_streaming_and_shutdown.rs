//! Live event streaming, global session-list pushes, safe session deletion,
//! graceful stream shutdown (`serverStopping`), and status-bar stream/read
//! projections (token usage, todo list, manual compaction).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use crate::test_store::TestLog as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use crate::provider_test_support::{FakeProvider, FakeStep};
use async_trait::async_trait;
use axum::http::StatusCode;
use futures::StreamExt;
use hya_api::v2 as pb;
use hya_backend::engine::{EventBus, SessionEngine};
use hya_backend::provider::{
    CompletionRequest, EventStream, Provider, ProviderError, ProviderRouter,
};
use hya_backend::server::{AppState, ShutdownReason, V2Grpc, build, router};
use hya_backend::store::SessionStore;
use hya_backend::tool::PermissionPlane;
use hya_native_v3_wire::domain::{
    Event, FinishReason, MessageId, ModelRef, PartId, Role, SessionId, TokenUsage,
};
use serde_json::{Value, json};
use tokio::sync::{Notify, Semaphore};

use crate::server::harness::{
    GatedProvider, b64_encode, base_state, collect_sse, create_session, create_session_id,
    default_caps, del, get_json, grpc_channel, id_str, ok_get, ok_patch, ok_post, open_sse,
    run_prompt, serve_server, start_turn, state_of, state_with_provider, wait_not_busy, wait_turn,
};
use crate::server::support;

const CHUNKS: [&str; 5] = ["Hello", ", liv", "e str", "eamin", "g!"];

struct StreamingTextProvider {
    fail: Option<String>,
}

#[async_trait]
impl Provider for StreamingTextProvider {
    crate::doubles::provider!("fake", default_caps());
    async fn stream(
        &self,
        _: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        if let Some(message) = &self.fail {
            return Err(ProviderError::HttpStatus {
                status: 400,
                message: message.clone(),
                retry_after: None,
            });
        }
        let part = PartId::new();
        let mut events = vec![crate::events::text_start(session, message, part)];
        events.extend(CHUNKS.iter().map(|c| Event::TextDelta {
            session,
            message,
            part,
            delta: (*c).into(),
        }));
        events.push(crate::events::text_end(session, message, part));
        events.push(crate::events::finished(
            session,
            message,
            Role::Assistant,
            FinishReason::Stop,
        ));
        Ok(Box::pin(futures::stream::iter(events).then(
            |ev| async move {
                tokio::task::yield_now().await;
                Ok(ev)
            },
        )))
    }
}

async fn assistant_message(app: &axum::Router, session: &str) -> Value {
    ok_get(app, &format!("/v2/sessions/{session}/messages")).await["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == json!("ROLE_ASSISTANT"))
        .cloned()
        .expect("assistant")
}

fn events_for<'a>(frames: &'a [Value], assistant: &str) -> Vec<&'a Value> {
    frames
        .iter()
        .filter_map(|f| f.get("event"))
        .filter(|e| {
            e.as_object()
                .into_iter()
                .flat_map(|o| o.values())
                .any(|p| p.get("message") == Some(&json!(assistant)))
        })
        .collect()
}

async fn live_assistant_deltas_stream_over_sse_and_grpc() {
    let state = state_with_provider(StreamingTextProvider { fail: None })
        .await
        .build();
    let app = router(state.clone());
    let session = create_session(&app, &std::env::temp_dir()).await;

    let mut grpc_stream = pb::events_client::EventsClient::new(grpc_channel(state).await)
        .stream_session_events(pb::StreamSessionEventsRequest {
            session: session.clone(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    let count = AtomicUsize::new(0);
    let collector = collect_sse(
        &app,
        &format!("/v2/sessions/{session}/events/stream"),
        move |f| {
            f["event"]["messageFinished"].is_object() && count.fetch_add(1, Ordering::SeqCst) == 1
        },
    )
    .await;

    let turn = start_turn(&app, &session, json!({"prompt": {"text": "stream please"}})).await;
    assert_eq!(
        wait_turn(&app, &session, &turn).await["state"],
        json!("TURN_STATE_FINISHED")
    );

    let frames = collector.await.unwrap();
    let assistant = assistant_message(&app, &session).await;
    let events = events_for(&frames, assistant["id"].as_str().unwrap());

    let finished_at = events
        .iter()
        .position(|e| e["messageFinished"].is_object())
        .unwrap();
    let appended: Vec<(usize, &Value)> = events
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, e)| e["partAppended"].is_object())
        .collect();
    assert!((1..=CHUNKS.len()).contains(&appended.len()));
    assert!(
        appended
            .iter()
            .all(|(i, e)| *i < finished_at && e.get("seq").is_none())
    );
    assert_eq!(
        appended
            .iter()
            .map(|(_, e)| e["partAppended"]["textDelta"].as_str().unwrap())
            .collect::<String>(),
        CHUNKS.concat()
    );

    let durable_part = assistant["parts"][0]["id"].as_str().unwrap();
    assert!(
        appended
            .iter()
            .all(|(_, e)| e["partAppended"]["part"] == json!(durable_part))
    );
    let started: Vec<_> = events
        .iter()
        .filter(|e| e["partStarted"]["part"] == json!(durable_part))
        .collect();
    assert!(
        started.iter().any(|e| e.get("seq").is_none())
            && started.iter().any(|e| e.get("seq").is_some())
    );
    let replaced = events
        .iter()
        .find(|e| e["partReplaced"]["part"] == json!(durable_part))
        .unwrap();
    assert_eq!(
        (
            &replaced["partReplaced"]["text"],
            replaced.get("seq").is_some()
        ),
        (&json!(CHUNKS.concat()), true)
    );
    assert_eq!(
        assistant["parts"][0]["text"]["text"],
        json!(CHUNKS.concat())
    );

    // gRPC stream receives the same live deltas before assistant finish.
    use pb::stream_event::Payload as P;
    let (mut deltas, mut finishes) = (String::new(), 0);
    tokio::time::timeout(Duration::from_secs(5), async {
        while finishes < 2 {
            let Some(pb::stream_frame::Frame::Event(ev)) =
                grpc_stream.next().await.unwrap().unwrap().frame
            else {
                continue;
            };
            match ev.payload {
                Some(P::PartAppended(a)) if ev.seq == 0 => {
                    assert_eq!(finishes, 1);
                    deltas.push_str(&a.text_delta);
                }
                Some(P::MessageFinished(_)) => finishes += 1,
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(deltas, CHUNKS.concat());
}

async fn provider_failure_exposes_error_on_turn_message_stream_and_replay() {
    let app = router(
        state_with_provider(StreamingTextProvider {
            fail: Some("invalid request: prompt rejected by upstream".into()),
        })
        .await
        .build(),
    );
    let session = create_session(&app, &std::env::temp_dir()).await;
    let collector = collect_sse(
        &app,
        &format!("/v2/sessions/{session}/events/stream"),
        |f| f["event"]["messageFinished"]["finish"] == json!("FINISH_REASON_ERROR"),
    )
    .await;

    let turn = start_turn(&app, &session, json!({"prompt": {"text": "fail please"}})).await;
    let waited = wait_turn(&app, &session, &turn).await;
    assert_eq!(
        (&waited["state"], &waited["errorCode"]),
        (&json!("TURN_STATE_FAILED"), &json!("provider_error"))
    );
    assert!(
        waited["errorMessage"]
            .as_str()
            .is_some_and(|t| t.contains("prompt rejected by upstream"))
    );
    assert_eq!(
        ok_get(&app, &format!("/v2/sessions/{session}/turns/{turn}")).await["errorMessage"],
        waited["errorMessage"]
    );

    let assistant = assistant_message(&app, &session).await;
    assert_eq!(
        (
            &assistant["finish"],
            &assistant["error"]["code"],
            &assistant["error"]["message"]
        ),
        (
            &json!("FINISH_REASON_ERROR"),
            &json!("provider_error"),
            &waited["errorMessage"]
        )
    );

    let frames = collector.await.unwrap();
    let assistant_id = assistant["id"].as_str().unwrap();
    let events = events_for(&frames, assistant_id);
    let reported = events
        .iter()
        .position(|e| e["errorReported"].is_object())
        .unwrap();
    let finished = events
        .iter()
        .position(|e| e["messageFinished"].is_object())
        .unwrap();
    assert!(
        reported < finished
            && events[reported]["errorReported"]["errorMessage"] == waited["errorMessage"]
    );
    assert!(
        ok_get(&app, &format!("/v2/sessions/{session}/events")).await["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["errorReported"]["message"] == json!(assistant_id))
    );
}

fn summary(frame: &Value) -> (String, String) {
    if frame.get("resync").is_some() {
        return (String::new(), "resync".into());
    }
    let event = &frame["event"];
    let session = event["session"].as_str().unwrap_or_default().to_owned();
    let key = event
        .as_object()
        .unwrap()
        .keys()
        .find(|k| !matches!(k.as_str(), "seq" | "session" | "timeRecorded"))
        .cloned()
        .unwrap_or_default();
    let kind = if key == "sessionUpdated" {
        let mut parts: Vec<String> = event["sessionUpdated"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(n, v)| match v {
                Value::Bool(b) => format!("{n}={b}"),
                _ => n.clone(),
            })
            .collect();
        parts.sort();
        format!("sessionUpdated.{}", parts.join(","))
    } else {
        key
    };
    (session, kind)
}

async fn global_stream_pushes_root_session_list_and_hides_children_over_sse_and_grpc() {
    let (gate, entered) = (Arc::new(Semaphore::new(0)), Arc::new(Notify::new()));
    let state = state_with_provider(GatedProvider::with_notify(
        Arc::clone(&gate),
        Arc::clone(&entered),
    ))
    .await
    .build();
    let app = router(state.clone());
    let ch = grpc_channel(state).await;
    let mut grpc_events = pb::events_client::EventsClient::new(ch.clone())
        .stream_global_events(pb::StreamGlobalEventsRequest {
            interactions_only: true,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    let mut grpc_sessions = pb::session_client::SessionClient::new(ch);

    let filtered = collect_sse(&app, "/v2/events/stream?interactionsOnly=true", |f| {
        f["event"]["sessionDeleted"].is_object()
    })
    .await;
    let unfiltered = collect_sse(&app, "/v2/events/stream", |f| {
        f["event"]["sessionDeleted"].is_object()
    })
    .await;

    let root = create_session(&app, &std::env::temp_dir()).await;
    let child = create_session_id(
        &app,
        json!({"workdir": std::env::temp_dir().to_string_lossy(), "parent": root}),
    )
    .await;
    for (id, p) in [
        (&root, json!({"title": "Renamed"})),
        (&child, json!({"title": "Child renamed"})),
        (&root, json!({"archived": true})),
        (&root, json!({"archived": false})),
    ] {
        let _ = ok_patch(&app, &format!("/v2/sessions/{id}"), p).await;
    }
    for id in [&child, &root] {
        let notified = entered.notified();
        let turn = start_turn(&app, id, json!({"prompt": {"text": "hi"}})).await;
        tokio::time::timeout(Duration::from_secs(5), notified)
            .await
            .unwrap();
        gate.add_permits(1);
        wait_turn(&app, id, &turn).await;
        wait_not_busy(&app, id).await;
    }
    grpc_sessions
        .delete_session(pb::DeleteSessionRequest {
            session: child.clone(),
        })
        .await
        .unwrap();
    grpc_sessions
        .delete_session(pb::DeleteSessionRequest {
            session: root.clone(),
        })
        .await
        .unwrap();

    // Verify interactionsOnly SSE stream.
    let filtered = filtered.await.unwrap();
    assert!(
        filtered
            .iter()
            .any(|f| f["event"]["projectsUpdated"].is_object())
    );
    let list_frames: Vec<Value> = filtered
        .into_iter()
        .filter(|f| !f["event"]["projectsUpdated"].is_object())
        .collect();
    let rows: Vec<(String, String)> = list_frames.iter().map(summary).collect();
    assert!(rows.iter().all(|(s, k)| *s != child
        && (k.starts_with("sessionStarted")
            || k.starts_with("sessionUpdated")
            || k == "sessionDeleted")));
    let root_kinds: Vec<&str> = rows
        .iter()
        .filter(|(s, _)| *s == root)
        .map(|(_, k)| k.as_str())
        .collect();
    let expected = [
        "sessionStarted",
        "sessionUpdated.title",
        "sessionUpdated.archived=true",
        "sessionUpdated.archived=false",
        "sessionUpdated.busy=true",
        "sessionUpdated.busy=false",
        "sessionDeleted",
    ];
    assert_eq!(root_kinds, expected);
    for frame in &list_frames {
        let ev = &frame["event"];
        let live = ev["sessionDeleted"].is_object() || ev["sessionUpdated"].get("busy").is_some();
        assert_eq!(ev.get("seq").is_none(), live, "{frame}");
    }

    // Verify unfiltered SSE stream has root busy/deleted, no child list frames, and engine traffic.
    let all_rows: Vec<(String, String)> = unfiltered.await.unwrap().iter().map(summary).collect();
    let busy_del = |s: &str| -> Vec<&str> {
        all_rows
            .iter()
            .filter(|(o, k)| {
                o == s && (k.starts_with("sessionUpdated.busy") || k == "sessionDeleted")
            })
            .map(|(_, k)| k.as_str())
            .collect()
    };
    assert_eq!(
        busy_del(&root),
        [
            "sessionUpdated.busy=true",
            "sessionUpdated.busy=false",
            "sessionDeleted"
        ]
    );
    assert!(
        busy_del(&child).is_empty()
            && all_rows
                .iter()
                .any(|(s, k)| *s == root && k == "messageStarted")
    );

    // Verify gRPC interactionsOnly stream matches.
    let mut grpc_rows = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = grpc_events.next().await {
            let Some(pb::stream_frame::Frame::Event(ev)) = frame.unwrap().frame else {
                continue;
            };
            let kind = match &ev.payload {
                Some(pb::stream_event::Payload::SessionStarted(_)) => "sessionStarted".into(),
                Some(pb::stream_event::Payload::SessionUpdated(u)) => {
                    if let Some(b) = u.busy {
                        assert_eq!(ev.seq, 0);
                        format!("sessionUpdated.busy={b}")
                    } else if let Some(a) = u.archived {
                        format!("sessionUpdated.archived={a}")
                    } else if u.title.is_some() {
                        "sessionUpdated.title".into()
                    } else {
                        "sessionUpdated.other".into()
                    }
                }
                Some(pb::stream_event::Payload::SessionDeleted(_)) => {
                    assert_eq!(ev.seq, 0);
                    "sessionDeleted".into()
                }
                Some(pb::stream_event::Payload::ProjectsUpdated(_)) => continue,
                _ => "other".into(),
            };
            let done = kind == "sessionDeleted";
            grpc_rows.push((ev.session, kind));
            if done {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        grpc_rows,
        expected
            .iter()
            .map(|k| (root.clone(), (*k).to_owned()))
            .collect::<Vec<_>>()
    );
}

async fn public_delete(state: AppState, session: SessionId, grpc: bool) -> Result<(), String> {
    if grpc {
        pb::session_client::SessionClient::new(V2Grpc::new(state))
            .delete_session(pb::DeleteSessionRequest {
                session: session.to_string(),
            })
            .await
            .map(|_| ())
            .map_err(|e| {
                assert_eq!(e.code(), tonic::Code::InvalidArgument);
                e.message().to_owned()
            })
    } else {
        let (s, body) = del(&router(state), &format!("/v2/sessions/{session}")).await;
        if s == StatusCode::OK {
            Ok(())
        } else {
            assert_eq!(
                (s, &body["error"]["code"]),
                (StatusCode::BAD_REQUEST, &json!("invalid_argument"))
            );
            Err(id_str(&body["error"]["message"]))
        }
    }
}

async fn delete_session_stops_background_job() {
    let dir = support::tempdir("delete-job");
    let provider = FakeProvider::scripted_turns(vec![
        vec![
            FakeStep::ToolCall {
                name: "bash".into(),
                input: json!({"command": "sleep 30", "background": true}),
            },
            FakeStep::Finish(FinishReason::ToolCalls),
        ],
        vec![
            FakeStep::Text("done".into()),
            FakeStep::Finish(FinishReason::Stop),
        ],
    ]);
    let (state, _, engine) = crate::server::harness::state_with_rules(
        provider,
        crate::common::policy(&["Bash"], &[]),
        dir.clone(),
    )
    .await;
    let state = state.build();
    let app = router(state.clone());
    let id = create_session(&app, &dir).await;
    let keep = create_session(&app, &dir).await;
    run_prompt(&app, &id, "start job").await;
    let session = id.parse().unwrap();
    let hub = engine.job_hub();
    assert_eq!(hub.running(session), 1);
    // An independently assembled engine in the same process and working
    // directory cannot see, wait on, or stop the first engine's job.
    let (_other_state, _, other) = crate::server::harness::state_with_rules(
        FakeProvider::scripted_turns(vec![]),
        crate::common::policy(&["Bash"], &[]),
        dir.clone(),
    )
    .await;
    assert!(other.job_hub().list(session).is_empty());
    other.job_hub().shutdown().await;
    assert_eq!(hub.running(session), 1);
    public_delete(state, session, false).await.unwrap();
    assert!(hub.list(session).is_empty());
    assert!(engine.replay(session).await.unwrap().is_empty());
    let listed = ok_get(&app, "/v2/sessions").await;
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["id"], keep);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A follow prompt settling on background work takes no steer once the daemon
/// shuts down: a steer is refused like a new turn, whether it arrives during
/// the shutdown or was accepted before it and waits for the session.
async fn a_steer_during_shutdown_resumes_no_settling_prompt() {
    let dir = support::tempdir("drain-steer");
    let (gate, entered) = (Arc::new(Semaphore::new(1)), Arc::new(Semaphore::new(0)));
    let store = SessionStore::connect_memory().await.unwrap();
    let (engine, _) = crate::server::harness::engine_on(
        store.clone(),
        GatedProvider::with_entered(Arc::clone(&gate), Arc::clone(&entered)),
        crate::common::policy(&[], &[]),
    );
    let state = state_of(store, Arc::clone(&engine), dir.clone()).build();
    let app = router(state.clone());
    let session = create_session(&app, &dir).await;
    let sid: SessionId = session.parse().unwrap();
    let work = |on: bool| {
        engine.set_transient_state(
            "test/team",
            sid,
            hya_backend::engine::BACKGROUND_WORK_KEY,
            on.then_some(Value::Bool(true)),
        );
    };
    work(true);
    let turn = start_turn(
        &app,
        &session,
        json!({"prompt": {"text": "go"}, "awaitBackgroundWork": true}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while engine.turn_active(sid) || engine.turn_released_at(sid).is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let settling = turn_after(&app, &session, &turn, 100).await;
    assert_eq!(settling["state"], json!("TURN_STATE_RUNNING"), "{settling}");
    let path = format!("/v2/sessions/{session}/turns/{turn}/steer");
    let steer =
        || crate::server::harness::post(&app, &path, json!({"prompt": {"text": "redirect"}}));

    // Another turn holds the session, so an accepted steer waits to resume.
    let held = engine.try_begin_session_turn(sid).await.unwrap();
    let mut accepted = std::pin::pin!(steer());
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut accepted)
            .await
            .is_err(),
        "the steer waits for the session"
    );
    let drain = tokio::spawn({
        let state = state.clone();
        async move { state.stop_for_restart(Duration::from_secs(5)).await }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while engine.draining().is_none() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    drop(held);
    let accepted = tokio::time::timeout(Duration::from_secs(5), accepted)
        .await
        .expect("the accepted steer is answered");
    let during = tokio::time::timeout(Duration::from_secs(5), steer())
        .await
        .expect("a steer is answered");
    work(false);
    drain.await.unwrap().unwrap();
    gate.add_permits(10);
    let busy = (StatusCode::CONFLICT, &json!("session_busy"));
    assert_eq!((during.0, &during.1["error"]["code"]), busy, "{during:?}");
    assert_eq!(
        (accepted.0, &accepted.1["error"]["code"]),
        busy,
        "{accepted:?}"
    );
    assert_eq!(
        entered.available_permits(),
        1,
        "a model request after shutdown"
    );
    let ended = turn_after(&app, &session, &turn, 2_000).await;
    assert_eq!(ended["state"], json!("TURN_STATE_FINISHED"), "{ended}");
    std::fs::remove_dir_all(dir).unwrap();
}

/// Holds a session deletion in its close hook, after deletion stopped the
/// session's writers and before it removes the log, and a steer with the text
/// `redirect` in its user-message hook, inside `SteerTurn` after its entry checks.
/// Signals `stopping` when a stop, such as a deletion, reaches the session's
/// `turn.stop` hooks, and with `hold_stop` holds the first one there, as a
/// bundle's hook can, until `stop_release`.
#[derive(Default)]
struct Held {
    closing: Notify,
    release: Notify,
    steering: Notify,
    steer: Notify,
    stopping: Notify,
    hold_stop: AtomicBool,
    stop_release: Notify,
}

impl hya_backend::engine::NativeHook for Held {
    crate::doubles::hook!("held", SessionClose, MessageUserBefore, TurnStop);
    fn turn_stop<'a>(
        &'a self,
        _: hya_backend::tool::host_runtime::NativeTurnStopInput,
    ) -> futures::future::BoxFuture<'a, Result<bool, hya_backend::tool::host_runtime::HostError>>
    {
        Box::pin(async move {
            self.stopping.notify_one();
            if self.hold_stop.swap(false, Ordering::SeqCst) {
                self.stop_release.notified().await;
            }
            Ok(false)
        })
    }
    fn session_close<'a>(
        &'a self,
        _: hya_backend::tool::host_runtime::NativeSessionCloseInput,
    ) -> futures::future::BoxFuture<'a, Result<(), hya_backend::tool::host_runtime::HostError>>
    {
        Box::pin(async move {
            self.closing.notify_one();
            self.release.notified().await;
            Ok(())
        })
    }
    fn message_user_before<'a>(
        &'a self,
        input: hya_backend::engine::hooks::NativeMessageUserBeforeInput,
    ) -> futures::future::BoxFuture<'a, Result<String, hya_backend::tool::host_runtime::HostError>>
    {
        Box::pin(async move {
            if input.text == "redirect" {
                self.steering.notify_one();
                self.steer.notified().await;
            }
            Ok(input.text)
        })
    }
}

/// What `SteerTurn` answers once the session is being deleted or the daemon
/// shuts down. A recorded key replays its receipt, or conflicts, as in every
/// state. Any other steer is refused like a new turn, also one that passed the
/// entry check and waits inside the running prompt when the stop begins.
async fn a_steer_during_deletion_or_shutdown_answers_a_recorded_key_first() {
    let mut failures = Vec::new();
    for delete in [true, false] {
        let stop = if delete { "delete" } else { "shutdown" };
        let dir = support::tempdir("stop-steer");
        let (gate, entered) = (Arc::new(Semaphore::new(1)), Arc::new(Semaphore::new(0)));
        let store = SessionStore::connect_memory().await.unwrap();
        let (engine, _) = crate::server::harness::engine_on(
            store.clone(),
            GatedProvider::with_entered(Arc::clone(&gate), Arc::clone(&entered)),
            crate::common::policy(&[], &[]),
        );
        let hook = Arc::new(Held::default());
        let engine = Arc::new((*engine).clone().with_hooks(hook.clone()));
        let state = state_of(store, Arc::clone(&engine), dir.clone()).build();
        let app = router(state.clone());
        let session = create_session(&app, &dir).await;
        let sid: SessionId = session.parse().unwrap();
        // A prompt recorded under key K has ended; a second prompt runs.
        let keyed = start_turn(
            &app,
            &session,
            json!({"prompt": {"text": "go"}, "clientMessageId": "K"}),
        )
        .await;
        wait_turn(&app, &session, &keyed).await;
        let running = start_turn(&app, &session, json!({"prompt": {"text": "run"}})).await;
        tokio::time::timeout(Duration::from_secs(5), entered.acquire_many(2))
            .await
            .unwrap()
            .unwrap()
            .forget();
        let steer = |turn: &str, body: Value| {
            let (app, path) = (
                app.clone(),
                format!("/v2/sessions/{session}/turns/{turn}/steer"),
            );
            tokio::spawn(async move { crate::server::harness::post(&app, &path, body).await })
        };
        let held = steer(&running, json!({"prompt": {"text": "redirect"}}));
        tokio::time::timeout(Duration::from_secs(5), hook.steering.notified())
            .await
            .unwrap();
        let deleted = if delete {
            let deleted = tokio::spawn(public_delete(state.clone(), sid, false));
            tokio::time::timeout(Duration::from_secs(5), hook.closing.notified())
                .await
                .unwrap();
            Some(deleted)
        } else {
            state
                .stop_for_restart(Duration::from_secs(5))
                .await
                .unwrap();
            None
        };
        assert!(
            !engine.turn_active(sid),
            "{stop} stopped the running prompt"
        );
        let replay = (StatusCode::OK, json!(["injected", keyed, keyed]));
        let busy = (StatusCode::CONFLICT, json!("session_busy"));
        let rows = [
            (
                "recorded key",
                steer(
                    &keyed,
                    json!({"prompt": {"text": "go"}, "clientMessageId": "K"}),
                ),
                replay,
            ),
            (
                "recorded key, other content",
                steer(
                    &keyed,
                    json!({"prompt": {"text": "other"}, "clientMessageId": "K"}),
                ),
                (StatusCode::BAD_REQUEST, json!("invalid_argument")),
            ),
            (
                "new key",
                steer(
                    &running,
                    json!({"prompt": {"text": "again"}, "clientMessageId": "N"}),
                ),
                busy.clone(),
            ),
        ];
        for (row, answer, want) in rows {
            let (status, body) = answer.await.unwrap();
            let got = if status == StatusCode::OK {
                (
                    status,
                    json!([body["outcome"], body["turnId"], body["messageId"]]),
                )
            } else {
                (status, body["error"]["code"].clone())
            };
            if got != want {
                failures.push(format!("{stop} · {row}: got {got:?}, want {want:?}"));
            }
        }
        hook.steer.notify_one();
        let (status, body) = held.await.unwrap();
        let got = (status, body["error"]["code"].clone());
        if got != busy {
            failures.push(format!(
                "{stop} · held in the running prompt: got {status} {body}, want {busy:?}"
            ));
        }
        if let Some(deleted) = deleted {
            hook.release.notify_one();
            deleted.await.unwrap().unwrap();
        }
        gate.add_permits(10);
        std::fs::remove_dir_all(dir).unwrap();
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A keyed steer that a settling follow prompt resumes, held in its
/// user-message hook while deletion or shutdown begins, is withdrawn: it and
/// the retries of its key during and after the hold answer session_busy, and
/// no steer is written.
async fn a_resumed_steer_held_when_deletion_or_shutdown_begins_is_withdrawn() {
    let mut failures = Vec::new();
    for delete in [true, false] {
        let stop = if delete { "delete" } else { "shutdown" };
        let dir = support::tempdir("held-resume");
        let gate = Arc::new(Semaphore::new(1));
        let store = SessionStore::connect_memory().await.unwrap();
        let (engine, _) = crate::server::harness::engine_on(
            store.clone(),
            GatedProvider::new(Arc::clone(&gate)),
            crate::common::policy(&[], &[]),
        );
        let hook = Arc::new(Held::default());
        let engine = Arc::new((*engine).clone().with_hooks(hook.clone()));
        let state = state_of(store, Arc::clone(&engine), dir.clone()).build();
        let app = router(state.clone());
        let session = create_session(&app, &dir).await;
        let sid: SessionId = session.parse().unwrap();
        let work = |on: bool| {
            engine.set_transient_state(
                "test/team",
                sid,
                hya_backend::engine::BACKGROUND_WORK_KEY,
                on.then_some(Value::Bool(true)),
            );
        };
        work(true);
        let turn = start_turn(
            &app,
            &session,
            json!({"prompt": {"text": "go"}, "awaitBackgroundWork": true}),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while engine.turn_active(sid) || engine.turn_released_at(sid).is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let steer = || {
            let (app, path) = (
                app.clone(),
                format!("/v2/sessions/{session}/turns/{turn}/steer"),
            );
            let body = json!({"prompt": {"text": "redirect"}, "clientMessageId": "K"});
            tokio::spawn(async move { crate::server::harness::post(&app, &path, body).await })
        };
        let first = steer();
        tokio::time::timeout(Duration::from_secs(5), hook.steering.notified())
            .await
            .unwrap();
        assert!(
            engine.turn_active(sid),
            "{stop}: the resume holds the session"
        );
        let stopped = if delete {
            let deleted = tokio::spawn(public_delete(state.clone(), sid, false));
            tokio::time::timeout(Duration::from_secs(5), hook.stopping.notified())
                .await
                .unwrap();
            deleted
        } else {
            let state = state.clone();
            let drain = tokio::spawn(async move {
                state
                    .stop_for_restart(Duration::from_secs(5))
                    .await
                    .map(drop)
                    .map_err(|e| e.to_string())
            });
            tokio::time::timeout(Duration::from_secs(5), async {
                while engine.draining().is_none() {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
            .await
            .unwrap();
            drain
        };
        let during = steer().await.unwrap();
        hook.steer.notify_one();
        let first = tokio::time::timeout(Duration::from_secs(5), first)
            .await
            .expect("the held steer is answered")
            .unwrap();
        if delete {
            // The log still exists while the deletion is held in its close hook.
            tokio::time::timeout(Duration::from_secs(5), hook.closing.notified())
                .await
                .unwrap();
        }
        let after = steer().await.unwrap();
        let written = steer_events(&engine, sid).await;
        if delete {
            hook.release.notify_one();
        }
        stopped.await.unwrap().unwrap();
        work(false);
        gate.add_permits(10);
        let busy = (StatusCode::CONFLICT, json!("session_busy"));
        for (row, (status, body)) in [("first", first), ("during", during), ("after", after)] {
            let got = (status, body["error"]["code"].clone());
            if got != busy {
                failures.push(format!(
                    "{stop} · {row}: got {status} {body}, want {busy:?}"
                ));
            }
        }
        if written != 0 {
            failures.push(format!("{stop}: {written} steer events written"));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The `hya.steer` records and `redirect` user text in the session's log.
async fn steer_events(engine: &SessionEngine, session: SessionId) -> usize {
    engine
        .replay(session)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| match &e.event {
            Event::Extension { bundle, .. } => bundle == "hya.steer",
            Event::TextDelta { delta, .. } => delta == "redirect",
            _ => false,
        })
        .count()
}

/// A keyed steer to a running prompt, held in its user-message hook while a
/// deletion is still in the session's `turn.stop` hooks, is withdrawn: it and
/// the retries of its key during and after the hold answer session_busy, and
/// no steer is written.
async fn a_steer_held_while_deletion_stops_the_turn_is_withdrawn() {
    let dir = support::tempdir("held-delete-steer");
    let (gate, entered) = (Arc::new(Semaphore::new(0)), Arc::new(Semaphore::new(0)));
    let store = SessionStore::connect_memory().await.unwrap();
    let (engine, _) = crate::server::harness::engine_on(
        store.clone(),
        GatedProvider::with_entered(Arc::clone(&gate), Arc::clone(&entered)),
        crate::common::policy(&[], &[]),
    );
    let hook = Arc::new(Held::default());
    let engine = Arc::new((*engine).clone().with_hooks(hook.clone()));
    let state = state_of(store, Arc::clone(&engine), dir.clone()).build();
    let app = router(state.clone());
    let session = create_session(&app, &dir).await;
    let sid: SessionId = session.parse().unwrap();
    let running = start_turn(&app, &session, json!({"prompt": {"text": "run"}})).await;
    tokio::time::timeout(Duration::from_secs(5), entered.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let steer = || {
        let (app, path) = (
            app.clone(),
            format!("/v2/sessions/{session}/turns/{running}/steer"),
        );
        let body = json!({"prompt": {"text": "redirect"}, "clientMessageId": "K"});
        tokio::spawn(async move { crate::server::harness::post(&app, &path, body).await })
    };
    let first = steer();
    tokio::time::timeout(Duration::from_secs(5), hook.steering.notified())
        .await
        .unwrap();
    hook.hold_stop.store(true, Ordering::SeqCst);
    let deleted = tokio::spawn(public_delete(state.clone(), sid, false));
    tokio::time::timeout(Duration::from_secs(5), hook.stopping.notified())
        .await
        .unwrap();
    let during = steer().await.unwrap();
    hook.steer.notify_one();
    let first = tokio::time::timeout(Duration::from_secs(5), first)
        .await
        .expect("the held steer is answered")
        .unwrap();
    let after = steer().await.unwrap();
    let written = steer_events(&engine, sid).await;
    hook.stop_release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), hook.closing.notified())
        .await
        .unwrap();
    hook.release.notify_one();
    deleted.await.unwrap().unwrap();
    gate.add_permits(10);
    let busy = (StatusCode::CONFLICT, json!("session_busy"));
    let mut failures = Vec::new();
    for (row, (status, body)) in [("first", first), ("during", during), ("after", after)] {
        if (status, body["error"]["code"].clone()) != busy {
            failures.push(format!("{row}: got {status} {body}, want {busy:?}"));
        }
    }
    if written != 0 {
        failures.push(format!("{written} steer events written"));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    std::fs::remove_dir_all(dir).unwrap();
}

/// Takes image input on every model but `fake/noimg`; each model request
/// waits for a permit of the gated provider inside.
struct ImageCaps(GatedProvider);

#[async_trait]
impl Provider for ImageCaps {
    fn id(&self) -> &str {
        "fake"
    }
    fn capabilities(&self, m: &ModelRef) -> Option<hya_backend::provider::Capabilities> {
        Some(hya_backend::provider::Capabilities {
            image_input: Some(!m.as_str().ends_with("noimg")),
            ..default_caps()
        })
    }
    async fn stream(
        &self,
        request: CompletionRequest,
        s: SessionId,
        m: MessageId,
    ) -> Result<EventStream, ProviderError> {
        self.0.stream(request, s, m).await
    }
}

/// Refuses turn admission once `refuse` is set, as a bundle's admission hook can.
#[derive(Default)]
struct Admission {
    refuse: AtomicBool,
}

impl hya_backend::engine::NativeHook for Admission {
    crate::doubles::hook!("admission", TurnAdmit);
    fn turn_admit<'a>(
        &'a self,
        _: hya_backend::tool::host_runtime::NativeTurnAdmitInput,
    ) -> futures::future::BoxFuture<
        'a,
        Result<
            hya_backend::tool::host_runtime::NativeTurnAdmitOutcome,
            hya_backend::tool::host_runtime::HostError,
        >,
    > {
        use hya_backend::tool::host_runtime::NativeTurnAdmitOutcome as O;
        Box::pin(async move {
            Ok(if self.refuse.load(Ordering::SeqCst) {
                O::Refuse {
                    reason: "admission closed".into(),
                }
            } else {
                O::Admit
            })
        })
    }
}

/// A retried steer key replays its receipt before any check of state that can
/// change between the two attempts. Each row steers a running prompt with key
/// K, changes one piece of that state, and retries K; the retry must replay
/// the first receipt at once. Only the request's own validation comes first:
/// the same key with other content is `invalid_argument`.
async fn a_recorded_steer_key_replays_before_any_check_of_live_state() {
    const ROWS: [&str; 6] = [
        "model without image input, turn running",
        "model without image input, turn ended",
        "admission hook of a child session refuses",
        "another steer held in its user-message hook",
        "another turn holds the settling prompt's session",
        "same key, other content",
    ];
    let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDRpixel";
    let mut failures = Vec::new();
    for row in ROWS {
        let dir = support::tempdir("steer-key-first");
        let (gate, entered) = (Arc::new(Semaphore::new(0)), Arc::new(Semaphore::new(0)));
        let store = SessionStore::connect_memory().await.unwrap();
        let (engine, _) = crate::server::harness::engine_on(
            store.clone(),
            ImageCaps(GatedProvider::with_entered(
                Arc::clone(&gate),
                Arc::clone(&entered),
            )),
            crate::common::policy(&[], &[]),
        );
        let (admission, held) = (Arc::new(Admission::default()), Arc::new(Held::default()));
        let engine = Arc::new(
            (*engine)
                .clone()
                .with_hooks(admission.clone())
                .with_hooks(held.clone()),
        );
        let state = state_of(store, Arc::clone(&engine), dir.clone()).build();
        let app = router(state.clone());
        let mut session = create_session(&app, &dir).await;
        if row.starts_with("admission") {
            session = create_session_id(
                &app,
                json!({"parent": session, "workdir": dir.to_string_lossy()}),
            )
            .await;
        }
        let sid: SessionId = session.parse().unwrap();
        let settle = row.starts_with("another turn");
        let work = |on: bool| {
            engine.set_transient_state(
                "test/team",
                sid,
                hya_backend::engine::BACKGROUND_WORK_KEY,
                on.then_some(Value::Bool(true)),
            );
        };
        work(settle);
        let turn = start_turn(
            &app,
            &session,
            json!({"prompt": {"text": "run"}, "awaitBackgroundWork": settle}),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(5), entered.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        let path = format!("/v2/sessions/{session}/turns/{turn}/steer");
        let image = json!([{"name": "a.png", "mime": "image/png", "data": b64_encode(png)}]);
        let keyed =
            json!({"prompt": {"text": "look", "attachments": image}, "clientMessageId": "K"});
        let (status, first) = crate::server::harness::post(&app, &path, keyed.clone()).await;
        assert_eq!(status, StatusCode::OK, "{row}: {first}");
        let receipt = json!(["injected", first["turnId"], first["messageId"]]);
        assert_eq!(receipt[0], first["outcome"], "{row}: {first}");
        let mut retry = keyed.clone();
        let mut want = (StatusCode::OK, receipt);
        let mut hold = None;
        let mut redirect = None;
        match row {
            "model without image input, turn running" | "model without image input, turn ended" => {
                ok_patch(
                    &app,
                    &format!("/v2/sessions/{session}"),
                    json!({"model": "fake/noimg"}),
                )
                .await;
                if row.ends_with("ended") {
                    gate.add_permits(10);
                    wait_turn(&app, &session, &turn).await;
                }
            }
            "admission hook of a child session refuses" => {
                admission.refuse.store(true, Ordering::SeqCst);
            }
            "another steer held in its user-message hook" => {
                let (app, path) = (app.clone(), path.clone());
                redirect = Some(tokio::spawn(async move {
                    crate::server::harness::post(
                        &app,
                        &path,
                        json!({"prompt": {"text": "redirect"}}),
                    )
                    .await
                }));
                tokio::time::timeout(Duration::from_secs(5), held.steering.notified())
                    .await
                    .unwrap();
            }
            "another turn holds the settling prompt's session" => {
                gate.add_permits(10);
                tokio::time::timeout(Duration::from_secs(5), async {
                    while engine.turn_active(sid) || engine.turn_released_at(sid).is_none() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .unwrap();
                hold = Some(engine.try_begin_session_turn(sid).await.unwrap());
            }
            _ => {
                retry["prompt"]["text"] = json!("other");
                want = (StatusCode::BAD_REQUEST, json!("invalid_argument"));
            }
        }
        let got = match tokio::time::timeout(
            Duration::from_secs(2),
            crate::server::harness::post(&app, &path, retry),
        )
        .await
        {
            Ok((StatusCode::OK, body)) => (
                StatusCode::OK,
                json!([body["outcome"], body["turnId"], body["messageId"]]),
            ),
            Ok((status, body)) => (status, body["error"]["code"].clone()),
            Err(_) => (StatusCode::REQUEST_TIMEOUT, json!("no answer within 2s")),
        };
        if got != want {
            failures.push(format!("{row}: got {got:?}, want {want:?}"));
        }
        admission.refuse.store(false, Ordering::SeqCst);
        held.steer.notify_one();
        if let Some(redirect) = redirect {
            redirect.await.unwrap();
        }
        drop(hold);
        work(false);
        gate.add_permits(10);
        wait_turn(&app, &session, &turn).await;
        std::fs::remove_dir_all(dir).unwrap();
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A steer keyed K that a settling follow prompt P accepted names that input
/// until it is answered, before it reaches the engine: the same key with
/// another target is `invalid_argument` at once, the same request replays the
/// receipt, and other content is `invalid_argument`. In the first row the
/// steer waits behind another turn that holds the session; in the second the
/// resume holds the session and the steer waits in its user-message hook.
async fn a_steer_key_a_settling_prompt_accepted_names_that_input() {
    const ROWS: [(&str, &str); 2] = [
        ("queued behind another turn", "look"),
        ("held in its user-message hook", "redirect"),
    ];
    let mut failures = Vec::new();
    for (row, text) in ROWS {
        let dir = support::tempdir("settling-key");
        let gate = Arc::new(Semaphore::new(1));
        let store = SessionStore::connect_memory().await.unwrap();
        let (engine, _) = crate::server::harness::engine_on(
            store.clone(),
            GatedProvider::new(Arc::clone(&gate)),
            crate::common::policy(&[], &[]),
        );
        let held = Arc::new(Held::default());
        let engine = Arc::new((*engine).clone().with_hooks(held.clone()));
        let state = state_of(store, Arc::clone(&engine), dir.clone()).build();
        let app = router(state.clone());
        let session = create_session(&app, &dir).await;
        let sid: SessionId = session.parse().unwrap();
        let work = |on: bool| {
            engine.set_transient_state(
                "test/team",
                sid,
                hya_backend::engine::BACKGROUND_WORK_KEY,
                on.then_some(Value::Bool(true)),
            );
        };
        work(true);
        let turn = start_turn(
            &app,
            &session,
            json!({"prompt": {"text": "go"}, "awaitBackgroundWork": true}),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while engine.turn_active(sid) || engine.turn_released_at(sid).is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let hold = if row.starts_with("queued") {
            Some(engine.try_begin_session_turn(sid).await.unwrap())
        } else {
            None
        };
        let steer = |target: &str, text: &str| {
            let (app, path) = (
                app.clone(),
                format!("/v2/sessions/{session}/turns/{target}/steer"),
            );
            let body = json!({"prompt": {"text": text}, "clientMessageId": "K"});
            tokio::spawn(async move { crate::server::harness::post(&app, &path, body).await })
        };
        let answer = |(status, body): (StatusCode, Value)| {
            if status == StatusCode::OK {
                (
                    status,
                    json!([body["outcome"], body["turnId"], body["messageId"]]),
                )
            } else {
                (status, body["error"]["code"].clone())
            }
        };
        let first = steer(&turn, text);
        let other = MessageId::new().to_string();
        let invalid = (StatusCode::BAD_REQUEST, json!("invalid_argument"));
        let mismatch = if hold.is_some() {
            // Until the settlement accepts the first steer, the key names nothing.
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let got = answer(steer(&other, text).await.unwrap());
                    if got.0 != StatusCode::OK {
                        return got;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or((StatusCode::OK, json!("turnMismatch for 5s")))
        } else {
            tokio::time::timeout(Duration::from_secs(5), held.steering.notified())
                .await
                .unwrap();
            answer(steer(&other, text).await.unwrap())
        };
        assert!(!first.is_finished(), "{row}: the first steer waits");
        if mismatch != invalid {
            failures.push(format!(
                "{row} · other target: got {mismatch:?}, want {invalid:?}"
            ));
        }
        let (same, changed) = (steer(&turn, text), steer(&turn, "other"));
        drop(hold);
        held.steer.notify_one();
        let first = answer(first.await.unwrap());
        assert_eq!(first.1[0], json!("injected"), "{row}: {first:?}");
        for (cell, got, want) in [
            ("same request", answer(same.await.unwrap()), first.clone()),
            (
                "other content",
                answer(changed.await.unwrap()),
                invalid.clone(),
            ),
        ] {
            if got != want {
                failures.push(format!("{row} · {cell}: got {got:?}, want {want:?}"));
            }
        }
        work(false);
        gate.add_permits(10);
        wait_turn(&app, &session, &turn).await;
        std::fs::remove_dir_all(dir).unwrap();
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A follow prompt settling on background work takes steers, but not while
/// its session is being deleted: such a steer is refused like a new turn and
/// starts no model request, so nothing is written after the deletion.
async fn a_steer_during_deletion_resumes_no_settling_prompt() {
    let dir = support::tempdir("delete-steer");
    let (gate, entered) = (Arc::new(Semaphore::new(1)), Arc::new(Semaphore::new(0)));
    let store = SessionStore::connect_memory().await.unwrap();
    let (engine, _) = crate::server::harness::engine_on(
        store.clone(),
        GatedProvider::with_entered(Arc::clone(&gate), Arc::clone(&entered)),
        crate::common::policy(&[], &[]),
    );
    let hook = Arc::new(Held::default());
    let engine = Arc::new((*engine).clone().with_hooks(hook.clone()));
    let state = state_of(store, Arc::clone(&engine), dir.clone()).build();
    let app = router(state.clone());
    let session = create_session(&app, &dir).await;
    let sid: SessionId = session.parse().unwrap();
    engine.set_transient_state(
        "test/team",
        sid,
        hya_backend::engine::BACKGROUND_WORK_KEY,
        Some(Value::Bool(true)),
    );
    let turn = start_turn(
        &app,
        &session,
        json!({"prompt": {"text": "go"}, "awaitBackgroundWork": true}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while engine.turn_active(sid) || engine.turn_released_at(sid).is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let settling = turn_after(&app, &session, &turn, 100).await;
    assert_eq!(settling["state"], json!("TURN_STATE_RUNNING"), "{settling}");

    let delete = tokio::spawn(public_delete(state, sid, false));
    tokio::time::timeout(Duration::from_secs(5), hook.closing.notified())
        .await
        .unwrap();
    let steered = crate::server::harness::post(
        &app,
        &format!("/v2/sessions/{session}/turns/{turn}/steer"),
        json!({"prompt": {"text": "redirect"}}),
    )
    .await;
    hook.release.notify_one();
    delete.await.unwrap().unwrap();
    gate.add_permits(10);
    tokio::time::timeout(Duration::from_secs(5), async {
        while engine.turn_active(sid) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        (steered.0, &steered.1["error"]["code"]),
        (StatusCode::CONFLICT, &json!("session_busy")),
        "{steered:?}"
    );
    assert_eq!(
        entered.available_permits(),
        1,
        "a model request after delete"
    );
    assert!(
        !engine.store().session_exists(sid).await.unwrap()
            && engine.replay(sid).await.unwrap().is_empty()
    );
    std::fs::remove_dir_all(dir).unwrap();
}

async fn cancel_turn(app: &axum::Router, session: &str, turn: &str) -> Value {
    ok_post(
        app,
        &format!("/v2/sessions/{session}/turns/{turn}/cancel"),
        json!({"onlyIfCurrent": true}),
    )
    .await
}

async fn turn_after(app: &axum::Router, session: &str, turn: &str, ms: u64) -> Value {
    ok_post(
        app,
        &format!("/v2/sessions/{session}/turns/{turn}/wait?timeoutMs={ms}"),
        Value::Null,
    )
    .await
}

/// Session service work (a title call holds a service lease) keeps a prompt's
/// completion pending after its run ends. An editor's cancel, which only
/// targets the current turn, must end that wait instead of being ignored.
async fn cancel_ends_a_prompt_waiting_for_service_work() {
    let (gate, entered) = (Arc::new(Semaphore::new(0)), Arc::new(Semaphore::new(0)));
    let state = state_with_provider(GatedProvider::with_entered(
        Arc::clone(&gate),
        Arc::clone(&entered),
    ))
    .await
    .build();
    let engine = state.engine.clone();
    let app = router(state);
    let session = create_session(&app, &std::env::temp_dir()).await;
    let sid: SessionId = session.parse().unwrap();
    let turn = start_turn(&app, &session, json!({"prompt": {"text": "hi"}})).await;
    entered.acquire().await.unwrap().forget();
    let lease = engine.acquire_service_lease(sid).await.unwrap();
    gate.add_permits(10);
    tokio::time::timeout(Duration::from_secs(5), async {
        while engine.turn_active(sid) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let pending = turn_after(&app, &session, &turn, 100).await;
    assert_eq!(pending["state"], json!("TURN_STATE_RUNNING"), "{pending}");
    let cancelled = cancel_turn(&app, &session, &turn).await;
    assert_eq!(
        cancelled["state"],
        json!("TURN_STATE_CANCELLED"),
        "{cancelled}"
    );
    let done = turn_after(&app, &session, &turn, 5_000).await;
    assert_eq!(done["state"], json!("TURN_STATE_CANCELLED"), "{done}");
    drop(lease);
}

/// `awaitBackgroundWork` keeps the turn open while a finite background job it
/// started runs; a cancel then ends the turn and stops the job.
async fn awaited_background_job_holds_the_turn_until_cancel_stops_it() {
    let dir = support::tempdir("await-job");
    let job = |text: &str| {
        vec![
            vec![
                FakeStep::ToolCall {
                    name: "bash".into(),
                    input: json!({"command": "sleep 30", "background": true}),
                },
                FakeStep::Finish(FinishReason::ToolCalls),
            ],
            vec![
                FakeStep::Text(text.into()),
                FakeStep::Finish(FinishReason::Stop),
            ],
        ]
    };
    let mut turns = job("plain");
    turns.extend(job("awaiting"));
    let (state, _, engine) = crate::server::harness::state_with_rules(
        FakeProvider::scripted_turns(turns),
        crate::common::policy(&["Bash"], &[]),
        dir.clone(),
    )
    .await;
    let app = router(state.build());
    let hub = engine.job_hub();

    // Without the flag the turn ends with the model's reply.
    let plain = create_session(&app, &dir).await;
    run_prompt(&app, &plain, "start job").await;
    let plain_id = plain.parse().unwrap();
    assert_eq!(hub.running(plain_id), 1);
    hub.stop(
        plain_id,
        None,
        hya_native_v3_wire::domain::JobEndReason::Shutdown,
    )
    .await;

    let session = create_session(&app, &dir).await;
    let sid: SessionId = session.parse().unwrap();
    let turn = start_turn(
        &app,
        &session,
        json!({"prompt": {"text": "start job"}, "awaitBackgroundWork": true}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while hub.running(sid) == 0 || engine.turn_active(sid) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let pending = turn_after(&app, &session, &turn, 300).await;
    assert_eq!(pending["state"], json!("TURN_STATE_RUNNING"), "{pending}");
    let current = ok_get(&app, &format!("/v2/sessions/{session}/turns/{turn}")).await;
    assert_eq!(current["state"], json!("TURN_STATE_RUNNING"), "{current}");
    let busy = start_turn_status(&app, &session).await;
    assert_eq!(busy, StatusCode::CONFLICT);
    let cancelled = cancel_turn(&app, &session, &turn).await;
    assert_eq!(
        cancelled["state"],
        json!("TURN_STATE_CANCELLED"),
        "{cancelled}"
    );
    let done = turn_after(&app, &session, &turn, 5_000).await;
    assert_eq!(done["state"], json!("TURN_STATE_CANCELLED"), "{done}");
    assert_eq!(hub.running(sid), 0);
    assert!(hub.list(sid).iter().all(|j| j.status() == "stopped"));
    std::fs::remove_dir_all(dir).unwrap();
}

/// `awaitBackgroundWork` waits only for work of the turn itself: a session
/// whose subagent sessions are old and idle ends the turn with the model's
/// reply. A subagent the turn creates keeps it open while a turn is requested
/// in the tree (a bundle waking the session), and briefly after that.
async fn awaited_turn_waits_only_for_its_own_child_sessions() {
    let dir = support::tempdir("await-subagent");
    let reply = |text: &str| {
        vec![
            FakeStep::Text(text.into()),
            FakeStep::Finish(FinishReason::Stop),
        ]
    };
    let (state, _, engine) = crate::server::harness::state_with_rules(
        FakeProvider::scripted_turns(vec![reply("one"), reply("two")]),
        crate::common::policy(&[], &[]),
        dir.clone(),
    )
    .await;
    let app = router(state.build());
    let session = create_session(&app, &dir).await;
    let sid: SessionId = session.parse().unwrap();
    let child = |app: axum::Router| {
        let parent = session.clone();
        async move { create_session_id(&app, json!({"parent": parent})).await }
    };
    child(app.clone()).await;
    let awaiting = json!({"prompt": {"text": "go"}, "awaitBackgroundWork": true});

    // An old, idle subagent session costs nothing.
    let started = tokio::time::Instant::now();
    let turn = start_turn(&app, &session, awaiting.clone()).await;
    let done = wait_turn(&app, &session, &turn).await;
    assert_eq!(done["state"], json!("TURN_STATE_FINISHED"), "{done}");
    assert!(
        started.elapsed() < Duration::from_millis(900),
        "{:?}",
        started.elapsed()
    );

    // A subagent created by the turn, then a turn requested on the session.
    let requested = engine.note_bundle_activity(sid);
    let turn = start_turn(&app, &session, awaiting).await;
    child(app.clone()).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while engine.turn_active(sid) || engine.turn_released_at(sid).is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let pending = turn_after(&app, &session, &turn, 800).await;
    assert_eq!(pending["state"], json!("TURN_STATE_RUNNING"), "{pending}");
    let released = tokio::time::Instant::now();
    drop(requested);
    let done = turn_after(&app, &session, &turn, 5_000).await;
    assert_eq!(done["state"], json!("TURN_STATE_FINISHED"), "{done}");
    assert!(
        released.elapsed() >= Duration::from_millis(400),
        "{:?}",
        released.elapsed()
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// A bundle that reports a session's background work
/// (`background_work` transient state, as the multi-agent supervisor does for
/// a team lead's pending wake-up) decides when an awaiting turn ends: `true`
/// holds it past the subagent quiet window, `false` ends it without that window.
async fn awaited_turn_follows_a_bundles_background_work_signal() {
    let dir = support::tempdir("await-signal");
    let reply = |text: &str| {
        vec![
            FakeStep::Text(text.into()),
            FakeStep::Finish(FinishReason::Stop),
        ]
    };
    let (state, _, engine) = crate::server::harness::state_with_rules(
        FakeProvider::scripted_turns(vec![reply("one"), reply("two")]),
        crate::common::policy(&[], &[]),
        dir.clone(),
    )
    .await;
    let app = router(state.build());
    let session = create_session(&app, &dir).await;
    let sid: SessionId = session.parse().unwrap();
    let child = |app: axum::Router| {
        let parent = session.clone();
        async move { create_session_id(&app, json!({"parent": parent})).await }
    };
    let awaiting = json!({"prompt": {"text": "go"}, "awaitBackgroundWork": true});
    let signal = |pending: Option<bool>| {
        engine.set_transient_state(
            "test/team",
            sid,
            hya_backend::engine::BACKGROUND_WORK_KEY,
            pending.map(Value::Bool),
        );
    };
    let settled = || async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while engine.turn_active(sid) || engine.turn_released_at(sid).is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    };

    // Pending work holds the turn well past the quiet window.
    signal(Some(true));
    let turn = start_turn(&app, &session, awaiting.clone()).await;
    child(app.clone()).await;
    settled().await;
    let pending = turn_after(&app, &session, &turn, 1_200).await;
    assert_eq!(pending["state"], json!("TURN_STATE_RUNNING"), "{pending}");
    let cleared = tokio::time::Instant::now();
    signal(Some(false));
    let done = turn_after(&app, &session, &turn, 5_000).await;
    assert_eq!(done["state"], json!("TURN_STATE_FINISHED"), "{done}");
    assert!(
        cleared.elapsed() < Duration::from_millis(300),
        "{:?}",
        cleared.elapsed()
    );

    // No pending work: the turn ends with the last activity in its tree,
    // without the quiet window that applies when no bundle reports.
    let requested = engine.note_bundle_activity(sid);
    let turn = start_turn(&app, &session, awaiting).await;
    child(app.clone()).await;
    settled().await;
    let pending = turn_after(&app, &session, &turn, 300).await;
    assert_eq!(pending["state"], json!("TURN_STATE_RUNNING"), "{pending}");
    let released = tokio::time::Instant::now();
    drop(requested);
    let done = turn_after(&app, &session, &turn, 5_000).await;
    assert_eq!(done["state"], json!("TURN_STATE_FINISHED"), "{done}");
    assert!(
        released.elapsed() < Duration::from_millis(300),
        "{:?}",
        released.elapsed()
    );
    signal(None);
    std::fs::remove_dir_all(dir).unwrap();
}

async fn start_turn_status(app: &axum::Router, session: &str) -> StatusCode {
    crate::server::harness::post(
        app,
        &format!("/v2/sessions/{session}/turns"),
        json!({"prompt": {"text": "next"}}),
    )
    .await
    .0
}

async fn delete_session_settles_inflight_root_turn() {
    for grpc in [false, true] {
        let (gate, entered) = (Arc::new(Semaphore::new(0)), Arc::new(Semaphore::new(0)));
        let state = state_with_provider(GatedProvider::with_entered(
            Arc::clone(&gate),
            Arc::clone(&entered),
        ))
        .await
        .build();
        let engine = state.engine.clone();
        let app = router(state.clone());
        let root: SessionId = create_session(&app, &std::env::temp_dir())
            .await
            .parse()
            .unwrap();
        let _ = start_turn(&app, &root.to_string(), json!({"prompt": {"text": "hi"}})).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !engine.turn_active(root) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        public_delete(state, root, grpc).await.unwrap();
        assert!(!engine.turn_active(root));
        gate.add_permits(10);
        assert!(
            !engine.store().session_exists(root).await.unwrap()
                && engine.replay(root).await.unwrap().is_empty()
        );
    }
}

async fn sse_frames_to_end(stream: &mut axum::body::BodyDataStream) -> Vec<Value> {
    let mut text = String::new();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(bytes)) = stream.next().await {
                text.push_str(&String::from_utf8_lossy(&bytes));
            }
        })
        .await
        .is_ok(),
        "SSE stream did not end: {text}"
    );
    text.lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .filter_map(|d| serde_json::from_str(d.trim()).ok())
        .collect()
}

fn assert_stopping_last(frames: &[Value], reason: &str, label: &str) {
    let last = frames.last().unwrap_or_else(|| panic!("{label}: no frame"));
    assert_eq!(last["event"]["serverStopping"], json!({"reason": reason}));
    assert!(last["event"].get("seq").is_none() && last["event"].get("session").is_none());
    assert_eq!(
        frames
            .iter()
            .filter(|f| f["event"]["serverStopping"].is_object())
            .count(),
        1
    );
}

#[tokio::test]
async fn stalled_request_reads_expire_while_the_server_is_running() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpStream;

    let state = base_state().await.build();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let (addr, server) = serve_server(&build(state), async move { stopped.await.unwrap() }).await;
    let mut preface = TcpStream::connect(addr).await.unwrap();
    preface.write_all(b"PRI *").await.unwrap();
    let mut upload = TcpStream::connect(addr).await.unwrap();
    upload
        .write_all(
            b"POST /v2/sessions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
                     Content-Length: 100\r\nExpect: 100-continue\r\n\r\n",
        )
        .await
        .unwrap();
    let mut ack = [0; 25];
    upload.read_exact(&mut ack).await.unwrap();
    assert_eq!(&ack, b"HTTP/1.1 100 Continue\r\n\r\n");

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut response = String::new();
        preface.read_to_string(&mut response).await.unwrap();
        assert!(response.is_empty());
        upload.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 4"), "{response}");
    })
    .await
    .expect("stalled clients retained their sockets");
    stop.send(()).unwrap();
    server.await.unwrap();
}

async fn shutdown_closes_http_and_grpc_streams_with_reason_and_marks_health_unavailable() {
    let state = base_state().await.build();
    let shutdown = state.streams();
    let app = router(state.clone());
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let streams = shutdown.clone();
    let (addr, server_task) = serve_server(&build(state), async move {
        let _ = stop_rx.await;
        streams.close(ShutdownReason::Stop);
    })
    .await;

    let _ = ok_get(&app, "/v2/health").await;
    let session = create_session(&app, &std::env::temp_dir()).await;
    let mut global = open_sse(&app, "/v2/events/stream").await;
    let mut asks = open_sse(&app, "/v2/events/stream?interactionsOnly=true").await;
    let mut own = open_sse(&app, &format!("/v2/sessions/{session}/events/stream")).await;

    let ch = tonic::transport::Channel::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut client = pb::events_client::EventsClient::new(ch);
    let grpc_global = client
        .stream_global_events(pb::StreamGlobalEventsRequest {
            interactions_only: true,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    let grpc_own = client
        .stream_session_events(pb::StreamSessionEventsRequest {
            session,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();

    assert!(
        tokio::time::timeout(Duration::from_millis(25), global.next())
            .await
            .is_err()
    );
    stop_tx.send(()).unwrap();

    for (label, s) in [
        ("global", &mut global),
        ("interactionsOnly", &mut asks),
        ("session", &mut own),
    ] {
        assert_stopping_last(&sse_frames_to_end(s).await, "stop", label);
    }
    assert_eq!(shutdown.reason(), Some(ShutdownReason::Stop));

    let (status, health) = get_json(&app, "/v2/health").await;
    assert_eq!(
        (status, &health["error"]["code"]),
        (StatusCode::SERVICE_UNAVAILABLE, &json!("unavailable"))
    );
    assert_stopping_last(
        &sse_frames_to_end(&mut open_sse(&app, "/v2/events/stream").await).await,
        "stop",
        "late",
    );

    for (label, mut stream) in [("grpc-global", grpc_global), ("grpc-session", grpc_own)] {
        let mut last = None;
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(frame)) = stream.next().await {
                if let Some(pb::stream_frame::Frame::Event(ev)) = frame.frame {
                    last = ev.payload;
                }
            }
        })
        .await
        .unwrap();
        match last {
            Some(pb::stream_event::Payload::ServerStopping(s)) => {
                assert_eq!(s.reason, "stop", "{label}")
            }
            other => panic!("{label}: last payload {other:?}"),
        }
    }
    tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("graceful shutdown")
        .unwrap();

    // Restart & Signal reasons surface on late streams without full TCP setup.
    for (reason, name) in [
        (ShutdownReason::Restart, "restart"),
        (ShutdownReason::Signal, "signal"),
    ] {
        let s = base_state().await.build();
        s.streams().close(reason);
        let mut late = open_sse(&router(s), "/v2/events/stream").await;
        assert_stopping_last(&sse_frames_to_end(&mut late).await, name, name);
    }
}

async fn shutdown_ends_an_open_grpc_pty_stream() {
    let state = base_state().await.build();
    let streams = state.streams();
    let app = router(state.clone());
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let (addr, server_task) = serve_server(&build(state), async move {
        let _ = stop_rx.await;
        streams.close(ShutdownReason::Stop);
    })
    .await;
    let cwd = support::tempdir("v2-pty-shutdown");
    let id = id_str(&ok_post(&app, "/v2/pty", json!({"shell": "/bin/sh", "cwd": cwd})).await["id"]);
    let ch = tonic::transport::Channel::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let (frames, rx) = tokio::sync::mpsc::channel(1);
    frames
        .send(pb::PtyClientFrame {
            frame: Some(pb::pty_client_frame::Frame::Attach(pb::PtyAttach {
                id: id.clone(),
                ..Default::default()
            })),
        })
        .await
        .unwrap();
    let _out = pb::pty_client::PtyClient::new(ch)
        .stream_pty(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .unwrap();
    stop_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), server_task)
        .await
        .expect("serve() hung on an open StreamPty")
        .unwrap();
    let _ = del(&app, &format!("/v2/pty/{id}")).await;
}

#[tokio::test]
async fn shutdown_ends_grpc_pty_waiting_for_attach() {
    use axum::body::{Body, Bytes};
    use tower::ServiceExt as _;

    let state = base_state().await.build();
    let streams = state.streams();
    let body = Body::from_stream(futures::stream::pending::<Result<Bytes, std::io::Error>>());
    let req = axum::http::Request::post("/hya.v2.Pty/StreamPty")
        .header("content-type", "application/grpc")
        .body(body)
        .unwrap();
    let mut call = Box::pin(V2Grpc::new(state).oneshot(req));
    // Poll the RPC to its first frame wait before closing the server streams.
    assert!(futures::poll!(&mut call).is_pending());
    streams.close(ShutdownReason::Stop);
    let response = tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .expect("StreamPty hung waiting for attach during shutdown")
        .unwrap();
    let status = tonic::Status::from_header_map(response.headers()).unwrap();
    assert_eq!(status.code(), tonic::Code::Unavailable);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn shutdown_cancels_grpc_pty_input_blocked_on_stdin() {
    use pb::{pty_client_frame::Frame as In, pty_server_frame::Frame as Out};
    use std::os::fd::AsRawFd as _;

    let state = base_state().await.build();
    let streams = state.streams();
    let app = router(state.clone());
    let (stop, stopping) = tokio::sync::oneshot::channel::<()>();
    let (addr, mut server_task) = serve_server(&build(state), async move {
        let _ = stopping.await;
        streams.close(ShutdownReason::Stop);
    })
    .await;
    let cwd = support::tempdir("v2-pty-blocked-stdin");
    let id = id_str(&ok_post(&app, "/v2/pty", json!({"shell": "/bin/sh", "cwd": cwd})).await["id"]);
    let channel = tonic::transport::Channel::from_shared(format!("http://{addr}"))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let (frames, rx) = tokio::sync::mpsc::channel(2);
    let frame = |f| pb::PtyClientFrame { frame: Some(f) };
    frames
        .send(frame(In::Attach(pb::PtyAttach {
            id: id.clone(),
            ..Default::default()
        })))
        .await
        .unwrap();
    let mut out = pb::pty_client::PtyClient::new(channel)
        .stream_pty(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .unwrap()
        .into_inner();
    frames
        .send(frame(In::Input(b"echo $$; exec sleep 60\n".to_vec())))
        .await
        .unwrap();
    let pid = tokio::time::timeout(Duration::from_secs(5), async {
        let mut line = Vec::new();
        while !line.ends_with(b"\n") {
            if let Some(Out::Output(data)) = out.message().await.unwrap().unwrap().frame {
                line.extend(data);
            }
        }
        String::from_utf8(line)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap()
    })
    .await
    .unwrap();
    // Keep the pipe full even if shutdown kills the shell group before the RPC wakes.
    let stdin = std::fs::File::open(format!("/proc/{pid}/fd/0")).unwrap();
    let fd = stdin.as_raw_fd();
    // SAFETY: fd refers to the open read end of the shell's stdin pipe.
    let capacity = unsafe { libc::fcntl(fd, libc::F_GETPIPE_SZ) };
    assert!(capacity > 0);
    frames
        .send(frame(In::Input(vec![
            b'x';
            2 * usize::try_from(capacity).unwrap()
        ])))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let mut queued: libc::c_int = 0;
            // SAFETY: FIONREAD writes the queued byte count into queued.
            assert_eq!(unsafe { libc::ioctl(fd, libc::FIONREAD, &mut queued) }, 0);
            if queued == capacity {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the gRPC input must fill the shell's stdin pipe before shutdown");

    let reader = tokio::spawn(async move { while let Some(Ok(_)) = out.next().await {} });
    stop.send(()).unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(5), &mut server_task).await;
    drop(stdin);
    let _ = del(&app, &format!("/v2/pty/{id}")).await;
    drop(frames);
    reader.abort();
    if stopped.is_err() {
        server_task.abort();
    }
    stopped
        .expect("serve() hung on a StreamPty blocked writing stdin")
        .unwrap();
}

async fn status_state(provider: FakeProvider, workdir: std::path::PathBuf) -> AppState {
    let (perm, _) = PermissionPlane::new(crate::common::policy(&["Read"], &[]));
    let store = SessionStore::connect_memory().await.unwrap();
    let engine = Arc::new(SessionEngine::new(
        store.clone(),
        Arc::new(ProviderRouter::new().with(Arc::new(provider))),
        support::test_runtime(support::hashline_tools()),
        perm,
        EventBus::default(),
    ));
    state_of(store.clone(), engine, workdir).build()
}

#[tokio::test(flavor = "multi_thread")]
async fn v2_session_cost_updates_cached_ancestor_from_grandchild() {
    let dir = support::tempdir("status-cost");
    let store = SessionStore::connect_memory().await.unwrap();
    let bus = EventBus::default();
    let (perm, _) = PermissionPlane::new(crate::common::policy(&["Read"], &[]));
    let engine = Arc::new(SessionEngine::new(
        store.clone(),
        FakeProvider::scripted_turns(vec![]).router(),
        support::test_runtime(support::hashline_tools()),
        perm,
        bus.clone(),
    ));
    let app = router(state_of(store.clone(), engine, dir.clone()).build());
    let root = create_session(&app, &dir).await;
    let child = create_session_id(&app, json!({"parent": root, "workdir": dir})).await;
    let leaf = create_session_id(&app, json!({"parent": child, "workdir": dir})).await;
    let root_path = format!("/v2/sessions/{root}");
    let before = ok_get(&app, &root_path).await;
    assert!(before.get("totalCost").is_none());
    let mut collector = None;
    for (id, cost) in [(&child, None), (&leaf, Some(0.125))] {
        // Subscribe after the child's event so only the grandchild can trigger
        // the ancestor's live refresh.
        if id == &leaf {
            collector = Some(
                collect_sse(
                    &app,
                    &format!("{root_path}/events/stream?includeDescendants=true"),
                    |f| f["event"].get("sessionCostChanged").is_some(),
                )
                .await,
            );
        }
        let session = id.parse().unwrap();
        let envelopes = store
            .append_batch_ok(
                session,
                vec![Event::UsageRecorded {
                    session,
                    message: None,
                    step: None,
                    purpose: hya_native_v3_wire::domain::UsagePurpose::Title,
                    model: ModelRef::new("fake"),
                    tokens: TokenUsage {
                        input: 100,
                        ..Default::default()
                    },
                    cost,
                }],
            )
            .await;
        for envelope in envelopes {
            bus.publish(envelope);
        }
    }
    let frames = collector.expect("leaf collector").await.unwrap();
    let events = frame_events(&frames);
    assert!(
        events
            .iter()
            .any(|e| e["session"] == root && e.get("sessionCostChanged").is_some()),
        "{frames:?}"
    );
    assert!(of_kind(events, "tokensRecorded").is_empty());
    let after = ok_get(&app, &root_path).await;
    assert_eq!(after["lastSeq"], before["lastSeq"]);
    assert!(after.get("ownCost").is_none());
    assert_eq!(
        after["totalCost"],
        json!({"amount": 0.125, "partial": true})
    );
    let leaf_path = format!("/v2/sessions/{leaf}");
    assert_eq!(
        ok_get(&app, &leaf_path).await["ownCost"],
        json!({"amount": 0.125})
    );
    let events = ok_get(&app, &format!("{leaf_path}/events")).await;
    assert_eq!(
        of_kind(
            events["events"].as_array().unwrap().clone(),
            "tokensRecorded"
        )[0]["cost"],
        0.125
    );
}

fn second_stop() -> impl Fn(&Value) -> bool + Send + 'static {
    let stops = AtomicUsize::new(0);
    move |f| {
        f["event"]["messageFinished"]["finish"] == json!("FINISH_REASON_STOP")
            && stops.fetch_add(1, Ordering::SeqCst) == 1
    }
}

fn of_kind(events: impl IntoIterator<Item = Value>, kind: &str) -> Vec<Value> {
    events
        .into_iter()
        .filter_map(|e| e.get(kind).cloned())
        .collect()
}

fn frame_events(frames: &[Value]) -> Vec<Value> {
    frames
        .iter()
        .filter_map(|f| f.get("event").cloned())
        .collect()
}

async fn message_and_session_usage_fold_from_recorded_rounds() {
    let dir = support::tempdir("status-usage");
    std::fs::write(dir.join("a.txt"), "a").unwrap();
    let usage = |input, cache_read, cache_write, output| TokenUsage {
        input,
        output,
        reasoning: 0,
        cache_read,
        cache_write,
        reasoning_unknown: true,
    };
    let provider = FakeProvider::scripted_turns(vec![
        vec![
            FakeStep::tool("read", json!({"path": dir.join("a.txt")})),
            FakeStep::Usage(usage(100, 1000, 50, 20)),
            FakeStep::Finish(FinishReason::ToolCalls),
        ],
        vec![
            FakeStep::Text("done".into()),
            FakeStep::Usage(usage(30, 1150, 0, 10)),
            FakeStep::Finish(FinishReason::Stop),
        ],
    ]);
    let state = status_state(provider, dir.clone()).await;
    let app = router(state.clone());
    let session = create_session(&app, &dir).await;
    let collector = collect_sse(
        &app,
        &format!("/v2/sessions/{session}/events/stream"),
        second_stop(),
    )
    .await;
    run_prompt(&app, &session, "read it").await;

    let assistant = assistant_message(&app, &session).await;
    assert_eq!(
        assistant["usage"],
        json!({"input": "130", "output": "30", "cacheRead": "2150", "cacheWrite": "50", "reasoningUnknown": true})
    );
    assert_eq!(
        assistant["roundUsage"],
        json!({"input": "30", "output": "10", "cacheRead": "1150", "reasoningUnknown": true})
    );
    assert_eq!(
        ok_get(&app, &format!("/v2/sessions/{session}")).await["usage"],
        assistant["usage"]
    );
    let message_id = id_str(&assistant["id"]);

    let expected = vec![
        json!({"message": message_id, "model": "fake", "usage": {"input": "100", "output": "20", "cacheRead": "1000", "cacheWrite": "50", "reasoningUnknown": true}}),
        json!({"message": message_id, "model": "fake", "usage": {"input": "30", "output": "10", "cacheRead": "1150", "reasoningUnknown": true}}),
    ];
    assert_eq!(
        of_kind(frame_events(&collector.await.unwrap()), "tokensRecorded"),
        expected
    );
    assert_eq!(
        of_kind(
            ok_get(&app, &format!("/v2/sessions/{session}/events")).await["events"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
            "tokensRecorded"
        ),
        expected
    );

    let msgs = pb::messages_client::MessagesClient::new(grpc_channel(state).await)
        .list_messages(pb::ListMessagesRequest {
            session,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    let round = msgs
        .messages
        .iter()
        .find(|m| m.id == message_id)
        .unwrap()
        .round_usage
        .unwrap();
    assert_eq!(
        (round.input, round.cache_read, round.cache_write),
        (30, 1150, 0)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

async fn todo_tool_calls_stream_and_fold_into_todo_read() {
    let dir = support::tempdir("status-todo");
    let provider = FakeProvider::scripted_turns(vec![
        FakeStep::tool_round(
            "todo",
            json!({"ops": [{"op": "add", "content": "first"}, {"op": "add", "content": "second"}]}),
        ),
        FakeStep::tool_round(
            "todo",
            json!({"ops": [{"op": "status", "id": "1", "status": "in_progress"}]}),
        ),
        FakeStep::tool_round("todo", json!({"ops": []})),
        FakeStep::text_round("planned"),
    ]);
    let state = status_state(provider, dir.clone()).await;
    let app = router(state.clone());
    let session = create_session(&app, &dir).await;
    let collector = collect_sse(
        &app,
        &format!("/v2/sessions/{session}/events/stream"),
        second_stop(),
    )
    .await;
    run_prompt(&app, &session, "plan it").await;

    let added = json!({"items": [{"id": "1", "content": "first", "status": "TODO_STATUS_PENDING"}, {"id": "2", "content": "second", "status": "TODO_STATUS_PENDING"}]});
    let started = json!({"items": [{"id": "1", "content": "first", "status": "TODO_STATUS_IN_PROGRESS"}, {"id": "2", "content": "second", "status": "TODO_STATUS_PENDING"}]});
    assert_eq!(
        of_kind(frame_events(&collector.await.unwrap()), "todoUpdated"),
        vec![added.clone(), started.clone()]
    );
    assert_eq!(
        of_kind(
            ok_get(&app, &format!("/v2/sessions/{session}/events")).await["events"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
            "todoUpdated"
        ),
        vec![added, started.clone()]
    );
    assert_eq!(
        ok_get(&app, &format!("/v2/sessions/{session}/todo")).await,
        started
    );

    let listed = pb::messages_client::MessagesClient::new(grpc_channel(state).await)
        .get_session_todo(pb::GetSessionTodoRequest { session })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        (listed.items.len(), listed.items[0].status),
        (2, pb::TodoStatus::InProgress as i32)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

async fn manual_compaction_streams_and_records_over_http_and_grpc() {
    let dir = support::tempdir("status-compact");
    let provider = FakeProvider::scripted_turns(
        ["one", "two", "summary-1", "three", "summary-2"]
            .into_iter()
            .map(FakeStep::text_round)
            .collect(),
    );
    let state = status_state(provider, dir.clone()).await;
    let app = router(state.clone());
    let session = create_session(&app, &dir).await;
    run_prompt(&app, &session, "first").await;
    run_prompt(&app, &session, "second").await;

    let events = ok_get(&app, &format!("/v2/sessions/{session}/events")).await;
    let cutoff = &events["events"].as_array().unwrap().last().unwrap()["seq"];
    let collector = collect_sse(
        &app,
        &format!("/v2/sessions/{session}/events/stream"),
        |f| f["event"]["compactionApplied"].is_object(),
    )
    .await;
    assert_eq!(
        ok_post(&app, &format!("/v2/sessions/{session}/compact"), json!({})).await["strategy"],
        json!("rewrite")
    );

    let applied = of_kind(frame_events(&collector.await.unwrap()), "compactionApplied");
    assert_eq!(applied.len(), 1);
    assert_eq!(
        (
            &applied[0]["strategy"],
            &applied[0]["manual"],
            &applied[0]["foldedCount"]
        ),
        (&json!("rewrite"), &json!(true), &json!(2))
    );
    let summary_msg = ok_get(&app, &format!("/v2/sessions/{session}/messages")).await["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == json!("ROLE_SYSTEM"))
        .cloned()
        .unwrap();
    assert_eq!(applied[0]["message"], summary_msg["id"]);
    assert_eq!(
        of_kind(
            ok_get(&app, &format!("/v2/sessions/{session}/events")).await["events"]
                .as_array()
                .cloned()
                .unwrap_or_default(),
            "compactionApplied"
        ),
        applied
    );

    // The new summary sits between two turns that both started before the cutoff.
    let fork = ok_post(
        &app,
        &format!("/v2/sessions/{session}/fork"),
        json!({"untilSeq": cutoff}),
    )
    .await;
    let fork_id = id_str(&fork["session"]["id"]);
    let copied = ok_get(&app, &format!("/v2/sessions/{fork_id}/messages")).await;
    assert_eq!(
        copied["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| id_str(&m["role"]))
            .collect::<Vec<_>>(),
        ["ROLE_USER", "ROLE_ASSISTANT", "ROLE_USER", "ROLE_ASSISTANT"]
    );

    // gRPC CompactSession reports the same record.
    run_prompt(&app, &session, "third").await;
    let ch = grpc_channel(state).await;
    let mut events = pb::events_client::EventsClient::new(ch.clone())
        .stream_session_events(pb::StreamSessionEventsRequest {
            session: session.clone(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    pb::session_client::SessionClient::new(ch)
        .compact_session(pb::CompactSessionRequest {
            session,
            ..Default::default()
        })
        .await
        .unwrap();
    let applied = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = events.next().await {
            if let Some(pb::stream_frame::Frame::Event(e)) = frame.unwrap().frame
                && let Some(pb::stream_event::Payload::CompactionApplied(a)) = e.payload
            {
                return a;
            }
        }
        panic!("stream ended")
    })
    .await
    .unwrap();
    assert!(applied.manual && applied.strategy == "rewrite");
    let _ = std::fs::remove_dir_all(&dir);
}

// Consolidated scenario suites.
#[tokio::test]
async fn v2_streaming_and_shutdown_suite_1() {
    live_assistant_deltas_stream_over_sse_and_grpc().await;
    provider_failure_exposes_error_on_turn_message_stream_and_replay().await;
    global_stream_pushes_root_session_list_and_hides_children_over_sse_and_grpc().await;
    delete_session_settles_inflight_root_turn().await;
    delete_session_stops_background_job().await;
    a_steer_during_deletion_resumes_no_settling_prompt().await;
    a_steer_during_shutdown_resumes_no_settling_prompt().await;
    a_steer_during_deletion_or_shutdown_answers_a_recorded_key_first().await;
    a_resumed_steer_held_when_deletion_or_shutdown_begins_is_withdrawn().await;
    a_steer_held_while_deletion_stops_the_turn_is_withdrawn().await;
    a_recorded_steer_key_replays_before_any_check_of_live_state().await;
    a_steer_key_a_settling_prompt_accepted_names_that_input().await;
    cancel_ends_a_prompt_waiting_for_service_work().await;
    awaited_background_job_holds_the_turn_until_cancel_stops_it().await;
    awaited_turn_waits_only_for_its_own_child_sessions().await;
    awaited_turn_follows_a_bundles_background_work_signal().await;
}

#[tokio::test]
async fn v2_streaming_and_shutdown_suite_2() {
    shutdown_closes_http_and_grpc_streams_with_reason_and_marks_health_unavailable().await;
    shutdown_ends_an_open_grpc_pty_stream().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn v2_streaming_and_shutdown_suite_3() {
    message_and_session_usage_fold_from_recorded_rounds().await;
    todo_tool_calls_stream_and_fold_into_todo_read().await;
    manual_compaction_streams_and_records_over_http_and_grpc().await;
}
