//! Encode, append and decode rows inside an existing transaction.
use super::{StoreError, materialize, session_placement};
use crate::store::error::sqlite;
use hya_domain::domain::{Event, EventSeq, SessionId, now_millis};
use sqlx::Row as _;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

pub(crate) fn validate_event_for_append(event: &Event) -> Result<(), StoreError> {
    if let Event::Extension { bundle, kind, .. } = event
        && (bundle.trim().is_empty() || kind.trim().is_empty())
    {
        return Err(StoreError::InvalidEvent(
            "extension event `bundle` and `kind` must be non-empty".to_owned(),
        ));
    }
    Ok(())
}

pub(super) fn bind_event_insert<'q>(
    query: sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'q>>,
    session: SessionId,
    seq: Option<u64>,
    ts: i64,
    payload: &'q str,
) -> Result<sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'q>>, StoreError> {
    let seq = seq
        .map(i64::try_from)
        .transpose()
        .map_err(|_| sqlite(sqlx::Error::Protocol("sequence exceeds i64 range".into())))?;
    Ok(query
        .bind(seq)
        .bind(session.storage_key())
        .bind(payload)
        .bind(ts))
}

pub(crate) async fn insert_event_in_tx_opts(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    session: SessionId,
    event: &Event,
    fixed: Option<(u64, i64, &str)>,
    update_activity: bool,
    pending_resume_nonempty: Option<&AtomicBool>,
) -> Result<(EventSeq, i64), StoreError> {
    let owned_payload;
    let (expected, ts_millis, payload) = match fixed {
        Some((seq, ts, payload)) => (Some(seq), ts, payload),
        None => {
            validate_event_for_append(event)?;
            owned_payload = serde_json::to_string(event)?;
            (None, now_millis(), owned_payload.as_str())
        }
    };
    let seq: i64 = bind_event_insert(
        sqlx::query("INSERT INTO event_log (seq, session_id, payload, ts) VALUES (?, ?, ?, ?) RETURNING seq"),
        session,
        expected,
        ts_millis,
        payload,
    )?
    .fetch_one(&mut **tx)
    .await.map_err(sqlite)?
    .try_get(0).map_err(sqlite)?;
    materialize::materialize_event_side_tables(tx, session, event, ts_millis).await?;
    if update_activity {
        materialize::update_session_activity(tx, session, ts_millis).await?;
    }
    match event {
        Event::MessageStarted {
            role: hya_domain::domain::Role::Assistant,
            ..
        } => {
            if pending_resume_nonempty.is_none_or(|flag| flag.load(Ordering::Acquire)) {
                sqlx::query("DELETE FROM pending_resume WHERE session_id = ?")
                    .bind(session.storage_key())
                    .execute(&mut **tx)
                    .await
                    .map_err(sqlite)?;
            }
        }
        Event::MessageFinished {
            message,
            role: hya_domain::domain::Role::Assistant,
            finish: hya_domain::domain::FinishReason::Cancelled,
            cause: Some(hya_domain::domain::FinishCause::Shutdown),
            ..
        } if session_placement::is_unarchived_root(tx, session).await? => {
            sqlx::query(
                "INSERT INTO pending_resume (session_id, message_id, created_at) VALUES (?, ?, ?) \
                 ON CONFLICT(session_id) DO UPDATE SET message_id = excluded.message_id, \
                 prompt_message_id = NULL, created_at = excluded.created_at",
            )
            .bind(session.storage_key())
            .bind(message.to_string())
            .bind(ts_millis)
            .execute(&mut **tx)
            .await
            .map_err(sqlite)?;
            if let Some(flag) = pending_resume_nonempty {
                flag.store(true, Ordering::Release);
            }
        }
        _ => {}
    }
    Ok((EventSeq(seq.max(0) as u64), ts_millis))
}

pub(crate) fn decode_session_key(key: &[u8]) -> Result<SessionId, StoreError> {
    let raw = std::str::from_utf8(key).map_err(|error| {
        StoreError::SessionKeyData(format!("invalid UTF-8 key {key:?}: {error}"))
    })?;
    raw.parse()
        .map_err(|error| StoreError::SessionKeyData(format!("invalid key {raw:?}: {error}")))
}

pub(crate) fn decode_event(
    payload: &str,
    session: SessionId,
    seq: i64,
) -> Result<Event, StoreError> {
    serde_json::from_slice(payload.as_bytes()).map_err(|source| StoreError::EventDecode {
        session,
        seq,
        source: Arc::new(source),
    })
}

pub(super) async fn expect_last_seqs_on(
    conn: &mut sqlx::SqliteConnection,
    expect: &[(SessionId, EventSeq)],
) -> Result<(), StoreError> {
    for (session, expected) in expect {
        let actual: i64 =
            sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM event_log WHERE session_id = ?")
                .bind(session.storage_key())
                .fetch_one(&mut *conn)
                .await
                .map_err(sqlite)?;
        let actual = u64::try_from(actual).unwrap_or_default();
        if actual != expected.0 {
            return Err(StoreError::StaleSessionSeq {
                session: *session,
                expected: expected.0,
                actual,
            });
        }
    }
    Ok(())
}
