//! Authority and run context shared by dispatch, reverse calls and tool batches.
//! Scopes outlive individual waiters, up to the terminal reply or cancellation.
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use hya_domain::domain::SessionId;
use hya_native_v3_wire::{
    rpc::CallError,
    wire::{CapabilitySpec, bundle as b},
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::ffi;
use crate::tool::{
    ToolCtx,
    call_chain::CallChain,
    deadline::{self, RunDeadline},
};

pub(super) type Scopes = Arc<StdMutex<HashMap<u64, Scope>>>;

/// Host-owned authority for staging an extension event and its commit receipt.
pub type EventStager = dyn Fn(
        hya_domain::domain::Event,
        Option<Box<dyn FnOnce() + Send>>,
    ) -> Result<(), crate::tool::host_runtime::HostError>
    + Send
    + Sync;

/// The application fields in a v3 call header.
#[derive(Clone, Copy, Debug, Default)]
pub struct CallOptions {
    /// Numeric interface ID.
    pub interface_id: u32,
    /// Numeric method ID within the interface.
    pub method_id: u32,
    /// Protobuf or protojson.
    pub encoding: u32,
    /// Absolute monotonic deadline, or zero.
    pub deadline_mono_ns: u64,
    /// Total run budget in nanoseconds, or zero.
    pub budget_ns: u64,
    /// Authority minted by the host for the call, or zero.
    pub context_token: ffi::Handle,
}

pub(super) fn nanos(d: Duration) -> u64 {
    d.as_nanos().try_into().unwrap_or(u64::MAX)
}

pub(super) fn monotonic_ns() -> u64 {
    let mut ts = std::mem::MaybeUninit::<libc::timespec>::uninit();
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, ts.as_mut_ptr()) },
        0
    );
    let ts = unsafe { ts.assume_init() };
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64)
}

pub(super) fn apply_run(options: &mut CallOptions, run: Option<&RunDeadline>) {
    if let Some(run) = run
        && options.deadline_mono_ns == 0
        && options.budget_ns == 0
    {
        let elapsed = run.elapsed();
        options.deadline_mono_ns = monotonic_ns()
            .saturating_add(nanos(run.budget().saturating_sub(elapsed)))
            .saturating_sub(nanos(elapsed.saturating_sub(run.budget())))
            .max(1);
        options.budget_ns = nanos(run.budget());
    }
}

/// One layer of an `ExclusiveStack` while a provider executes it.
#[derive(Clone, Debug, PartialEq)]
pub struct BusLayer {
    /// Mount point of the stack.
    pub point: String,
    /// Position in the stack, where 0 is the active owner.
    pub cursor: u32,
    /// Contract of the current call, or `None` for a system mount.
    pub exact: Option<CapabilitySpec>,
}

#[derive(Clone, Default)]
pub(super) struct Scope {
    pub session: Option<SessionId>,
    pub run: Option<deadline::RunContext>,
    pub deadline_mono_ns: u64,
    pub stage: Option<Arc<EventStager>>,
    pub tool: Option<Arc<ToolScope>>,
    pub bus_lifetime: Option<CancellationToken>,
    pub layer: Option<BusLayer>,
    /// Set for a call that serves a bus request. Any other call is a root.
    pub call_chain: Option<CallChain>,
}

impl Scope {
    pub(super) fn for_tool(tool: Arc<ToolScope>) -> Self {
        // Cancellation propagates from a finished tool to its bus requests,
        // but cancelling only those requests must not expire tool cleanup.
        Self {
            bus_lifetime: Some(tool.expired.child_token()),
            tool: Some(tool),
            ..Self::default()
        }
    }

    pub fn deadline(&self) -> Option<&RunDeadline> {
        self.run.as_ref().and_then(deadline::RunContext::deadline)
    }
}

pub(super) struct ToolScope {
    pub ctx: ToolCtx,
    pub name: String,
    pub metadata: b::ToolCallContext,
    pub expired: CancellationToken,
    pub reserve: Option<Arc<crate::tool::tool_host::Reserve>>,
    pub extend: Option<Arc<crate::tool::tool_host::Extend>>,
    pub effects: Mutex<Reservations>,
    pub reverse_calls: tokio_util::task::TaskTracker,
    pub permit: StdMutex<Option<tokio::sync::OwnedSemaphorePermit>>,
}

#[derive(Default)]
pub(super) struct Reservations {
    pub next: u64,
    pub held: HashMap<u64, Reservation>,
}

pub(super) struct Reservation {
    pub paths: Vec<std::path::PathBuf>,
    pub guards: Vec<Arc<dyn Send + Sync>>,
}

impl ToolScope {
    pub(super) fn active(
        &self,
    ) -> Result<tokio_util::task::task_tracker::TaskTrackerToken, CallError> {
        let tok = self.reverse_calls.token();
        self.check_active()?;
        Ok(tok)
    }
    pub(super) fn check_active(&self) -> Result<(), CallError> {
        if self.expired.is_cancelled() || self.ctx.cancel.is_cancelled() {
            Err(ffi::STATUS_CANCELLED.into())
        } else {
            Ok(())
        }
    }
    pub(super) async fn drain_effects(&self) {
        self.reverse_calls.close();
        self.reverse_calls.wait().await;
        self.effects.lock().await.held.clear();
    }
}
