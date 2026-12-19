//! Coordinate service activity and cancellation with the bundle and session lifetimes.
use super::{SessionEngine, bundle_sessions};
use crate::core_kernel::CoreError;
use hya_domain::domain::SessionId;

/// While held, keep service activity visible and its bundle generation pinned.
/// Publish the end of activity before releasing the work guard.
pub struct ServiceLease {
    _activity: crate::engine::service_activity::ActivityLease,
    _work: bundle_sessions::BundleWork,
}

impl SessionEngine {
    pub async fn acquire_service_lease(
        &self,
        s: SessionId,
    ) -> Result<crate::engine::ServiceLease, CoreError> {
        self.bundle_root(s).await?;
        Ok(ServiceLease {
            _activity: self.service_leases.acquire(self.bus.clone(), s),
            _work: self.turn_gate.bundle_sessions.start(s, false),
        })
    }
    pub async fn active_sessions(&self) -> (Vec<SessionId>, bool) {
        let mut active = self.admitted_scope_sessions();
        active.extend(self.service_leases.sessions());
        active.extend(self.turn_gate.active_sessions());
        (active.into_iter().collect(), true)
    }
    pub async fn cancel_service_work(&self, s: SessionId) -> bool {
        self.executions.cancel_session(s);
        let mut c = self.cancel_admitted_scope_work(s);
        let services = self
            .generation_for_session(Some(s))
            .snapshot
            .push_services();
        for r in futures::future::join_all(
            services
                .into_iter()
                .map(|svc| async move { svc.cancel_session(s).await }),
        )
        .await
        {
            match r {
                Ok(v) => c |= v,
                Err(error) => {
                    tracing::warn!(session = %s, %error, "native service cancellation failed")
                }
            }
        }
        c
    }
}
