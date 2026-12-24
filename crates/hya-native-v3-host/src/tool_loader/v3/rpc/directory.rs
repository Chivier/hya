//! Optional reverse RPC adapter. The normal runtime offer (including
//! offline hosts) is unchanged until the backend attaches a bus explicitly.
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use hya_native_v3_wire::{
    dispatch::host::capability_directory as directory,
    ffi::*,
    rpc::{CallError, Packet, bus},
    wire::host::{
        DiscoverCapabilitiesRequest, DiscoverCapabilitiesResponse, InvokeCapabilityRequest,
        InvokeCapabilityResponse, InvokeNextRequest, OpenBusStreamRequest, OpenBusStreamResponse,
        PreparedEvent,
    },
};

use tokio_util::sync::CancellationToken;

use super::{HOST_MESSAGE_BYTES, HostRpc, Incoming, Reply};
use crate::tool::NextTool;
use crate::tool_loader::v3::{
    Attachment, BUS_INTERFACE, BusCallPort, BusContext, BusHost, Conduit, Payload,
};

struct Directory {
    bus: Arc<dyn BusHost>,
    prepared_commit: Arc<Mutex<()>>,
}

struct DirectoryPort {
    incoming: Incoming,
    prepared_commit: Arc<Mutex<()>>,
}

impl BusCallPort for DirectoryPort {
    fn mint_prepared_event(
        &self,
        out: &mut Packet<InvokeCapabilityResponse, Attachment>,
        event: hya_domain::domain::Event,
    ) -> Result<PreparedEvent, CallError> {
        self.incoming
            .mint_prepared_event(&self.prepared_commit, out, event)
    }

    fn open_bus_conduit(&self, cfg: ConduitConfig) -> Result<(ConduitHandle, Conduit), StatusCode> {
        self.incoming.open_bus_conduit(cfg)
    }

    fn call_lifetime(&self) -> Option<CancellationToken> {
        self.incoming.call_lifetime()
    }

    fn tool_point(&self) -> Option<String> {
        self.incoming.scope()?.tool?.ctx.nested.mount_point()
    }

    fn call_next_tool<'a>(
        &'a self,
        caller: &'a str,
        instance: u64,
        input: serde_json::Value,
    ) -> BoxFuture<'a, Result<NextTool, CallError>> {
        Box::pin(async move {
            let tool = self
                .incoming
                .scope()
                .and_then(|s| s.tool)
                .ok_or(STATUS_FAILED_PRECONDITION)?;
            tool.call_next(&self.incoming, caller, instance, input)
                .await
        })
    }
}

struct DirectoryCall {
    ctx: BusContext,
    port: Arc<dyn BusCallPort>,
}

impl directory::Handler<DirectoryCall, Attachment> for Directory {
    async fn discover<'a>(
        &'a self,
        call: &'a DirectoryCall,
        req: Packet<DiscoverCapabilitiesRequest, Attachment>,
    ) -> Result<Packet<DiscoverCapabilitiesResponse, Attachment>, CallError> {
        call.ctx.check()?;
        if call.ctx.session.is_none() && req.message.mount_point.is_none() {
            return Err(STATUS_PERMISSION_DENIED.into());
        }
        Ok(Packet::new(
            self.bus.discover(call.ctx.clone(), req.message).await?,
        ))
    }

    async fn invoke<'a>(
        &'a self,
        call: &'a DirectoryCall,
        req: Packet<InvokeCapabilityRequest, Attachment>,
    ) -> Result<Packet<InvokeCapabilityResponse, Attachment>, CallError> {
        call.ctx.check()?;
        if call.ctx.session.is_none()
            && (req.message.exact.is_some() || req.message.mount_point.is_none())
        {
            return Err(STATUS_PERMISSION_DENIED.into());
        }
        let port: Arc<dyn BusCallPort> = Arc::clone(&call.port);
        let reply = self
            .bus
            .invoke_packet(call.ctx.clone(), port, bus::unpack(req)?)
            .await?;
        bus::pack_packet(reply)
    }

    async fn invoke_next<'a>(
        &'a self,
        call: &'a DirectoryCall,
        req: Packet<InvokeNextRequest, Attachment>,
    ) -> Result<Packet<InvokeCapabilityResponse, Attachment>, CallError> {
        call.ctx.check()?;
        if call.ctx.session.is_none() {
            return Err(STATUS_PERMISSION_DENIED.into());
        }
        let port: Arc<dyn BusCallPort> = Arc::clone(&call.port);
        let reply = self
            .bus
            .invoke_next(call.ctx.clone(), port, bus::unpack(req)?)
            .await?;
        bus::pack_packet(reply)
    }

    async fn open_stream<'a>(
        &'a self,
        call: &'a DirectoryCall,
        req: Packet<OpenBusStreamRequest, Attachment>,
    ) -> Result<Packet<OpenBusStreamResponse, Attachment>, CallError> {
        call.ctx.check()?;
        if call.ctx.session.is_none() {
            return Err(STATUS_PERMISSION_DENIED.into());
        }
        let port: Arc<dyn BusCallPort> = Arc::clone(&call.port);
        Ok(Packet::new(
            self.bus
                .open_stream(call.ctx.clone(), port, req.message)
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
        let ctx = call.bus_context_opt()?;
        let _lifetime = ctx.cancel.clone().drop_guard();
        ctx.check()?;
        let child = DirectoryCall {
            ctx: ctx.clone(),
            port: Arc::new(DirectoryPort {
                incoming: call.clone(),
                prepared_commit: Arc::clone(&self.prepared_commit),
            }),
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
    let directory = Arc::new(Directory {
        bus,
        prepared_commit: Arc::clone(&rpc.prepared_commit),
    });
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
