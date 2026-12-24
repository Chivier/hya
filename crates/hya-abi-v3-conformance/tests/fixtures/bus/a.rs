//! First provider also implements a legacy declared Hook and is the lower
//! layer of `test/bus-layer`.
use hya_bus::bus::{
    self, ExecuteCapabilityRequest, ExecuteCapabilityResponse, MountBuilder, provider,
};
use hya_bus::dispatch::bundle::{bundle_api, hook};
use hya_bus::status::*;
use hya_bus::wire::{
    self as w, bundle as b,
    handshake::{DescribeResponse, Registration, registration},
};
use hya_bus::{AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router};
#[path = "../../../../../tests/fixtures/bus_contract.rs"]
mod contract;

struct Basic;
impl BundleAuthor for Basic {
    fn new() -> Self {
        Self
    }
    fn describe(&self) -> DescribeResponse {
        let mut d = DescribeResponse {
            registrations: vec![
                Registration {
                    handle: 1,
                    interface_id: hook::ID,
                    descriptor: Some(registration::Descriptor::Hook(b::HookRegistration {
                        declared_points: vec!["test/bus-a:legacy".into()],
                        ..Default::default()
                    })),
                },
                Registration {
                    handle: 2,
                    interface_id: bundle_api::ID,
                    descriptor: Some(registration::Descriptor::Api(b::ApiRegistration {
                        endpoints: vec![b::Endpoint {
                            id: "hold".into(),
                            method: w::HttpMethod::Post as i32,
                            scope: b::ApiScope::Session as i32,
                            path: "/hold".into(),
                            ..Default::default()
                        }],
                    })),
                },
            ],
            ..Default::default()
        };
        bus::offer(&mut d, 42, "normalize", false, [contract::spec(1)]);
        bus::mount(
            &mut d,
            // Advertised, but without an `open_stream` handler.
            MountBuilder::exclusive("hya.api/layered", 43)
                .pure_mode()
                .with_streams(),
        );
        bus::mount(
            &mut d,
            MountBuilder::exclusive("hya.api/offered", 44).scoped_mode(),
        );
        d
    }
    fn route(router: &mut Router<Self>) {
        hya_bus::register_interface!(router, provider);
        hya_bus::register_interface!(router, hook);
        hya_bus::register_interface!(router, bundle_api);
    }
}

impl hook::Handler<CallContext<'_>, AttachmentData> for Basic {
    async fn invoke_declared(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::InvokeDeclaredRequest, AttachmentData>,
    ) -> Result<Packet<b::InvokeDeclaredResponse, AttachmentData>, CallError> {
        let mut reply = Packet::new(b::InvokeDeclaredResponse::default());
        let out = hya_bus::conversion::json(&mut reply, &serde_json::json!("legacy"))?;
        reply.message.output = Some(out);
        Ok(reply)
    }
}

/// `POST /hold` returns only when it is cancelled, and records that.
impl bundle_api::Handler<CallContext<'_>, AttachmentData> for Basic {
    async fn handle(
        &self,
        ctx: &CallContext<'_>,
        req: Packet<b::HandleRequest, AttachmentData>,
    ) -> Result<Packet<w::BundleApiResult, AttachmentData>, CallError> {
        let body: serde_json::Value = hya_bus::conversion::decode_body(&req, &req.message.body)?
            .ok_or(STATUS_INVALID_ARGUMENT)?;
        let marker = std::path::Path::new(body["marker"].as_str().ok_or(STATUS_INVALID_ARGUMENT)?);
        std::fs::create_dir(marker).map_err(|_| STATUS_INTERNAL)?;
        ctx.cancellation().cancelled().await;
        std::fs::create_dir(marker.join("cancelled")).map_err(|_| STATUS_INTERNAL)?;
        Err(STATUS_CANCELLED.into())
    }
}

impl provider::Handler<CallContext<'_>, AttachmentData> for Basic {
    async fn execute(
        &self,
        _: &CallContext<'_>,
        req: Packet<ExecuteCapabilityRequest, AttachmentData>,
    ) -> Result<Packet<ExecuteCapabilityResponse, AttachmentData>, CallError> {
        let msg = req.message;
        if matches!(msg.handle, 43 | 44) {
            let point = msg.mount_point.as_deref().unwrap_or_default();
            if msg.exact.is_some() {
                return Err(STATUS_INVALID_ARGUMENT.into());
            }
            let mut reply = Packet::new(ExecuteCapabilityResponse {
                payload: format!("{point}@{}", msg.stack_cursor).into_bytes(),
                ..Default::default()
            });
            let args: serde_json::Value = serde_json::from_slice(&msg.payload).unwrap_or_default();
            if let Some(session) = args["offer"].as_str() {
                let payload = hya_bus::conversion::json(&mut reply, &serde_json::json!("a"))?;
                reply.message.prepared_event_offers = vec![w::PreparedEventOffer {
                    session: session.into(),
                    kind: "offered".into(),
                    payload: Some(payload),
                }];
            }
            return Ok(reply);
        }
        if msg.handle != 42 || msg.exact != Some(contract::spec(1)) || !req.attachments.is_empty() {
            return Err(STATUS_INVALID_ARGUMENT.into());
        }
        let text = std::str::from_utf8(&msg.payload).map_err(|_| STATUS_INVALID_ARGUMENT)?;
        if let Some(code) = text.strip_prefix("fail:") {
            return Err(code
                .parse::<u32>()
                .map_err(|_| STATUS_INVALID_ARGUMENT)?
                .into());
        }
        if let Some(marker) = text.strip_prefix("slow:") {
            let path = std::path::Path::new(marker);
            // Publish each transition in one filesystem operation. A waiter
            // must never observe a partially written marker.
            std::fs::create_dir(path).map_err(|_| STATUS_INTERNAL)?;
            // Block until the test has seen its caller return.
            let (start, release) = (std::time::Instant::now(), path.join("release"));
            while !release.exists() && start.elapsed().as_secs() < 30 {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            std::fs::create_dir(path.join("drained")).map_err(|_| STATUS_INTERNAL)?;
        }
        Ok(Packet::new(ExecuteCapabilityResponse {
            exact: msg.exact,
            payload: text.trim().as_bytes().to_vec(),
            prepared_event_offers: Vec::new(),
        }))
    }
}
hya_bus::export_native_bundle_v3!(Basic, id = "test/bus-a", version = "1.0.0");
