//! Occupies the top of a tool, an API and a contract stack and delegates down.
use hya_bus::bus::{
    self, ExecuteCapabilityRequest, ExecuteCapabilityResponse, InvokeNextRequest, MountBuilder,
    provider,
};
use hya_bus::dispatch::bundle::tool;
use hya_bus::dispatch::host::capability_directory as directory;
use hya_bus::status::*;
use hya_bus::tools::{Tool, ToolOutput, ToolRequest, Tools};
use hya_bus::wire::{
    self as w, bundle as b,
    handshake::{DescribeResponse, Registration, registration::Descriptor},
};
use hya_bus::{AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router};
use serde_json::{Value, json};
#[path = "../../../../../tests/fixtures/bus_contract.rs"]
mod contract;

const API: u64 = 10;
const CONTRACT: u64 = 11;
const ALONE: u64 = 12;
const OVER_API: u64 = 13;

struct Read;
struct Layer(Tools<Read>);
impl BundleAuthor for Layer {
    fn new() -> Self {
        Self(Tools::new(Read))
    }
    fn describe(&self) -> DescribeResponse {
        let mut d = DescribeResponse {
            optional: vec![bus::requirement_v2()],
            registrations: vec![Registration {
                handle: 1,
                interface_id: tool::ID,
                descriptor: Some(Descriptor::Tool(b::ToolRegistration {
                    schema: Some(w::ToolSchema {
                        name: "read".into(),
                        description: "Read through the next layer.".into(),
                        ..Default::default()
                    }),
                    conduit_completions: true,
                    ..Default::default()
                })),
            }],
            ..Default::default()
        };
        let peer = ["test/bus-a"];
        for mount in [
            MountBuilder::exclusive("hya.api/layered", API).replaces(peer),
            MountBuilder::exclusive("test/text/normalize", CONTRACT)
                .contract(contract::spec(1))
                .replaces(peer),
            MountBuilder::exclusive("hya.api/alone", ALONE),
            // The layer below serves this one through its bundle API.
            MountBuilder::exclusive("hya.api/host-peer", OVER_API).replaces(["test/host-peer"]),
        ] {
            bus::mount(&mut d, mount.scoped_mode());
        }
        d
    }
    fn route(router: &mut Router<Self>) {
        hya_bus::register_interface!(router, provider);
        Tools::register(router, |layer| &layer.0);
    }
}

/// `{"on": <point>}` names another mount point, `{"again": true}` re-enters
/// the caller's own stack from the top. Anything else is passed down.
async fn delegate(ctx: &CallContext<'_>, payload: Vec<u8>) -> Value {
    let args: Value = serde_json::from_slice(&payload).unwrap_or_default();
    let reply = if let Some(point) = args["on"].as_str() {
        ctx.host()
            .call(
                directory::INVOKE_NEXT,
                Packet::new(InvokeNextRequest {
                    payload,
                    mount_point: Some(point.into()),
                }),
            )
            .await
            .map(|_| json!("accepted"))
    } else if args["again"] == true {
        bus::invoke_point(ctx, "hya.api/layered", b"{}".to_vec())
            .await
            .map(|_| json!("accepted"))
    } else {
        bus::invoke_next(ctx, payload).await.map(|r| {
            json!({
                "provider": r.served_by.provider,
                "revision": r.served_by.spec.revision,
                "payload": String::from_utf8_lossy(&r.payload),
            })
        })
    };
    reply.unwrap_or_else(|e| json!({ "error": e.code, "message": e.message }))
}

impl provider::Handler<CallContext<'_>, AttachmentData> for Layer {
    async fn execute(
        &self,
        ctx: &CallContext<'_>,
        req: Packet<ExecuteCapabilityRequest, AttachmentData>,
    ) -> Result<Packet<ExecuteCapabilityResponse, AttachmentData>, CallError> {
        let msg = req.message;
        let (point, exact) = match msg.handle {
            API => ("hya.api/layered", None),
            CONTRACT => ("test/text/normalize", Some(contract::spec(1))),
            ALONE => ("hya.api/alone", None),
            OVER_API => ("hya.api/host-peer", None),
            _ => return Err(STATUS_INVALID_ARGUMENT.into()),
        };
        if msg.exact != exact || msg.mount_point.as_deref() != Some(point) || msg.stack_cursor != 0
        {
            return Err(STATUS_INVALID_ARGUMENT.into());
        }
        let below = delegate(ctx, msg.payload).await;
        Ok(Packet::new(ExecuteCapabilityResponse {
            exact: msg.exact,
            payload: json!({ "below": below }).to_string().into_bytes(),
            prepared_event_offers: Vec::new(),
        }))
    }
}

impl Tool for Read {
    async fn effects(
        &self,
        request: Packet<b::EffectsRequest, AttachmentData>,
    ) -> Result<b::EffectsResponse, CallError> {
        let footprint = b::EffectFootprint {
            effect_class: b::EffectClass::ReadOnly as i32,
            ..Default::default()
        };
        Ok(b::EffectsResponse {
            footprints: vec![footprint; request.message.arguments.len()],
        })
    }

    async fn execute(
        &self,
        ctx: &CallContext<'_>,
        _: u64,
        request: ToolRequest<'_>,
    ) -> Result<ToolOutput, CallError> {
        let index = request
            .message
            .call
            .as_ref()
            .and_then(|call| call.arguments)
            .ok_or(STATUS_INVALID_ARGUMENT)?
            .index as usize;
        let args: Value = serde_json::from_slice(&request.attachments[index].bytes)
            .map_err(|_| STATUS_INVALID_ARGUMENT)?;
        // `lower` replaces the input that the host authorized for this layer.
        let input = args.get("lower").unwrap_or(&args).to_string().into_bytes();
        let below = delegate(ctx, input).await;
        Ok(ToolOutput {
            bytes: json!({ "below": below }).to_string().into_bytes(),
            opaque: false,
            notices: w::NoticesPolicy::Unspecified,
        })
    }
}
hya_bus::export_native_bundle_v3!(Layer, id = "test/bus-layer", version = "1.0.0");
