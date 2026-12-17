#![allow(clippy::unwrap_used, clippy::expect_used)]
use crate::store::SessionStore;
use hya_domain::domain::{AgentName, Event, ModelRef};
use hya_domain::domain::{MessageId, Role, SessionId};
use sqlx::Row;

#[tokio::test]
async fn failed_batch_rolls_back_events_and_materialization() {
    let store = SessionStore::connect_memory().await.unwrap();
    let session = SessionId::new();
    let message = MessageId::new();
    sqlx::query(
        "CREATE TRIGGER reject_finish BEFORE INSERT ON event_log \
        WHEN json_extract(NEW.payload, '$.type') = 'message_finished' \
        BEGIN SELECT RAISE(ABORT, 'test failure'); END",
    )
    .execute(&store.writer_pool)
    .await
    .unwrap();
    let result = store
        .append_events(
            session,
            vec![
                crate::events::started(session, message, Role::Assistant),
                crate::events::finished(
                    session,
                    message,
                    Role::Assistant,
                    hya_domain::domain::FinishReason::Stop,
                ),
            ],
        )
        .await;
    assert!(result.is_err());
    assert!(store.replay(session).await.unwrap().is_empty());
    let open: i64 = sqlx::query_scalar("SELECT count(*) FROM open_assistant_message")
        .fetch_one(&store.read_pool)
        .await
        .unwrap();
    assert_eq!(open, 0);
}

#[tokio::test]
async fn second_event_sql_failure_rolls_back_blob_and_both_claim_changes() {
    use crate::store::{ClaimRequest, GuardedAppend};
    let store = SessionStore::connect_memory().await.unwrap();
    let (session, other) = (SessionId::new(), SessionId::new());
    let held = store
        .acquire_bundle_claim("test", "old", "owner", None, None)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER reject_second BEFORE INSERT ON event_log \
         WHEN json_extract(NEW.payload, '$.title') = 'second' \
         BEGIN SELECT RAISE(ABORT, 'second event failed'); END",
    )
    .execute(&store.writer_pool)
    .await
    .unwrap();
    let batch = GuardedAppend {
        fence: Some(held.clone()),
        events: vec![
            (session, crate::events::title(session, "first".into())),
            (other, crate::events::title(other, "second".into())),
        ],
        acquire: vec![ClaimRequest {
            bundle: "test".into(),
            claim_key: "new".into(),
            owner: "owner".into(),
            ttl_ms: None,
            metadata: serde_json::Value::Null,
        }],
        release: vec![held.clone()],
        blobs: vec![(session, "snapshot".into(), vec![1])],
        ..Default::default()
    };
    let error = store.append_guarded(batch.clone()).await.unwrap_err();
    assert!(error.to_string().contains("second event failed"), "{error}");
    for s in [session, other] {
        assert!(store.replay(s).await.unwrap().is_empty());
    }
    assert!(
        store
            .file_blob(session, "snapshot")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .get_bundle_claim_at("test", "new", 0)
            .await
            .unwrap()
            .is_none()
    );
    store.validate_bundle_claim(&held).await.unwrap();

    sqlx::query("DROP TRIGGER reject_second")
        .execute(&store.writer_pool)
        .await
        .unwrap();
    let (events, claims) = store.append_guarded(batch).await.unwrap();
    assert_eq!(events.len(), 2);
    // Sequence numbers are global across the two sessions.
    assert_eq!([events[0].seq.0, events[1].seq.0], [1, 2]);
    for (session, event) in [(session, &events[0]), (other, &events[1])] {
        assert_eq!(
            store.replay(session).await.unwrap().as_slice(),
            std::slice::from_ref(event)
        );
    }
    assert_eq!(claims.len(), 1);
    store.validate_bundle_claim(&claims[0]).await.unwrap();
    assert!(store.validate_bundle_claim(&held).await.is_err());
    assert_eq!(
        store.file_blob(session, "snapshot").await.unwrap(),
        Some(vec![1])
    );
}

#[tokio::test]
async fn session_created_materializes_project_and_kind() {
    let store = SessionStore::connect_memory().await.unwrap();
    let root = SessionId::new();
    let child = SessionId::new();
    let project = hya_domain::domain::ProjectId::new();
    store
        .append_event(
            root,
            &crate::events::extension(
                root,
                "hya/multi-agent".into(),
                "agent_registered".into(),
                serde_json::json!({
                    "agent_session": child,
                    "handle": "general-1",
                }),
            ),
        )
        .await
        .unwrap();
    let sessions: i64 = sqlx::query_scalar("SELECT count(*) FROM session")
        .fetch_one(&store.read_pool)
        .await
        .unwrap();
    assert_eq!(
        sessions, 0,
        "extension events must not create placeholder sessions"
    );
    for (session, parent, kind) in [
        (root, None, hya_domain::domain::SessionKind::Project),
        (child, Some(root), hya_domain::domain::SessionKind::Project),
    ] {
        store
            .append_event(
                session,
                &Event::SessionCreated {
                    session,
                    parent,
                    agent: AgentName::new("build"),
                    model: ModelRef::new("fake"),
                    workdir: "/repo".into(),
                    project: Some(project),
                    kind,
                },
            )
            .await
            .unwrap();
    }
    let temp = SessionId::new();
    store
        .append_event(
            temp,
            &Event::SessionCreated {
                session: temp,
                parent: None,
                agent: AgentName::new("build"),
                model: ModelRef::new("fake"),
                workdir: "/scratch".into(),
                project: None,
                kind: hya_domain::domain::SessionKind::Temporary,
            },
        )
        .await
        .unwrap();

    for (session, expected_project, expected_kind) in [
        (root, Some(project.to_string()), "project"),
        (child, Some(project.to_string()), "project"),
        (temp, None, "temporary"),
    ] {
        let row = sqlx::query("SELECT project_id, kind FROM session WHERE id = ?")
            .bind(session.storage_key())
            .fetch_one(&store.read_pool)
            .await
            .unwrap();
        assert_eq!(
            row.try_get::<Option<String>, _>("project_id").unwrap(),
            expected_project
        );
        assert_eq!(row.try_get::<String, _>("kind").unwrap(), expected_kind);
    }
}

// A bundle-appended second SessionCreated must not make the projection
// disagree with the first-wins session row and project listing.
#[tokio::test]
async fn duplicate_session_created_keeps_projection_and_session_row_in_agreement() {
    let store = SessionStore::connect_memory().await.unwrap();
    let (root, child) = (SessionId::new(), SessionId::new());
    let (p1, p2) = (
        hya_domain::domain::ProjectId::new(),
        hya_domain::domain::ProjectId::new(),
    );
    let created = |session, parent, workdir: &str, project| Event::SessionCreated {
        session,
        parent,
        agent: AgentName::new("build"),
        model: ModelRef::new("fake"),
        workdir: workdir.into(),
        project: Some(project),
        kind: hya_domain::domain::SessionKind::Project,
    };
    store
        .append_event(root, &created(root, None, "/repo", p1))
        .await
        .unwrap();
    store
        .append_event(child, &created(child, Some(root), "/repo", p1))
        .await
        .unwrap();
    store
        .append_events(child, vec![created(child, None, "/other", p2)])
        .await
        .unwrap();
    let proj = store.read_projection(child).await.unwrap();
    let row = sqlx::query("SELECT workdir FROM session WHERE id = ?")
        .bind(child.storage_key())
        .fetch_one(&store.read_pool)
        .await
        .unwrap();
    let store = &store;
    let listed = |p| async move {
        store
            .list_sessions_in(Some(p))
            .await
            .unwrap()
            .iter()
            .any(|i| i.session == child)
    };
    assert_eq!(proj.session.parent, Some(root));
    assert_eq!(proj.session.project, Some(p1));
    assert_eq!(
        proj.session.workdir.as_deref(),
        Some(row.try_get::<String, _>("workdir").unwrap().as_str())
    );
    assert!(listed(p1).await && !listed(p2).await);
}
