//! Bind application-facing turn admission and capacity requests to a session's lineage.
use super::SessionEngine;
use super::locks::lock;
use super::stream_governor::{
    DEPTH_COUNT, DepthAdmissionMetrics, Permit, Resource, StepReservation, StreamGovernorPolicy,
};
use super::turn_gate::{TurnLease, TurnOutcomeWatch};
use crate::core_kernel::CoreError;
use crate::engine::TurnBinding;
use crate::tool::ToolError;
use hya_domain::domain::{SessionId, TurnId};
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
