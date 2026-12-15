//! Crash recovery: a process that died with assistant turns open leaves them
//! closed (cause `interrupted`) by the next runtime owner, exactly once.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use hya_backend::store::SessionStore;
use hya_native_v3_wire::domain::{
    Event, FinishCause, FinishReason, MessageId, OwnerRunId, PartId, PartProjection, Role,
    SessionId, ToolCallId, ToolPartState,
};

fn temp_db() -> String {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir()
        .join(format!(
            "hya-interrupted-{nanos}-{}-{id}.db",
            std::process::id()
        ))
        .to_string_lossy()
        .into_owned()
}

fn remove_db(path: &str) {
    for suffix in ["", "-wal", "-shm", ".runtime-owner.lock"] {
        let _ = std::fs::remove_file(format!("{path}{suffix}"));
    }
}

/// One session whose assistant turn died mid-tool-call,
/// plus one session whose turn finished cleanly.
fn crashed_log(open: SessionId, done: SessionId) -> Vec<(SessionId, Event)> {
    let open_message = MessageId::new();
    let done_message = MessageId::new();
    let part = PartId::new();
    let call = ToolCallId::new();
    vec![
        (
            open,
            Event::MessageStarted {
                session: open,
                message: open_message,
                role: Role::Assistant,
                agent: None,
                model: None,
            },
        ),
        (
            open,
            Event::ToolCallRequested {
                session: open,
                message: open_message,
                part,
                call,
                name: "bash".into(),
                input: serde_json::json!({"command": "sleep 100"}),
                provider_data: None,
            },
        ),
        (
            done,
            Event::MessageStarted {
                session: done,
                message: done_message,
                role: Role::Assistant,
                agent: None,
                model: None,
            },
        ),
        (
            done,
            Event::MessageFinished {
                session: done,
                message: done_message,
                role: Role::Assistant,
                finish: FinishReason::Stop,
                tokens: None,
                cause: None,
            },
        ),
    ]
}

fn finish_events(
    events: &[hya_native_v3_wire::domain::Envelope],
) -> Vec<(FinishReason, Option<FinishCause>)> {
    events
        .iter()
        .filter_map(|envelope| match &envelope.event {
            Event::MessageFinished { finish, cause, .. } => Some((*finish, *cause)),
            _ => None,
        })
        .collect()
}

async fn assert_recovered(store: &SessionStore, open: SessionId, done: SessionId) {
    let events = store.replay(open).await.unwrap();
    assert_eq!(
        finish_events(&events),
        vec![(FinishReason::Cancelled, Some(FinishCause::Interrupted))],
        "the open turn is closed exactly once with cause interrupted"
    );
    assert!(events.iter().any(|e| matches!(&e.event,
        Event::ToolError { value: Some(v), message_text, .. }
            if v["error"]["tool"] == "bash"
                && v["error"]["type"] == "interrupted"
                && v["error"]["code"] == "INTERRUPTED"
                && v["error"]["message"] == message_text.as_str()
                && v["error"].get("retryable").is_none()
    )));
    let projection = store.read_projection(open).await.unwrap();
    let message = projection.session.messages.first().unwrap();
    assert_eq!(message.cause, Some(FinishCause::Interrupted));
    assert!(message.parts.iter().all(|part| !matches!(
        part,
        PartProjection::Tool {
            state: ToolPartState::Pending { .. } | ToolPartState::Running { .. },
            ..
        }
    )));
    let done_events = store.replay(done).await.unwrap();
    assert_eq!(
        finish_events(&done_events),
        vec![(FinishReason::Stop, None)],
        "a finished turn is never touched"
    );
}

#[tokio::test]
async fn recovery_closes_open_turns_once_and_is_idempotent_across_reopen() {
    let path = temp_db();
    let open = SessionId::new();
    let done = SessionId::new();
    {
        let store = SessionStore::connect(&path).await.unwrap();
        store.claim_runtime_owner(OwnerRunId::new()).unwrap();
        for (session, event) in crashed_log(open, done) {
            store.append_event(session, &event).await.unwrap();
        }
        // The process "dies" here: no drain, the store handle is dropped.
    }

    let store = SessionStore::connect(&path).await.unwrap();
    let owner = OwnerRunId::new();
    store.claim_runtime_owner(owner).unwrap();
    let report = store.recover_interrupted_turns(owner).await.unwrap();
    assert_eq!(report.sessions, 1);
    assert_eq!(report.messages, 1);
    assert_recovered(&store, open, done).await;

    // Same owner again: nothing left to close.
    let again = store.recover_interrupted_turns(owner).await.unwrap();
    assert_eq!((again.sessions, again.messages, again.events), (0, 0, 0));
    drop(store);

    // A later process: still nothing to do, and the log is unchanged.
    let store = SessionStore::connect(&path).await.unwrap();
    let owner = OwnerRunId::new();
    store.claim_runtime_owner(owner).unwrap();
    let later = store.recover_interrupted_turns(owner).await.unwrap();
    assert_eq!((later.sessions, later.messages, later.events), (0, 0, 0));
    assert_recovered(&store, open, done).await;
    drop(store);
    remove_db(&path);
}

#[tokio::test]
async fn recovery_requires_the_runtime_owner_claim() {
    let store = SessionStore::connect_memory().await.unwrap();
    assert!(
        store
            .recover_interrupted_turns(OwnerRunId::new())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn recovery_replays_permission_state_and_expires_interrupted_scopes() {
    use hya_native_v3_wire::domain::Projection;
    use hya_native_v3_wire::domain::permission::{
        PermissionBatch, PermissionGrant, PermissionGrantScope, PermissionGroup, PermissionSource,
    };

    let path = temp_db();
    let open = SessionId::new();
    let done = SessionId::new();
    {
        let store = SessionStore::connect(&path)
            .await
            .unwrap()
            .with_projection_snapshot_interval(1);
        store.claim_runtime_owner(OwnerRunId::new()).unwrap();
        for (session, event) in crashed_log(open, done) {
            store.append_event(session, &event).await.unwrap();
        }
        let legacy = store.replay(open).await.unwrap();
        let old = Projection::from_events(&legacy);
        assert!(old.session.pending_groups.is_empty());
        assert!(old.session.active_grants.is_empty());
        let Event::ToolCallRequested { message, call, .. } = legacy.last().unwrap().event else {
            panic!("test log has a pending call");
        };
        let mut events = vec![Event::PermissionBatchDecided {
            session: open,
            message,
            batch: Box::new(PermissionBatch {
                snapshot_generation: 17,
                step: 0,
                first_call: call,
                settled: false,
                closes_step: false,
                allowed_count: 0,
                denied_count: 0,
                pending_count: 1,
                denied_calls: Vec::new(),
                attribution: Vec::new(),
                groups: vec![PermissionGroup {
                    key: "group".into(),
                    pattern: "sleep".into(),
                }],
                closed_groups: Vec::new(),
            }),
        }];
        for (id, scope) in [
            ("step", PermissionGrantScope::Step),
            ("turn", PermissionGrantScope::Turn),
            ("session", PermissionGrantScope::Session),
        ] {
            events.push(Event::PermissionGrantIssued {
                session: open,
                grant: PermissionGrant {
                    id: id.into(),
                    scope,
                    source: PermissionSource::User,
                    pattern: "sleep".into(),
                    snapshot_generation: 17,
                    binding: None,
                    budget: Some(2),
                },
            });
        }
        let notice = MessageId::new();
        events.push(Event::MessageStarted {
            session: open,
            message: notice,
            role: Role::System,
            agent: None,
            model: None,
        });
        events.push(Event::MessageFinished {
            session: open,
            message: notice,
            role: Role::System,
            finish: FinishReason::Stop,
            tokens: None,
            cause: None,
        });
        let Event::PermissionGrantIssued { grant, .. } = &events[2] else {
            panic!("turn grant")
        };
        store
            .append_events(
                done,
                vec![Event::PermissionGrantIssued {
                    session: done,
                    grant: grant.clone(),
                }],
            )
            .await
            .unwrap();
        assert!(
            store
                .read_projection(done)
                .await
                .unwrap()
                .session
                .active_grants
                .contains_key("turn")
        );
        store.append_events(open, events).await.unwrap();
        let folded = store.read_projection(open).await.unwrap();
        assert_eq!(folded.session.pending_groups["group"], "sleep");
        assert_eq!(folded.session.active_grants.len(), 3);
        assert_eq!(
            Projection::decode_snapshot(&folded.encode_snapshot().unwrap()).unwrap(),
            Projection::from_events(&store.replay(open).await.unwrap()),
        );
    }

    let store = SessionStore::connect(&path).await.unwrap();
    let owner = OwnerRunId::new();
    store.claim_runtime_owner(owner).unwrap();
    assert_eq!(
        store
            .recover_interrupted_turns(owner)
            .await
            .unwrap()
            .messages,
        1
    );
    let recovered = store.read_projection(open).await.unwrap();
    assert_eq!(
        recovered,
        Projection::from_events(&store.replay(open).await.unwrap())
    );
    assert!(recovered.session.pending_groups.is_empty());
    assert_eq!(
        recovered.session.active_grants.keys().collect::<Vec<_>>(),
        ["session"]
    );
    assert!(
        store
            .read_projection(done)
            .await
            .unwrap()
            .session
            .active_grants
            .is_empty()
    );
    let replay = store.replay(done).await.unwrap();
    assert!(replay.iter().any(|entry| matches!(&entry.event,
        Event::PermissionGrantRevoked { grant, reason: hya_native_v3_wire::domain::permission::PermissionRevocation::Expired, .. }
        if grant.id == "turn"
    )));
    assert_eq!(
        store.recover_interrupted_turns(owner).await.unwrap().events,
        0
    );
    drop(store);
    remove_db(&path);
}
