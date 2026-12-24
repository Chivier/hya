//! Shared directory contract and per-call lifetime for both native transports.
mod drain;

use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use hya_domain::domain::SessionId;
use hya_native_v3_transport::{conduit::Conduit, payload::Attachment};
use hya_native_v3_wire::{
    dispatch::{
        bundle::{bundle_api, hook},
        host::capability_directory as directory,
    },
    ffi::*,
    rpc::{CallError, Packet},
    wire::host::{
        DiscoverCapabilitiesRequest, DiscoverCapabilitiesResponse, InvokeCapabilityRequest,
        InvokeCapabilityResponse, InvokeNextRequest, OpenBusStreamRequest, OpenBusStreamResponse,
        PreparedEvent,
    },
};
use tokio_util::sync::CancellationToken;

use super::scope::{BusLayer, CallOptions, Scope, apply_run, monotonic_ns};
use crate::tool::{NextTool, call_chain::CallChain};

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
    /// The mount layer the borrowing native call executes, if any.
    pub layer: Option<BusLayer>,
    /// Bus hops that led to the borrowing native call.
    pub call_chain: CallChain,
}

/// Bus state for native calls that an adapter other than `CapabilityProvider`
/// makes to serve one bus request, such as a bundle API or a hook.
#[derive(Clone)]
pub struct BusFrame {
    /// Hops up to and including the one being served.
    pub call_chain: CallChain,
    /// Bundle ID and layer, when the request reaches a stack through
    /// that bundle's API.
    pub api_layer: Option<(String, BusLayer)>,
    /// Session that a delegated API request keeps, even at a global endpoint,
    /// so that its layer can delegate further.
    pub session: Option<SessionId>,
    /// Deadline of the request, or zero.
    pub deadline_mono_ns: u64,
}

tokio::task_local! { static FRAME: BusFrame; }

impl BusFrame {
    /// Give the frame to native calls started while polling `future`.
    /// Spawned tasks do not inherit it, so a turn starts its own chain.
    pub fn scope<F: Future>(self, future: F) -> impl Future<Output = F::Output> {
        FRAME.scope(self, future)
    }

    /// A scope for a call that names no session but may serve the request.
    /// Without one, its own bus calls would start a new chain.
    pub(super) fn sessionless(opts: &CallOptions) -> Option<Scope> {
        let serves = matches!(opts.interface_id, bundle_api::ID | hook::ID);
        (serves && opts.context_token == 0 && FRAME.try_with(|_| ()).is_ok()).then(Scope::default)
    }

    /// Fill what an ordinary call from `bundle`'s host adapter left open.
    pub(super) fn apply(scope: &mut Scope, opts: &mut CallOptions, bundle: &str) {
        if scope.call_chain.is_some() {
            return;
        }
        let _ = FRAME.try_with(|frame| {
            scope.call_chain = Some(frame.call_chain.clone());
            // Serving the request can cause other calls, such as lifecycle hooks.
            let serves = match &frame.api_layer {
                Some((id, _)) => id == bundle && opts.interface_id == bundle_api::ID,
                None => opts.interface_id == hook::ID,
            };
            if !serves {
                return;
            }
            scope.layer = frame.api_layer.as_ref().map(|(_, layer)| layer.clone());
            scope.session = scope.session.or(frame.session);
            opts.deadline_mono_ns = match (opts.deadline_mono_ns, frame.deadline_mono_ns) {
                (0, t) | (t, 0) => t,
                (a, b) => a.min(b),
            };
        });
    }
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

    /// Open a host-managed Slab conduit on this bundle generation for `OpenStream`.
    /// It closes if the request fails.
    fn open_bus_conduit(&self, cfg: ConduitConfig) -> Result<(ConduitHandle, Conduit), StatusCode>;

    /// Token that ends with the native call this request borrows, or `None`
    /// if that call is over. The request itself may end long before.
    fn call_lifetime(&self) -> Option<CancellationToken>;

    /// Mount point of the tool call this request borrows, if it borrows one.
    fn tool_point(&self) -> Option<String>;

    /// Run the layer below `caller`'s own one in that tool's stack, with the
    /// permissions, effects and lifetime of a nested tool call.
    fn call_next_tool<'a>(
        &'a self,
        caller: &'a str,
        instance: u64,
        input: serde_json::Value,
    ) -> BoxFuture<'a, Result<NextTool, CallError>>;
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
