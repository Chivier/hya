//! Write-through session placement and open-assistant-message recovery indexes.
//! Maintained in the event-append transaction; transcript/team/mail reads fold events.
//! Migration 0005 adds SQLite insert triggers for Project activity so bulk
//! inserts derive the same indexes as appends through this module.

use hya_native_v3_wire::domain::{Event, MessageId, Role, SessionId};
use sqlx::Sqlite;

use crate::store::StoreError;

// Include events that update pending_resume in the append path.
pub(crate) fn updates_side_tables(event: &Event) -> bool {
    matches!(
        event,
        Event::SessionCreated { .. }
            | Event::MessageStarted {
                role: Role::Assistant,
                ..
            }
            | Event::MessageFinished { .. }
    )
}

/// Materialize the side-table rows for one appended event, on the event's own
/// transaction. Non-matching events are a cheap match away.
pub(crate) async fn materialize_event_side_tables(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    root: SessionId,
    event: &Event,
    ts_millis: i64,
) -> Result<(), StoreError> {
    let root_key = root.storage_key();
    let root_key = root_key.as_slice();
    match event {
        Event::SessionCreated {
            session,
            parent,
            agent,
            model,
            workdir,
            project,
            kind,
        } => {
            let project = project.as_ref().map(ToString::to_string);
            sqlx::query(
                "INSERT OR IGNORE INTO session \
                 (id, parent_id, agent, model, workdir, title, permission, created_at, updated_at, \
                  project_id, kind, last_event_ts) \
                 VALUES (?, ?, ?, ?, ?, NULL, '{}', ?, ?, ?, ?, \
                         (SELECT MAX(ts) FROM event_log WHERE session_id = ?))",
            )
            .bind(session.storage_key())
            .bind(parent.as_ref().map(SessionId::storage_key))
            .bind(agent.as_str())
            .bind(model.as_str())
            .bind(workdir)
            .bind(ts_millis)
            .bind(ts_millis)
            .bind(&project)
            .bind(kind.as_str())
            // The insert trigger ran before the session placement existed.
            .bind(session.storage_key())
            .execute(&mut **tx)
            .await?;
        }
        Event::MessageStarted {
            message,
            role: Role::Assistant,
            ..
        } => {
            sqlx::query(
                "INSERT OR IGNORE INTO open_assistant_message (session_id, message_id) \
                 VALUES (?, ?)",
            )
            .bind(root_key)
            .bind(open_message_key(*message)?)
            .execute(&mut **tx)
            .await?;
        }
        Event::MessageFinished { message, .. } => {
            sqlx::query(
                "DELETE FROM open_assistant_message WHERE session_id = ? AND message_id = ?",
            )
            .bind(root_key)
            .bind(open_message_key(*message)?)
            .execute(&mut **tx)
            .await?;
        }
        _ => {}
    }
    Ok(())
}

/// The `open_assistant_message.message_id` text: the id's JSON string form.
pub(crate) fn open_message_key(message: MessageId) -> Result<String, StoreError> {
    match serde_json::to_value(message)? {
        serde_json::Value::String(key) => Ok(key),
        other => Ok(other.to_string()),
    }
}

/// Update `session.last_event_ts` monotonically for one session inside a transaction.
pub(crate) async fn update_session_activity(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    session: SessionId,
    ts_millis: i64,
) -> Result<(), StoreError> {
    sqlx::query(
        "UPDATE session SET last_event_ts = ? \
         WHERE id = ? AND (last_event_ts IS NULL OR last_event_ts < ?)",
    )
    .bind(ts_millis)
    .bind(session.storage_key())
    .bind(ts_millis)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Update `session.last_event_ts` once per distinct project session in a single
/// SQLite statement per committed writer batch (avoiding N sqlx roundtrips).
pub(crate) async fn update_session_activity_batch(
    tx: &mut sqlx::Transaction<'_, Sqlite>,
    updates: &std::collections::HashMap<SessionId, i64>,
) -> Result<(), StoreError> {
    if updates.is_empty() {
        return Ok(());
    }
    if updates.len() == 1
        && let Some((&session, &ts_millis)) = updates.iter().next()
    {
        return update_session_activity(tx, session, ts_millis).await;
    }
    // Chunk to stay well under SQLite's bind parameter limit (32766).
    let items: Vec<(SessionId, i64)> = updates.iter().map(|(&s, &ts)| (s, ts)).collect();
    for chunk in items.chunks(256) {
        let mut sql = String::from("WITH batch(id, ts) AS (VALUES (?, ?)");
        for _ in 1..chunk.len() {
            sql.push_str(", (?, ?)");
        }
        sql.push_str(
            ") UPDATE session SET last_event_ts = (SELECT ts FROM batch WHERE batch.id = session.id) \
             WHERE id IN (SELECT id FROM batch) \
               AND (last_event_ts IS NULL OR last_event_ts < (SELECT ts FROM batch WHERE batch.id = session.id))",
        );
        let mut query = sqlx::query(&sql);
        for (session, ts_millis) in chunk {
            query = query.bind(session.storage_key()).bind(*ts_millis);
        }
        query.execute(&mut **tx).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::store::SessionStore;
    use hya_native_v3_wire::domain::{AgentName, Event, ModelRef};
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
                        hya_native_v3_wire::domain::FinishReason::Stop,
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
    async fn session_created_materializes_project_and_kind() {
        let store = SessionStore::connect_memory().await.unwrap();
        let root = SessionId::new();
        let child = SessionId::new();
        let project = hya_native_v3_wire::domain::ProjectId::new();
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
            (root, None, hya_native_v3_wire::domain::SessionKind::Project),
            (
                child,
                Some(root),
                hya_native_v3_wire::domain::SessionKind::Project,
            ),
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
                    kind: hya_native_v3_wire::domain::SessionKind::Temporary,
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
            hya_native_v3_wire::domain::ProjectId::new(),
            hya_native_v3_wire::domain::ProjectId::new(),
        );
        let created = |session, parent, workdir: &str, project| Event::SessionCreated {
            session,
            parent,
            agent: AgentName::new("build"),
            model: ModelRef::new("fake"),
            workdir: workdir.into(),
            project: Some(project),
            kind: hya_native_v3_wire::domain::SessionKind::Project,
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
}
