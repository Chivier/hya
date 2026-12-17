//! Bind application-facing turn admission and capacity requests to a session's lineage.
use super::SessionEngine;
use super::locks::lock;
use super::stream_governor::{
    DEPTH_COUNT, DepthAdmissionMetrics, Permit, Resource, StepReservation, StreamGovernorPolicy,
};
use super::turn_gate::{BundleActivityGuard, TurnLease, TurnOutcomeWatch};
use crate::core_kernel::CoreError;
use crate::engine::TurnBinding;
use crate::tool::ToolError;
use hya_domain::domain::{SessionId, TurnId};
use std::sync::Arc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

impl SessionEngine {
    pub fn watch_turn_outcomes(&self, s: SessionId) -> TurnOutcomeWatch {
        self.turn_gate.watch(s)
    }
    pub fn try_begin_turn(&self, s: SessionId) -> Result<TurnLease, CoreError> {
        self.turn_gate.try_acquire(s)
    }
    pub async fn try_begin_session_turn(&self, s: SessionId) -> Result<TurnLease, CoreError> {
        self.bundle_root(s).await?;
        self.try_begin_turn(s)
    }
    pub fn turn_active(&self, s: SessionId) -> bool {
        lock(&self.turn_gate.state).active.contains_key(&s)
    }
    /// When the latest turn or bundle call on `s` ended, if recently.
    pub fn turn_released_at(&self, s: SessionId) -> Option<Instant> {
        lock(&self.turn_gate.state).released_at.get(&s).copied()
    }
    /// Count a call a bundle makes on `s` that can start a turn there (a
    /// turn request, or mail through a bundle API) until the guard drops, so
    /// observers can tell that a turn may be about to start (`bundle_active`).
    pub fn note_bundle_activity(&self, s: SessionId) -> BundleActivityGuard {
        *lock(&self.turn_gate.state)
            .bundle_calls
            .entry(s)
            .or_default() += 1;
        BundleActivityGuard {
            gate: Arc::clone(&self.turn_gate),
            session: s,
        }
    }
    /// Whether a bundle call on `s` is in flight (`note_bundle_activity`).
    pub fn bundle_active(&self, s: SessionId) -> bool {
        lock(&self.turn_gate.state).bundle_calls.contains_key(&s)
    }
    /// Resolves at the next end of a turn or bundle call on any session, a
    /// change of a bundle's background work signal
    /// ([`Self::bundle_background_work`]), or a drain.
    /// Create it before checking the state it reports on, so a change
    /// between the check and the wait is not missed.
    pub fn turn_released(&self) -> std::pin::Pin<Box<tokio::sync::futures::Notified<'_>>> {
        let mut released = Box::pin(self.turn_gate.released.notified());
        released.as_mut().enable();
        released
    }
    pub fn active_turn_identity(&self, s: SessionId) -> Option<u64> {
        lock(&self.turn_gate.state).active.get(&s).map(|t| t.id)
    }
    pub fn active_turn_id(&self, s: SessionId) -> Option<TurnId> {
        lock(&self.turn_gate.state)
            .active
            .get(&s)
            .map(|t| t.turn_id)
    }
    pub fn active_turn_binding(&self, s: SessionId) -> Option<TurnBinding> {
        lock(&self.turn_gate.state)
            .active
            .get(&s)
            .and_then(|t| t.binding.clone())
    }
    pub async fn begin_turn(
        &self,
        s: SessionId,
        c: &CancellationToken,
    ) -> Result<Option<TurnLease>, CoreError> {
        self.bundle_root(s).await?;
        self.turn_gate.acquire(s, c).await
    }
}

impl SessionEngine {
    pub(in crate::engine::engine) async fn admit_model_stream(
        &self,
        d: u32,
        c: &CancellationToken,
    ) -> Result<Permit, CoreError> {
        self.stream_governor
            .admit_turn_resource(Resource::Stream, d, c)
            .await
    }

    pub(super) async fn admit_step(
        &self,
        res: Option<StepReservation>,
        d: u32,
        c: &CancellationToken,
    ) -> Result<Permit, CoreError> {
        match res {
            Some(s) => self.stream_governor.redeem_step(s, c).await,
            None => {
                self.stream_governor
                    .admit_turn_resource(Resource::Step, d, c)
                    .await
            }
        }
    }
}

impl SessionEngine {
    pub async fn admit_unbound_stream(
        &self,
        c: &CancellationToken,
    ) -> Result<impl Drop + Send + use<>, ToolError> {
        let d = match super::turn_gate::held_session() {
            Some(s) => {
                self.session_lineage(s)
                    .await
                    .map_err(|e| ToolError::Other(e.to_string()))?
                    .1
            }
            None => 0,
        };
        self.stream_governor.admit_unbound(d, c).await
    }

    pub async fn reserve_turn_step(&self, s: SessionId) -> Result<StepReservation, CoreError> {
        self.stream_governor
            .reserve_step(self.session_lineage(s).await?.1)
    }

    pub fn configure_stream_governor(&self, policy: StreamGovernorPolicy) -> Result<(), CoreError> {
        self.stream_governor.configure(policy)
    }
    pub fn stream_governor_metrics(&self) -> [DepthAdmissionMetrics; DEPTH_COUNT] {
        self.stream_governor.metrics()
    }
}
