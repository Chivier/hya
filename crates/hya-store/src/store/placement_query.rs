//! Merge acknowledged writes with a database snapshot without folding transcripts.
use super::{
    SessionPlacement, SessionStore, StoreError, decode_session_key,
    session_placement::ARCHIVE_EVENT,
};
use crate::store::error::sqlite;
use hya_domain::domain::{Event, EventSeq, SessionId};
use sqlx::Row;
use std::collections::HashMap;
impl SessionStore {
    /// Read placement rows and indexed archive state without folding transcripts.
    /// Include RAM-acknowledged writes that have yet to reach SQLite.
    pub async fn session_placements(
        &self,
    ) -> Result<HashMap<SessionId, SessionPlacement>, StoreError> {
        // Capture RAM first so a flush can't move a change past both snapshots.
        let queued = self
            .write_queue
            .as_ref()
            .map(|queue| queue.acknowledged_batches())
            .unwrap_or_default();
        let rows = self
            .run_read_bounded("session_placements", async |conn| {
                sqlx::query(&format!(
                    "SELECT s.id, s.parent_id IS NULL AS is_root, s.project_id,
                            a.seq AS archive_seq, json_extract(a.payload, '$.type') AS archive_kind
                     FROM session s LEFT JOIN event_log a ON a.seq = (
                        SELECT seq FROM event_log WHERE session_id = s.id AND {ARCHIVE_EVENT}
                        ORDER BY seq DESC LIMIT 1
                     )"
                ))
                .fetch_all(conn)
                .await
                .map_err(sqlite)
            })
            .await?;
        let mut placements = HashMap::with_capacity(rows.len());
        for row in rows {
            let id = decode_session_key(row.try_get::<&[u8], _>("id").map_err(sqlite)?)?;
            let project = row
                .try_get::<Option<&str>, _>("project_id")
                .map_err(sqlite)?
                .map(str::parse)
                .transpose()
                .map_err(|error| {
                    StoreError::SessionKeyData(format!("invalid project for {id}: {error}"))
                })?;
            placements.insert(
                id,
                SessionPlacement {
                    is_root: row.try_get("is_root").map_err(sqlite)?,
                    project,
                    archived: row
                        .try_get::<Option<&str>, _>("archive_kind")
                        .map_err(sqlite)?
                        == Some("session_archived"),
                    archive_seq: EventSeq(
                        row.try_get::<Option<i64>, _>("archive_seq")
                            .map_err(sqlite)?
                            .unwrap_or(0) as u64,
                    ),
                },
            );
        }
        for batch in queued {
            for (_, envelope, _) in &batch.events {
                let archived = match envelope.event {
                    Event::SessionCreated {
                        session,
                        parent,
                        project,
                        ..
                    } => {
                        placements.entry(session).or_insert(SessionPlacement {
                            is_root: parent.is_none(),
                            project,
                            archived: false,
                            archive_seq: EventSeq(0),
                        });
                        continue;
                    }
                    Event::SessionArchived { .. } => true,
                    Event::SessionUnarchived { .. } => false,
                    _ => continue,
                };
                if let Some(session) = envelope.event.session()
                    && let Some(row) = placements.get_mut(&session)
                    && envelope.seq > row.archive_seq
                {
                    row.archived = archived;
                    row.archive_seq = envelope.seq;
                }
            }
        }
        Ok(placements)
    }
}
