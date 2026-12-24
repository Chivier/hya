//! Standalone consumer. It only knows the contract, never a provider ID.
use hya_bus::bus::Spec;
use hya_bus::conduit::{ConduitBatch, ConduitConfig, ConduitRecord};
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
    let mut out = json!({
        "provider": reply.served_by.provider,
        "revision": reply.served_by.spec.revision,
        "payload": String::from_utf8_lossy(&reply.payload),
    });
    if !reply.prepared_events.is_empty() {
        out["events"] = json!(
            reply
                .prepared_events
                .iter()
                .map(|e| &e.event)
                .collect::<Vec<_>>()
        );
    }
    Ok(out.to_string())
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
    if args["events"] == true {
        return reply_stdout(Ok(reply));
    }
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

/// Alternate two sessions and every other header field.
fn record(stream: u64, seq: u64, args: &Value) -> ConduitRecord {
    let vary = args["vary"] == true;
    let pick = |n| if vary { seq % n } else { 0 };
    ConduitRecord {
        kind: 1 + pick(3) as u32,
        flags: pick(7) as u32,
        session_id: args["session"].as_u64().unwrap_or(1) + pick(2),
        stream_id: stream,
        conflation_key: pick(5),
        seq,
        payload: vec![seq as u8; args["size"].as_u64().unwrap_or(0) as usize],
    }
}

/// Read until `count` records or the end of the stream.
async fn read(
    stream: &bus::BusStream<'_>,
    session: u64,
    count: u64,
) -> (Vec<ConduitRecord>, Option<u32>) {
    let mut seen = Vec::new();
    while (seen.len() as u64) < count {
        match stream.recv_batch(session, 8).await {
            Ok(batch) => seen.extend(batch),
            Err(e) => return (seen, Some(e.code)),
        }
    }
    (seen, None)
}

/// `metadata` goes to the provider, `then` is what this side does.
async fn stream(ctx: &CallContext<'_>, args: &Value) -> Result<Value, CallError> {
    let exact = args["exact"].as_object().map(|s| Spec {
        namespace: s["namespace"].as_str().unwrap_or_default().into(),
        operation: s["operation"].as_str().unwrap_or_default().into(),
        major: 1,
        revision: 1,
        schema_sha256: vec![s["schema"].as_u64().unwrap_or_default() as u8; 32],
    });
    let own = spec(1);
    let point = args["stream"].as_str().unwrap_or_default();
    let target = match (&exact, args["preferred"].as_str()) {
        (Some(exact), preferred) => bus::StreamTarget::Contract { exact, preferred },
        (None, preferred) if args["own_contract"] == true => bus::StreamTarget::Contract {
            exact: &own,
            preferred,
        },
        (None, Some(preferred)) => bus::StreamTarget::PointOn { point, preferred },
        (None, None) => bus::StreamTarget::Point(point),
    };
    // Zeros ask the host for its defaults.
    let config = ConduitConfig {
        direction: 0,
        delivery_class: 0,
        record_kind: 0,
        session_byte_cap: args["session_bytes"].as_u64().unwrap_or(0),
        global_byte_cap: 0,
        session_record_cap: args["window"].as_u64().unwrap_or(0) as usize,
        global_record_cap: 0,
    };
    let metadata = args["metadata"].to_string().into_bytes();
    let stream = bus::open_stream_with_metadata(ctx, target, config, metadata).await?;
    let id = stream.stream_id();
    let (count, session) = (
        args["count"].as_u64().unwrap_or(0),
        args["read"].as_u64().unwrap_or(0),
    );
    let mut sent: ConduitBatch = (1..=count).map(|seq| record(id, seq, args)).collect();
    if let (Some(session), Some(last)) = (args["last_session"].as_u64(), sent.back_mut()) {
        last.session_id = session;
    }
    let mut out = json!({
        "provider": stream.served_by().provider,
        "revision": stream.served_by().spec.revision,
    });
    let push = async |sent: &mut ConduitBatch| {
        stream.send_conduit().push(sent).await.err().map(|e| e.code)
    };
    match args["then"].as_str() {
        // Push and read at once, then close only the sending direction.
        Some("echo") => {
            let want: Vec<_> = sent.iter().cloned().collect();
            let (pushed, (mut got, _)) =
                tokio::join!(push(&mut sent), read(&stream, session, count));
            // Order holds within a session.
            let ordered = |rows: &[ConduitRecord]| {
                let mut last = std::collections::HashMap::new();
                rows.iter()
                    .all(|r| last.insert(r.session_id, r.seq).is_none_or(|p| p < r.seq))
            };
            out["ordered"] = json!(ordered(&got));
            got.sort_by_key(|r| r.seq);
            let same = want.iter().zip(&got).all(|(a, b)| {
                (
                    a.kind,
                    a.flags,
                    a.session_id,
                    a.stream_id,
                    a.conflation_key,
                    a.seq,
                ) == (
                    b.kind,
                    b.flags,
                    b.session_id,
                    b.stream_id,
                    b.conflation_key,
                    b.seq,
                ) && a.payload == b.payload
            });
            out["pushed"] = json!(pushed);
            out["received"] = json!(got.len());
            out["same"] = json!(same);
            if args["mismatch"] == true {
                let rows = got.iter().map(|r| (r.seq, r.session_id, r.flags));
                out["rows"] = json!(rows.take(4).collect::<Vec<_>>());
            }
            // Already closed if the stream failed.
            let _ = stream.send_conduit().close();
            out["end"] = json!(read(&stream, session, u64::MAX).await.1);
        }
        // Read only after both windows had time to fill.
        Some("duplex") => {
            let (pushed, (got, _)) = tokio::join!(push(&mut sent), async {
                for _ in 0..2000 {
                    tokio::task::yield_now().await;
                }
                read(&stream, session, count).await
            });
            out["pushed"] = json!(pushed);
            out["received"] = json!(got.len());
        }
        // Close the sending direction at once, then read to the end.
        Some("finish") => {
            out["pushed"] = json!(push(&mut sent).await);
            let _ = stream.send_conduit().close();
            let (got, end) = read(&stream, session, u64::MAX).await;
            out["received"] = json!(got.len());
            out["bytes"] = json!(got.iter().map(|r| r.payload.len()).sum::<usize>());
            out["end"] = json!(end);
        }
        // Close the sending direction and return at once.
        Some("upload") => {
            out["pushed"] = json!(push(&mut sent).await);
            stream.send_conduit().close()?;
        }
        // Send only after the other side has ended its direction.
        Some("answer") => {
            let (got, end) = read(&stream, session, u64::MAX).await;
            out["received"] = json!(got.len());
            out["end"] = json!(end);
            out["pushed"] = json!(push(&mut sent).await);
            stream.send_conduit().close()?;
        }
        // Close both directions, then keep the call open until the other side
        // has seen the end.
        Some("leave") => {
            out["pushed"] = json!(push(&mut sent).await);
            stream.close()?;
            let marker = args["metadata"]["marker"].as_str().unwrap_or_default();
            while !std::path::Path::new(marker).exists() {
                tokio::task::yield_now().await;
            }
        }
        // The other side closes.
        Some("wait") => {
            if let Some(path) = args["opened"].as_str() {
                std::fs::create_dir(path).map_err(|_| STATUS_INTERNAL)?;
            }
            let (got, end) = read(&stream, session, u64::MAX).await;
            out["received"] = json!(got.len());
            out["end"] = json!(end);
            out["pushed"] = json!(push(&mut ConduitBatch::from([record(id, 1, args)])).await);
        }
        // Return with the stream still open.
        _ => {
            out["pushed"] = json!(push(&mut sent).await);
        }
    }
    Ok(out)
}

impl driver::Handler<CallContext<'_>, AttachmentData> for Client {
    async fn run(
        &self,
        ctx: &CallContext<'_>,
        req: Packet<b::RunRequest, AttachmentData>,
    ) -> Result<Packet<b::RunResponse, AttachmentData>, CallError> {
        let args: Value = decode_body(&req, &req.message.args)?.ok_or(STATUS_INVALID_ARGUMENT)?;
        let called = if args.get("metadata").is_some() {
            stream(ctx, &args).await.map(|v| v.to_string())
        } else if let Some(point) = args["point"].as_str() {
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
