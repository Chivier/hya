//! Generations prevent an old miss from overwriting a concurrent invalidation.
use super::{AgentEffortPreference, AgentModelPreference, ModelEffortPreference};
#[cfg(test)]
use std::sync::{Arc, Mutex};
use std::{
    collections::HashMap,
    sync::{PoisonError, RwLock},
};

#[derive(Default)]
struct CacheSlot<T> {
    generation: u64,
    value: Option<T>,
}

#[derive(Default)]
pub(super) struct VersionedCache<T> {
    inner: RwLock<CacheSlot<T>>,
}

impl<T> VersionedCache<T> {
    pub(super) fn read_or_generation<R>(&self, f: impl FnOnce(&T) -> R) -> Result<R, u64> {
        let guard = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        match guard.value.as_ref() {
            Some(value) => Ok(f(value)),
            None => Err(guard.generation),
        }
    }

    pub(super) fn backfill(&self, expected_generation: u64, value: T) {
        let mut guard = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        if guard.generation == expected_generation {
            guard.value = Some(value);
        }
    }

    pub(super) fn invalidate(&self) {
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
    pub(super) agent_effort: VersionedCache<HashMap<String, AgentEffortPreference>>,
    pub(super) agent_model: VersionedCache<Vec<AgentModelPreference>>,
    pub(super) model_effort: VersionedCache<HashMap<(String, String), ModelEffortPreference>>,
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

    pub(super) fn invalidate_agent_effort(&self) {
        self.agent_effort.invalidate();
    }

    pub(super) fn invalidate_agent_model(&self) {
        self.agent_model.invalidate();
    }

    pub(super) fn invalidate_model_effort(&self) {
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
    pub(super) async fn maybe_pause_before_backfill(&self) {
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
