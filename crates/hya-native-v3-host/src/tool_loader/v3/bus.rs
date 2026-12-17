//! Shared directory contract and per-call lifetime for both native transports.
mod drain;

use std::time::Duration;

use futures::future::BoxFuture;
use hya_domain::domain::SessionId;
use hya_native_v3_wire::{
    dispatch::host::capability_directory as directory,
    ffi::*,
    rpc::CallError,
    wire::host::{
        DiscoverCapabilitiesRequest, DiscoverCapabilitiesResponse, InvokeCapabilityRequest,
        InvokeCapabilityResponse,
    },
};
use tokio_util::sync::CancellationToken;

use super::scope::{CallOptions, apply_run, monotonic_ns};

/// Negotiation offer for an opted-in host that will mount a bus dispatcher.
pub const BUS_INTERFACE: (&str, u32, u32) = (
    "hya.native.v3.host.CapabilityDirectory",
    directory::ID,
    directory::REVISION,
);

/// Session and lifetime minted by the caller's native generation. No staging
/// credentials, provider handles or tool authority cross this boundary.
#[derive(Clone)]
pub struct BusContext {
    /// Session of the borrowing native call.
    pub session: SessionId,
    /// The earlier of the parent's and request's deadlines, or zero.
    pub deadline_mono_ns: u64,
    /// Cancelled on reverse cancellation, expiry or parent completion.
    pub cancel: CancellationToken,
}

impl BusContext {
    /// Apply the current run budget without extending an explicit deadline.
    pub fn inherit_deadline(&mut self) {
        let mut opts = CallOptions::default();
        apply_run(&mut opts, crate::tool::deadline::current().as_deref());
        if opts.deadline_mono_ns != 0
            && (self.deadline_mono_ns == 0 || opts.deadline_mono_ns < self.deadline_mono_ns)
        {
            self.deadline_mono_ns = opts.deadline_mono_ns;
        }
    }

    /// Time left on the monotonic clock, or None for an unbounded call.
    pub fn remaining(&self) -> Option<Duration> {
        (self.deadline_mono_ns != 0)
            .then(|| Duration::from_nanos(self.deadline_mono_ns.saturating_sub(monotonic_ns())))
    }

    /// Recheck immediately before registering an in-flight dispatch.
    pub fn check(&self) -> Result<(), CallError> {
        if self.deadline_mono_ns != 0 && monotonic_ns() >= self.deadline_mono_ns {
            Err(STATUS_DEADLINE_EXCEEDED.into())
        } else if self.cancel.is_cancelled() {
            Err(STATUS_CANCELLED.into())
        } else {
            Ok(())
        }
    }
}

/// Backend scoped to the authenticated caller. Its implementation owns
/// policy, selection and activation. The loader only owns wire and lifetime.
pub trait BusHost: Send + Sync {
    /// Find permitted providers in the current read view.
    fn discover<'a>(
        &'a self,
        ctx: BusContext,
        request: DiscoverCapabilitiesRequest,
    ) -> BoxFuture<'a, Result<DiscoverCapabilitiesResponse, CallError>>;

    /// Resolve the exact requested revision and execute at most once.
    fn invoke<'a>(
        &'a self,
        ctx: BusContext,
        request: InvokeCapabilityRequest,
    ) -> BoxFuture<'a, Result<InvokeCapabilityResponse, CallError>>;
}
