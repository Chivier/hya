//! Optional hya-bus reverse RPCs. The normal runtime offer (including
//! offline hosts) is unchanged until the backend attaches a bus explicitly.
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use hya_native_v3_wire::{
    dispatch::host::capability_directory as directory,
    domain::SessionId,
    ffi::*,
    rpc::{CallError, Packet},
    wire::host::{
        DiscoverCapabilitiesRequest, DiscoverCapabilitiesResponse, InvokeCapabilityRequest,
        InvokeCapabilityResponse,
    },
};
use tokio_util::sync::CancellationToken;

use super::{
    Attachment, HOST_MESSAGE_BYTES, HostRpc, Incoming, Payload, Reply, control::monotonic_ns,
};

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
        let mut opts = super::CallOptions::default();
        super::control::apply_run(&mut opts, super::control::current_run());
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

    /// Both native transports retain the provider's lease through a timeout.
    pub(super) async fn dispatch_until_deadline<T>(
        &self,
        run: impl Future<Output = Result<T, CallError>>,
    ) -> Result<T, CallError> {
        tokio::pin!(run);
        let reply = if let Some(remaining) = self.remaining() {
            tokio::select! {
                result = &mut run => result,
                () = tokio::time::sleep(remaining) => {
                    self.cancel.cancel();
                    let _ = run.await;
                    return Err(STATUS_DEADLINE_EXCEEDED.into());
                }
            }
        } else {
            run.await
        };
        self.check()?;
        reply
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

struct Directory(Arc<dyn BusHost>);

impl directory::Handler<BusContext, Attachment> for Directory {
    async fn discover<'a>(
        &'a self,
        ctx: &'a BusContext,
        req: Packet<DiscoverCapabilitiesRequest, Attachment>,
    ) -> Result<Packet<DiscoverCapabilitiesResponse, Attachment>, CallError> {
        ctx.check()?;
        Ok(Packet::new(
            self.0.discover(ctx.clone(), req.message).await?,
        ))
    }

    async fn invoke<'a>(
        &'a self,
        ctx: &'a BusContext,
        req: Packet<InvokeCapabilityRequest, Attachment>,
    ) -> Result<Packet<InvokeCapabilityResponse, Attachment>, CallError> {
        if req.message.payload.len() > 24 * 1024 {
            return Err(STATUS_RESOURCE_EXHAUSTED.into());
        }
        ctx.check()?;
        let reply = self.0.invoke(ctx.clone(), req.message).await?;
        if reply.payload.len() > 24 * 1024 {
            return Err(STATUS_RESOURCE_EXHAUSTED.into());
        }
        Ok(Packet::new(reply))
    }
}

impl Directory {
    async fn dispatch(&self, call: Incoming, req: Payload) -> Result<Payload, CallError> {
        if req.message.len() > HOST_MESSAGE_BYTES || !req.attachments.is_empty() {
            return Err(STATUS_RESOURCE_EXHAUSTED.into());
        }
        let ctx = call.bus_context()?;
        let _lifetime = ctx.cancel.clone().drop_guard();
        ctx.check()?;
        let run = directory::dispatch(
            self,
            &ctx,
            call.grant_revision,
            call.options.method_id,
            call.options.encoding,
            req,
        );
        let reply = ctx.dispatch_until_deadline(run).await?;
        if reply.message.len() > HOST_MESSAGE_BYTES {
            return Err(STATUS_RESOURCE_EXHAUSTED.into());
        }
        Ok(reply)
    }
}

/// Add hya-bus to a single mounted host. Composing this adapter does not
/// grant the interface to a plugin which did not negotiate it.
pub fn with_bus(mut rpc: HostRpc, bus: Arc<dyn BusHost>) -> HostRpc {
    let directory = Arc::new(Directory(bus));
    let fallback = rpc.dispatch.take();
    rpc.interfaces.retain(|&(_, id, _)| id != directory::ID);
    rpc.interfaces.push(BUS_INTERFACE);
    rpc.dispatch = Some(Arc::new(move |call, pkt| {
        if call.options.interface_id == directory::ID {
            let dir = Arc::clone(&directory);
            Box::pin(async move { Reply::from(dir.dispatch(call, pkt).await) })
        } else if let Some(dispatch) = fallback.as_ref() {
            dispatch(call, pkt)
        } else {
            Box::pin(async { Reply::status(STATUS_UNIMPLEMENTED) })
        }
    }));
    rpc
}

#[cfg(test)]
mod tests;
