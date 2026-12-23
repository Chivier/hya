//! A published slot belongs to one native generation. Do not look it up by
//! bundle name after activation, even if another generation has taken over.
use crate::app::host_runtime::AppHostRuntime;
use crate::app::host_runtime::bus::Access;
use crate::app::native_generation::bus::{read_spec, write_spec};
use crate::app::native_rpc::{LazyLoaded, Peer};
use crate::engine::hya_bus::{self as bus, CallContext, Endpoint, Error, Offer, Spec};
use crate::engine::mount_table::ExecutionMode;
use crate::tool_loader::{BusContext, CallOptions, HOST_MESSAGE_BYTES};
use futures::future::BoxFuture;
use hya_native_v3_wire::{
    dispatch::bundle::capability_provider, ffi::*, rpc::bus as transport,
    wire::bundle::ExecuteCapabilityRequest,
};
use std::sync::{Arc, Weak};

const _: () = assert!(bus::MAX_PAYLOAD == BUS_MAX_PAYLOAD);

/// Hold the complete generation during dispatch, without importing the bundle owner.
pub(crate) trait Generation: Send + Sync + 'static {
    fn peer(&self) -> &Arc<LazyLoaded>;
    fn has_services(&self) -> bool;
}

struct Provider<G> {
    generation: Weak<G>,
    access: Arc<Access>,
    handle: u64,
    mode: ExecutionMode,
}

pub(crate) fn offers<G: Generation>(
    generation: &Arc<G>,
    host: &AppHostRuntime,
) -> Result<Vec<Offer>, Error> {
    let desc = &generation.peer().description;
    // A project-only copy or a server-only service in a CLI host cannot START.
    if !generation.has_services()
        && desc
            .exports
            .iter()
            .any(|e| e.interface == "hya.native.v3.bundle.Service")
    {
        return Ok(vec![]);
    }
    let mut out = Vec::with_capacity(desc.capability_offers.len() + desc.mount_offers.len());
    for row in &desc.capability_offers {
        out.push(Offer {
            spec: read_spec(row.spec.clone().ok_or(Error::Invalid)?)?,
            endpoint: Arc::new(Provider {
                generation: Arc::downgrade(generation),
                access: host.bus.clone(),
                handle: row.handle,
                mode: ExecutionMode::Pure,
            }),
        });
    }
    for row in &desc.mount_offers {
        let Some(raw_spec) = row.spec.clone() else {
            continue;
        };
        let mode = ExecutionMode::from_proto_u32(row.mode).unwrap_or(ExecutionMode::Scoped);
        out.push(Offer {
            spec: read_spec(raw_spec)?,
            endpoint: Arc::new(Provider {
                generation: Arc::downgrade(generation),
                access: host.bus.clone(),
                handle: row.handle,
                mode,
            }),
        });
    }
    Ok(out)
}

impl<G: Generation> Endpoint for Provider<G> {
    fn execute<'a>(
        &'a self,
        ctx: CallContext,
        spec: &'a Spec,
        payload: Vec<u8>,
    ) -> BoxFuture<'a, Result<Vec<u8>, Error>> {
        Box::pin(async move {
            let generation = self.generation.upgrade().ok_or(Error::Unavailable)?;
            let lazy = generation.peer();
            let instance = &lazy.bus;
            // Per-call-chain cycle guard + 16-hop cap (replaces cross-session physical waits).
            let mount_point = ctx
                .mount_point
                .clone()
                .unwrap_or_else(|| format!("{}/{}", spec.namespace, spec.operation));
            let _next_chain = ctx
                .call_chain
                .enter_hop(instance.id(), mount_point.clone())?;
            // Hot providers without a service have no START barrier. Avoid
            // registering two waiters for a load that has already completed.
            // Admission below still checks retirement, revocation and cancellation.
            let loaded = if !generation.has_services()
                && let Some(raw) = lazy.get_if_loaded()
            {
                Arc::clone(raw)
            } else {
                tokio::select! {
                    biased;
                    () = ctx.cancel.cancelled() => return Err(Error::Cancelled),
                    () = instance.retiring() => return Err(Error::Unavailable),
                    result = async {
                        lazy.wait_services_ready().await;
                        if generation.has_services() && !instance.ready() {
                            return Err(Error::Unavailable)
                        }
                        lazy.load_for_bus().await
                    } => result?,
                }
            };
            let method = capability_provider::EXECUTE;
            let encoding = loaded.encoding as u32;
            // A legacy handler would see an empty request and could execute it.
            if payload.len() > BINARY_MAX_PAYLOAD && !loaded.description.bus_attachments {
                return Err(Error::Incompatible);
            }
            let packet = transport::pack(ExecuteCapabilityRequest {
                handle: self.handle,
                exact: Some(write_spec(spec.clone())),
                payload,
                mount_point: ctx.mount_point.clone(),
                stack_cursor: ctx.stack_cursor as u32,
            })
            .map_err(|_| Error::Limit)?
            .encode(encoding)
            .map_err(|_| Error::Invalid)?;
            if packet.message.len() > HOST_MESSAGE_BYTES {
                return Err(Error::Limit);
            }
            let opts = CallOptions {
                interface_id: method.id.interface,
                method_id: method.id.method,
                encoding,
                deadline_mono_ns: ctx.deadline_mono_ns,
                ..Default::default()
            };
            let client = loaded.client();
            let _in_flight = instance.admit()?;
            let policy = self.access.policy.snapshot();
            if policy.discover_only
                || !policy.allows(&ctx.caller, &lazy.description.bundle_id, spec, ctx.session)
            {
                return Err(Error::Denied);
            }
            BusContext {
                session: ctx.session,
                cancel: ctx.cancel.clone(),
                deadline_mono_ns: ctx.deadline_mono_ns,
                stack_cursor: ctx.stack_cursor as u32,
                mount_point: Some(mount_point.clone()),
            }
            .check()
            .map_err(|e| {
                if e.code == STATUS_CANCELLED {
                    Error::Cancelled
                } else {
                    Error::Deadline
                }
            })?;
            let call = match self.mode {
                ExecutionMode::Pure => client
                    .invoke_for_session(ctx.session, opts, packet, None)
                    .map_err(|_| Error::Unavailable)?,
                ExecutionMode::Scoped => client
                    .invoke_scoped_capability(
                        ctx.session,
                        opts,
                        packet,
                        None,
                        ctx.stack_cursor as u32,
                        Some(mount_point),
                    )
                    .map_err(|_| Error::Unavailable)?,
            };
            let reply = Peer::wait_with(&client, call, Some(&ctx.cancel)).await;
            let response = Peer::decode_reply_raw(encoding, method, reply)
                .and_then(transport::unpack)
                .map_err(|err| match err.code {
                    STATUS_CANCELLED => Error::Cancelled,
                    STATUS_DEADLINE_EXCEEDED => Error::Deadline,
                    STATUS_RESOURCE_EXHAUSTED => Error::Limit,
                    STATUS_INVALID_ARGUMENT => Error::Invalid,
                    STATUS_PERMISSION_DENIED => Error::Denied,
                    STATUS_UNAVAILABLE => Error::Unavailable,
                    _ => Error::BadReply,
                })?;
            if response.exact.and_then(|raw| read_spec(raw).ok()).as_ref() != Some(spec) {
                return Err(Error::BadReply);
            }
            if response.payload.len() > bus::MAX_PAYLOAD {
                return Err(Error::Limit);
            }
            Ok(response.payload)
        })
    }
}
