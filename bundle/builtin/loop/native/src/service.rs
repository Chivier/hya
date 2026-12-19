//! Managed ABI v3 service tracking `hya/loop` driver
//! lifecycle and run statistics.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use hya_bundle_iteration_driver::session_runs::SessionRuns;
use hya_bus::dispatch::bundle::service;
use hya_bus::wire::{self as w, bundle as b};
use hya_bus::{AttachmentData, CallContext, CallError, Packet};
use serde_json::json;

use crate::driver::LoopRunner;

/// Lifecycle and health service for `hya/loop`.
#[derive(Default)]
pub struct LoopService {
    running: AtomicBool,
    active_runs: AtomicU64,
    completed_runs: AtomicU64,
}

/// RAII guard decrementing `active_runs` and incrementing `completed_runs` on drop.
pub(crate) struct LoopRunGuard {
    service: Arc<LoopService>,
}

impl Drop for LoopRunGuard {
    fn drop(&mut self) {
        self.service.active_runs.fetch_sub(1, Ordering::AcqRel);
        self.service.completed_runs.fetch_add(1, Ordering::AcqRel);
    }
}

impl LoopService {
    /// Construct a new stopped [`LoopService`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record that a loop driver run has entered execution.
    pub(crate) fn enter_run(self: &Arc<Self>) -> LoopRunGuard {
        self.active_runs.fetch_add(1, Ordering::AcqRel);
        LoopRunGuard {
            service: Arc::clone(self),
        }
    }

    /// Number of currently executing loop runs.
    #[must_use]
    pub fn active_runs(&self) -> u64 {
        self.active_runs.load(Ordering::Acquire)
    }

    /// Number of completed loop runs since startup.
    #[must_use]
    pub fn completed_runs(&self) -> u64 {
        self.completed_runs.load(Ordering::Acquire)
    }
}

impl service::Handler<CallContext<'_>, AttachmentData> for LoopService {
    async fn start(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Result<Packet<w::Empty, AttachmentData>, CallError> {
        self.running.store(true, Ordering::Release);
        Ok(Packet::default())
    }

    async fn stop(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::StopRequest, AttachmentData>,
    ) -> Result<Packet<w::Empty, AttachmentData>, CallError> {
        self.running.store(false, Ordering::Release);
        Ok(Packet::default())
    }

    async fn health(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Result<Packet<b::HealthResponse, AttachmentData>, CallError> {
        let healthy = self.running.load(Ordering::Acquire);
        let reply = Packet::new(b::HealthResponse {
            healthy,
            status: if healthy { "ready" } else { "stopped" }.into(),
            details: None,
        });
        let mut reply = reply;
        reply.message.details = Some(hya_bus::conversion::json(
            &mut reply,
            &json!({ "active_runs": self.active_runs(), "completed_runs": self.completed_runs() }),
        )?);
        Ok(reply)
    }
}

/// The service the host starts and stops: [`LoopService`] plus the worker
/// that runs the loops `/loop` starts.
pub struct LoopLifecycle {
    /// Run counters and health.
    pub service: Arc<LoopService>,
    /// Loops started by `/loop` in an open session.
    pub runs: Arc<SessionRuns<LoopRunner>>,
}

impl service::Handler<CallContext<'_>, AttachmentData> for LoopLifecycle {
    async fn start(
        &self,
        runtime: &CallContext<'_>,
        export: Packet<b::ExportRef, AttachmentData>,
    ) -> Result<Packet<w::Empty, AttachmentData>, CallError> {
        self.runs.start(runtime)?;
        self.service.start(runtime, export).await
    }

    async fn stop(
        &self,
        runtime: &CallContext<'_>,
        request: Packet<b::StopRequest, AttachmentData>,
    ) -> Result<Packet<w::Empty, AttachmentData>, CallError> {
        self.runs.stop().await;
        self.service.stop(runtime, request).await
    }

    async fn health(
        &self,
        runtime: &CallContext<'_>,
        export: Packet<b::ExportRef, AttachmentData>,
    ) -> Result<Packet<b::HealthResponse, AttachmentData>, CallError> {
        self.service.health(runtime, export).await
    }
}
