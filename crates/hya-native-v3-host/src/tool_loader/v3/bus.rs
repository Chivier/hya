//! Shared directory contract and per-call lifetime for both native transports.
mod drain;

use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use hya_domain::domain::SessionId;
use hya_native_v3_transport::{conduit::Conduit, payload::Attachment};
use hya_native_v3_wire::{
    dispatch::host::capability_directory as directory,
    ffi::*,
    rpc::{CallError, Packet},
    wire::host::{
        DiscoverCapabilitiesRequest, DiscoverCapabilitiesResponse, InvokeCapabilityRequest,
        InvokeCapabilityResponse, InvokeNextRequest, OpenBusStreamRequest, OpenBusStreamResponse,
        PreparedEvent,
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

/// Session and lifetime minted by the caller's native generation.
#[derive(Clone)]
pub struct BusContext {
    /// Session of the borrowing native call, or `None` for global/sessionless
    /// `CapabilityDirectory (16@2)` system-mount calls (`hya.api/*`, `hya.hook/*`).
    pub session: Option<SessionId>,
    /// The earlier of the parent's and request's deadlines, or zero.
    pub deadline_mono_ns: u64,
    /// Cancelled on reverse cancellation, expiry or parent completion.
    pub cancel: CancellationToken,
    /// Current `ExclusiveStack` cursor for `InvokeNext` delegation (0 for root).
    pub stack_cursor: u32,
    /// Logical mount point of the enclosing `ExclusiveStack` call, if any.
    pub mount_point: Option<String>,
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

/// Per-call host operations provided by the transport adapter to [`BusHost`].
pub trait BusCallPort: Send + Sync {
    /// Mint a one-shot [`PreparedEvent`] capability redeemable in `SessionStore.AppendBatch`.
    fn mint_prepared_event(
        &self,
        out: &mut Packet<InvokeCapabilityResponse, Attachment>,
        event: hya_domain::domain::Event,
    ) -> Result<PreparedEvent, CallError>;

    /// Reserve a host-managed Slab conduit on this bundle generation for `OpenStream`.
    fn open_bus_conduit(&self, cfg: ConduitConfig) -> Result<(ConduitHandle, Conduit), StatusCode>;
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

    /// Resolve the exact requested revision or mount point and execute at most once.
    fn invoke<'a>(
        &'a self,
        ctx: BusContext,
        request: InvokeCapabilityRequest,
    ) -> BoxFuture<'a, Result<InvokeCapabilityResponse, CallError>>;

    /// Resolve with access to per-call host operations (e.g. minting one-shot `PreparedEventCapability`).
    fn invoke_packet<'a>(
        &'a self,
        ctx: BusContext,
        _port: Arc<dyn BusCallPort>,
        request: InvokeCapabilityRequest,
    ) -> BoxFuture<'a, Result<Packet<InvokeCapabilityResponse, Attachment>, CallError>> {
        Box::pin(async move {
            let reply = self.invoke(ctx, request).await?;
            Ok(Packet::new(reply))
        })
    }

    /// Delegate down the active `ExclusiveStack` to `stack_cursor + 1`.
    fn invoke_next<'a>(
        &'a self,
        _ctx: BusContext,
        _port: Arc<dyn BusCallPort>,
        _request: InvokeNextRequest,
    ) -> BoxFuture<'a, Result<Packet<InvokeCapabilityResponse, Attachment>, CallError>> {
        Box::pin(async { Err(STATUS_UNIMPLEMENTED.into()) })
    }

    /// Open a bidirectional Slab-backed bus stream (`16@2` `OpenStream`).
    fn open_stream<'a>(
        &'a self,
        _ctx: BusContext,
        _port: Arc<dyn BusCallPort>,
        _request: OpenBusStreamRequest,
    ) -> BoxFuture<'a, Result<OpenBusStreamResponse, CallError>> {
        Box::pin(async { Err(STATUS_UNIMPLEMENTED.into()) })
    }
}
