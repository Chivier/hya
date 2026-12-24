//! A published slot belongs to one native generation. Do not look it up by
//! bundle name after activation, even if another generation has taken over.
use super::process::is_tool;
use super::stream::{accept_budget, conduit, conduit_ref, lifetime};
use crate::app::bus_bridge::{self, NativeSide};
use crate::app::host_runtime::AppHostRuntime;
use crate::app::host_runtime::bus::{Access, Dispatch};
use crate::app::native_generation::bus::{read_spec, write_spec};
use crate::app::native_rpc::{LazyLoaded, Peer, offered_events};
use crate::engine::hya_bus::{
    self as bus, CallContext, Endpoint, Error, MountHandler, Offer, Reply, Spec, StreamEndpoint,
    StreamHandler, StreamPeer, StreamRequest,
};
use crate::engine::mount_table::ExecutionMode;
use crate::tool_loader::{
    BusLayer, Call, CallOptions, HOST_MESSAGE_BYTES, LoadedV3, Payload, V3Client,
};
use futures::future::BoxFuture;
use hya_domain::domain::bus_mount::MountPoint;
use hya_native_v3_wire::{
    dispatch::bundle::capability_provider,
    ffi::*,
    rpc::{CallError, Packet, bus as transport},
    wire::{
        ConduitRef,
        bundle::{AcceptBusStreamRequest, ExecuteCapabilityRequest},
    },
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
    /// Every mount whose export implements `OpenStream`, whether or not the
    /// mount advertises streams.
    pub(crate) streams: Vec<StreamHandler>,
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
        let endpoint = endpoint(row.handle, mode);
        let spec = row.spec.clone().map(read_spec).transpose()?;
        if let Some(spec) = spec.clone() {
            out.contracts.push(Offer {
                spec,
                endpoint: endpoint.clone(),
            });
        }
        let Some(export) = desc
            .exports
            .iter()
            .find(|e| e.interface_id == capability_provider::ID && e.handle == row.handle)
        else {
            continue;
        };
        if is_tool(&row.point) {
            continue;
        }
        if export.revision >= capability_provider::OPEN_STREAM.id.since {
            out.streams.push(StreamHandler {
                point: row.point.clone(),
                spec,
                endpoint: endpoint.clone(),
            });
        }
        if matches!(MountPoint::parse(&row.point), Ok(MountPoint::System { .. })) {
            out.mounts.push(MountHandler {
                point: row.point.clone(),
                endpoint,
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

impl<G: Generation> Provider<G> {
    async fn load(&self, generation: &G, ctx: &CallContext) -> Result<Arc<LoadedV3>, Error> {
        let lazy = generation.peer();
        // Hot providers without a service have no START barrier. Avoid
        // registering two waiters for a load that has already completed.
        // Admission still checks retirement, revocation and cancellation.
        if !generation.has_services()
            && let Some(raw) = lazy.get_if_loaded()
        {
            return Ok(Arc::clone(raw));
        }
        tokio::select! {
            biased;
            () = ctx.cancel.cancelled() => Err(Error::Cancelled),
            () = lazy.bus.retiring() => Err(Error::Unavailable),
            result = async {
                lazy.wait_services_ready().await;
                if generation.has_services() && !lazy.bus.ready() {
                    return Err(Error::Unavailable)
                }
                lazy.load_for_bus().await
            } => result,
        }
    }

    /// Recheck policy, cancellation and deadline once the call is admitted.
    fn authorize(
        &self,
        ctx: &CallContext,
        provider: &str,
        spec: Option<&Spec>,
    ) -> Result<(), Error> {
        let target = Dispatch {
            access: ctx.access,
            caller: &ctx.caller,
            provider,
            point: ctx.mount_point.as_deref(),
            session: ctx.session,
        };
        if !self.access.policy.snapshot().permits(target, spec) {
            return Err(Error::Denied);
        }
        lifetime(ctx).check().map_err(|e| {
            if e.code == STATUS_CANCELLED {
                Error::Cancelled
            } else {
                Error::Deadline
            }
        })
    }

    fn start(
        &self,
        client: &V3Client,
        ctx: CallContext,
        spec: Option<&Spec>,
        opts: CallOptions,
        packet: Payload,
    ) -> Result<Call, Error> {
        match self.mode {
            ExecutionMode::Pure => client.invoke_for_session(ctx.session, opts, packet, None),
            ExecutionMode::Scoped => client.invoke_scoped_capability(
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
            ),
        }
        .map_err(|_| Error::Unavailable)
    }
}

fn failure(err: &CallError) -> Error {
    match err.code {
        STATUS_CANCELLED => Error::Cancelled,
        STATUS_DEADLINE_EXCEEDED => Error::Deadline,
        STATUS_RESOURCE_EXHAUSTED => Error::Limit,
        STATUS_INVALID_ARGUMENT => Error::Invalid,
        STATUS_PERMISSION_DENIED => Error::Denied,
        STATUS_UNAVAILABLE => Error::Unavailable,
        // Such as the outcome of its own `invoke_next`.
        code @ STATUS_UNKNOWN..=STATUS_UNAUTHENTICATED if code != STATUS_DATA_LOSS => {
            Error::Provider(code)
        }
        _ => Error::BadReply,
    }
}

/// Whether a reply names the requested contract, or none if none was.
fn echoes(exact: Option<hya_native_v3_wire::wire::CapabilitySpec>, spec: Option<&Spec>) -> bool {
    matches!(exact.map(read_spec).transpose(), Ok(reply) if reply.as_ref() == spec)
}

impl<G: Generation> Endpoint for Provider<G> {
    fn execute<'a>(
        &'a self,
        ctx: CallContext,
        spec: Option<&'a Spec>,
        payload: Vec<u8>,
    ) -> BoxFuture<'a, Result<Reply, Error>> {
        Box::pin(async move {
            let generation = self.generation.upgrade().ok_or(Error::Unavailable)?;
            let lazy = generation.peer();
            let loaded = self.load(&generation, &ctx).await?;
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
            let opts = options(method.id, encoding, &ctx);
            let client = loaded.client();
            let _in_flight = lazy.bus.admit()?;
            self.authorize(&ctx, &lazy.description.bundle_id, spec)?;
            let cancel = ctx.cancel.clone();
            let call = self.start(&client, ctx, spec, opts, packet)?;
            let reply = Peer::wait_with(&client, call, Some(&cancel)).await;
            let response = Peer::decode_reply_raw(encoding, method, reply)
                .and_then(transport::unpack_packet)
                .map_err(|err| failure(&err))?;
            if !echoes(response.message.exact.clone(), spec) {
                return Err(Error::BadReply);
            }
            if response.message.payload.len() > bus::MAX_PAYLOAD {
                return Err(Error::Limit);
            }
            let offers = &response.message.prepared_event_offers;
            if self.mode == ExecutionMode::Pure && !offers.is_empty() {
                return Err(Error::PureEvents);
            }
            let events = offered_events(&response, offers, &lazy.description.bundle_id)
                .map_err(|_| Error::BadReply)?;
            Ok(Reply {
                payload: response.message.payload,
                events,
            })
        })
    }
}

fn options(
    method: hya_native_v3_wire::rpc::MethodId,
    encoding: u32,
    ctx: &CallContext,
) -> CallOptions {
    CallOptions {
        interface_id: method.interface,
        method_id: method.method,
        encoding,
        deadline_mono_ns: ctx.deadline_mono_ns,
        ..Default::default()
    }
}

impl<G: Generation> StreamEndpoint for Provider<G> {
    fn open_stream<'a>(
        &'a self,
        ctx: CallContext,
        spec: Option<&'a Spec>,
        request: StreamRequest,
    ) -> BoxFuture<'a, Result<StreamPeer, Error>> {
        Box::pin(async move {
            let budget = accept_budget(&ctx)?;
            let accept = async {
                let generation = self.generation.upgrade().ok_or(Error::Unavailable)?;
                let loaded = self.load(&generation, &ctx).await?;
                self.accept(&generation, &loaded, &ctx, spec, request).await
            };
            tokio::time::timeout(budget, accept)
                .await
                .unwrap_or(Err(Error::Deadline))
        })
    }
}

impl<G: Generation> Provider<G> {
    async fn accept(
        &self,
        generation: &Arc<G>,
        loaded: &LoadedV3,
        ctx: &CallContext,
        spec: Option<&Spec>,
        request: StreamRequest,
    ) -> Result<StreamPeer, Error> {
        let lazy = generation.peer();
        let method = capability_provider::OPEN_STREAM;
        let encoding = loaded.encoding as u32;
        let client = loaded.client();
        let in_flight = lazy.bus.admit()?;
        self.authorize(ctx, &lazy.description.bundle_id, spec)?;
        let open = |direction| {
            client
                .open_bus_conduit(conduit(&request.limits, direction))
                .map_err(|_| Error::Unavailable)
        };
        let (recv, to_bundle) = open(HOST_TO_BUNDLE)?;
        let (send, from_bundle) = open(BUNDLE_TO_HOST)?;
        let describe = |id| {
            Some(ConduitRef {
                id,
                ..conduit_ref(&request.limits)
            })
        };
        let packet = Packet::new(AcceptBusStreamRequest {
            handle: self.handle,
            exact: spec.cloned().map(write_spec),
            mount_point: ctx.mount_point.clone(),
            stack_cursor: ctx.stack_cursor as u32,
            recv_conduit: describe(recv),
            send_conduit: describe(send),
            stream_id: request.stream_id,
            metadata: request.metadata,
        })
        .encode(encoding)
        .map_err(|_| Error::Invalid)?;
        if packet.message.len() > HOST_MESSAGE_BYTES {
            return Err(Error::Limit);
        }
        let opts = options(method.id, encoding, ctx);
        let call = self.start(&client, ctx.clone(), spec, opts, packet)?;
        // A provider may ignore cancellation. Its generation then waits for the
        // reply, but the caller and the conduits do not.
        let cancel = ctx.cancel.child_token();
        let _abandoned = cancel.clone().drop_guard();
        let reply = tokio::spawn(async move {
            let _in_flight = in_flight;
            Peer::wait_with(&client, call, Some(&cancel)).await
        });
        let reply = tokio::select! {
            biased;
            () = ctx.cancel.cancelled() => return Err(Error::Cancelled),
            () = lazy.bus.retiring() => return Err(Error::Unavailable),
            reply = reply => reply.map_err(|_| Error::Unavailable)?,
        };
        let response = Peer::decode_reply_raw(encoding, method, reply)
            .map_err(|err| match err.code {
                STATUS_UNIMPLEMENTED => Error::Unsupported,
                STATUS_FAILED_PRECONDITION => Error::Refused,
                _ => failure(&err),
            })?
            .message;
        if !response.accepted {
            return Err(Error::Refused);
        }
        if !echoes(response.exact, spec) {
            return Err(Error::BadReply);
        }
        Ok(Box::new(bus_bridge::Provider::Native {
            side: NativeSide {
                to_bundle,
                from_bundle,
            },
            retired: lazy.bus.retirement(),
        }))
    }
}
