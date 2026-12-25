//! Replay reference requests through the SDK test host.
use std::collections::BTreeMap;

use hya_bus::{
    AttachmentData, BundleAuthor, Packet, conversion,
    dispatch::provider::protocol::Handler,
    test_host::TestHost,
    wire::{self as w, provider as p},
};
use serde_json::Value;

mod scenario;

/// A pinned `@version` selects the model, so every request has to keep it.
async fn assert_pinned_model<B>(bundle: &B, host: &TestHost, input: &p::EncodeInput, compact: bool)
where
    B: BundleAuthor + for<'ctx> Handler<hya_bus::CallContext<'ctx>, AttachmentData>,
{
    let context = host.context();
    let mut input = input.clone();
    input.model = "fixture-model@001".into();
    input.reasoning_effort = None;
    let check = |wire: &p::EncodedRequest, body: &[u8]| {
        let sent = format!(
            "{} {} {}",
            wire.url,
            headers(wire),
            String::from_utf8_lossy(body)
        );
        assert!(sent.contains("fixture-model"), "{sent}");
        assert_eq!(
            sent.matches("fixture-model").count(),
            sent.matches("fixture-model@001").count(),
            "{sent}"
        );
    };
    let reply = Handler::encode(
        bundle,
        &context,
        Packet::new(p::EncodeRequest {
            input: Some(input.clone()),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    let wire = reply.message.request.as_ref().unwrap();
    let mut body = Vec::new();
    for slice in &wire.body_slices {
        if let Some(p::body_slice::Source::Bytes(reference)) = &slice.source {
            body.extend_from_slice(&reply.attachment(reference).unwrap().bytes);
        }
    }
    check(wire, &body);
    bundle
        .release_encoder(
            &context,
            Packet::new(p::ReleaseEncoderRequest {
                encoder: reply.message.encoder,
            }),
        )
        .await
        .unwrap();
    if compact {
        input.authority.as_mut().unwrap().purpose = p::RequestPurpose::Compaction as i32;
        let request = Packet::new(p::CompactEncodeRequest {
            input: Some(input),
            ..Default::default()
        });
        let reply = bundle.compact_request(&context, request).await.unwrap();
        let wire = reply.message.request.as_ref().unwrap();
        let body = reply.attachment(wire.json_body.as_ref().unwrap()).unwrap();
        check(wire, &body.bytes);
    }
}

pub async fn assert_parity<B>(kind: &str, handle: u64, expected: &str)
where
    B: BundleAuthor + for<'ctx> Handler<hya_bus::CallContext<'ctx>, AttachmentData>,
{
    let host = TestHost::new("provider-golden");
    let context = host.context();
    let bundle = B::new();
    bundle
        .negotiate(&w::handshake::NegotiateRequest {
            host_version: "1.2.3".into(),
            ..Default::default()
        })
        .unwrap();
    let expected: Value = serde_json::from_str(expected).unwrap();
    assert_eq!(expected["commit"], "2274c51");

    let mut input = p::EncodeInput {
        handle,
        model: scenario::model(kind).into(),
        base_url: "https://example.test/v1".into(),
        authority: Some(p::RequestAuthority {
            token: 9,
            purpose: p::RequestPurpose::Completion as i32,
            bearer_token: Some(10),
            account_id: Some("fixture-account".into()),
            ..Default::default()
        }),
        temperature: Some(0.2),
        max_output_tokens: Some(2048),
        output_limit: Some(8192),
        reasoning_effort: Some("high".into()),
        images: true,
        prompt_cache: true,
        ..Default::default()
    };
    assert_pinned_model(&bundle, &host, &input, expected["compact"].is_object()).await;
    let mut previous = Vec::<Vec<u8>>::new();
    let mut encoder = None;
    for (index, (unchanged, messages)) in scenario::transcript(kind).into_iter().enumerate() {
        let mut request = Packet::new(p::EncodeRequest {
            input: Some(input.clone()),
            encoder,
            ..Default::default()
        });
        if index == 0 {
            request.message.segments.push(p::EncodeSegment {
                kind: p::SegmentKind::System as i32,
                content: Some(p::encode_segment::Content::System(p::SystemSegment {
                    instructions: Some("instructions".into()),
                    body: None,
                })),
                ..Default::default()
            });
            let mut tools = Vec::new();
            for tool in scenario::tools() {
                tools.push(w::ToolSchema {
                    name: tool.name.to_string(),
                    description: tool.description,
                    input_schema: Some(conversion::json(&mut request, &tool.input_schema).unwrap()),
                    output_schema: None,
                });
            }
            request.message.segments.push(p::EncodeSegment {
                kind: p::SegmentKind::Tools as i32,
                content: Some(p::encode_segment::Content::Tools(p::ToolsSegment { tools })),
                ..Default::default()
            });
        } else {
            request.message.invalidate.push(p::SegmentInvalidation {
                kind: p::SegmentKind::History as i32,
                from_revision: unchanged as u64,
            });
        }
        for (index, message) in messages.iter().enumerate().skip(unchanged) {
            let encoded = conversion::encode_message(&mut request, message).unwrap();
            request.message.segments.push(p::EncodeSegment {
                kind: p::SegmentKind::History as i32,
                revision: index as u64,
                content: Some(p::encode_segment::Content::Messages(p::MessageSegment {
                    messages: vec![encoded],
                })),
            });
        }

        let reply = Handler::encode(&bundle, &context, request).await.unwrap();
        if let Some(handle) = encoder {
            assert_eq!(reply.message.encoder, handle);
        }
        encoder = Some(reply.message.encoder);
        let wire = reply.message.request.as_ref().unwrap();
        let mut reused_rows = 0;
        let mut next = Vec::new();
        for part in &wire.body_slices {
            use p::body_slice::Source;
            next.push(match part.source.as_ref().unwrap() {
                Source::Bytes(reference) => reply.attachment(reference).unwrap().bytes.clone(),
                Source::PreviousIndex(index) => {
                    let bytes = previous[*index as usize].clone();
                    reused_rows += usize::from(bytes.starts_with(b"{") && bytes.ends_with(b"}"));
                    bytes
                }
            });
        }
        if matches!(index, 1 | 2) {
            assert!(reused_rows > 0, "{kind}: expected indexed history reuse");
        }
        let body = next.concat();
        let step = &expected["steps"][index];
        assert_eq!(step["unchanged"], unchanged, "{kind} step {index}");
        assert_eq!(
            std::str::from_utf8(&body).unwrap(),
            step["body"].as_str().unwrap(),
            "{kind} step {index}"
        );
        assert_eq!(headers(wire), step["headers"], "{kind} step {index}");
        previous = next;
    }
    input.authority.as_mut().unwrap().gateway_partition = true;
    let reply = Handler::encode(
        &bundle,
        &context,
        Packet::new(p::EncodeRequest {
            encoder,
            input: Some(input.clone()),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    let wire = reply.message.request.unwrap();
    assert_eq!(headers(&wire), expected["gateway"]);
    assert!(
        wire.body_slices
            .iter()
            .all(|slice| matches!(slice.source, Some(p::body_slice::Source::PreviousIndex(_))))
    );

    if let Some(compact) = expected["compact"].as_object() {
        let authority = input.authority.as_mut().unwrap();
        authority.gateway_partition = false;
        authority.purpose = p::RequestPurpose::Compaction as i32;
        let mut request = Packet::new(p::CompactEncodeRequest {
            input: Some(input),
            system: Some("instructions".into()),
            ..Default::default()
        });
        for message in scenario::transcript(kind).remove(0).1 {
            let message = conversion::encode_message(&mut request, &message).unwrap();
            request.message.messages.push(message);
        }
        let reply = bundle.compact_request(&context, request).await.unwrap();
        let wire = reply.message.request.as_ref().unwrap();
        assert_eq!(wire.url, compact["url"].as_str().unwrap());
        assert_eq!(headers(wire), compact["headers"]);
        let body = &reply
            .attachment(wire.json_body.as_ref().unwrap())
            .unwrap()
            .bytes;
        assert_eq!(body, compact["body"].as_str().unwrap().as_bytes());
        let mut request = Packet::new(p::CompactReplyRequest {
            handle,
            payload: None,
        });
        request.message.payload =
            Some(conversion::json(&mut request, &compact["response"]).unwrap());
        let reply = bundle.compact_reply(&context, request).await.unwrap();
        let marker = &reply
            .attachment(reply.message.marker.as_ref().unwrap())
            .unwrap()
            .bytes;
        assert_eq!(marker, compact["marker"].as_str().unwrap().as_bytes());
    }

    bundle
        .release_encoder(
            &context,
            Packet::new(p::ReleaseEncoderRequest {
                encoder: encoder.unwrap(),
            }),
        )
        .await
        .unwrap();

    let decoder = bundle
        .open_decoder(
            &context,
            Packet::new(p::OpenDecoderRequest {
                handle,
                session: scenario::session().to_string(),
                message_id: scenario::message_id().to_string(),
                reasoning_effort: Some("high".into()),
            }),
        )
        .await
        .unwrap()
        .message;
    let mut ids = BTreeMap::new();
    let chunks: Vec<_> = scenario::sse(kind).chunks(3).collect();
    for (index, frames) in chunks
        .iter()
        .copied()
        .chain(std::iter::once(&[][..]))
        .enumerate()
    {
        let eof = index == chunks.len();
        let mut request = Packet::new(p::DecodeReadRequest {
            decoder: decoder.decoder,
            durable_conduit: decoder.durable_conduit,
            eof,
            ..Default::default()
        });
        if !frames.is_empty() {
            let mut data = Vec::new();
            let mut offsets = Vec::new();
            for frame in frames {
                data.extend_from_slice(frame.as_bytes());
                offsets.extend_from_slice(&(data.len() as u32).to_le_bytes());
            }
            request.message.data = Some(
                request
                    .attach(AttachmentData {
                        media: 2,
                        bytes: data,
                    })
                    .unwrap(),
            );
            request.message.frame_offsets = Some(
                request
                    .attach(AttachmentData {
                        media: 3,
                        bytes: offsets,
                    })
                    .unwrap(),
            );
        }
        let reply = bundle.decode_read(&context, request).await.unwrap();
        let count = reply.message.records_emitted as usize;
        let mut actual = Vec::new();
        if count != 0 {
            for record in host
                .receive_stream(decoder.durable_conduit, decoder.decoder, count)
                .await
                .unwrap()
            {
                let packet = Packet::<_, AttachmentData> {
                    message: record.payload,
                    attachments: Vec::new(),
                }
                .decode::<p::DecodeRecord>(context.encoding() as u32)
                .unwrap();
                let event = packet
                    .message
                    .event
                    .unwrap()
                    .envelope
                    .unwrap()
                    .event
                    .unwrap();
                let payloads = Packet {
                    message: (),
                    attachments: packet
                        .message
                        .attachments
                        .into_iter()
                        .map(|data| AttachmentData {
                            media: data.media,
                            bytes: data.data,
                        })
                        .collect(),
                };
                let event =
                    conversion::decode_event(&payloads, scenario::session(), event).unwrap();
                actual.push(scenario::stable_event(&event, &mut ids));
            }
        }
        let target = if eof {
            &expected["eof"]
        } else {
            &expected["reads"][index]
        };
        assert_eq!(actual.len(), count, "{kind} read {index}");
        assert_eq!(
            serde_json::to_vec(&actual).unwrap(),
            serde_json::to_vec(target).unwrap(),
            "{kind} read {index}"
        );
    }
    bundle
        .release_decoder(
            &context,
            Packet::new(p::ReleaseDecoderRequest {
                decoder: decoder.decoder,
            }),
        )
        .await
        .unwrap();
}

fn headers(wire: &p::EncodedRequest) -> Value {
    let mut headers = BTreeMap::new();
    for header in &wire.headers {
        headers.insert(
            header.name.clone(),
            String::from_utf8(header.value.clone()).unwrap(),
        );
    }
    for binding in &wire.auth_headers {
        assert_eq!(binding.auth_token, 10);
        headers.insert(
            binding.name.clone(),
            format!("{}fixture-key", binding.prefix),
        );
    }
    serde_json::to_value(headers).unwrap()
}
