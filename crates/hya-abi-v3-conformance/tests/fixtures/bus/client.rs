//! Standalone consumer. It only knows the contract, never a provider ID.
use hya_bus::conversion::decode_body;
use hya_bus::dispatch::bundle::driver;
use hya_bus::status::*;
use hya_bus::wire::{
    bundle as b,
    handshake::{DescribeResponse, Export},
};
use hya_bus::{AttachmentData, BundleAuthor, CallContext, CallError, Packet, Router, bus};
use serde_json::{Value, json};

#[path = "../../../../../tests/fixtures/bus_contract.rs"]
mod contract;
use contract::spec;

struct Client;
impl BundleAuthor for Client {
    fn new() -> Self {
        Self
    }
    fn describe(&self) -> DescribeResponse {
        DescribeResponse {
            optional: vec![bus::requirement()],
            exports: vec![Export {
                interface: "hya.native.v3.bundle.Driver".into(),
                interface_id: driver::ID,
                revision: driver::REVISION,
                handle: 1,
                name: "normalize".into(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }
    fn route(router: &mut Router<Self>) {
        hya_bus::register_interface!(router, driver);
        router.binary_driver(
            1,
            spec(1),
            None,
            |input| {
                std::str::from_utf8(input).map_err(|_| STATUS_INVALID_ARGUMENT)?;
                Ok(input.into())
            },
            |_provider, output| {
                std::str::from_utf8(output).map_err(|_| STATUS_DATA_LOSS)?;
                Ok(output.into())
            },
        );
    }
}

async fn normalize(ctx: &CallContext<'_>, args: &Value) -> Result<Value, CallError> {
    let preferred = args["provider"].as_str();
    let exact = if args["exact_v1"] == true {
        spec(1)
    } else {
        let found = bus::discover(ctx, &[spec(1), spec(2)], preferred).await?;
        found
            .selected()
            .ok_or(STATUS_FAILED_PRECONDITION)?
            .spec
            .clone()
    };
    let text = args["text"].as_str().ok_or(STATUS_INVALID_ARGUMENT)?;
    let bytes = match exact.revision {
        1 => text.as_bytes().to_vec(),
        2 => json!({"text": text, "locale": "en"})
            .to_string()
            .into_bytes(),
        _ => return Err(STATUS_DATA_LOSS.into()),
    };
    let reply = bus::invoke(ctx, &exact, preferred, bytes).await?;
    let result = match exact.revision {
        1 => String::from_utf8(reply.payload).map_err(|_| STATUS_DATA_LOSS)?,
        _ => serde_json::from_slice::<Value>(&reply.payload)
            .map_err(|_| STATUS_DATA_LOSS)?["normalized"]
            .as_str().ok_or(STATUS_DATA_LOSS)?.to_owned(),
    };
    Ok(json!({"provider":reply.served_by.provider,"revision":exact.revision,"value":result}))
}

impl driver::Handler<CallContext<'_>, AttachmentData> for Client {
    async fn run(
        &self,
        ctx: &CallContext<'_>,
        req: Packet<b::RunRequest, AttachmentData>,
    ) -> Result<Packet<b::RunResponse, AttachmentData>, CallError> {
        let args = decode_body(&req, &req.message.args)?.ok_or(STATUS_INVALID_ARGUMENT)?;
        let output = match normalize(ctx, &args).await {
            Ok(value) => value,
            Err(e) => json!({"error": e.code}),
        };
        Ok(Packet::new(b::RunResponse {
            stdout: output.to_string(),
            ..Default::default()
        }))
    }
}

hya_bus::export_native_bundle_v3!(Client, id = "test/bus-client", version = "1.0.0");
