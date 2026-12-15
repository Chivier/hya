//! Interactions, permission modes, saved permission rules, tool-part &
//! member-lifecycle wire contract, and prompt image attachments over HTTP/gRPC.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use futures::future::BoxFuture;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::provider_test_support::{FakeProvider, FakeStep};
use async_trait::async_trait;
use axum::http::StatusCode;
use futures::StreamExt;
use hya_api::v2 as pb;
use hya_backend::engine::{EventBus, SessionEngine};
use hya_backend::provider::{
    Capabilities, CompletionRequest, EventStream, Provider, ProviderError, ProviderRouter,
};
use hya_backend::server::router;
use hya_backend::store::{SavedPermission, SessionStore};
use hya_backend::tool::interaction::{
    InteractionError, QuestionAnswer, QuestionInfo, QuestionKind, QuestionOption, QuestionPrompt,
    QuestionRequest,
};
use hya_backend::tool::permission::{
    Action, AskRequest, Decision, GrantScope, Invocation, Mode, RememberScope, Resource,
};
use hya_backend::tool::{PermissionPlane, PermissionPolicy, PermissionRuleSpec};
use hya_native_v3_wire::domain::{
    Envelope, Event, FinishReason, MemberId, Message, MessageId, ModelRef, Part,
    PermissionRequestId, QuestionRequestId, Role, SessionId, ToolCallId,
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::server::harness::{
    assert_bad, assert_err, b64_encode, base_state, collect_sse, create_session, create_session_id,
    grpc_channel, grpc_code, grpc_json, id_str, ok_del, ok_get, ok_patch, ok_post, open_sse, patch,
    post, sse_frames_until_stream, start_turn, state_of, state_with_rules, wait_not_busy,
    wait_turn,
};
use crate::server::support;

fn bash_ask(
    id: PermissionRequestId,
    session: SessionId,
    cmd: &str,
    msg: Option<MessageId>,
    call: Option<ToolCallId>,
) -> (AskRequest, oneshot::Receiver<Decision>) {
    let (reply, rx) = oneshot::channel();
    (
        AskRequest {
            expires_after: None,
            id,
            session: Some(session),
            message_id: msg,
            call_id: call,
            action: Action::Bash,
            resource: Resource::Command(cmd.into()),
            remember: RememberScope {
                pattern: cmd.into(),
                scope: Some(GrantScope::Project("prj_test".into())),
                session_root: false,
            },
            reply,
        },
        rx,
    )
}

fn select_question(
    id: QuestionRequestId,
    session: SessionId,
) -> (
    QuestionRequest,
    oneshot::Receiver<Result<Vec<QuestionAnswer>, InteractionError>>,
) {
    let info = QuestionInfo {
        question: "Which branch?".into(),
        header: "Branch".into(),
        options: vec![
            QuestionOption {
                label: "main".into(),
                description: "the default branch".into(),
            },
            QuestionOption {
                label: "dev".into(),
                description: String::new(),
            },
        ],
        multiple: true,
        custom: Some(false),
    };
    let kind = QuestionKind::Select {
        options: vec!["main".into(), "dev".into()],
        allow_custom: false,
    };
    let (tx, rx) = oneshot::channel();
    (
        QuestionRequest {
            id,
            session: Some(session),
            prompt: "Which branch?".into(),
            info: info.clone(),
            kind: kind.clone(),
            questions: vec![QuestionPrompt::new(info, kind)],
            reply: hya_backend::tool::QuestionReply::Many(tx),
        },
        rx,
    )
}

// ---- Interactions & Filtering ----

async fn permission_and_question_asks_stream_list_and_resolve_over_http_and_grpc() {
    let (ask_tx, ask_rx) = mpsc::unbounded_channel();
    let (q_tx, q_rx) = mpsc::unbounded_channel();
    let state = base_state()
        .await
        .with_permission_requests(ask_rx)
        .with_question_requests(q_rx)
        .build();
    let app = router(state.clone());
    let mut grpc = pb::interactions_client::InteractionsClient::new(grpc_channel(state).await);

    // 1. Permission ask streams, matches HTTP & gRPC listings, and "always" persists a saved rule.
    let ask_frames = collect_sse(&app, "/v2/events/stream", |f| {
        f["event"]["permissionRequested"].is_object()
    })
    .await;
    let (perm_id, session, message, call) = (
        PermissionRequestId::new(),
        SessionId::new(),
        MessageId::new(),
        ToolCallId::new(),
    );
    let (req, reply_rx) = bash_ask(
        perm_id,
        session,
        "printf hi > file",
        Some(message),
        Some(call),
    );
    ask_tx.send(req).unwrap();

    let frames = ask_frames.await.unwrap();
    let ev = frames
        .iter()
        .map(|f| &f["event"])
        .find(|e| e["permissionRequested"].is_object())
        .unwrap();
    assert!(ev.get("seq").is_none());
    let expected_perm = json!({
        "id": perm_id.to_string(), "session": session.to_string(),
        "type": "INTERACTION_TYPE_PERMISSION", "title": "bash printf hi > file",
        "payload": { "action": "bash", "resource": "printf hi > file", "always": ["printf hi > file"], "messageId": message.to_string(), "callId": call.to_string() },
    });
    assert_eq!(ev["permissionRequested"]["interaction"], expected_perm);
    assert_eq!(
        ok_get(&app, &format!("/v2/interactions?session={session}")).await["interactions"],
        json!([expected_perm])
    );
    assert_eq!(
        ok_get(&app, "/v2/interactions").await["interactions"][0]["id"],
        json!(perm_id.to_string())
    );
    assert!(
        ok_get(&app, "/v2/interactions?type=INTERACTION_TYPE_QUESTION")
            .await
            .get("interactions")
            .is_none()
    );
    assert_eq!(
        grpc_json(
            grpc.list_interactions(pb::ListInteractionsRequest::default())
                .await
        )["interactions"],
        json!([expected_perm])
    );

    let resolved_perm = collect_sse(&app, "/v2/events/stream", |f| {
        f["event"]["interactionResolved"].is_object()
    })
    .await;
    assert_eq!(
        ok_post(
            &app,
            &format!("/v2/interactions/{perm_id}/respond"),
            json!({"permission": {"allowed": true, "persist": true}})
        )
        .await["applied"],
        json!(true)
    );
    let _ = reply_rx.await;
    assert!(
        resolved_perm
            .await
            .unwrap()
            .iter()
            .any(|f| f["event"]["interactionResolved"]["request"] == json!(perm_id.to_string()))
    );
    assert!(
        ok_get(&app, "/v2/permissions/rules").await["rules"]
            .as_array()
            .is_some_and(|r| !r.is_empty())
    );

    // 2. Question ask streams with options/header, matches HTTP & gRPC listing, and reject resolves.
    let q_frames = collect_sse(&app, "/v2/events/stream", |f| {
        f["event"]["questionRequested"].is_object()
    })
    .await;
    let q_id = QuestionRequestId::new();
    let (q_req, _q_rx) = select_question(q_id, session);
    q_tx.send(q_req).unwrap();
    let streamed = q_frames
        .await
        .unwrap()
        .into_iter()
        .find_map(|f| {
            f["event"]["questionRequested"]["interaction"]
                .as_object()
                .cloned()
                .map(Value::Object)
        })
        .unwrap();
    assert_eq!(
        (&streamed["options"], &streamed["detail"]),
        (&json!(["main", "dev"]), &json!("Branch"))
    );
    assert_eq!(
        ok_get(&app, "/v2/interactions?type=INTERACTION_TYPE_QUESTION").await["interactions"][0],
        streamed
    );
    let grpc_q = &grpc
        .list_interactions(pb::ListInteractionsRequest::default())
        .await
        .unwrap()
        .into_inner()
        .interactions[0];
    assert_eq!(
        (grpc_q.id.as_str(), grpc_q.detail.as_str()),
        (q_id.to_string().as_str(), "Branch")
    );

    let resolved_q = collect_sse(&app, "/v2/events/stream", |f| {
        f["event"]["interactionResolved"].is_object()
    })
    .await;
    let _ = ok_post(
        &app,
        &format!("/v2/interactions/{q_id}/respond"),
        json!({"question": {"rejected": true}}),
    )
    .await;
    assert!(
        resolved_q
            .await
            .unwrap()
            .iter()
            .any(|f| f["event"]["interactionResolved"]["request"] == json!(q_id.to_string()))
    );
}

async fn abandoned_questions_are_pruned_and_resolved() {
    let (q_tx, q_rx) = mpsc::unbounded_channel();
    let state = base_state().await.with_question_requests(q_rx).build();
    let app = router(state);
    let session = SessionId::new();
    let ask = async || {
        let requested = collect_sse(&app, "/v2/events/stream", |f| {
            f["event"]["questionRequested"].is_object()
        })
        .await;
        let id = QuestionRequestId::new();
        let (req, asker) = select_question(id, session);
        q_tx.send(req).unwrap();
        let _ = requested.await.unwrap();
        // The asking tool call is cancelled.
        drop(asker);
        let resolved = collect_sse(&app, "/v2/events/stream", move |f| {
            f["event"]["interactionResolved"]["request"] == json!(id.to_string())
        })
        .await;
        (id, resolved)
    };

    let resolved_within = async |h| {
        tokio::time::timeout(Duration::from_secs(5), h)
            .await
            .is_ok()
    };
    let (_, resolved) = ask().await;
    assert!(
        ok_get(&app, "/v2/interactions")
            .await
            .get("interactions")
            .is_none()
    );
    assert!(
        resolved_within(resolved).await,
        "listing kept the abandoned question"
    );

    let (id, resolved) = ask().await;
    assert_err(
        post(
            &app,
            &format!("/v2/interactions/{id}/respond"),
            json!({"question": {"answer": "main"}}),
        )
        .await,
        StatusCode::NOT_FOUND,
        "not_found",
    );
    assert!(
        resolved_within(resolved).await,
        "answering did not resolve the abandoned question"
    );
}

async fn multi_question_asks_take_one_answer_per_question() {
    let (q_tx, q_rx) = mpsc::unbounded_channel();
    let app = router(base_state().await.with_question_requests(q_rx).build());
    let requested = collect_sse(&app, "/v2/events/stream", |f| {
        f["event"]["questionRequested"].is_object()
    })
    .await;
    let id = QuestionRequestId::new();
    let (mut req, asker) = select_question(id, SessionId::new());
    let note = QuestionKind::FreeText { default: None };
    req.questions.push(QuestionPrompt::new(
        QuestionInfo::from_prompt_kind("Release note?", &note),
        note,
    ));
    q_tx.send(req).unwrap();
    let asked = requested.await.unwrap();
    let questions =
        &asked.last().unwrap()["event"]["questionRequested"]["interaction"]["payload"]["questions"];
    assert_eq!(questions[1]["question"], "Release note?");

    let uri = format!("/v2/interactions/{id}/respond");
    // A single answer cannot resolve a two-question ask. Invalid batch
    // lengths, labels, or mixtures of response kinds leave the ask pending.
    for bad in [
        json!({"question": {"answer": "main"}}),
        json!({"questionBatch": {"answers": []}}),
        json!({"questionBatch": {"answers": [{"labels": ["main"]}]}}),
        json!({"questionBatch": {"answers": [{"labels": ["nope"]}, {"labels": ["x"]}]}}),
        json!({"question": {"answer": "main"}, "questionBatch": {"answers": [{"labels": ["main"]}, {"labels": ["x"]}]}}),
    ] {
        assert_bad(post(&app, &uri, bad).await);
    }
    let r = ok_post(
        &app,
        &uri,
        json!({"questionBatch": {"answers": [{"labels": ["dev"]}, {"labels": ["ship it"]}]}}),
    )
    .await;
    assert_eq!(r["applied"], true);
    use hya_backend::tool::interaction::QuestionAnswer as A;
    assert_eq!(
        asker.await.unwrap().unwrap(),
        vec![A::Selected(1), A::FreeText("ship it".into())]
    );
}

#[tokio::test]
async fn v2_interactions_grpc_applies_all_batch_answers() {
    use hya_backend::tool::interaction::QuestionAnswer as A;
    use pb::respond_interaction_request::Response;

    let (q_tx, q_rx) = mpsc::unbounded_channel();
    let state = base_state().await.with_question_requests(q_rx).build();
    let app = router(state.clone());
    let requested = collect_sse(&app, "/v2/events/stream", |f| {
        f["event"]["questionRequested"].is_object()
    })
    .await;
    let id = QuestionRequestId::new();
    let (mut req, asker) = select_question(id, SessionId::new());
    req.questions[0].info.custom = None;
    let note = QuestionKind::FreeText { default: None };
    req.questions.push(QuestionPrompt::new(
        QuestionInfo::from_prompt_kind("Release note?", &note),
        note,
    ));
    q_tx.send(req).unwrap();
    let asked = requested.await.unwrap();
    let questions =
        &asked.last().unwrap()["event"]["questionRequested"]["interaction"]["payload"]["questions"];
    assert!(questions[0].get("custom").is_none());
    assert_eq!(questions[1]["custom"], true);

    let mut grpc = pb::interactions_client::InteractionsClient::new(grpc_channel(state).await);
    let response = grpc
        .respond_interaction(pb::RespondInteractionRequest {
            request: id.to_string(),
            response: Some(Response::QuestionBatch(pb::QuestionBatchResponse {
                answers: ["dev", "ship it"]
                    .into_iter()
                    .map(|label| pb::QuestionAnswer {
                        labels: vec![label.into()],
                    })
                    .collect(),
            })),
        })
        .await
        .unwrap();
    assert!(response.into_inner().applied);
    assert_eq!(
        asker.await.unwrap().unwrap(),
        vec![A::Selected(1), A::FreeText("ship it".into())]
    );
}

async fn invalid_question_responses_leave_the_ask_pending() {
    use hya_backend::tool::interaction::QuestionAnswer as A;

    let (q_tx, q_rx) = mpsc::unbounded_channel();
    let app = router(base_state().await.with_question_requests(q_rx).build());
    let requested = collect_sse(&app, "/v2/events/stream", |f| {
        f["event"]["questionRequested"].is_object()
    })
    .await;
    let id = QuestionRequestId::new();
    let (mut req, mut asker) = select_question(id, SessionId::new());
    req.questions.push(req.questions[0].clone());
    req.questions[0].info.multiple = false;
    req.info.multiple = false;
    q_tx.send(req).unwrap();
    requested.await.unwrap();

    let uri = format!("/v2/interactions/{id}/respond");
    for invalid in [
        json!({"questionBatch": {"answers": [{"labels": []}, {"labels": ["dev"]}]}}),
        json!({"questionBatch": {"answers": [{"labels": ["main", "dev"]}, {"labels": ["dev"]}]}}),
        json!({"questionBatch": {"answers": [{"labels": ["dev", "dev"]}, {"labels": ["dev"]}]}}),
        json!({"questionBatch": {"answers": [{"labels": ["dev"]}, {"labels": ["main", "main"]}]}}),
        json!({"question": {"rejected": true}, "questionBatch": {"answers": [{"labels": ["dev"]}, {"labels": ["main"]}]}}),
        json!({"question": {"rejected": true, "answer": "dev"}}),
        json!({"question": {"answer": "dev", "unsupportedReason": "missing forms"}}),
        json!({"question": {"rejected": true, "answer": "dev", "unsupportedReason": "missing forms"}}),
    ] {
        assert_bad(post(&app, &uri, invalid).await);
        assert!(matches!(
            asker.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        let pending = ok_get(&app, "/v2/interactions").await;
        assert_eq!(pending["interactions"][0]["id"], id.to_string());
    }

    let r = ok_post(
        &app,
        &uri,
        json!({"questionBatch": {"answers": [{"labels": ["dev"]}, {"labels": ["dev", "main"]}]}}),
    )
    .await;
    assert_eq!(r["applied"], true);
    assert_eq!(
        asker.await.unwrap().unwrap(),
        vec![A::Selected(1), A::SelectedMany(vec![1, 0])]
    );
}

async fn stream_filtering_descendant_questions_interactions_only_and_catalog_notices() {
    let (ask_tx, ask_rx) = mpsc::unbounded_channel();
    let (q_tx, q_rx) = mpsc::unbounded_channel();
    let state = base_state()
        .await
        .with_permission_requests(ask_rx)
        .with_question_requests(q_rx)
        .build();
    let app = router(state.clone());
    let mut events_client = pb::events_client::EventsClient::new(grpc_channel(state.clone()).await);

    // Descendant questions reach parent stream on `include_descendants: true`.
    let root = create_session(&app, &std::env::temp_dir()).await;
    let child = create_session_id(
        &app,
        json!({"parent": root, "workdir": std::env::temp_dir().to_string_lossy()}),
    )
    .await;
    let mut parent_stream = events_client
        .stream_session_events(pb::StreamSessionEventsRequest {
            session: root.clone(),
            include_descendants: true,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    let q_id = QuestionRequestId::new();
    let (q_req, _q_rx) = select_question(q_id, child.parse().unwrap());
    q_tx.send(q_req).unwrap();
    let (ev_session, asked) = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = parent_stream.next().await {
            if let Some(pb::stream_frame::Frame::Event(e)) = frame.unwrap().frame
                && let Some(pb::stream_event::Payload::QuestionRequested(a)) = e.payload
            {
                return (e.session, a);
            }
        }
        panic!("stream ended")
    })
    .await
    .unwrap();
    assert_eq!(
        (ev_session.as_str(), asked.request.as_str()),
        (child.as_str(), q_id.to_string().as_str())
    );

    // Global `interactionsOnly` keeps root list frames, catalog notices, and asks on HTTP & gRPC.
    let is_ask = |f: &Value| f["event"]["permissionRequested"].is_object();
    let filtered = collect_sse(&app, "/v2/events/stream?interactionsOnly=true", is_ask).await;
    let unfiltered = collect_sse(&app, "/v2/events/stream", is_ask).await;
    let session_cat = collect_sse(&app, &format!("/v2/sessions/{root}/events/stream"), |f| {
        f["event"]["catalogUpdated"].is_object()
    })
    .await;
    let mut grpc_global = events_client
        .stream_global_events(pb::StreamGlobalEventsRequest {
            interactions_only: true,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();

    let _ = create_session(&app, &std::env::temp_dir()).await;
    state.notify_catalog_updated();
    let (req, _rx) = bash_ask(
        PermissionRequestId::new(),
        SessionId::new(),
        "ls",
        None,
        None,
    );
    ask_tx.send(req).unwrap();

    assert!(
        unfiltered
            .await
            .unwrap()
            .iter()
            .any(|f| f["event"]["sessionStarted"].is_object())
    );
    let filtered_kinds: Vec<String> = filtered
        .await
        .unwrap()
        .iter()
        .filter_map(|f| f["event"].as_object())
        .flat_map(|e| e.keys().cloned().collect::<Vec<_>>())
        .filter(|k| {
            !matches!(
                k.as_str(),
                "seq" | "session" | "timeRecorded" | "projectsUpdated"
            )
        })
        .collect();
    assert!(
        filtered_kinds.contains(&"sessionStarted".into())
            && filtered_kinds.contains(&"catalogUpdated".into())
    );
    assert_eq!(
        filtered_kinds.last().map(String::as_str),
        Some("permissionRequested")
    );

    let last_cat = session_cat.await.unwrap().pop().unwrap();
    assert!(
        last_cat["event"]["catalogUpdated"].is_object() && last_cat["event"].get("seq").is_none()
    );

    let mut grpc_kinds = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = grpc_global.next().await {
            if let Some(pb::stream_frame::Frame::Event(e)) = frame.unwrap().frame {
                match e.payload {
                    Some(pb::stream_event::Payload::SessionStarted(_)) => {
                        grpc_kinds.push("sessionStarted")
                    }
                    Some(pb::stream_event::Payload::CatalogUpdated(_)) => {
                        grpc_kinds.push("catalogUpdated")
                    }
                    Some(pb::stream_event::Payload::PermissionRequested(_)) => {
                        grpc_kinds.push("permissionRequested");
                        break;
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .unwrap();
    assert!(
        grpc_kinds.contains(&"sessionStarted")
            && grpc_kinds.contains(&"catalogUpdated")
            && grpc_kinds.last() == Some(&"permissionRequested")
    );
}

// ---- Permission Modes ----

async fn permission_modes_list_update_replay_and_yolo_approves_tree_asks() {
    let (ask_tx, ask_rx) = mpsc::unbounded_channel();
    let app = router(base_state().await.with_permission_requests(ask_rx).build());
    let dir = std::env::temp_dir();

    let modes = ok_get(&app, "/v2/permission-modes").await;
    assert_eq!(
        (&modes["modes"][0]["id"], &modes["modes"][4]["id"]),
        (&json!("default"), &json!("bypass"))
    );

    let root = create_session(&app, &dir).await;
    let child = create_session_id(
        &app,
        json!({"parent": root, "workdir": dir.to_string_lossy()}),
    )
    .await;
    let other = create_session(&app, &dir).await;

    for invalid in ["strict", "acme/approver/careful", "careful"] {
        assert_err(
            patch(
                &app,
                &format!("/v2/sessions/{root}"),
                json!({"permissionMode": invalid}),
            )
            .await,
            StatusCode::BAD_REQUEST,
            "invalid_argument",
        );
    }

    let send_ask = |session: &str, cmd: &str| {
        let id = PermissionRequestId::new();
        let (req, rx) = bash_ask(id, session.parse().unwrap(), cmd, None, None);
        ask_tx.send(req).unwrap();
        (id.to_string(), rx)
    };
    let (child_id, child_rx) = send_ask(&child, "printf child");
    let (_, root_rx) = send_ask(&root, "printf root");
    let (other_id, mut other_rx) = send_ask(&other, "printf other");
    tokio::time::timeout(Duration::from_secs(5), async {
        while
            ok_get(&app, "/v2/interactions?type=INTERACTION_TYPE_PERMISSION").await["interactions"]
                .as_array()
                .map_or(0, Vec::len)
                < 3
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();

    let resolved = collect_sse(&app, "/v2/events/stream", {
        let child_id = child_id.clone();
        move |f| f["event"]["interactionResolved"]["request"] == json!(child_id)
    })
    .await;

    assert_eq!(
        ok_patch(
            &app,
            &format!("/v2/sessions/{child}"),
            json!({"permissionMode": "yolo"})
        )
        .await["permissionMode"],
        json!("bypass")
    );
    assert_eq!(
        ok_get(&app, &format!("/v2/sessions/{root}")).await["permissionMode"],
        json!("bypass")
    );
    assert_eq!(
        (child_rx.await.unwrap(), root_rx.await.unwrap()),
        (Decision::AllowOnce, Decision::AllowOnce)
    );
    assert!(
        resolved
            .await
            .unwrap()
            .iter()
            .any(|f| f["event"]["interactionResolved"]["request"] == json!(child_id))
    );
    assert!(other_rx.try_recv().is_err());
    assert!(
        ok_get(&app, &format!("/v2/sessions/{root}/events")).await["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["sessionUpdated"]["permissionMode"] == json!("bypass"))
    );

    let (_, late_rx) = send_ask(&child, "printf late");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), late_rx)
            .await
            .unwrap()
            .unwrap(),
        Decision::AllowOnce
    );
    let _ = ok_patch(
        &app,
        &format!("/v2/sessions/{root}"),
        json!({"permissionMode": "manual"}),
    )
    .await;
    let (_, mut m_rx) = send_ask(&child, "printf manual");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let ids: Vec<String> = ok_get(
                &app,
                "/v2/interactions?type=INTERACTION_TYPE_PERMISSION",
            )
            .await["interactions"]
                .as_array()
                .map_or_else(Vec::new, |r| r.iter().map(|x| id_str(&x["id"])).collect());
            if ids.len() >= 2 && ids.contains(&other_id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(m_rx.try_recv().is_err());
}

async fn bypass_rechecks_pending_and_late_asks_against_explicit_denies() {
    let dir = std::env::temp_dir();
    let plane = PermissionPlane::new(PermissionPolicy::default())
        .0
        .with_policy(
            hya_backend::tool::PermissionPolicy::compile(hya_backend::tool::PermissionRuleSpec {
                deny: vec!["Bash(blocked)".into()],
                ..Default::default()
            })
            .unwrap(),
        );
    let engine = Arc::new(SessionEngine::new(
        SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new()),
        support::test_runtime(Arc::new(hya_backend::tool::ToolRegistry::default())),
        plane,
        EventBus::default(),
    ));
    let (tx, rx) = mpsc::unbounded_channel();
    let app = router(state_of(engine, &dir).with_permission_requests(rx).build());
    let session = create_session(&app, &dir).await;
    let send = |command| {
        let (ask, reply) = bash_ask(
            PermissionRequestId::new(),
            session.parse().unwrap(),
            command,
            None,
            None,
        );
        tx.send(ask).unwrap();
        reply
    };
    let pending = send("allowed");
    let denied = send("blocked");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if ok_get(&app, "/v2/interactions?type=INTERACTION_TYPE_PERMISSION").await["interactions"]
                .as_array().is_some_and(|asks| asks.len() == 2)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    assert_eq!(
        ok_patch(
            &app,
            &format!("/v2/sessions/{session}"),
            json!({"permissionMode": "bypass"})
        )
        .await["permissionMode"],
        "bypass",
    );
    assert_eq!(pending.await.unwrap(), Decision::AllowOnce);
    assert_eq!(denied.await.unwrap(), Decision::Reject { feedback: None });
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), send("blocked"))
            .await
            .unwrap()
            .unwrap(),
        Decision::Reject { feedback: None },
    );
}

// ---- Saved Permission Rules ----

async fn authorized_without_ask(
    plane: &PermissionPlane,
    asks: &mut mpsc::UnboundedReceiver<AskRequest>,
) -> bool {
    // Saved grants take effect through the session snapshot the engine compiles.
    let wd = std::env::temp_dir();
    let plane = plane
        .with_permission_workdir(wd.clone())
        .compile_for_session(&[wd], &[], |m| (0, m, None), |p| Some(p.to_path_buf()))(
    )
    .1;
    let mut task = {
        tokio::spawn(async move {
            plane
                .authorize(&Invocation::tool("write", Mode::Ask))
                .await
                .is_ok()
        })
    };
    tokio::select! {
        res = &mut task => res.unwrap(),
        ask = tokio::time::timeout(Duration::from_secs(2), asks.recv()) => {
            if let Ok(Some(req)) = ask { let _ = req.reply.send(Decision::AllowOnce); let _ = task.await.unwrap(); false }
            else { task.await.unwrap() }
        }
    }
}

async fn saved_rules_report_allow_time_reload_and_revoke() {
    let store = SessionStore::connect_memory().await.unwrap();
    for row in [
        SavedPermission {
            id: "psv_write".into(),
            project_id: "global".into(),
            action: "tool".into(),
            resource: "write".into(),
            time_created_ms: Some(1_700_000_000_000),
        },
        SavedPermission {
            id: "psv_outside".into(),
            project_id: "prj_scoped".into(),
            action: "externaldirectory".into(),
            resource: "/outside/*".into(),
            time_created_ms: Some(1_700_000_000_000),
        },
    ] {
        store.save_permission(&row).await.unwrap();
    }
    let (plane, mut asks) = PermissionPlane::new(PermissionPolicy::default());
    let engine = Arc::new(SessionEngine::new(
        store,
        Arc::new(ProviderRouter::new().with(Arc::new(FakeProvider::scripted(vec![])))),
        support::test_runtime(support::hashline_tools()),
        plane.clone(),
        EventBus::default(),
    ));
    let state = state_of(engine, std::env::temp_dir()).build();
    assert_eq!(state.restore_saved_permissions().await.unwrap(), 2);
    assert!(authorized_without_ask(&plane, &mut asks).await);

    let app = router(state);
    let rules = ok_get(&app, "/v2/permissions/rules").await["rules"]
        .as_array()
        .cloned()
        .unwrap();
    let w = rules.iter().find(|r| r["id"] == "psv_write").unwrap();
    assert_eq!(
        (
            &w["permission"],
            &w["tool"],
            &w["timeCreated"],
            &w["projectId"]
        ),
        (
            &json!("RULE_PERMISSION_ALLOW"),
            &json!("write"),
            &json!("2023-11-14T22:13:20+00:00"),
            &json!("global")
        )
    );
    let ext = rules.iter().find(|r| r["id"] == "psv_outside").unwrap();
    assert_eq!(
        (&ext["tool"], &ext["pattern"], &ext["projectId"]),
        (
            &json!("externaldirectory"),
            &json!("/outside/*"),
            &json!("prj_scoped")
        )
    );

    let _ = ok_del(&app, "/v2/permissions/rules/psv_write").await;
    assert!(!authorized_without_ask(&plane, &mut asks).await);
    assert_eq!(
        ok_get(&app, "/v2/permissions/rules").await["rules"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

// ---- Tool Parts & Member Updates ----

fn payloads(frames: &[Value]) -> Vec<(String, Value, bool)> {
    frames
        .iter()
        .filter_map(|f| f.get("event"))
        .filter_map(|e| {
            let durable = e.get("seq").is_some();
            e.as_object()?
                .iter()
                .find(|(k, _)| !matches!(k.as_str(), "seq" | "session" | "timeRecorded"))
                .map(|(k, v)| (k.clone(), v.clone(), durable))
        })
        .collect()
}

async fn tool_parts_stream_live_args_states_and_match_grpc_reads_and_replay() {
    let dir = support::tempdir("tool-parts");
    let (present, missing) = (dir.join("present.txt"), dir.join("missing.txt"));
    std::fs::write(&present, "hello tool output").unwrap();
    let provider = FakeProvider::scripted_turns(vec![
        vec![
            FakeStep::ToolCall {
                name: "read".into(),
                input: json!({"path": present}),
            },
            FakeStep::ToolCall {
                name: "read".into(),
                input: json!({"path": missing}),
            },
            FakeStep::Finish(FinishReason::ToolCalls),
        ],
        vec![
            FakeStep::Text("done".into()),
            FakeStep::Finish(FinishReason::Stop),
        ],
    ]);
    let (state, _, _) =
        state_with_rules(provider, crate::common::policy(&["Read"], &[]), dir.clone()).await;
    let state = state.build();
    let app = router(state.clone());
    let session = create_session(&app, &dir).await;

    let ch = grpc_channel(state).await;
    let mut events_client = pb::events_client::EventsClient::new(ch.clone());
    let mut grpc_stream = events_client
        .stream_session_events(pb::StreamSessionEventsRequest {
            session: session.clone(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    let saw_tool = Arc::new(AtomicBool::new(false));
    let collector = collect_sse(&app, &format!("/v2/sessions/{session}/events/stream"), {
        let saw_tool = Arc::clone(&saw_tool);
        move |f| {
            if f["event"]["toolStateChanged"].is_object() {
                saw_tool.store(true, Ordering::SeqCst);
            }
            saw_tool.load(Ordering::SeqCst) && f["event"]["messageFinished"].is_object()
        }
    })
    .await;

    let turn = start_turn(&app, &session, json!({"prompt": {"text": "read both"}})).await;
    assert_eq!(
        wait_turn(&app, &session, &turn).await["state"],
        json!("TURN_STATE_FINISHED")
    );

    let listed = ok_get(&app, &format!("/v2/sessions/{session}/messages")).await;
    let tools: Vec<(String, Value)> = listed["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["parts"].as_array().cloned().unwrap_or_default())
        .filter(|p| p["toolCall"].is_object())
        .map(|p| (id_str(&p["id"]), p["toolCall"].clone()))
        .collect();
    assert_eq!(tools.len(), 2);
    let ((ok_part, ok), (err_part, err)) = (&tools[0], &tools[1]);
    assert_eq!(
        (&ok["tool"], &ok["state"]),
        (&json!("read"), &json!("TOOL_EXECUTION_STATE_OK"))
    );
    assert_eq!(
        serde_json::from_str::<Value>(ok["inputJson"].as_str().unwrap()).unwrap(),
        json!({"path": present})
    );
    assert!(
        ok["outputJson"]
            .as_str()
            .unwrap()
            .contains("hello tool output")
    );
    assert_eq!(err["state"], json!("TOOL_EXECUTION_STATE_ERROR"));
    assert!(ok.get("errorJson").is_none());
    let diagnostic = serde_json::from_str::<Value>(err["errorJson"].as_str().unwrap()).unwrap();
    let failure = &diagnostic["error"];
    assert_eq!(failure["tool"], "read");
    assert_eq!(failure["code"], "FILE_NOT_FOUND");
    assert_eq!(failure["type"], "io");
    assert_eq!(failure["type"], err["errorCode"]);
    assert_eq!(failure["message"], err["errorMessage"]);
    assert!(failure["message"].as_str().unwrap().contains("missing.txt"));
    assert_eq!(failure["retryable"], false);

    let stream = payloads(&collector.await.unwrap());
    let pos =
        |p: &dyn Fn(&str, &Value) -> bool| stream.iter().position(|(k, v, _)| p(k, v)).unwrap();
    let starts: Vec<_> = stream
        .iter()
        .enumerate()
        .filter(|(_, (kind, value, _))| kind == "partStarted" && value["part"] == json!(ok_part))
        .collect();
    let [
        (live_start, (_, live_part, false)),
        (durable_start, (_, durable_part, true)),
    ] = starts.as_slice()
    else {
        panic!("expected live start followed by its durable counterpart: {starts:?}");
    };
    assert_eq!(live_part, durable_part);
    let appended = pos(&|k, v| k == "partAppended" && v["part"] == json!(ok_part));
    let running = pos(&|k, v| {
        k == "toolStateChanged"
            && v["part"] == json!(ok_part)
            && v["state"] == json!("TOOL_EXECUTION_STATE_RUNNING")
    });
    let done = pos(&|k, v| {
        k == "toolStateChanged"
            && v["part"] == json!(ok_part)
            && v["state"] == json!("TOOL_EXECUTION_STATE_OK")
    });
    let failed = pos(&|k, v| {
        k == "toolStateChanged"
            && v["part"] == json!(err_part)
            && v["state"] == json!("TOOL_EXECUTION_STATE_ERROR")
    });
    assert_eq!(stream[failed].1["errorJson"], err["errorJson"]);
    assert_eq!(stream[failed].1["tool"], "read");
    assert!(*live_start < appended && appended < *durable_start);
    assert!(*durable_start < running && running < done);
    assert!(!stream[appended].2 && stream[running].2 && stream[done].2 && stream[failed].2);

    // gRPC stream receives identical live argument deltas, and gRPC reads/replay match HTTP.
    let grpc_frames = tokio::time::timeout(Duration::from_secs(5), async {
        let (mut out, mut saw) = (Vec::new(), false);
        while let Some(frame) = grpc_stream.next().await {
            let f = serde_json::to_value(frame.unwrap()).unwrap();
            saw |= f["event"]["toolStateChanged"].is_object();
            let fin = saw && f["event"]["messageFinished"].is_object();
            out.push(f);
            if fin {
                break;
            }
        }
        out
    })
    .await
    .unwrap();
    let arg_deltas = |s: &[(String, Value, bool)]| -> Vec<Value> {
        s.iter()
            .filter(|(k, v, _)| {
                k == "partAppended" && (v["part"] == json!(ok_part) || v["part"] == json!(err_part))
            })
            .map(|(_, v, d)| {
                assert!(!d);
                v.clone()
            })
            .collect()
    };
    assert_eq!(arg_deltas(&payloads(&grpc_frames)), arg_deltas(&stream));
    assert_eq!(
        grpc_json(
            pb::messages_client::MessagesClient::new(ch)
                .list_messages(pb::ListMessagesRequest {
                    session: session.clone(),
                    ..Default::default()
                })
                .await
        ),
        listed
    );
    assert_eq!(
        grpc_json(
            events_client
                .list_events(pb::ListEventsRequest {
                    session: session.clone(),
                    ..Default::default()
                })
                .await
        ),
        ok_get(&app, &format!("/v2/sessions/{session}/events")).await
    );
    let _ = std::fs::remove_dir_all(&dir);
}

async fn permission_interactions_name_tool_and_correlate_call_id() {
    let dir = support::tempdir("tool-perm");
    let provider = FakeProvider::scripted_turns(vec![
        vec![
            FakeStep::ToolCall {
                name: "bash".into(),
                input: json!({"command": "printf guarded", "timeout": 5000}),
            },
            FakeStep::Finish(FinishReason::ToolCalls),
        ],
        vec![FakeStep::Finish(FinishReason::Stop)],
    ]);
    let (state, asks, _) = state_with_rules(
        provider,
        PermissionPolicy::compile(PermissionRuleSpec {
            ask: vec!["Bash".into()],
            ..Default::default()
        })
        .unwrap(),
        dir.clone(),
    )
    .await;
    let app = router(state.with_permission_requests(asks).build());
    let session = create_session(&app, &dir).await;

    let collector = collect_sse(&app, "/v2/events/stream", |f| {
        f["event"]["permissionRequested"].is_object()
    })
    .await;
    let turn = start_turn(&app, &session, json!({"prompt": {"text": "run it"}})).await;
    let asked = collector
        .await
        .unwrap()
        .into_iter()
        .find_map(|f| f["event"]["permissionRequested"].as_object().cloned())
        .unwrap();
    let streamed = &asked["interaction"]["payload"];
    let listed = ok_get(&app, &format!("/v2/interactions?session={session}")).await["interactions"]
        [0]
    .clone();
    assert_eq!(listed["id"], asked["request"]);
    for payload in [streamed, &listed["payload"]] {
        assert_eq!(
            (&payload["action"], &payload["tool"], &payload["resource"]),
            (&json!("bash"), &json!("bash"), &json!("printf guarded"))
        );
        assert_eq!(payload["input"]["timeout"].as_f64(), Some(5000.0));
        assert!(
            payload["callId"].as_str().is_some_and(|s| !s.is_empty())
                && payload["messageId"].as_str().is_some_and(|s| !s.is_empty())
        );
    }
    let _ = ok_post(
        &app,
        &format!(
            "/v2/interactions/{}/respond",
            asked["request"].as_str().unwrap()
        ),
        json!({"permission": {"allowed": false}}),
    )
    .await;
    wait_turn(&app, &session, &turn).await;

    let msgs = ok_get(&app, &format!("/v2/sessions/{session}/messages")).await;
    let call_ids: Vec<Value> = msgs["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["parts"].as_array().cloned().unwrap_or_default())
        .filter_map(|p| p["toolCall"].get("callId").cloned())
        .collect();
    assert_eq!(call_ids, vec![streamed["callId"].clone()]);
    let _ = std::fs::remove_dir_all(&dir);
}

async fn member_updates_reports_and_archival_revival_match_across_sse_grpc_and_replay() {
    let dir = support::tempdir("member-lifecycle");
    let (state, _, engine) = state_with_rules(
        FakeProvider::scripted(vec![]),
        PermissionPolicy::default(),
        dir.clone(),
    )
    .await;
    let state = state.build();
    let app = router(state.clone());
    let root_id = create_session(&app, &dir).await;
    let lead_id = create_session_id(
        &app,
        json!({"parent": root_id, "workdir": dir.to_string_lossy()}),
    )
    .await;
    let child_id = create_session_id(
        &app,
        json!({"parent": lead_id, "workdir": dir.to_string_lossy()}),
    )
    .await;
    let (root, lead, child): (SessionId, SessionId, SessionId) = (
        root_id.parse().unwrap(),
        lead_id.parse().unwrap(),
        child_id.parse().unwrap(),
    );

    let member = MemberId::new();
    let handle = "main/lead/helper";
    // `hya/multi-agent` facts as the bundle writes them; no bundle reducer is
    // loaded here, so snapshots carry them as raw records.
    let fact = |session: SessionId, kind: &str, payload: Value| Event::Extension {
        session,
        bundle: "hya/multi-agent".into(),
        kind: kind.into(),
        payload,
    };
    let reg = |s: SessionId, h: &str, p: Option<&str>| {
        fact(
            root,
            "agent_registered",
            json!({"agent_session": s, "handle": h, "parent": p, "agent_type": "build", "mode": "resident"}),
        )
    };
    let emit = |ev: Event| {
        let engine = engine.clone();
        async move {
            let (seq, ts_millis) = engine
                .store()
                .append_event(ev.session().unwrap(), &ev)
                .await
                .unwrap();
            engine.bus().publish(Envelope {
                seq,
                ts_millis,
                event: ev,
            });
        }
    };

    let member_collector = collect_sse(
        &app,
        &format!("/v2/sessions/{lead_id}/events/stream"),
        |f| {
            f["event"]["extensionEvent"]["bundle"] == json!("hya/multi-agent")
                && f["event"]["extensionEvent"]["kind"] == json!("subagent_reported")
        },
    )
    .await;
    for ev in [
        reg(root, "main", None),
        reg(lead, "lead", Some("main")),
        reg(child, "helper", Some("main/lead")),
        fact(
            lead,
            "member_spawned",
            json!({"member": member, "child": child, "subagent_type": "build", "description": "nested review", "depth": 2, "directive": "review", "tool_call": ToolCallId::new()}),
        ),
        fact(
            lead,
            "member_status_changed",
            json!({"member": member, "status": "running"}),
        ),
        fact(
            lead,
            "subagent_reported",
            json!({"member": member, "child": child, "handle": handle, "outcome": "done", "report": "review complete"}),
        ),
    ] {
        emit(ev).await;
    }
    let updates: Vec<Value> = payloads(&member_collector.await.unwrap())
        .into_iter()
        .filter(|(k, v, _)| k == "extensionEvent" && v["bundle"] == json!("hya/multi-agent"))
        .map(|(_, v, d)| {
            assert!(d);
            v
        })
        .collect();
    assert_eq!(
        (
            updates.len(),
            updates[2]["kind"].as_str(),
            updates[2]["payload"]["handle"].as_str(),
        ),
        (3, Some("subagent_reported"), Some(handle))
    );
    let lead_snap = ok_get(&app, &format!("/v2/sessions/{lead_id}")).await;
    assert_eq!(
        lead_snap["extensions"]["hya/multi-agent"][2]["payload"]["outcome"],
        json!("done")
    );

    // Archival & revival match snapshots, replay, SSE, and gRPC.
    let sse = open_sse(&app, &format!("/v2/sessions/{root_id}/events/stream")).await;
    let ch = grpc_channel(state).await;
    let mut live = pb::events_client::EventsClient::new(ch.clone())
        .stream_global_events(pb::StreamGlobalEventsRequest {
            interactions_only: false,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_inner();
    let mut session_client = pb::session_client::SessionClient::new(ch);

    let mut live_frames = Vec::new();
    for (archived, expected_kind, ev) in [
        (
            true,
            "agent_archived",
            fact(
                root,
                "agent_archived",
                json!({"handle": handle, "child": child, "reason": "reported"}),
            ),
        ),
        (
            false,
            "agent_restarted",
            fact(
                root,
                "agent_restarted",
                json!({"handle": handle, "child": child, "epoch": 1}),
            ),
        ),
    ] {
        if !archived {
            engine
                .store()
                .append_event(root, &reg(child, "helper", Some("main/lead")))
                .await
                .unwrap();
        }
        emit(ev).await;
        let json = serde_json::to_value(
            tokio::time::timeout(Duration::from_secs(5), live.message())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            (
                json["event"]["extensionEvent"]["bundle"].as_str(),
                json["event"]["extensionEvent"]["kind"].as_str(),
            ),
            (Some("hya/multi-agent"), Some(expected_kind))
        );
        live_frames.push(json);

        let snap = ok_get(&app, &format!("/v2/sessions/{root_id}")).await;
        let ma = &snap["extensions"]["hya/multi-agent"];
        let records = ma.as_array().unwrap();
        assert_eq!(
            records.last().unwrap()["kind"],
            json!(expected_kind),
            "{archived}"
        );
        assert_eq!(
            grpc_json(
                session_client
                    .get_session(pb::GetSessionRequest {
                        session: root_id.clone()
                    })
                    .await
            )["extensions"]["hya/multi-agent"],
            *ma
        );
    }
    let sse_frames = sse_frames_until_stream(sse, |f| {
        f["event"]["extensionEvent"]["kind"] == json!("agent_restarted")
    })
    .await;
    assert_eq!(sse_frames, live_frames);
    let replay: Vec<_> = ok_get(&app, &format!("/v2/sessions/{root_id}/events")).await["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| {
            e["extensionEvent"]["kind"] == json!("agent_archived")
                || e["extensionEvent"]["kind"] == json!("agent_restarted")
        })
        .cloned()
        .collect();
    assert_eq!(
        replay,
        live_frames
            .iter()
            .map(|f| f["event"].clone())
            .collect::<Vec<_>>()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- Prompt Attachments ----

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDRpixel";
const JPEG: &[u8] = b"\xff\xd8\xff\xe0\x00\x10JFIFpixel";

struct RecordingVisionProvider {
    requests: Arc<Mutex<Vec<CompletionRequest>>>,
    image_input: Option<bool>,
}

#[async_trait]
impl Provider for RecordingVisionProvider {
    fn id(&self) -> &str {
        "recording"
    }
    fn capabilities(&self, _: &ModelRef) -> Option<Capabilities> {
        Some(Capabilities {
            streaming_tool_calls: true,
            image_input: self.image_input,
            ..Capabilities::default()
        })
    }
    async fn stream(
        &self,
        req: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        self.requests.lock().unwrap().push(req);
        Ok(Box::pin(futures::stream::iter([Ok(
            Event::MessageFinished {
                session,
                message,
                role: Role::Assistant,
                finish: FinishReason::Stop,
                tokens: None,
                cause: None,
            },
        )])))
    }
}

fn req_media(
    requests: &Mutex<Vec<CompletionRequest>>,
    idx: usize,
) -> Vec<(String, String, Option<String>)> {
    requests.lock().unwrap()[idx]
        .messages
        .iter()
        .filter_map(|m| match m {
            Message::User { parts, .. } => Some(parts),
            _ => None,
        })
        .flatten()
        .filter_map(|p| match p {
            Part::Media {
                media_type,
                data,
                filename,
                ..
            } => Some((media_type.clone(), data.clone(), filename.clone())),
            _ => None,
        })
        .collect()
}

fn attachment_parts(message: &Value) -> Vec<Value> {
    message["parts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p.get("attachment").is_some())
        .cloned()
        .collect()
}

async fn prompt_attachments_round_trip_sniff_fork_and_validation() {
    let dir = support::tempdir("attach");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let app = router(
        state_with_rules(
            RecordingVisionProvider {
                requests: Arc::clone(&requests),
                image_input: None,
            },
            PermissionPolicy::default(),
            dir.clone(),
        )
        .await
        .0
        .build(),
    );
    let session = create_session(&app, &dir).await;

    // PNG reaches provider, lists as AttachmentPart without bytes, replays `partsAdded`.
    let turn = start_turn(&app, &session, json!({"prompt": {"text": "what?", "attachments": [{"name": "pixel.png", "mime": "image/png", "data": b64_encode(PNG), "path": "/tmp/pixel.png"}]}})).await;
    wait_turn(&app, &session, &turn).await;
    wait_not_busy(&app, &session).await;
    assert_eq!(
        req_media(&requests, 0),
        vec![(
            "image/png".into(),
            format!("data:image/png;base64,{}", b64_encode(PNG)),
            Some("pixel.png".into())
        )]
    );
    let msgs = ok_get(&app, &format!("/v2/sessions/{session}/messages")).await["messages"]
        .as_array()
        .cloned()
        .unwrap();
    let att = &attachment_parts(msgs.iter().find(|m| m["id"] == json!(turn)).unwrap())[0];
    assert_eq!(
        (
            &att["attachment"]["name"],
            &att["attachment"]["mime"],
            &att["attachment"]["size"]
        ),
        (
            &json!("pixel.png"),
            &json!("image/png"),
            &json!(PNG.len().to_string())
        )
    );
    assert!(att["attachment"].get("data").is_none());
    let added = ok_get(&app, &format!("/v2/sessions/{session}/events")).await["events"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|e| e.get("partsAdded").cloned())
        .unwrap();
    assert_eq!(
        (&added["message"], &added["parts"][0]["id"]),
        (&json!(turn), &att["id"])
    );

    // MIME sniffed when omitted, resent on later turns, and kept across fork.
    let s2 = create_session(&app, &dir).await;
    let t2 = start_turn(&app, &s2, json!({"prompt": {"text": "look", "attachments": [{"name": "photo.jpg", "data": b64_encode(JPEG)}]}})).await;
    wait_turn(&app, &s2, &t2).await;
    wait_not_busy(&app, &s2).await;
    let fork = id_str(
        &ok_post(&app, &format!("/v2/sessions/{s2}/fork"), json!({})).await["session"]["id"],
    );
    let t3 = start_turn(&app, &fork, json!({"prompt": {"text": "in fork"}})).await;
    wait_turn(&app, &fork, &t3).await;
    assert_eq!(req_media(&requests, 1), req_media(&requests, 2));
    assert_eq!(req_media(&requests, 1)[0].0, "image/jpeg");

    // Invalid attachments & non-vision models rejected before admission.
    let s3 = create_session(&app, &dir).await;
    let mut eleven = PNG.to_vec();
    eleven.resize(11 * 1024 * 1024, 1);
    for bad in [
        json!({"text": "t", "attachments": [{"name": "a.txt", "mime": "text/plain", "data": b64_encode(b"hello")}]}),
        json!({"text": "t", "attachments": [{"name": "a.svg", "mime": "image/svg+xml", "data": b64_encode(b"<svg/>")}]}),
        json!({"text": "t", "attachments": [{"name": "a.png", "mime": "image/png", "data": b64_encode(JPEG)}]}),
        json!({"text": "t", "attachments": [{"name": "a.bin", "data": b64_encode(b"not an image")}]}),
        json!({"text": "t", "attachments": [{"name": "empty.png", "mime": "image/png", "data": ""}]}),
        json!({"text": "t", "attachments": [{"name": "", "mime": "image/png", "data": b64_encode(PNG)}]}),
        json!({"text": "t", "attachments": [{"name": "huge.png", "mime": "image/png", "data": b64_encode(&eleven)}]}),
    ] {
        assert_err(
            post(
                &app,
                &format!("/v2/sessions/{s3}/turns"),
                json!({"prompt": bad}),
            )
            .await,
            StatusCode::BAD_REQUEST,
            "invalid_argument",
        );
    }
    assert!(
        ok_get(&app, &format!("/v2/sessions/{s3}/messages")).await["messages"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );

    let nv_requests = Arc::new(Mutex::new(Vec::new()));
    let nv_app = router(
        state_with_rules(
            RecordingVisionProvider {
                requests: Arc::clone(&nv_requests),
                image_input: Some(false),
            },
            PermissionPolicy::default(),
            dir.clone(),
        )
        .await
        .0
        .build(),
    );
    let nv_s = create_session(&nv_app, &dir).await;
    assert_err(post(&nv_app, &format!("/v2/sessions/{nv_s}/turns"), json!({"prompt": {"text": "t", "attachments": [{"name": "a.png", "mime": "image/png", "data": b64_encode(PNG)}]}})).await, StatusCode::BAD_REQUEST, "invalid_argument");
    assert!(nv_requests.lock().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

async fn prompt_attachments_five_mib_image_matches_between_http_and_grpc() {
    let dir = support::tempdir("attach-grpc");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let state = state_with_rules(
        RecordingVisionProvider {
            requests: Arc::clone(&requests),
            image_input: None,
        },
        PermissionPolicy::default(),
        dir.clone(),
    )
    .await
    .0
    .build();
    let app = router(state.clone());
    let ch = grpc_channel(state).await;
    let mut turns = pb::turn_client::TurnClient::new(ch.clone())
        .max_encoding_message_size(hya_backend::server::MAX_TURN_GRPC_MESSAGE_BYTES);
    let mut messages = pb::messages_client::MessagesClient::new(ch);

    let (grpc_s, http_s) = (
        create_session(&app, &dir).await,
        create_session(&app, &dir).await,
    );
    let mut image = PNG.to_vec();
    image.resize(5 * 1024 * 1024, 3);

    let created = turns
        .create_turn(pb::CreateTurnRequest {
            session: grpc_s.clone(),
            kind: Some(pb::create_turn_request::Kind::Prompt(pb::PromptTurn {
                text: "see".into(),
                attachments: vec![pb::PromptAttachment {
                    name: "pixel.png".into(),
                    mime: "image/png".into(),
                    data: image.clone(),
                    path: String::new(),
                }],
            })),
        })
        .await
        .unwrap()
        .into_inner();
    wait_turn(&app, &grpc_s, &created.turn.unwrap().id).await;
    let http_turn = start_turn(&app, &http_s, json!({"prompt": {"text": "see", "attachments": [{"name": "pixel.png", "mime": "image/png", "data": b64_encode(&image)}]}})).await;
    wait_turn(&app, &http_s, &http_turn).await;

    assert_eq!(req_media(&requests, 0), req_media(&requests, 1));
    let grpc_user = grpc_json(
        messages
            .list_messages(pb::ListMessagesRequest {
                session: grpc_s.clone(),
                ..Default::default()
            })
            .await,
    )["messages"][0]
        .clone();
    let http_user =
        ok_get(&app, &format!("/v2/sessions/{http_s}/messages")).await["messages"][0].clone();
    assert_eq!(
        attachment_parts(&grpc_user)[0]["attachment"],
        attachment_parts(&http_user)[0]["attachment"]
    );
    assert_eq!(
        grpc_code(
            turns
                .create_turn(pb::CreateTurnRequest {
                    session: grpc_s,
                    kind: Some(pb::create_turn_request::Kind::Prompt(pb::PromptTurn {
                        text: "t".into(),
                        attachments: vec![pb::PromptAttachment {
                            name: "a.txt".into(),
                            mime: "text/plain".into(),
                            data: b"hello".to_vec(),
                            path: String::new()
                        }],
                    })),
                })
                .await
        ),
        tonic::Code::InvalidArgument
    );
    let _ = std::fs::remove_dir_all(&dir);
}

struct NestedRead;

impl hya_backend::tool::Tool for NestedRead {
    fn name(&self) -> &str {
        "nested_read"
    }

    fn schema(&self) -> hya_native_v3_wire::domain::ToolSchema {
        hya_native_v3_wire::domain::ToolSchema {
            name: self.name().into(),
            description: "Read a file through the nested tool plane".into(),
            input_schema: json!({"type": "object"}),
            output_schema: None,
        }
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a hya_backend::tool::ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, hya_backend::tool::ToolError>> {
        Box::pin(async move { ctx.nested.call("read", input).await })
    }
}

async fn nested_tool_results_do_not_stream_phantom_tool_parts() {
    let dir = support::tempdir("nested-tool-parts");
    let file = dir.join("nested.txt");
    std::fs::write(&file, "nested read succeeded").unwrap();
    let provider = FakeProvider::scripted_turns(vec![
        vec![
            FakeStep::ToolCall {
                name: "nested_read".into(),
                input: json!({"path": file}),
            },
            FakeStep::Finish(FinishReason::ToolCalls),
        ],
        vec![FakeStep::Finish(FinishReason::Stop)],
    ]);
    let tools = support::hashline_tools();
    tools.register(Arc::new(NestedRead)).unwrap();
    let engine = Arc::new(SessionEngine::new(
        SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new().with(Arc::new(provider))),
        support::test_runtime(tools),
        PermissionPlane::new(crate::common::policy(&["Read", "Tool(nested_read)"], &[])).0,
        EventBus::default(),
    ));
    let app = router(state_of(engine, dir.clone()).build());
    let session = create_session(&app, &dir).await;
    let saw_result = Arc::new(AtomicBool::new(false));
    let collector = collect_sse(
        &app,
        &format!("/v2/sessions/{session}/events/stream"),
        move |frame| {
            let state = &frame["event"]["toolStateChanged"];
            if state["state"] == "TOOL_EXECUTION_STATE_OK" {
                saw_result.store(true, Ordering::SeqCst);
            }
            saw_result.load(Ordering::SeqCst) && frame["event"]["messageFinished"].is_object()
        },
    )
    .await;
    let turn = start_turn(&app, &session, json!({"prompt": {"text": "Read the file"}})).await;
    assert_eq!(
        wait_turn(&app, &session, &turn).await["state"],
        "TURN_STATE_FINISHED"
    );
    let listed = ok_get(&app, &format!("/v2/sessions/{session}/messages")).await;
    let parts: Vec<_> = listed["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["parts"].as_array())
        .flatten()
        .filter(|part| part["toolCall"].is_object())
        .collect();
    assert_eq!(parts.len(), 1);
    assert!(
        parts[0]["toolCall"]["outputJson"]
            .as_str()
            .unwrap()
            .contains("nested read succeeded")
    );
    let part = id_str(&parts[0]["id"]);
    let states: Vec<_> = payloads(&collector.await.unwrap())
        .into_iter()
        .filter_map(|(kind, data, _)| (kind == "toolStateChanged").then_some(data))
        .collect();
    assert!(
        states
            .iter()
            .any(|state| state["state"] == "TOOL_EXECUTION_STATE_OK")
    );
    assert!(
        states.iter().all(|state| state["part"] == part),
        "{states:?}"
    );
}

// Consolidated scenario suites.
#[tokio::test]
async fn v2_interactions_and_tools_suite_1() {
    permission_and_question_asks_stream_list_and_resolve_over_http_and_grpc().await;
    abandoned_questions_are_pruned_and_resolved().await;
    multi_question_asks_take_one_answer_per_question().await;
    invalid_question_responses_leave_the_ask_pending().await;
    stream_filtering_descendant_questions_interactions_only_and_catalog_notices().await;
    permission_modes_list_update_replay_and_yolo_approves_tree_asks().await;
    bypass_rechecks_pending_and_late_asks_against_explicit_denies().await;
}

#[tokio::test]
async fn v2_interactions_and_tools_suite_2() {
    saved_rules_report_allow_time_reload_and_revoke().await;
    prompt_attachments_round_trip_sniff_fork_and_validation().await;
    prompt_attachments_five_mib_image_matches_between_http_and_grpc().await;
    nested_tool_results_do_not_stream_phantom_tool_parts().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn v2_interactions_and_tools_suite_3() {
    tool_parts_stream_live_args_states_and_match_grpc_reads_and_replay().await;
    permission_interactions_name_tool_and_correlate_call_id().await;
    member_updates_reports_and_archival_revival_match_across_sse_grpc_and_replay().await;
}

#[tokio::test]
async fn only_session_streams_renew_unattended_approvals() {
    let (sender, asks) = mpsc::unbounded_channel();
    let app = router(base_state().await.with_permission_requests(asks).build());
    let root = create_session(&app, &std::env::temp_dir()).await;
    let child = create_session_id(&app, json!({"parent": root})).await;
    let child_id = child.parse().unwrap();
    let _global = open_sse(&app, "/v2/events/stream?interactionsOnly=true").await;
    let foreground = open_sse(
        &app,
        &format!("/v2/sessions/{root}/events/stream?includeDescendants=true"),
    )
    .await;

    let (ask, mut answer) = bash_ask(
        PermissionRequestId::new(),
        child_id,
        "echo background",
        None,
        None,
    );
    let id = ask.id.to_string();
    let requested = collect_sse(&app, "/v2/events/stream", move |f| {
        f["event"]["permissionRequested"]["interaction"]["id"] == id
    })
    .await;
    sender.send(ask).unwrap();
    requested.await.unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(30 * 60 + 1)).await;
    assert_eq!(answer.try_recv(), Err(oneshot::error::TryRecvError::Empty));

    // The last matching stream closes, then a brief reattachment resets the fallback.
    drop(foreground);
    tokio::time::advance(Duration::from_secs(29 * 60)).await;
    tokio::time::resume();
    let reopened = open_sse(&app, &format!("/v2/sessions/{child}/events/stream")).await;
    tokio::time::pause();
    drop(reopened);
    tokio::time::advance(Duration::from_secs(29 * 60)).await;
    assert_eq!(answer.try_recv(), Err(oneshot::error::TryRecvError::Empty));
    tokio::time::advance(Duration::from_secs(60)).await;
    let decision = tokio::time::timeout(Duration::from_secs(1), answer)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(decision, Decision::Reject { feedback: Some(f) } if f.contains("expired")));
}

#[tokio::test]
async fn shortest_explicit_deadline_survives_follower_rotation_and_attendance() {
    let (sender, asks) = mpsc::unbounded_channel();
    let app = router(base_state().await.with_permission_requests(asks).build());
    let session = create_session(&app, &std::env::temp_dir()).await;
    let session_id = session.parse().unwrap();
    let mut stream = open_sse(&app, &format!("/v2/sessions/{session}/events/stream")).await;
    let cmd = "echo grouped";
    let (head, once) = bash_ask(PermissionRequestId::new(), session_id, cmd, None, None);
    let head_id = head.id.to_string();
    sender.send(head).unwrap();
    let (mut next, next_answer) = bash_ask(PermissionRequestId::new(), session_id, cmd, None, None);
    next.expires_after = Some(Duration::ZERO);
    sender.send(next).unwrap();
    let (mut shortest, shortest_answer) =
        bash_ask(PermissionRequestId::new(), session_id, cmd, None, None);
    shortest.expires_after = Some(Duration::from_secs(5));
    sender.send(shortest).unwrap();
    let (barrier, _barrier_answer) = bash_ask(
        PermissionRequestId::new(),
        session_id,
        "echo barrier",
        None,
        None,
    );
    let barrier_id = barrier.id.to_string();
    sender.send(barrier).unwrap();

    let observed = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(chunk) = stream.next().await {
            if String::from_utf8_lossy(&chunk.unwrap()).contains(&barrier_id) {
                return true;
            }
        }
        false
    })
    .await
    .unwrap();
    assert!(observed);
    ok_post(
        &app,
        &format!("/v2/interactions/{head_id}/respond"),
        json!({"permission": {"allowed": true}}),
    )
    .await;
    assert_eq!(once.await.unwrap(), Decision::AllowOnce);
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5)).await;
    for answer in [next_answer, shortest_answer] {
        let decision = tokio::time::timeout(Duration::from_secs(1), answer)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(decision, Decision::Reject { feedback: Some(f) } if f.contains("expired"))
        );
    }
}
