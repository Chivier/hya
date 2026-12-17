use crate::store::error::sqlite;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError, Weak};

use hya_domain::domain::{Envelope, Event, SessionId};
use sqlx::SqliteConnection;

use crate::store::StoreError;

/// Archive and unarchive rows of `event_log`: the exact predicate of the
/// partial index `event_log_session_archive`, so lookups can use it.
pub(super) const ARCHIVE_EVENT: &str = "(instr(payload, '\"session_archived\"') > 0 \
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
    sqlx::query_scalar(&UNARCHIVED_ROOT_SQL)
        .bind(session.storage_key())
        .fetch_one(conn)
        .await
        .map_err(sqlite)
}

pub use hya_session::store::{SessionPlacement, SessionPlacementChange, SessionPlacementObserver};

#[derive(Default)]
pub(crate) struct PlacementFeed {
    observers: OnceLock<Mutex<Vec<Weak<SessionPlacementObserver>>>>,
    // Memory stores have no write queue to order publication after COMMIT.
    pub(crate) memory_writer: Arc<tokio::sync::Mutex<()>>,
}

impl PlacementFeed {
    pub(super) fn subscribe(&self, observer: &Arc<SessionPlacementObserver>) {
        self.observers
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::downgrade(observer));
    }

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

#[cfg(test)]
pub(super) fn unarchived_root_sql() -> &'static str {
    &UNARCHIVED_ROOT_SQL
}
