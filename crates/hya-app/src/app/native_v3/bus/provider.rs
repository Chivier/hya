//! A published slot belongs to one native generation. Do not look it up by
//! bundle name after activation, even if another generation has taken over.
use crate::app::host_runtime::AppHostRuntime;
use crate::app::host_runtime::bus::{Access, Dispatch};
use crate::app::native_generation::bus::{read_spec, write_spec};
use crate::app::native_rpc::{LazyLoaded, Peer};
use crate::engine::hya_bus::{
    self as bus, CallContext, Endpoint, Error, MountHandler, Offer, Spec,
};
use crate::engine::mount_table::ExecutionMode;
use crate::tool_loader::{BusContext, BusLayer, CallOptions, HOST_MESSAGE_BYTES};
use futures::future::BoxFuture;
use hya_domain::domain::bus_mount::{MountPoint, SystemMountKind};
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

/// Callable endpoints of one generation.
#[derive(Default)]
pub(crate) struct Offers {
    pub(crate) contracts: Vec<Offer>,
    pub(crate) mounts: Vec<MountHandler>,
}

pub(crate) fn offers<G: Generation>(
    generation: &Arc<G>,
    host: &AppHostRuntime,
) -> Result<Offers, Error> {
    let desc = &generation.peer().description;
    // A project-only copy or a server-only service in a CLI host cannot START.
    if !generation.has_services()
        && desc
            .exports
            .iter()
            .any(|e| e.interface == "hya.native.v3.bundle.Service")
    {
        return Ok(Offers::default());
    }
    let endpoint = |handle, mode| {
        Arc::new(Provider {
            generation: Arc::downgrade(generation),
            access: host.bus.clone(),
            handle,
            mode,
        })
    };
    let mut out = Offers::default();
    // The SDK lists a contract mount in both tables. Its mount row wins,
    // because only that one carries the execution mode.
    for row in &desc.mount_offers {
        let mode = ExecutionMode::from_proto_u32(row.mode).unwrap_or(ExecutionMode::Scoped);
        if let Some(spec) = row.spec.clone() {
            out.contracts.push(Offer {
                spec: read_spec(spec)?,
                endpoint: endpoint(row.handle, mode),
            });
        }
        // A tool runs through its own export, never through this interface.
        let callable = match MountPoint::parse(&row.point) {
            Ok(MountPoint::System { kind, .. }) => kind != SystemMountKind::Tool,
            _ => false,
        };
        if callable
            && desc
                .exports
                .iter()
                .any(|e| e.interface_id == capability_provider::ID && e.handle == row.handle)
        {
            out.mounts.push(MountHandler {
                point: row.point.clone(),
                endpoint: endpoint(row.handle, mode),
            });
        }
    }
    for row in &desc.capability_offers {
        let spec = read_spec(row.spec.clone().ok_or(Error::Invalid)?)?;
        if out.contracts.iter().all(|o| o.spec != spec) {
            out.contracts.push(Offer {
                spec,
                endpoint: endpoint(row.handle, ExecutionMode::Pure),
            });
        }
    }
    Ok(out)
}

impl<G: Generation> Endpoint for Provider<G> {
    fn execute<'a>(
        &'a self,
        ctx: CallContext,
        spec: Option<&'a Spec>,
        payload: Vec<u8>,
    ) -> BoxFuture<'a, Result<Vec<u8>, Error>> {
        Box::pin(async move {
            let generation = self.generation.upgrade().ok_or(Error::Unavailable)?;
            let lazy = generation.peer();
            let instance = &lazy.bus;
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
                exact: spec.cloned().map(write_spec),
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
            let target = Dispatch {
                access: ctx.access,
                caller: &ctx.caller,
                provider: &lazy.description.bundle_id,
                point: ctx.mount_point.as_deref(),
                session: ctx.session,
            };
            if !self.access.policy.snapshot().permits(target, spec) {
                return Err(Error::Denied);
            }
            BusContext {
                session: Some(ctx.session),
                cancel: ctx.cancel.clone(),
                deadline_mono_ns: ctx.deadline_mono_ns,
                layer: None,
                call_chain: ctx.call_chain.clone(),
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
                        ctx.mount_point.map(|point| BusLayer {
                            point,
                            cursor: ctx.stack_cursor as u32,
                            exact: spec.cloned().map(write_spec),
                        }),
                        ctx.call_chain,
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
            if response
                .exact
                .map(read_spec)
                .transpose()
                .ok()
                .as_ref()
                .map(Option::as_ref)
                != Some(spec)
            {
                return Err(Error::BadReply);
            }
            if response.payload.len() > bus::MAX_PAYLOAD {
                return Err(Error::Limit);
            }
            Ok(response.payload)
        })
    }
}
