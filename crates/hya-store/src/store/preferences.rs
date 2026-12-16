//! Durable model and reasoning effort preferences.

use std::collections::HashMap;
#[cfg(test)]
use std::sync::{Arc, Mutex};
use std::sync::{PoisonError, RwLock};

use hya_native_v3_wire::domain::{AgentName, OwnerRunId};
use sqlx::{Row, SqlitePool, sqlite::SqliteRow};

use crate::store::durable_write::MutationKind;
use crate::store::{SessionStore, StoreError};

#[derive(Default)]
struct CacheSlot<T> {
    generation: u64,
    value: Option<T>,
}

#[derive(Default)]
struct VersionedCache<T> {
    inner: RwLock<CacheSlot<T>>,
}

impl<T> VersionedCache<T> {
    fn read_or_generation<R>(&self, f: impl FnOnce(&T) -> R) -> Result<R, u64> {
        let guard = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        match guard.value.as_ref() {
            Some(value) => Ok(f(value)),
            None => Err(guard.generation),
        }
    }

    fn backfill(&self, expected_generation: u64, value: T) {
        let mut guard = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        if guard.generation == expected_generation {
            guard.value = Some(value);
        }
    }

    fn invalidate(&self) {
        let mut guard = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        guard.generation = guard.generation.wrapping_add(1);
        guard.value = None;
    }
}

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct BackfillPause {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[cfg(test)]
impl BackfillPause {
    pub(crate) fn new() -> Self {
        Self {
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
        }
    }

    pub(crate) async fn wait_until_entered(&self) {
        self.entered.notified().await;
    }

    pub(crate) fn release(&self) {
        self.release.notify_one();
    }
}

/// Process-local cache for the three tiny preference tables on file-backed
/// stores owned by `WriteQueue`. Lazily loaded on first read and invalidated on
/// every mutation. A monotonic generation per table prevents a stale miss read
/// from overwriting a concurrent write's invalidation.
#[derive(Default)]
pub(crate) struct PreferenceCache {
    agent_effort: VersionedCache<HashMap<String, AgentEffortPreference>>,
    agent_model: VersionedCache<Vec<AgentModelPreference>>,
    model_effort: VersionedCache<HashMap<(String, String), ModelEffortPreference>>,
    #[cfg(test)]
    before_backfill: Mutex<Option<BackfillPause>>,
}

impl PreferenceCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn invalidate_all(&self) {
        self.invalidate_agent_effort();
        self.invalidate_agent_model();
        self.invalidate_model_effort();
    }

    fn invalidate_agent_effort(&self) {
        self.agent_effort.invalidate();
    }

    fn invalidate_agent_model(&self) {
        self.agent_model.invalidate();
    }

    fn invalidate_model_effort(&self) {
        self.model_effort.invalidate();
    }

    #[cfg(test)]
    pub(crate) fn arm_backfill_pause(&self, pause: BackfillPause) {
        *self
            .before_backfill
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(pause);
    }

    #[cfg(test)]
    async fn maybe_pause_before_backfill(&self) {
        let pause = self
            .before_backfill
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(pause) = pause {
            let released = pause.release.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            pause.entered.notify_one();
            released.await;
        }
    }
}

impl SessionStore {
    /// Read the complete table in SQL order. Only a queued writer can keep
    /// the cache coherent. Capture the generation before reading the rows.
    async fn list_preferences<T, C>(
        &self,
        cache: &VersionedCache<C>,
        sql: &str,
        decode: impl Fn(SqliteRow) -> Result<T, StoreError>,
        read: impl FnOnce(&C) -> Vec<T>,
        index: impl FnOnce(&[T]) -> C,
    ) -> Result<Vec<T>, StoreError> {
        let pool = self.read_pool_checked()?;
        let generation = if self.write_queue.is_some() {
            match cache.read_or_generation(read) {
                Ok(cached) => return Ok(cached),
                Err(generation) => Some(generation),
            }
        } else {
            None
        };
        let rows = sqlx::query(sql).fetch_all(pool).await?;
        let values: Vec<_> = rows.into_iter().map(decode).collect::<Result<_, _>>()?;
        if let Some(generation) = generation {
            #[cfg(test)]
            self.preferences.maybe_pause_before_backfill().await;
            cache.backfill(generation, index(&values));
        }
        Ok(values)
    }

    /// On a single-key miss, move the decoded rows directly into the index.
    async fn cached_effort<K: std::hash::Hash + Eq, V>(
        &self,
        pool: &SqlitePool,
        cache: &VersionedCache<HashMap<K, V>>,
        sql: &str,
        decode: impl Fn(SqliteRow) -> Result<V, StoreError>,
        key: impl Fn(&V) -> K,
        lookup: impl Fn(&HashMap<K, V>) -> Option<V>,
    ) -> Result<Option<V>, StoreError> {
        let generation = match cache.read_or_generation(&lookup) {
            Ok(cached) => return Ok(cached),
            Err(generation) => generation,
        };
        let rows = sqlx::query(sql).fetch_all(pool).await?;
        let mut map = HashMap::with_capacity(rows.len());
        for row in rows {
            let pref = decode(row)?;
            map.insert(key(&pref), pref);
        }
        let result = lookup(&map);
        #[cfg(test)]
        self.preferences.maybe_pause_before_backfill().await;
        cache.backfill(generation, map);
        Ok(result)
    }

    /// Run a preference write and then `invalidate` in a detached task, so a
    /// caller dropped after the write is queued cannot leave the cache stale.
    async fn mutate_preference<const N: usize>(
        &self,
        owner: OwnerRunId,
        sql: &'static str,
        values: [&str; N],
        updated_at: Option<i64>,
        invalidate: fn(&PreferenceCache),
    ) -> Result<(), StoreError> {
        // The queue accounts for the text fields only. A timestamp, if present,
        // is always the final parameter. Own the inputs before detaching.
        let bytes = values.iter().map(|v| v.len()).sum();
        let input = values.map(str::to_owned);
        let store = self.clone();
        tokio::spawn(async move {
            let result = store
                .mutate_owned(
                    owner,
                    MutationKind::Other,
                    bytes,
                    input,
                    move |values, conn| {
                        Box::pin(async move {
                            let mut query = sqlx::query(sql);
                            for value in values {
                                query = query.bind(value.as_str());
                            }
                            if let Some(ms) = updated_at {
                                query = query.bind(ms);
                            }
                            query.execute(conn).await?;
                            Ok(())
                        })
                    },
                )
                .await;
            invalidate(&store.preferences);
            result
        })
        .await
        .map_err(|err| {
            StoreError::from(sqlx::Error::Protocol(format!(
                "preference write task failed: {err}"
            )))
        })?
    }
}

const MAX_AGENT_ID_LENGTH: usize = 1_024;
const MAX_PROVIDER_ID_LENGTH: usize = 1_024;
const MAX_MODEL_ID_LENGTH: usize = 4_096;
const MAX_EFFORT_LENGTH: usize = 64;

/// One persisted effort choice for a stable Agent id.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentEffortPreference {
    /// Stable catalog Agent id.
    pub agent_id: String,
    /// Canonical effort label.
    pub effort: String,
    /// Unix timestamp in milliseconds of the last update.
    pub updated_at: i64,
}

impl SessionStore {
    /// List preferences in stable Agent id order.
    pub async fn list_agent_effort_preferences(
        &self,
    ) -> Result<Vec<AgentEffortPreference>, StoreError> {
        self.list_preferences(
            &self.preferences.agent_effort,
            "SELECT agent_id, effort, updated_at FROM agent_effort_preference ORDER BY agent_id",
            decode_agent_effort_preference,
            |map| {
                let mut out: Vec<_> = map.values().cloned().collect();
                out.sort_unstable_by(|a, b| a.agent_id.cmp(&b.agent_id));
                out
            },
            |out| {
                out.iter()
                    .map(|p| (p.agent_id.clone(), p.clone()))
                    .collect()
            },
        )
        .await
    }

    /// Read one Agent's preference for live request resolution.
    pub async fn get_agent_effort_preference(
        &self,
        agent_id: &str,
    ) -> Result<Option<AgentEffortPreference>, StoreError> {
        let pool = self.read_pool_checked()?;
        if self.write_queue.is_some() {
            return self.cached_effort(
                pool,
                &self.preferences.agent_effort,
                "SELECT agent_id, effort, updated_at FROM agent_effort_preference ORDER BY agent_id",
                decode_agent_effort_preference,
                |p| p.agent_id.clone(),
                |map| map.get(agent_id).cloned(),
            )
            .await;
        }
        let row = sqlx::query(
            "SELECT agent_id, effort, updated_at FROM agent_effort_preference WHERE agent_id = ?",
        )
        .bind(agent_id)
        .fetch_optional(pool)
        .await?;
        row.map(decode_agent_effort_preference).transpose()
    }

    /// Upsert a preference while holding the runtime owner fence.
    pub async fn upsert_agent_effort_preference(
        &self,
        owner: OwnerRunId,
        agent_id: &str,
        effort: &str,
        updated_at: i64,
    ) -> Result<(), StoreError> {
        validate_agent_effort_preference(agent_id, effort)?;
        self.mutate_preference(
            owner,
            "INSERT INTO agent_effort_preference (agent_id, effort, updated_at) VALUES (?, ?, ?)
                         ON CONFLICT(agent_id) DO UPDATE SET
                            effort = excluded.effort, updated_at = excluded.updated_at",
            [agent_id, effort],
            Some(updated_at),
            PreferenceCache::invalidate_agent_effort,
        )
        .await
    }

    /// Clear a preference; absent rows are intentionally idempotent.
    pub async fn clear_agent_effort_preference(
        &self,
        owner: OwnerRunId,
        agent_id: &str,
    ) -> Result<(), StoreError> {
        validate_non_empty_trimmed(agent_id, "agent_id", MAX_AGENT_ID_LENGTH)?;
        self.mutate_preference(
            owner,
            "DELETE FROM agent_effort_preference WHERE agent_id = ?",
            [agent_id],
            None,
            PreferenceCache::invalidate_agent_effort,
        )
        .await
    }
}

/// One durable base-model preference for a catalog Agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentModelPreference {
    /// Stable catalog Agent identity that owns this preference.
    pub agent: AgentName,
    /// Provider identity for the selected base model.
    pub provider_id: String,
    /// Provider-local identity for the selected base model.
    pub model_id: String,
}

impl SessionStore {
    /// List every stored Agent model preference in stable Agent-id order.
    ///
    /// The returned rows are decoded and validated before they leave the store,
    /// so a malformed auxiliary row is reported as typed store data rather than
    /// being silently exposed to callers.
    ///
    /// # Errors
    /// Returns a typed store-data error for malformed rows or a SQLite error
    /// when the query cannot be completed.
    pub async fn list_agent_model_preferences(
        &self,
    ) -> Result<Vec<AgentModelPreference>, StoreError> {
        self.list_preferences(
            &self.preferences.agent_model,
            "SELECT agent_id, provider_id, model_id \
             FROM agent_model_preference ORDER BY agent_id",
            decode_agent_model_preference,
            Clone::clone,
            <[_]>::to_vec,
        )
        .await
    }

    /// Replace one Agent's durable model preference under the runtime-owner fence.
    ///
    /// The owner claim is checked before and after acquiring the SQLite writer
    /// transaction. The second check keeps the row replacement inside the same
    /// writer transaction that establishes the mutation boundary.
    ///
    /// # Errors
    /// Returns a typed store-data error when an identity is empty or exceeds its
    /// bound, [`StoreError::RuntimeOwnerClaimRequired`] without the matching
    /// owner claim, or a SQLite transaction error.
    pub async fn upsert_agent_model_preference(
        &self,
        owner: OwnerRunId,
        entry: &AgentModelPreference,
    ) -> Result<(), StoreError> {
        validate_agent_model_preference(entry)?;
        self.mutate_preference(
            owner,
            "INSERT INTO agent_model_preference (agent_id, provider_id, model_id) \
                 VALUES (?, ?, ?) \
                 ON CONFLICT(agent_id) DO UPDATE SET \
                     provider_id = excluded.provider_id, \
                     model_id = excluded.model_id",
            [entry.agent.as_str(), &entry.provider_id, &entry.model_id],
            None,
            PreferenceCache::invalidate_agent_model,
        )
        .await
    }

    /// Remove one Agent's durable model preference under the runtime-owner fence.
    ///
    /// Removing an absent row succeeds, which makes clearing a preference
    /// idempotent while retaining the same owner and input validation rules as
    /// upsert.
    ///
    /// # Errors
    /// Returns a typed store-data error when the Agent identity is empty or
    /// exceeds its bound, [`StoreError::RuntimeOwnerClaimRequired`] without the
    /// matching owner claim, or a SQLite transaction error.
    pub async fn remove_agent_model_preference(
        &self,
        owner: OwnerRunId,
        agent: &AgentName,
    ) -> Result<(), StoreError> {
        validate_non_empty_trimmed(agent.as_str(), "agent_id", MAX_AGENT_ID_LENGTH)?;
        self.mutate_preference(
            owner,
            "DELETE FROM agent_model_preference WHERE agent_id = ?",
            [agent.as_str()],
            None,
            PreferenceCache::invalidate_agent_model,
        )
        .await
    }
}

/// One persisted effort choice for an exact provider/model pair.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModelEffortPreference {
    /// Provider route identifier.
    pub provider_id: String,
    /// Provider-local model identifier.
    pub model_id: String,
    /// Canonical effort label.
    pub effort: String,
    /// Unix timestamp in milliseconds of the last update.
    pub updated_at: i64,
}

impl SessionStore {
    /// List preferences in stable provider/model order.
    pub async fn list_model_effort_preferences(
        &self,
    ) -> Result<Vec<ModelEffortPreference>, StoreError> {
        self.list_preferences(
            &self.preferences.model_effort,
            "SELECT provider_id, model_id, effort, updated_at
             FROM model_effort_preference ORDER BY provider_id, model_id",
            decode_model_effort_preference,
            |map| {
                let mut out: Vec<_> = map.values().cloned().collect();
                out.sort_unstable_by(|a, b| {
                    a.provider_id
                        .cmp(&b.provider_id)
                        .then_with(|| a.model_id.cmp(&b.model_id))
                });
                out
            },
            |out| {
                out.iter()
                    .map(|p| ((p.provider_id.clone(), p.model_id.clone()), p.clone()))
                    .collect()
            },
        )
        .await
    }

    /// Read one exact provider/model preference for live request resolution.
    pub async fn get_model_effort_preference(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> Result<Option<ModelEffortPreference>, StoreError> {
        let pool = self.read_pool_checked()?;
        if self.write_queue.is_some() {
            return self
                .cached_effort(
                    pool,
                    &self.preferences.model_effort,
                    "SELECT provider_id, model_id, effort, updated_at
                 FROM model_effort_preference ORDER BY provider_id, model_id",
                    decode_model_effort_preference,
                    |p| (p.provider_id.clone(), p.model_id.clone()),
                    |map| {
                        map.get(&(provider_id.to_owned(), model_id.to_owned()))
                            .cloned()
                    },
                )
                .await;
        }
        let row = sqlx::query(
            "SELECT provider_id, model_id, effort, updated_at
             FROM model_effort_preference WHERE provider_id = ? AND model_id = ?",
        )
        .bind(provider_id)
        .bind(model_id)
        .fetch_optional(pool)
        .await?;
        row.map(decode_model_effort_preference).transpose()
    }

    /// Upsert a preference while holding the runtime owner fence.
    pub async fn upsert_model_effort_preference(
        &self,
        owner: OwnerRunId,
        provider_id: &str,
        model_id: &str,
        effort: &str,
        updated_at: i64,
    ) -> Result<(), StoreError> {
        validate_model_effort_preference(provider_id, model_id, effort)?;
        self.mutate_preference(
            owner,
            "INSERT INTO model_effort_preference
                    (provider_id, model_id, effort, updated_at) VALUES (?, ?, ?, ?)
                 ON CONFLICT(provider_id, model_id) DO UPDATE SET
                    effort = excluded.effort, updated_at = excluded.updated_at",
            [provider_id, model_id, effort],
            Some(updated_at),
            PreferenceCache::invalidate_model_effort,
        )
        .await
    }

    /// Clear a preference; absent rows are intentionally idempotent.
    pub async fn clear_model_effort_preference(
        &self,
        owner: OwnerRunId,
        provider_id: &str,
        model_id: &str,
    ) -> Result<(), StoreError> {
        validate_model_key(provider_id, model_id)?;
        self.mutate_preference(
            owner,
            "DELETE FROM model_effort_preference WHERE provider_id = ? AND model_id = ?",
            [provider_id, model_id],
            None,
            PreferenceCache::invalidate_model_effort,
        )
        .await
    }
}

fn validate_agent_effort_preference(agent_id: &str, effort: &str) -> Result<(), StoreError> {
    validate_non_empty_trimmed(agent_id, "agent_id", MAX_AGENT_ID_LENGTH)?;
    validate_non_empty_trimmed(effort, "effort", MAX_EFFORT_LENGTH)
}

fn validate_agent_model_preference(entry: &AgentModelPreference) -> Result<(), StoreError> {
    validate_non_empty_trimmed(entry.agent.as_str(), "agent_id", MAX_AGENT_ID_LENGTH)?;
    validate_model_key(&entry.provider_id, &entry.model_id)
}

fn validate_model_effort_preference(
    provider_id: &str,
    model_id: &str,
    effort: &str,
) -> Result<(), StoreError> {
    validate_model_key(provider_id, model_id)?;
    validate_non_empty_trimmed(effort, "effort", MAX_EFFORT_LENGTH)
}

fn validate_model_key(provider_id: &str, model_id: &str) -> Result<(), StoreError> {
    validate_non_empty_trimmed(provider_id, "provider_id", MAX_PROVIDER_ID_LENGTH)?;
    validate_non_empty_trimmed(model_id, "model_id", MAX_MODEL_ID_LENGTH)
}

fn validate_non_empty_trimmed(
    value: &str,
    field: &'static str,
    maximum: usize,
) -> Result<(), StoreError> {
    if value.trim().is_empty() || value.chars().count() > maximum {
        return Err(StoreError::InvalidPreferenceData {
            field,
            detail: format!(
                "must contain a non-whitespace character and be at most {maximum} characters"
            ),
        });
    }
    Ok(())
}

fn decode_agent_effort_preference(row: SqliteRow) -> Result<AgentEffortPreference, StoreError> {
    let agent_id: String = row.try_get("agent_id")?;
    let effort: String = row.try_get("effort")?;
    validate_agent_effort_preference(&agent_id, &effort)?;
    Ok(AgentEffortPreference {
        agent_id,
        effort,
        updated_at: row.try_get("updated_at")?,
    })
}

fn decode_agent_model_preference(row: SqliteRow) -> Result<AgentModelPreference, StoreError> {
    let agent_id = decode_text(&row, "agent_id")?;
    let provider_id = decode_text(&row, "provider_id")?;
    let model_id = decode_text(&row, "model_id")?;
    let preference = AgentModelPreference {
        agent: AgentName::new(agent_id),
        provider_id,
        model_id,
    };
    validate_agent_model_preference(&preference)?;
    Ok(preference)
}

fn decode_text(row: &SqliteRow, field: &'static str) -> Result<String, StoreError> {
    row.try_get::<String, _>(field)
        .map_err(|error| StoreError::InvalidPreferenceData {
            field,
            detail: error.to_string(),
        })
}

fn decode_model_effort_preference(row: SqliteRow) -> Result<ModelEffortPreference, StoreError> {
    let provider_id: String = row.try_get("provider_id")?;
    let model_id: String = row.try_get("model_id")?;
    let effort: String = row.try_get("effort")?;
    validate_model_effort_preference(&provider_id, &model_id, &effort)?;
    Ok(ModelEffortPreference {
        provider_id,
        model_id,
        effort,
        updated_at: row.try_get("updated_at")?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use hya_native_v3_wire::domain::SessionId;

    #[tokio::test]
    async fn preference_cache_backfill_race_does_not_overwrite_concurrent_write() {
        let _lock = crate::store::file_store_test_lock().await;
        let dir = std::env::temp_dir().join(format!("hya-pref-race-{}", SessionId::new()));
        std::fs::create_dir(&dir).unwrap();
        let db = dir.join("prefs.db");
        let store = Arc::new(SessionStore::connect(db.to_str().unwrap()).await.unwrap());
        let owner = OwnerRunId::new();
        store.claim_runtime_owner(owner).unwrap();

        // 1. Agent effort preference cache backfill race
        store
            .upsert_agent_effort_preference(owner, "build", "low", 1)
            .await
            .unwrap();
        let pause = BackfillPause::new();
        store.preferences.arm_backfill_pause(pause.clone());
        let reader_store = Arc::clone(&store);
        let reader = tokio::spawn(async move {
            reader_store
                .get_agent_effort_preference("build")
                .await
                .unwrap()
        });
        pause.wait_until_entered().await;
        store
            .upsert_agent_effort_preference(owner, "build", "high", 2)
            .await
            .unwrap();
        pause.release();
        let stale_read = reader.await.unwrap().unwrap();
        assert_eq!(stale_read.effort, "low");
        assert_eq!(
            store
                .get_agent_effort_preference("build")
                .await
                .unwrap()
                .unwrap()
                .effort,
            "high"
        );
        assert_eq!(
            store.list_agent_effort_preferences().await.unwrap()[0].effort,
            "high"
        );

        // 2. Agent model preference cache backfill race
        let old_model = AgentModelPreference {
            agent: AgentName::new("build"),
            provider_id: "openai".into(),
            model_id: "gpt-old".into(),
        };
        let new_model = AgentModelPreference {
            agent: AgentName::new("build"),
            provider_id: "openai".into(),
            model_id: "gpt-new".into(),
        };
        store
            .upsert_agent_model_preference(owner, &old_model)
            .await
            .unwrap();
        let pause = BackfillPause::new();
        store.preferences.arm_backfill_pause(pause.clone());
        let reader_store = Arc::clone(&store);
        let reader =
            tokio::spawn(async move { reader_store.list_agent_model_preferences().await.unwrap() });
        pause.wait_until_entered().await;
        store
            .upsert_agent_model_preference(owner, &new_model)
            .await
            .unwrap();
        pause.release();
        assert_eq!(reader.await.unwrap(), vec![old_model]);
        assert_eq!(
            store.list_agent_model_preferences().await.unwrap(),
            vec![new_model]
        );

        // 3. Model effort preference cache backfill race
        store
            .upsert_model_effort_preference(owner, "openai", "gpt-new", "low", 1)
            .await
            .unwrap();
        let pause = BackfillPause::new();
        store.preferences.arm_backfill_pause(pause.clone());
        let reader_store = Arc::clone(&store);
        let reader = tokio::spawn(async move {
            reader_store
                .get_model_effort_preference("openai", "gpt-new")
                .await
                .unwrap()
        });
        pause.wait_until_entered().await;
        store
            .upsert_model_effort_preference(owner, "openai", "gpt-new", "max", 2)
            .await
            .unwrap();
        pause.release();
        assert_eq!(reader.await.unwrap().unwrap().effort, "low");
        assert_eq!(
            store
                .get_model_effort_preference("openai", "gpt-new")
                .await
                .unwrap()
                .unwrap()
                .effort,
            "max"
        );
        assert_eq!(
            store.list_model_effort_preferences().await.unwrap()[0].effort,
            "max"
        );

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn dropped_preference_write_still_invalidates_the_cache() {
        let _lock = crate::store::file_store_test_lock().await;
        let dir = std::env::temp_dir().join(format!("hya-pref-drop-{}", SessionId::new()));
        std::fs::create_dir(&dir).unwrap();
        let store = SessionStore::connect(dir.join("prefs.db").to_str().unwrap())
            .await
            .unwrap();
        let owner = OwnerRunId::new();
        store.claim_runtime_owner(owner).unwrap();
        let effort = async || {
            store
                .get_model_effort_preference("openai", "gpt")
                .await
                .unwrap()
                .unwrap()
                .effort
        };
        store
            .upsert_model_effort_preference(owner, "openai", "gpt", "low", 1)
            .await
            .unwrap();
        assert_eq!(effort().await, "low");

        let mut write =
            Box::pin(store.upsert_model_effort_preference(owner, "openai", "gpt", "max", 2));
        assert!(futures::poll!(&mut write).is_pending());
        drop(write);
        let wait = std::time::Duration::from_secs(5);
        tokio::time::timeout(wait, async {
            while sqlx::query_scalar::<_, String>("SELECT effort FROM model_effort_preference")
                .fetch_one(&store.read_pool)
                .await
                .unwrap()
                != "max"
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the queued write commits without its caller");
        tokio::time::timeout(wait, async {
            while effort().await != "max" {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the committed preference is visible through the cache");

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
