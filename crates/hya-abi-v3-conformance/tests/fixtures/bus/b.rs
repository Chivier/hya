//! Second provider requires a successfully started Service before Execute.
use hya_bus::bus::{self, ExecuteCapabilityRequest, ExecuteCapabilityResponse, provider};
use hya_bus::dispatch::bundle::service;
use hya_bus::status::*;
use hya_bus::wire::{
    Empty, bundle as b,
    handshake::{DescribeResponse, Export},
};
use hya_bus::{AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router};
use hya_native_v3_wire::ffi::BINARY_MAX_PAYLOAD;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
#[path = "../../../../../tests/fixtures/bus_contract.rs"]
mod contract;

struct Localized(AtomicBool);
impl BundleAuthor for Localized {
    fn new() -> Self {
        Self(AtomicBool::new(false))
    }
    fn describe(&self) -> DescribeResponse {
        let mut d = DescribeResponse {
            exports: vec![Export {
                interface: "hya.native.v3.bundle.Service".into(),
                interface_id: service::ID,
                revision: service::REVISION,
                handle: 1,
                name: "dictionary".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        bus::offer(&mut d, 91, "normalize", true, [contract::spec(2)]);
        d
    }
    fn route(router: &mut Router<Self>) {
        hya_bus::register_interface!(router, provider);
        hya_bus::register_interface!(router, service);
    }
}

impl service::Handler<CallContext<'_>, AttachmentData> for Localized {
    async fn start(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Result<Packet<Empty, AttachmentData>, CallError> {
        if self.0.swap(true, Ordering::SeqCst) {
            return Err(STATUS_ALREADY_EXISTS.into());
        }
        Ok(Packet::default())
    }

    async fn stop(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::StopRequest, AttachmentData>,
    ) -> Result<Packet<Empty, AttachmentData>, CallError> {
        self.0.store(false, Ordering::SeqCst);
        Ok(Packet::default())
    }
}

impl provider::Handler<CallContext<'_>, AttachmentData> for Localized {
    async fn execute(
        &self,
        ctx: &CallContext<'_>,
        req: Packet<ExecuteCapabilityRequest, AttachmentData>,
    ) -> Result<Packet<ExecuteCapabilityResponse, AttachmentData>, CallError> {
        if !self.0.load(Ordering::SeqCst) {
            return Err(STATUS_FAILED_PRECONDITION.into());
        }
        let msg = req.message;
        if msg.handle != 91 || msg.exact != Some(contract::spec(2)) || !req.attachments.is_empty() {
            return Err(STATUS_INVALID_ARGUMENT.into());
        }
        let input: Value =
            serde_json::from_slice(&msg.payload).map_err(|_| STATUS_INVALID_ARGUMENT)?;
        if input["locale"] != "en"
            || input["test_encoding"]
                .as_i64()
                .is_some_and(|expected| expected != ctx.encoding() as i64)
        {
            return Err(STATUS_INVALID_ARGUMENT.into());
        }
        // Explicit fault injection for the host's Execute boundary tests.
        if let Some(mode) = input["test_reply"].as_str() {
            let mut reply = Packet::new(ExecuteCapabilityResponse {
                exact: msg.exact,
                payload: Vec::new(),
                prepared_event_offers: Vec::new(),
            });
            match mode {
                "inline" => reply.message.payload = vec![7; BINARY_MAX_PAYLOAD],
                "attached" => reply.message.payload = vec![7; BINARY_MAX_PAYLOAD + 1],
                "at" => reply.message.payload = vec![7; bus::MAX_PAYLOAD],
                "above" => reply.message.payload = vec![7; bus::MAX_PAYLOAD + 1],
                "wrong-contract" => reply.message.exact = Some(contract::spec(1)),
                "oversize-frame" => {
                    let mut spec = contract::spec(2);
                    spec.namespace = "x".repeat(64 * 1024);
                    reply.message.exact = Some(spec);
                }
                "empty-attachment" | "attachment" => {
                    reply.attach(AttachmentData {
                        media: 0,
                        bytes: if mode == "attachment" {
                            vec![1]
                        } else {
                            Vec::new()
                        },
                    })?;
                }
                _ => return Err(STATUS_INVALID_ARGUMENT.into()),
            }
            return Ok(reply);
        }
        let text = input["text"].as_str().ok_or(STATUS_INVALID_ARGUMENT)?;
        Ok(Packet::new(ExecuteCapabilityResponse {
            exact: msg.exact,
            payload: json!({"normalized":text.trim()}).to_string().into_bytes(),
            prepared_event_offers: Vec::new(),
        }))
    }
}
hya_bus::export_native_bundle_v3!(Localized, id = "test/bus-b", version = "1.0.0");
