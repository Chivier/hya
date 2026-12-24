//! Occupies the top of a tool, an API and a contract stack and delegates down.
use hya_bus::bus::{
    self, ExecuteCapabilityRequest, ExecuteCapabilityResponse, InvokeNextRequest, MountBuilder,
    provider,
};
use hya_bus::dispatch::bundle::{bundle_api, tool};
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
const OVER_HOLD: u64 = 14;
const OFFERED: u64 = 15;

struct Read;
struct Layer(Tools<Read>);
impl BundleAuthor for Layer {
    fn new() -> Self {
        Self(Tools::new(Read))
    }
    fn describe(&self) -> DescribeResponse {
        let mut d = DescribeResponse {
            optional: vec![bus::requirement_v2()],
            registrations: vec![
                Registration {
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
                },
                Registration {
                    handle: 2,
                    interface_id: bundle_api::ID,
                    descriptor: Some(Descriptor::Api(b::ApiRegistration {
                        endpoints: vec![b::Endpoint {
                            id: "again".into(),
                            method: w::HttpMethod::Get as i32,
                            scope: b::ApiScope::Global as i32,
                            path: "/again".into(),
                            ..Default::default()
                        }],
                    })),
                },
            ],
            ..Default::default()
        };
        let peer = ["test/bus-a"];
        for mount in [
            MountBuilder::exclusive("hya.api/layered", API).replaces(peer),
            MountBuilder::exclusive("test/text/normalize", CONTRACT)
                .contract(contract::spec(1))
                .replaces(peer),
            MountBuilder::exclusive("hya.api/alone", ALONE),
            MountBuilder::exclusive("hya.api/offered", OFFERED).replaces(peer),
            // The layers below serve these through their bundle APIs.
            MountBuilder::exclusive("hya.api/host-peer", OVER_API).replaces(["test/host-peer"]),
            MountBuilder::exclusive("hya.api/bus-a", OVER_HOLD).replaces(peer),
        ] {
            bus::mount(&mut d, mount.scoped_mode());
        }
        d
    }
    fn route(router: &mut Router<Self>) {
        hya_bus::register_interface!(router, provider);
        hya_bus::register_interface!(router, bundle_api);
        Tools::register(router, |layer| &layer.0);
    }
}

/// `{"on": <point>}` names another mount point, `{"again": true}` re-enters
/// the caller's own stack from the top. Anything else is passed down. With
/// `{"raise": true}` a provider fails like the layer below it, and with
/// `{"offer": <session>}` every provider offers an event of its own.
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
            let mut below = json!({
                "provider": r.served_by.provider,
                "revision": r.served_by.spec.revision,
                "payload": String::from_utf8_lossy(&r.payload),
            });
            if !r.prepared_events.is_empty() {
                below["events"] = json!(
                    r.prepared_events
                        .iter()
                        .map(|e| &e.event)
                        .collect::<Vec<_>>()
                );
            }
            below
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
            OFFERED => ("hya.api/offered", None),
            OVER_HOLD => ("hya.api/bus-a", None),
            _ => return Err(STATUS_INVALID_ARGUMENT.into()),
        };
        if msg.exact != exact || msg.mount_point.as_deref() != Some(point) || msg.stack_cursor != 0
        {
            return Err(STATUS_INVALID_ARGUMENT.into());
        }
        let args: Value = serde_json::from_slice(&msg.payload).unwrap_or_default();
        if let Some(code) = args["fail"].as_u64() {
            return Err((code as u32).into());
        }
        let below = delegate(ctx, msg.payload).await;
        if let (true, Some(code)) = (args["raise"] == true, below["error"].as_u64()) {
            return Err((code as u32).into());
        }
        let mut reply = Packet::new(ExecuteCapabilityResponse {
            exact: msg.exact,
            payload: json!({ "below": below }).to_string().into_bytes(),
            prepared_event_offers: Vec::new(),
        });
        if let Some(session) = args["offer"].as_str() {
            let payload = hya_bus::conversion::json(&mut reply, &json!("layer"))?;
            reply.message.prepared_event_offers = vec![w::PreparedEventOffer {
                session: session.into(),
                kind: "offered".into(),
                payload: Some(payload),
            }];
        }
        Ok(reply)
    }
}

/// `GET /again` calls itself through the bus, without a session, until the
/// host refuses or the calls are clearly unbounded.
impl bundle_api::Handler<CallContext<'_>, AttachmentData> for Layer {
    async fn handle(
        &self,
        ctx: &CallContext<'_>,
        req: Packet<b::HandleRequest, AttachmentData>,
    ) -> Result<Packet<w::BundleApiResult, AttachmentData>, CallError> {
        let query = req.message.query.get("depth");
        let depth: u32 = query.and_then(|d| d.parse().ok()).unwrap_or(0);
        let mut body = json!({ "depth": depth });
        if depth < 40 {
            let next = json!({
                "method": "GET",
                "path": "/again",
                "query": { "depth": (depth + 1).to_string() },
            });
            let point = "hya.api/bus-layer";
            match bus::invoke_point(ctx, point, next.to_string().into_bytes()).await {
                Ok(reply) => {
                    let mut reply: Value =
                        serde_json::from_slice(&reply.payload).map_err(|_| STATUS_DATA_LOSS)?;
                    body = reply["body"].take();
                }
                Err(e) => body["error"] = json!(e.code),
            }
        }
        let mut reply = Packet::new(w::BundleApiResult {
            status: 200,
            ..Default::default()
        });
        reply.message.body = Some(hya_bus::conversion::json(&mut reply, &body)?);
        Ok(reply)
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
