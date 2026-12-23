//! Optional reverse RPC adapter. The normal runtime offer (including
//! offline hosts) is unchanged until the backend attaches a bus explicitly.
use std::sync::Arc;

use hya_native_v3_wire::{
    dispatch::host::capability_directory as directory,
    ffi::*,
    rpc::{CallError, Packet, bus},
    wire::host::{
        DiscoverCapabilitiesRequest, DiscoverCapabilitiesResponse, InvokeCapabilityRequest,
        InvokeCapabilityResponse, InvokeNextRequest, OpenBusStreamRequest, OpenBusStreamResponse,
    },
};

use super::{HOST_MESSAGE_BYTES, HostRpc, Incoming, Reply};
use crate::tool_loader::v3::{Attachment, BUS_INTERFACE, BusContext, BusHost, Payload};

struct Directory(Arc<dyn BusHost>);

struct DirectoryCall {
    ctx: BusContext,
    incoming: Incoming,
}

impl directory::Handler<DirectoryCall, Attachment> for Directory {
    async fn discover<'a>(
        &'a self,
        call: &'a DirectoryCall,
        req: Packet<DiscoverCapabilitiesRequest, Attachment>,
    ) -> Result<Packet<DiscoverCapabilitiesResponse, Attachment>, CallError> {
        call.ctx.check()?;
        Ok(Packet::new(
            self.0.discover(call.ctx.clone(), req.message).await?,
        ))
    }

    async fn invoke<'a>(
        &'a self,
        call: &'a DirectoryCall,
        req: Packet<InvokeCapabilityRequest, Attachment>,
    ) -> Result<Packet<InvokeCapabilityResponse, Attachment>, CallError> {
        call.ctx.check()?;
        let reply = self
            .0
            .invoke_packet(call.ctx.clone(), &call.incoming, bus::unpack(req)?)
            .await?;
        bus::pack_packet(reply)
    }

    async fn invoke_next<'a>(
        &'a self,
        call: &'a DirectoryCall,
        req: Packet<InvokeNextRequest, Attachment>,
    ) -> Result<Packet<InvokeCapabilityResponse, Attachment>, CallError> {
        call.ctx.check()?;
        let reply = self
            .0
            .invoke_next(call.ctx.clone(), &call.incoming, bus::unpack(req)?)
            .await?;
        bus::pack_packet(reply)
    }

    async fn open_stream<'a>(
        &'a self,
        call: &'a DirectoryCall,
        req: Packet<OpenBusStreamRequest, Attachment>,
    ) -> Result<Packet<OpenBusStreamResponse, Attachment>, CallError> {
        call.ctx.check()?;
        Ok(Packet::new(
            self.0
                .open_stream(call.ctx.clone(), &call.incoming, req.message)
                .await?,
        ))
    }
}

impl Directory {
    async fn dispatch(self: Arc<Self>, call: Incoming, req: Payload) -> Result<Payload, CallError> {
        let allows_attachments = matches!(
            call.options.method_id,
            m if m == directory::INVOKE.id.method || m == directory::INVOKE_NEXT.id.method
        );
        if req.message.len() > HOST_MESSAGE_BYTES
            || (!req.attachments.is_empty() && !allows_attachments)
        {
            return Err(STATUS_RESOURCE_EXHAUSTED.into());
        }
        let ctx = call.bus_context()?;
        let _lifetime = ctx.cancel.clone().drop_guard();
        ctx.check()?;
        let child = DirectoryCall {
            ctx: ctx.clone(),
            incoming: call.clone(),
        };
        let (revision, opts) = (call.grant_revision, call.options);
        let run = async move {
            directory::dispatch(&*self, &child, revision, opts.method_id, opts.encoding, req).await
        };
        let reply = if ctx.deadline_mono_ns == 0 {
            // Admitted reverse calls already run to terminal on waiter drop.
            let result = run.await;
            ctx.check()?;
            result?
        } else {
            let (runtime, drains) = call.bus_runtime();
            ctx.dispatch_until_deadline(run, runtime, drains).await?
        };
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
