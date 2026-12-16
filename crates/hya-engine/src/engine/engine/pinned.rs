//! Read the generation pinned to a session tree or the currently published generation.
use super::SessionEngine;
use crate::engine::generation::{
    GenerationId, RuntimeGeneration, SessionGenerationInfo, publish_generation,
};
use hya_domain::domain::SessionId;
use std::{sync::Arc, time::Duration};

use super::bundle_sessions::BundleSessions;
use crate::provider::ProviderRouter;

pub(super) fn pinned(
    sessions: &BundleSessions,
    session: SessionId,
) -> Option<Arc<RuntimeGeneration>> {
    let root = sessions.known_root(session).unwrap_or(session);
    sessions.pinned_generation(root)
}
impl SessionEngine {
    /// Wait-free lookup of the [`ProviderRouter`] belonging to `session`'s
    /// pinned generation (or the latest published generation when `None` or unpinned).
    #[must_use]
    pub fn provider_router_for_session(&self, session: Option<SessionId>) -> Arc<ProviderRouter> {
        Arc::clone(self.generation_for_session(session).provider_router())
    }
    pub fn bundle_session_idle_secs(&self) -> u64 {
        self.current_generation().bundle_session_idle().as_secs()
    }

    pub fn with_bundle_session_idle(self, idle: Duration) -> Self {
        publish_generation!(self.generation, bundle_session_idle: Some(&idle));
        self
    }
}

impl SessionEngine {
    /// Wait-free read of the current published runtime generation ID.
    #[must_use]
    pub fn current_generation_id(&self) -> GenerationId {
        self.generation.load().id
    }
    /// Wait-free snapshot of the current published [`RuntimeGeneration`].
    #[must_use]
    pub fn current_generation(&self) -> Arc<RuntimeGeneration> {
        self.generation.load_full()
    }
    /// Return generation isolation metadata for `session` (resolving child
    /// sessions to their root tree).
    #[must_use]
    pub fn session_generation_info(&self, session: SessionId) -> SessionGenerationInfo {
        let latest_generation = self.current_generation_id();
        match self.turn_gate.bundle_sessions.generation_state(session) {
            Some((runtime_generation, reload_pending)) => SessionGenerationInfo {
                runtime_generation,
                latest_generation,
                reload_pending,
            },
            None => SessionGenerationInfo {
                runtime_generation: latest_generation,
                latest_generation,
                reload_pending: false,
            },
        }
    }
    /// Return the [`RuntimeGeneration`] pinned to `session`'s root tree, if pinned.
    #[must_use]
    pub fn pinned_generation(&self, session: SessionId) -> Option<Arc<RuntimeGeneration>> {
        pinned(&self.turn_gate.bundle_sessions, session)
    }
    /// Resolve the active [`RuntimeGeneration`] for `session`, falling back to
    /// the current published generation if unpinned or `None`.
    #[must_use]
    pub fn generation_for_session(&self, session: Option<SessionId>) -> Arc<RuntimeGeneration> {
        session
            .and_then(|s| self.pinned_generation(s))
            .unwrap_or_else(|| self.current_generation())
    }
}
