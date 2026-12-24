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
        router.json_driver(
            1,
            spec(1),
            None,
            |args| {
                if args.boolean("exact_v1") != Some(true) || args.contains_key("provider") {
                    return None;
                }
                let text = args.text("text")?;
                (text.len() <= bus::MAX_PAYLOAD).then(|| text.as_bytes().into())
            },
            finish_v1,
        );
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

fn error_stdout(code: u32) -> String {
    json!({"error": code}).to_string()
}

// Both entry points have the same v1 output, including provider failures.
fn finish_v1(reply: Result<(&str, &[u8]), u32>) -> Result<String, CallError> {
    let (provider, bytes) = match reply {
        Ok(pair) => pair,
        Err(code) => return Ok(error_stdout(code)),
    };
    let Ok(value) = hya_bus::conversion::utf8(bytes) else {
        return Ok(error_stdout(STATUS_DATA_LOSS));
    };
    let mut out = String::with_capacity(provider.len() + value.len() + 48);
    out.push_str(r#"{"provider":"#);
    bus::push_json_string(&mut out, provider).map_err(|_| STATUS_INTERNAL)?;
    out.push_str(r#","revision":1,"value":"#);
    bus::push_json_string(&mut out, value).map_err(|_| STATUS_INTERNAL)?;
    out.push('}');
    Ok(out)
}

fn reply_stdout(reply: Result<bus::Reply, CallError>) -> Result<String, CallError> {
    let reply = reply?;
    Ok(json!({
        "provider": reply.served_by.provider,
        "revision": reply.served_by.spec.revision,
        "payload": String::from_utf8_lossy(&reply.payload),
    })
    .to_string())
}

async fn normalize(ctx: &CallContext<'_>, args: &Value) -> Result<String, CallError> {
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
        2 => {
            let mut input = json!({"text": text, "locale": "en"});
            if args["verify_large"] == true {
                input["test_encoding"] = json!(ctx.encoding() as i32);
            }
            input.to_string().into_bytes()
        }
        _ => return Err(STATUS_DATA_LOSS.into()),
    };
    let reply = bus::invoke(ctx, &exact, preferred, bytes).await?;
    if exact.revision == 1 {
        return finish_v1(Ok((&reply.served_by.provider, &reply.payload)));
    }
    let result = serde_json::from_slice::<Value>(&reply.payload).map_err(|_| STATUS_DATA_LOSS)?;
    let value = result["normalized"].as_str().ok_or(STATUS_DATA_LOSS)?;
    if args["verify_large"] == true {
        // Verify the entire reply here. RunResponse stdout is a control
        // message and cannot carry the large echo back to the test process.
        if value != text.trim() {
            return Err(STATUS_DATA_LOSS.into());
        }
        return Ok(json!({
            "provider": reply.served_by.provider,
            "revision": exact.revision,
            "encoding": ctx.encoding() as i32,
            "bytes": value.len(),
        })
        .to_string());
    }
    Ok(
        json!({"provider":reply.served_by.provider,"revision":exact.revision,"value":value})
            .to_string(),
    )
}

impl driver::Handler<CallContext<'_>, AttachmentData> for Client {
    async fn run(
        &self,
        ctx: &CallContext<'_>,
        req: Packet<b::RunRequest, AttachmentData>,
    ) -> Result<Packet<b::RunResponse, AttachmentData>, CallError> {
        let args: Value = decode_body(&req, &req.message.args)?.ok_or(STATUS_INVALID_ARGUMENT)?;
        let called = if let Some(point) = args["point"].as_str() {
            let payload = args["payload"].to_string().into_bytes();
            reply_stdout(bus::invoke_point(ctx, point, payload).await)
        } else if args["next"] == true {
            reply_stdout(bus::invoke_next(ctx, b"{}".to_vec()).await)
        } else {
            normalize(ctx, &args).await
        };
        let output = match called {
            Ok(value) => value,
            Err(e) => error_stdout(e.code),
        };
        Ok(Packet::new(b::RunResponse {
            stdout: output,
            ..Default::default()
        }))
    }
}

hya_bus::export_native_bundle_v3!(Client, id = "test/bus-client", version = "1.0.0");
