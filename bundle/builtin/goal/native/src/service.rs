//! Managed ABI v3 service backing the `hya/goal` native bundle.

use std::sync::atomic::{AtomicBool, Ordering};

use hya_bus::dispatch::bundle::service;
use hya_bus::wire::{self as w, bundle as b};
use hya_bus::{AttachmentData, CallContext, CallError, Packet};

/// Stable bundle identity for the built-in goal-mode bundle.
pub const BUNDLE_ID: &str = "hya/goal";

/// Stable service identifier within `hya/goal`.
pub const GOAL_SERVICE_ID: &str = "goal";

/// Lifecycle service tracking readiness of the `hya/goal` native driver.
#[derive(Debug, Default)]
pub struct GoalDriverService {
    started: AtomicBool,
}

impl GoalDriverService {
    /// Construct a new stopped [`GoalDriverService`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Return `true` when the service has been started and not yet stopped.
    #[must_use]
    pub fn is_started(&self) -> bool {
        self.started.load(Ordering::Acquire)
    }
}

impl service::Handler<CallContext<'_>, AttachmentData> for GoalDriverService {
    async fn start(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Result<Packet<w::Empty, AttachmentData>, CallError> {
        self.started.store(true, Ordering::Release);
        Ok(Packet::default())
    }

    async fn stop(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::StopRequest, AttachmentData>,
    ) -> Result<Packet<w::Empty, AttachmentData>, CallError> {
        self.started.store(false, Ordering::Release);
        Ok(Packet::default())
    }

    async fn health(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Result<Packet<b::HealthResponse, AttachmentData>, CallError> {
        let healthy = self.started.load(Ordering::Acquire);
        let reply = Packet::new(b::HealthResponse {
            healthy,
            status: if healthy { "ready" } else { "stopped" }.into(),
            details: None,
        });

        Ok(reply)
    }
}
