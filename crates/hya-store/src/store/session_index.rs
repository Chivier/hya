//! Event-sourced in-memory session summary index.
//!
//! Pure cache of `event_log` and `session` placement rows, seeded at startup
//! from SQLite and updated synchronously at the writer publication boundary.
//! Eliminates full `event_log` `GROUP BY` scans for `list_sessions*`,
//! `session_info`, `session_exists`, and `cached_parent_fast`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{PoisonError, RwLock};

use hya_native_v3_wire::domain::{Envelope, Event, ProjectId, SessionId};
use sqlx::{Row as _, SqlitePool};

use crate::store::{SessionInfo, StoreError, decode_session_key};

#[derive(Clone, Debug)]
struct Entry {
    started_millis: i64,
    updated_millis: i64,
    events: u64,
    has_session_created: bool,
    parent: Option<SessionId>,
    project: Option<ProjectId>,
}

#[derive(Default)]
pub(crate) struct SessionSummaryIndex {
    enabled: AtomicBool,
    permanently_disabled: AtomicBool,
    entries: RwLock<HashMap<SessionId, Entry>>,
}

impl SessionSummaryIndex {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub(crate) fn is_permanently_disabled(&self) -> bool {
        self.permanently_disabled.load(Ordering::Acquire)
    }

    /// Fast path for a freshly created/empty database: enable immediately with
    /// no full-table `GROUP BY` scan.
    pub(crate) fn enable_empty(&self) {
        if self.is_permanently_disabled() {
            return;
        }
        let mut guard = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        guard.clear();
        drop(guard);
        self.enabled.store(true, Ordering::Release);
    }

    /// Permanently disable the in-memory index after an ambiguous commit/delete
    /// failure so reads fall back to SQLite instead of serving stale state.
    pub(crate) fn disable(&self) {
        self.permanently_disabled.store(true, Ordering::Release);
        self.invalidate();
    }

    /// A later list can seed a fresh index under the writer barrier.
    pub(super) fn invalidate(&self) {
        self.enabled.store(false, Ordering::Release);
        self.entries
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    pub(crate) fn contains_any(&self, sessions: &[SessionId]) -> bool {
        if !self.is_enabled() {
            return false;
        }
        let guard = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        sessions.iter().any(|session| guard.contains_key(session))
    }

    /// Seed the index once from the sole writer connection before the queue starts.
    pub(crate) async fn seed_from_pool(&self, pool: &SqlitePool) -> Result<(), StoreError> {
        let rows = sqlx::query(
            "SELECT e.session_id, MIN(e.ts) AS started, MAX(e.ts) AS updated, COUNT(*) AS n, \
                    s.id IS NOT NULL AS has_session, s.parent_id, s.project_id \
             FROM event_log e \
             LEFT JOIN session s ON s.id = e.session_id \
             GROUP BY e.session_id",
        )
        .fetch_all(pool)
        .await?;
        let mut map = HashMap::with_capacity(rows.len());
        for row in rows {
            let key: Vec<u8> = row.try_get("session_id")?;
            let session = decode_session_key(&key)?;
            let started_millis: i64 = row.try_get("started")?;
            let updated_millis: i64 = row.try_get("updated")?;
            let n: i64 = row.try_get("n")?;
            let has_session_created: bool = row.try_get("has_session")?;
            let parent = row
                .try_get::<Option<Vec<u8>>, _>("parent_id")?
                .map(|raw| decode_session_key(&raw))
                .transpose()?;
            let project = row
                .try_get::<Option<String>, _>("project_id")?
                .map(|raw| {
                    raw.parse().map_err(|error| {
                        StoreError::SessionKeyData(format!(
                            "invalid project for {session}: {error}"
                        ))
                    })
                })
                .transpose()?;
            map.insert(
                session,
                Entry {
                    started_millis,
                    updated_millis,
                    events: n.max(0) as u64,
                    has_session_created,
                    parent,
                    project,
                },
            );
        }
        let mut guard = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        *guard = map;
        drop(guard);
        self.enabled.store(true, Ordering::Release);
        Ok(())
    }

    /// Record a batch of newly visible envelopes at the publication boundary.
    pub(crate) fn record_events<'a>(
        &self,
        events: impl IntoIterator<Item = (SessionId, &'a Envelope)>,
    ) {
        if !self.is_enabled() {
            return;
        }
        let mut guard = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        for (session, env) in events {
            let entry = guard.entry(session).or_insert_with(|| Entry {
                started_millis: env.ts_millis,
                updated_millis: env.ts_millis,
                events: 0,
                has_session_created: false,
                parent: None,
                project: None,
            });
            entry.started_millis = entry.started_millis.min(env.ts_millis);
            entry.updated_millis = entry.updated_millis.max(env.ts_millis);
            entry.events = entry.events.saturating_add(1);
            if let Event::SessionCreated {
                parent, project, ..
            } = &env.event
                && !entry.has_session_created
            {
                entry.has_session_created = true;
                entry.parent = *parent;
                entry.project = *project;
            }
        }
    }

    pub(crate) fn remove_all(&self, sessions: impl IntoIterator<Item = SessionId>) {
        if !self.is_enabled() {
            return;
        }
        let mut guard = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        for session in sessions {
            guard.remove(&session);
        }
    }

    pub(crate) fn contains(&self, session: SessionId) -> Option<bool> {
        if !self.is_enabled() {
            return None;
        }
        let guard = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        Some(guard.contains_key(&session))
    }

    /// Returns `true` if `session` belongs to a project (or if index is disabled,
    /// conservatively returns `true` so `session.last_event_ts` is still updated).
    pub(crate) fn has_project(&self, session: SessionId) -> bool {
        if !self.is_enabled() {
            return true;
        }
        let guard = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        guard
            .get(&session)
            .is_some_and(|entry| entry.project.is_some())
    }

    pub(crate) fn cached_parent(&self, session: SessionId) -> Option<Option<SessionId>> {
        if !self.is_enabled() {
            return None;
        }
        let guard = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        guard
            .get(&session)
            .filter(|entry| entry.has_session_created)
            .map(|entry| entry.parent)
    }

    pub(crate) fn session_info(&self, session: SessionId) -> Option<Option<SessionInfo>> {
        if !self.is_enabled() {
            return None;
        }
        let guard = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        Some(guard.get(&session).map(|entry| SessionInfo {
            session,
            started_millis: entry.started_millis,
            updated_millis: entry.updated_millis,
            events: entry.events,
        }))
    }

    pub(crate) fn list_sessions(&self, project: Option<ProjectId>) -> Option<Vec<SessionInfo>> {
        if !self.is_enabled() {
            return None;
        }
        let guard = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        let mut out: Vec<SessionInfo> = guard
            .iter()
            .filter(|(_, entry)| match project {
                None => true,
                Some(project) => entry.has_session_created && entry.project == Some(project),
            })
            .map(|(&session, entry)| SessionInfo {
                session,
                started_millis: entry.started_millis,
                updated_millis: entry.updated_millis,
                events: entry.events,
            })
            .collect();
        out.sort_unstable_by(|a, b| {
            b.updated_millis
                .cmp(&a.updated_millis)
                .then_with(|| b.session.storage_key().cmp(&a.session.storage_key()))
        });
        Some(out)
    }

    pub(crate) fn list_sessions_in_since(
        &self,
        project: ProjectId,
        since_millis: i64,
        limit: usize,
        exclude: Option<SessionId>,
    ) -> Option<Vec<SessionInfo>> {
        if !self.is_enabled() {
            return None;
        }
        let limit = limit.clamp(1, 200);
        let guard = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        let mut out: Vec<SessionInfo> = guard
            .iter()
            .filter(|(session, entry)| {
                entry.has_session_created
                    && entry.project == Some(project)
                    && entry.updated_millis >= since_millis
                    && exclude != Some(**session)
            })
            .map(|(&session, entry)| SessionInfo {
                session,
                started_millis: entry.started_millis,
                updated_millis: entry.updated_millis,
                events: entry.events,
            })
            .collect();
        out.sort_unstable_by(|a, b| {
            b.updated_millis
                .cmp(&a.updated_millis)
                .then_with(|| b.session.storage_key().cmp(&a.session.storage_key()))
        });
        out.truncate(limit);
        Some(out)
    }
}
