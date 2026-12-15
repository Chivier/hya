use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError, Weak};

use hya_native_v3_wire::domain::{Envelope, Event, EventSeq, ProjectId, SessionId};
use sqlx::{Row, SqliteConnection};

use crate::store::{SessionStore, StoreError, decode_session_key};

/// Archive and unarchive rows of `event_log`: the exact predicate of the
/// partial index `event_log_session_archive`, so lookups can use it.
const ARCHIVE_EVENT: &str = "(instr(payload, '\"session_archived\"') > 0 \
     OR instr(payload, '\"session_unarchived\"') > 0) \
     AND CASE WHEN json_valid(payload) THEN json_extract(payload, '$.type') END \
         IN ('session_archived', 'session_unarchived')";

static UNARCHIVED_ROOT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT EXISTS (SELECT 1 FROM session s WHERE s.id = ? AND s.parent_id IS NULL \
           AND (SELECT json_extract(payload, '$.type') FROM event_log \
                WHERE session_id = s.id AND {ARCHIVE_EVENT} ORDER BY seq DESC LIMIT 1) \
               IS NOT 'session_archived')"
    )
});

/// Whether `session` is a created root session whose latest archive event, if
/// any, is an unarchive. Reads indexed state only, so it is cheap on a writer.
pub(super) async fn is_unarchived_root(
    conn: &mut SqliteConnection,
    session: SessionId,
) -> Result<bool, StoreError> {
    Ok(sqlx::query_scalar(&UNARCHIVED_ROOT_SQL)
        .bind(session.storage_key())
        .fetch_one(conn)
        .await?)
}

/// Session placement and latest archive state for initializing live indexes.
pub struct SessionPlacement {
    /// Whether the session has no parent.
    pub is_root: bool,
    /// The session's recorded Project, if any.
    pub project: Option<ProjectId>,
    /// Whether the session is archived.
    pub archived: bool,
    /// Sequence of the latest archive/unarchive event, or zero if none.
    pub archive_seq: EventSeq,
}

/// A change to the session placement index at the store visibility boundary.
#[derive(Clone, Copy, Debug)]
pub enum SessionPlacementChange {
    /// A session became visible with its immutable parent and Project.
    Created(SessionId, Option<SessionId>, Option<ProjectId>),
    /// A session changed archive state at the given event sequence.
    Archived(SessionId, EventSeq, bool),
    /// A session's log was removed.
    Deleted(SessionId),
}

/// Inline callback for enqueueing a visible placement change.
pub type SessionPlacementObserver = dyn Fn(SessionPlacementChange) + Send + Sync;

#[derive(Default)]
pub(crate) struct PlacementFeed {
    observers: OnceLock<Mutex<Vec<Weak<SessionPlacementObserver>>>>,
    // Memory stores have no write queue to order publication after COMMIT.
    pub(crate) memory_writer: Arc<tokio::sync::Mutex<()>>,
}

impl PlacementFeed {
    pub(crate) fn observed(&self) -> bool {
        self.observers.get().is_some()
    }

    pub(crate) fn event(&self, envelope: &Envelope) {
        let change = match envelope.event {
            Event::SessionCreated {
                session,
                parent,
                project,
                ..
            } => SessionPlacementChange::Created(session, parent, project),
            Event::SessionArchived { session, .. } => {
                SessionPlacementChange::Archived(session, envelope.seq, true)
            }
            Event::SessionUnarchived { session } => {
                SessionPlacementChange::Archived(session, envelope.seq, false)
            }
            _ => return,
        };
        self.publish(change);
    }

    pub(crate) fn deleted(&self, ids: &[SessionId]) {
        for &id in ids {
            self.publish(SessionPlacementChange::Deleted(id));
        }
    }

    fn publish(&self, change: SessionPlacementChange) {
        if let Some(observers) = self.observers.get() {
            observers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|observer| {
                    let Some(observer) = observer.upgrade() else {
                        return false;
                    };
                    observer(change);
                    true
                });
        }
    }
}

impl SessionStore {
    /// Enqueue placement changes from the writer before reading a startup snapshot.
    /// Retain the observer while subscribed. It runs under the writer's
    /// publication barrier and must only enqueue the supplied change.
    pub fn observe_session_placements(&self, observer: &Arc<SessionPlacementObserver>) {
        self.placements
            .observers
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::downgrade(observer));
    }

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
                Ok(sqlx::query(&format!(
                    "SELECT s.id, s.parent_id IS NULL AS is_root, s.project_id,
                            a.seq AS archive_seq, json_extract(a.payload, '$.type') AS archive_kind
                     FROM session s LEFT JOIN event_log a ON a.seq = (
                        SELECT seq FROM event_log WHERE session_id = s.id AND {ARCHIVE_EVENT}
                        ORDER BY seq DESC LIMIT 1
                     )"
                ))
                .fetch_all(conn)
                .await?)
            })
            .await?;
        let mut placements = HashMap::with_capacity(rows.len());
        for row in rows {
            let id = decode_session_key(row.try_get::<&[u8], _>("id")?)?;
            let project = row
                .try_get::<Option<&str>, _>("project_id")?
                .map(str::parse)
                .transpose()
                .map_err(|error| {
                    StoreError::SessionKeyData(format!("invalid project for {id}: {error}"))
                })?;
            placements.insert(
                id,
                SessionPlacement {
                    is_root: row.try_get("is_root")?,
                    project,
                    archived: row.try_get::<Option<&str>, _>("archive_kind")?
                        == Some("session_archived"),
                    archive_seq: EventSeq(
                        row.try_get::<Option<i64>, _>("archive_seq")?.unwrap_or(0) as u64,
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use hya_native_v3_wire::domain::{MessageId, PartId, SessionKind};

    #[tokio::test]
    async fn memory_guarded_append_notifies_placement_observer() {
        let store = SessionStore::connect(":memory:").await.unwrap();
        let session = SessionId::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let observer: Arc<SessionPlacementObserver> = Arc::new(move |change| {
            tx.send(change).unwrap();
        });
        store.observe_session_placements(&observer);
        let events = vec![
            Event::SessionCreated {
                session,
                parent: None,
                agent: "build".into(),
                model: "fake".into(),
                workdir: "/tmp".into(),
                project: None,
                kind: SessionKind::Project,
            },
            crate::events::archive(session, 1.into()),
        ];
        let (envelopes, _) = store
            .append_guarded(crate::store::GuardedAppend {
                events: events.into_iter().map(|event| (session, event)).collect(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(SessionPlacementChange::Created(id, None, None)) if id == session
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(SessionPlacementChange::Archived(id, seq, true))
                if id == session && seq == envelopes[1].seq
        ));
    }

    #[tokio::test]
    async fn non_canonical_json_archive_and_files_changed_are_indexed() {
        let store = SessionStore::connect(":memory:").await.unwrap();
        let project = ProjectId::new();
        let s_spaced = SessionId::new();
        let s_reordered = SessionId::new();
        let s_false_pos = SessionId::new();

        for s in [s_spaced, s_reordered, s_false_pos] {
            store
                .append_event(
                    s,
                    &Event::SessionCreated {
                        session: s,
                        parent: None,
                        agent: "build".into(),
                        model: "fake".into(),
                        workdir: "/tmp".into(),
                        project: Some(project),
                        kind: SessionKind::Project,
                    },
                )
                .await
                .unwrap();
        }

        // Insert non-canonical valid JSON directly into event_log:
        // - spaced colon after `"type"`
        // - `"type"` NOT the first JSON key
        // - malformed non-JSON row (must not break index/query)
        // - `text_delta` containing `"session_archived"` and `"files_changed"` as text
        let msg = MessageId::new();
        let part = PartId::new();
        let mut tx = store.begin_transaction().await.unwrap();
        let spaced_archive =
            format!(r#"{{ "type" : "session_archived", "session" : "{s_spaced}" }}"#);
        sqlx::query("INSERT INTO event_log (session_id, payload, ts) VALUES (?, ?, 10)")
            .bind(s_spaced.storage_key())
            .bind(&spaced_archive)
            .execute(&mut **tx.inner_mut())
            .await
            .unwrap();

        let reordered_archive =
            format!(r#"{{"session":"{s_reordered}","type":"session_archived"}}"#);
        let reordered_unarchive =
            format!(r#"{{"session" : "{s_reordered}", "type" : "session_unarchived"}}"#);
        sqlx::query("INSERT INTO event_log (session_id, payload, ts) VALUES (?, ?, 11)")
            .bind(s_reordered.storage_key())
            .bind(&reordered_archive)
            .execute(&mut **tx.inner_mut())
            .await
            .unwrap();
        sqlx::query("INSERT INTO event_log (session_id, payload, ts) VALUES (?, ?, 12)")
            .bind(s_reordered.storage_key())
            .bind(&reordered_unarchive)
            .execute(&mut **tx.inner_mut())
            .await
            .unwrap();

        // Non-canonical `files_changed` (reordered keys + spaced colons) must fire trigger.
        let non_canonical_files = format!(
            r#"{{"session": "{s_spaced}", "message": "{msg}", "files": [{{"path": "/noncanon/a.rs", "before": {{"kind": "absent"}}}}], "type": "files_changed"}}"#
        );
        sqlx::query("INSERT INTO event_log (session_id, payload, ts) VALUES (?, ?, 15)")
            .bind(s_spaced.storage_key())
            .bind(&non_canonical_files)
            .execute(&mut **tx.inner_mut())
            .await
            .unwrap();

        // False-positive text_delta mentioning type names + malformed non-JSON row.
        let false_pos_text = format!(
            r#"{{"type":"text_delta","session":"{s_false_pos}","message":"{msg}","part":"{part}","delta":"literal \"session_archived\" and \"files_changed\""}}"#
        );
        sqlx::query("INSERT INTO event_log (session_id, payload, ts) VALUES (?, ?, 16)")
            .bind(s_false_pos.storage_key())
            .bind(&false_pos_text)
            .execute(&mut **tx.inner_mut())
            .await
            .unwrap();
        sqlx::query("INSERT INTO event_log (session_id, payload, ts) VALUES (?, ?, 17)")
            .bind(s_false_pos.storage_key())
            .bind("not valid json \"session_archived\" \"files_changed\"")
            .execute(&mut **tx.inner_mut())
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let placements = store.session_placements().await.unwrap();
        assert!(placements[&s_spaced].archived);
        assert!(!placements[&s_reordered].archived);
        assert!(placements[&s_reordered].archive_seq > EventSeq(0));
        assert!(!placements[&s_false_pos].archived);
        assert_eq!(placements[&s_false_pos].archive_seq, EventSeq(0));

        // Verify `event_log_file_changed` trigger indexed the non-canonical `files_changed` row.
        let file_changes = store
            .project_file_changes(project, 0, 50, None)
            .await
            .unwrap();
        assert_eq!(file_changes.len(), 1);
        assert_eq!(file_changes[0].path, "/noncanon/a.rs");
        assert!(file_changes[0].created);

        // Verify SQLite uses the partial covering index `event_log_session_archive`.
        let plan_rows: Vec<String> = sqlx::query(
            "EXPLAIN QUERY PLAN \
             SELECT seq FROM event_log WHERE session_id = ? \
               AND (instr(payload, '\"session_archived\"') > 0 \
                    OR instr(payload, '\"session_unarchived\"') > 0) \
               AND CASE WHEN json_valid(payload) THEN json_extract(payload, '$.type') END \
                   IN ('session_archived', 'session_unarchived') \
             ORDER BY seq DESC LIMIT 1",
        )
        .bind(s_spaced.storage_key())
        .fetch_all(&store.read_pool)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.try_get::<String, _>("detail").unwrap())
        .collect();
        assert!(
            plan_rows
                .iter()
                .any(|line| line.contains("event_log_session_archive")),
            "expected query plan to use event_log_session_archive, got: {plan_rows:?}"
        );
    }

    /// The shutdown-cancel resume check reads the session row and the archive
    /// index inside the writer transaction instead of replaying the log.
    #[tokio::test]
    async fn shutdown_cancel_resume_check_does_not_replay_the_log() {
        let store = SessionStore::connect(":memory:").await.unwrap();
        let session = SessionId::new();
        let message = MessageId::new();
        store
            .append_events(
                session,
                vec![
                    Event::SessionCreated {
                        session,
                        parent: None,
                        agent: "build".into(),
                        model: "fake".into(),
                        workdir: "/tmp".into(),
                        project: None,
                        kind: SessionKind::Project,
                    },
                    crate::events::started(
                        session,
                        message,
                        hya_native_v3_wire::domain::Role::Assistant,
                    ),
                ],
            )
            .await
            .unwrap();
        // A replay of this log fails on the row no reducer can decode.
        sqlx::query("INSERT INTO event_log (session_id, ts, payload) VALUES (?, 1, ?)")
            .bind(session.storage_key())
            .bind(format!(
                r#"{{"type":"future_event","session":"{session}"}}"#
            ))
            .execute(&store.writer_pool)
            .await
            .unwrap();
        store
            .append_event(
                session,
                &Event::MessageFinished {
                    session,
                    message,
                    role: hya_native_v3_wire::domain::Role::Assistant,
                    finish: hya_native_v3_wire::domain::FinishReason::Cancelled,
                    tokens: None,
                    cause: Some(hya_native_v3_wire::domain::FinishCause::Shutdown),
                },
            )
            .await
            .unwrap();
        let resumes: i64 = sqlx::query_scalar("SELECT count(*) FROM pending_resume")
            .fetch_one(&store.writer_pool)
            .await
            .unwrap();
        assert_eq!(resumes, 1);

        let plan: Vec<String> =
            sqlx::query(&format!("EXPLAIN QUERY PLAN {}", *UNARCHIVED_ROOT_SQL))
                .bind(session.storage_key())
                .fetch_all(&store.writer_pool)
                .await
                .unwrap()
                .into_iter()
                .map(|row| row.try_get("detail").unwrap())
                .collect();
        assert!(
            plan.iter()
                .any(|line| line.contains("USING INDEX event_log_session_archive")),
            "{plan:?}"
        );
    }
}
