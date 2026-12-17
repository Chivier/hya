//! Write-through session placement and open-assistant-message recovery indexes.
//! Maintained in the event-append transaction; transcript/team/mail reads fold events.
//! Migration 0005 adds SQLite insert triggers for Project activity so bulk
//! inserts derive the same indexes as appends through this module.

use crate::store::error::sqlite;
use hya_domain::domain::{Event, MessageId, Role, SessionId};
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
            .await
            .map_err(sqlite)?;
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
            .await
            .map_err(sqlite)?;
        }
        Event::MessageFinished { message, .. } => {
            sqlx::query(
                "DELETE FROM open_assistant_message WHERE session_id = ? AND message_id = ?",
            )
            .bind(root_key)
            .bind(open_message_key(*message)?)
            .execute(&mut **tx)
            .await
            .map_err(sqlite)?;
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
    .await
    .map_err(sqlite)?;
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
        query.execute(&mut **tx).await.map_err(sqlite)?;
    }
    Ok(())
}
