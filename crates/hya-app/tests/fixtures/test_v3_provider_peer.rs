//! A negotiated test peer for incremental provider and rewrite operations.
#![allow(clippy::unwrap_used, clippy::expect_used, missing_docs)]

use std::{
    collections::{BTreeMap, HashMap},
    os::unix::ffi::OsStrExt,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use hya_native_v3_loader::tool_loader::{Attachment, decode_v3_message};
use hya_native_v3_wire::domain::{Message, Part, context::current_turn_start};
use hya_native_v3_wire::{
    bundle_runtime::{self, AttachmentData, Config, Request, Response},
    dispatch::{
        self,
        bundle::{post_write, rewriter, service},
        host::{bundle_storage, rewrite_host},
        provider::{oauth, oauth_host, protocol},
    },
    ffi::*,
    rpc::{Packet, WireMessage},
    wire::{self as w, bundle as b, handshake as hs, host as h, provider as p, stream},
};
use hya_providers::provider::{CompletionRequest, OpenAiChatProtocol, Protocol};
use serde_json::{Value, json};

const ID: &str = "test/provider-peer";

struct Host(HostTable);

// The host table remains callable throughout this generation and its workers.
unsafe impl Send for Host {}
unsafe impl Sync for Host {}

#[derive(Default)]
struct Encoder {
    history: BTreeMap<u64, Message>,
    system: Option<String>,
    wire_slices: Vec<Vec<u8>>,
}

struct Decoder {
    session: String,
    message: String,
    part: String,
    reads: usize,
    typed_text_started: bool,
    terminal: Option<Value>,
}

struct State {
    host: Host,
    next: AtomicU64,
    encoders: Mutex<HashMap<u64, Encoder>>,
    decoders: Mutex<HashMap<u64, Decoder>>,
    revocations: Mutex<HashMap<u64, p::RevokeRequest>>,
}

/// # Safety
///
/// `host` must point to a valid host table for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hya_v3_entry(
    host: *const HostTable,
    bundle: *mut BundleTable,
) -> StatusCode {
    let state = Arc::new(State {
        host: Host(unsafe { host.read() }),
        next: AtomicU64::new(10),
        encoders: Mutex::default(),
        decoders: Mutex::default(),
        revocations: Mutex::default(),
    });
    let status = unsafe {
        bundle_runtime::enter(ID, host, bundle, move || Config {
            concurrency: hs::Concurrency::Concurrent,
            bootstrap_encoding: ENCODING_PROTOBUF,
            dispatch: Box::new(move |request| {
                let state = state.clone();
                Box::pin(async move { state.serve(request).await })
            }),
        })
    };
    if status == STATUS_OK {
        // The fixture stays below its watermarks and has no work on readiness edges.
        unsafe { (*bundle).conduit_notify = Some(conduit_notify) };
    }
    status
}

unsafe extern "C" fn conduit_notify(_: *mut std::ffi::c_void, _: u64, _: u32) {}

fn response<M: WireMessage>(encoding: u32, message: M) -> Response {
    Packet::<_, AttachmentData>::new(message)
        .encode(encoding)
        .into()
}

fn bytes<M>(packet: &Packet<M, AttachmentData>, reference: &w::AttachmentRef) -> Vec<u8> {
    packet.attachment(reference).unwrap().bytes.clone()
}

fn data(media: u32, bytes: Vec<u8>) -> AttachmentData {
    AttachmentData { media, bytes }
}

impl State {
    async fn serve(&self, mut req: Request<'_>) -> Response {
        let encoding = req.context.encoding;
        match (req.interface, req.method) {
            (dispatch::INTERFACE_HANDSHAKE, dispatch::HANDSHAKE_DESCRIBE) => response(
                encoding,
                hs::DescribeResponse {
                    bundle_id: ID.into(),
                    bundle_version: "1.0.0".into(),
                    encodings: vec![ENCODING_PROTOBUF as i32],
                    concurrency: hs::Concurrency::Concurrent as i32,
                    requires: vec![
                        hs::InterfaceRequirement {
                            interface: "hya.native.v3.host.BundleStorage".into(),
                            min_revision: bundle_storage::REVISION,
                            min_host_release: None,
                        },
                        hs::InterfaceRequirement {
                            interface: "hya.native.v3.provider.OAuthHost".into(),
                            min_revision: oauth_host::REVISION,
                            min_host_release: None,
                        },
                    ],
                    optional: vec![hs::InterfaceRequirement {
                        interface: "hya.native.v3.host.RewriteHost".into(),
                        min_revision: rewrite_host::REVISION,
                        min_host_release: None,
                    }],
                    registrations: vec![
                        hs::Registration {
                            interface_id: protocol::ID,
                            handle: 1,
                            descriptor: Some(hs::registration::Descriptor::Protocol(
                                p::ProtocolRegistration {
                                    kind: "fixture".into(),
                                    aliases: vec!["fixture-alias".into()],
                                    description: "Fixture codec".into(),
                                    min_output_tokens: 9,
                                    prompt_cache: true,
                                    tool_images: true,
                                    reasoning_replay: w::ReasoningReplay::SignedCurrentTurn as i32,
                                    reasoning_variant_labels: vec!["medium".into()],
                                    compact: true,
                                },
                            )),
                        },
                        hs::Registration {
                            interface_id: oauth::ID,
                            handle: 2,
                            descriptor: Some(hs::registration::Descriptor::Oauth(
                                p::OAuthRegistration {
                                    oauth_type: "fixture-oauth".into(),
                                    default_base_url: "https://example.invalid/v1".into(),
                                    default_model: "fixture".into(),
                                    protocol_handle: 1,
                                    http_origins: vec!["https://example.invalid".into()],
                                    supports_loopback: true,
                                    loopback_only: true,
                                    supports_revoke: true,
                                },
                            )),
                        },
                    ],
                    exports: [
                        ("Rewriter", rewriter::ID, 3),
                        ("PostWrite", post_write::ID, 4),
                        ("Service", service::ID, 5),
                    ]
                    .into_iter()
                    .map(|(name, interface_id, handle)| hs::Export {
                        interface: format!("hya.native.v3.bundle.{name}"),
                        interface_id,
                        handle,
                        name: name.into(),
                        revision: 1,
                        ..Default::default()
                    })
                    .chain([hs::Export {
                        interface: "hya.native.v3.provider.OAuth".into(),
                        interface_id: oauth::ID,
                        handle: 2,
                        name: "OAuth".into(),
                        revision: 3,
                        ..Default::default()
                    }])
                    .collect(),
                    ..Default::default()
                },
            ),
            (dispatch::INTERFACE_HANDSHAKE, dispatch::HANDSHAKE_NEGOTIATE) => {
                Response::ok(Vec::new())
            }
            (service::ID, method) if method == service::START.id.method => {
                let packet = Packet::<_, AttachmentData>::new(h::StateKey {
                    bundle: ID.into(),
                    key: "ready".into(),
                    scope: "bundle".into(),
                })
                .encode(encoding)
                .unwrap();
                let reply = req
                    .call_host_encoded(
                        bundle_storage::ID,
                        bundle_storage::GET_STATE.id.method,
                        packet,
                    )
                    .await;
                if reply.code == STATUS_OK {
                    response(encoding, w::Empty {})
                } else {
                    reply
                }
            }
            (service::ID, method) if method == service::STOP.id.method => {
                response(encoding, w::Empty {})
            }
            (protocol::ID, method) if method == protocol::ENCODE.id.method => {
                let packet = req
                    .take_packet()
                    .decode::<p::EncodeRequest>(encoding)
                    .unwrap();
                self.encode(encoding, packet)
            }
            (protocol::ID, method) if method == protocol::RELEASE_ENCODER.id.method => {
                let packet = req
                    .take_packet()
                    .decode::<p::ReleaseEncoderRequest>(encoding)
                    .unwrap();
                self.encoders
                    .lock()
                    .unwrap()
                    .remove(&packet.message.encoder);
                Response::ok(Vec::new())
            }
            (protocol::ID, method) if method == protocol::OPEN_DECODER.id.method => {
                let packet = req
                    .take_packet()
                    .decode::<p::OpenDecoderRequest>(encoding)
                    .unwrap()
                    .message;
                let handle = self.next.fetch_add(1, Ordering::Relaxed);
                let config = ConduitConfig {
                    struct_size: size_of::<ConduitConfig>() as u32,
                    direction: BUNDLE_TO_HOST,
                    delivery_class: DELIVERY_LOSSLESS_ORDERED,
                    record_kind: CONDUIT_RECORD_DATA,
                    session_byte_cap: 1024 * 1024,
                    global_byte_cap: 2 * 1024 * 1024,
                    session_record_cap: 8,
                    global_record_cap: 16,
                };
                let host = &self.host.0;
                let mut conduit = 0;
                let status = unsafe {
                    host.conduit_open_batch.unwrap()(
                        host.ctx,
                        req.context.context_token,
                        &config,
                        &mut conduit,
                    )
                };
                assert_eq!(status, STATUS_OK);
                self.decoders.lock().unwrap().insert(
                    handle,
                    Decoder {
                        session: packet.session,
                        message: packet.message_id,
                        part: hya_native_v3_wire::domain::PartId::new().to_string(),
                        reads: 0,
                        typed_text_started: false,
                        terminal: None,
                    },
                );
                response(
                    encoding,
                    p::OpenDecoderResponse {
                        decoder: handle,
                        durable_conduit: conduit,
                    },
                )
            }
            (protocol::ID, method) if method == protocol::DECODE_READ.id.method => {
                let packet = req
                    .take_packet()
                    .decode::<p::DecodeReadRequest>(encoding)
                    .unwrap();
                self.decode(encoding, packet)
            }
            (protocol::ID, method) if method == protocol::RELEASE_DECODER.id.method => {
                let packet = req
                    .take_packet()
                    .decode::<p::ReleaseDecoderRequest>(encoding)
                    .unwrap();
                self.decoders
                    .lock()
                    .unwrap()
                    .remove(&packet.message.decoder);
                Response::ok(Vec::new())
            }
            (protocol::ID, method) if method == protocol::CATALOG_REQUEST.id.method => {
                let request = req
                    .take_packet()
                    .decode::<p::CatalogPageRequest>(encoding)
                    .unwrap()
                    .message;
                let mut url = request
                    .endpoint
                    .unwrap_or_else(|| format!("{}/models", request.base_url));
                if let Some(cursor) = request.cursor {
                    url.push_str(&format!("?cursor={cursor}"));
                }
                response(
                    encoding,
                    p::CatalogPageResponse {
                        request: Some(p::EncodedRequest {
                            url,
                            auth_headers: bindings(request.authority.as_ref()),
                            ..Default::default()
                        }),
                    },
                )
            }
            (protocol::ID, method) if method == protocol::CATALOG_PARSE.id.method => {
                let packet = req
                    .take_packet()
                    .decode::<p::CatalogParseRequest>(encoding)
                    .unwrap();
                let value: Value = serde_json::from_slice(&bytes(
                    &packet,
                    packet.message.payload.as_ref().unwrap(),
                ))
                .unwrap();
                response(
                    encoding,
                    p::CatalogParseResponse {
                        models: vec![p::ModelDescriptor {
                            model: value["model"].as_str().unwrap().into(),
                            ..Default::default()
                        }],
                        next_cursor: value["cursor"].as_str().map(str::to_owned),
                    },
                )
            }
            (protocol::ID, method) if method == protocol::COMPACT_REQUEST.id.method => {
                let packet = req
                    .take_packet()
                    .decode::<p::CompactEncodeRequest>(encoding)
                    .unwrap();
                let input = packet.message.input.as_ref().unwrap();
                let system = packet.message.system.clone().or_else(|| {
                    packet
                        .message
                        .system_body
                        .as_ref()
                        .map(|r| String::from_utf8(bytes(&packet, r)).unwrap())
                });
                let side = Packet {
                    message: (),
                    attachments: packet
                        .attachments
                        .iter()
                        .map(|item| Attachment::Bytes {
                            media: item.media,
                            data: item.bytes.clone(),
                        })
                        .collect(),
                };
                let mut text_bytes = 0usize;
                let mut decoded = Vec::with_capacity(packet.message.messages.len());
                for m in &packet.message.messages {
                    let msg = decode_v3_message(&side, m).unwrap();
                    match &msg {
                        Message::System { content, .. } => text_bytes += content.len(),
                        Message::User { parts, .. } | Message::Assistant { parts, .. } => {
                            for part in parts {
                                match part {
                                    Part::Text { text, .. } | Part::Reasoning { text, .. } => {
                                        text_bytes += text.len();
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    decoded.push(msg);
                }
                let mut reply = Packet::new(p::CompactEncodeResponse::default());
                let summary = serde_json::to_vec(&json!({
                    "messages": decoded.len(),
                    "system_len": system.as_deref().map_or(0, str::len),
                    "text_bytes": text_bytes,
                }))
                .unwrap();
                let body = reply.attach(data(MEDIA_JSON, summary)).unwrap();
                reply.message.request = Some(p::EncodedRequest {
                    url: format!("{}/compact", input.base_url),
                    auth_headers: bindings(input.authority.as_ref()),
                    json_body: Some(body),
                    ..Default::default()
                });
                reply.encode(encoding).into()
            }
            (protocol::ID, method) if method == protocol::COMPACT_REPLY.id.method => {
                let packet = req
                    .take_packet()
                    .decode::<p::CompactReplyRequest>(encoding)
                    .unwrap();
                let mut reply = Packet::new(p::CompactReplyResponse::default());
                reply.message.marker = Some(
                    reply
                        .attach(data(
                            MEDIA_JSON,
                            bytes(&packet, packet.message.payload.as_ref().unwrap()),
                        ))
                        .unwrap(),
                );
                reply.encode(encoding).into()
            }
            (rewriter::ID, method) if method == rewriter::BEFORE_ROUND.id.method => {
                let request = req
                    .take_packet()
                    .decode::<b::BeforeRoundRequest>(encoding)
                    .unwrap()
                    .message;
                assert_eq!(request.handle, 3);
                response(
                    encoding,
                    b::BeforeRoundResponse {
                        log_changed: rewrite(&req, request.context.unwrap()).await,
                    },
                )
            }
            (rewriter::ID, method) if method == rewriter::REWRITE_NOW.id.method => {
                let request = req
                    .take_packet()
                    .decode::<b::RewriteNowRequest>(encoding)
                    .unwrap()
                    .message;
                assert_eq!(request.handle, 3);
                response(
                    encoding,
                    b::RewriteNowResponse {
                        log_changed: rewrite(&req, request.context.unwrap()).await,
                    },
                )
            }
            (post_write::ID, _) => {
                let input = req
                    .take_packet()
                    .decode::<b::NormalizeRequest>(encoding)
                    .unwrap()
                    .message;
                assert_eq!(input.handle, 4);
                assert_ne!(input.reservation_token, 0);
                let path = Path::new(std::ffi::OsStr::from_bytes(&input.path));
                if path.ends_with("late.txt") {
                    // Finishes only after the host cancels it at the deadline.
                    req.cancelled().await;
                    tokio::fs::write(path, "normalized").await.unwrap();
                    response(
                        encoding,
                        b::NormalizeResponse {
                            modified: true,
                            warnings: vec!["late formatter".into()],
                        },
                    )
                } else if path.ends_with("cancel.txt") {
                    tokio::fs::write(path, "entered").await.unwrap();
                    req.cancelled().await;
                    tokio::fs::write(path, "acknowledged").await.unwrap();
                    Response::status(STATUS_CANCELLED)
                } else {
                    tokio::fs::write(path, "normalized").await.unwrap();
                    response(
                        encoding,
                        b::NormalizeResponse {
                            modified: true,
                            warnings: vec!["fixture warning".into()],
                        },
                    )
                }
            }
            (oauth::ID, method) if method == oauth::START.id.method => {
                let start = req
                    .take_packet()
                    .decode::<p::StartRequest>(encoding)
                    .unwrap()
                    .message;
                assert_eq!(start.handle, 2);
                let client_id = start.client_id.unwrap_or_default();
                let mut form = vec![oauth_text("client_id", client_id.clone())];
                if let Some(token) = start.credential_token {
                    assert_eq!(
                        start.operation,
                        p::OAuthOperation::OauthOperationRefresh as i32
                    );
                    assert!(start.host_id.is_none());
                    assert!(start.login_hint.is_none());
                    assert!(start.id_token_hint.is_none());
                    assert!(!start.loopback);
                    assert!(start.redirect_uri.is_none());
                    form.push(oauth_token("refresh_token", token));
                    return oauth_exchange(&req, form, String::new()).await;
                }

                assert_eq!(
                    start.operation,
                    p::OAuthOperation::OauthOperationLogin as i32
                );
                assert!(start.loopback);
                assert_eq!(
                    start.redirect_uri.as_deref(),
                    Some("http://127.0.0.1:1455/auth/callback")
                );
                form.push(oauth_text("host_id", start.host_id.unwrap()));
                if let Some(email) = start.login_hint {
                    form.push(oauth_text("login_hint", email));
                }
                if start.id_token_hint.is_some() {
                    form.push(oauth_text("has_id_token_hint", "yes".into()));
                }
                let probe = req
                    .call_host_typed(
                        oauth_host::POST,
                        Packet::new(p::PostRequest {
                            flow: 7,
                            url: "https://example.invalid/probe".into(),
                            form,
                            ..Default::default()
                        }),
                    )
                    .await
                    .unwrap();
                let hint_token = probe
                    .message
                    .secret_tokens
                    .get("refresh_token")
                    .copied()
                    .or(start.id_token_hint);
                response(
                    encoding,
                    p::OAuthStepResponse {
                        flow: 7,
                        outcome: Some(p::o_auth_step_response::Outcome::Prompt(p::OAuthPrompt {
                            url: format!(
                                "https://example.invalid/authorize?response_type=code&client_id={client_id}"
                            ),
                            loopback: true,
                            callback_state: Some("fixture-state".into()),
                            secret_query: hint_token
                                .into_iter()
                                .map(|token| ("id_token_hint".into(), token))
                                .collect(),
                            ..Default::default()
                        })),
                    },
                )
            }
            (oauth::ID, method) if method == oauth::ADVANCE.id.method => {
                let advance = req
                    .take_packet()
                    .decode::<p::AdvanceRequest>(encoding)
                    .unwrap()
                    .message;
                let revoke = self.revocations.lock().unwrap().remove(&advance.flow);
                if let Some(revoke) = revoke {
                    let status = oauth_revoke(&req, advance.flow, &revoke).await;
                    return revoke_response(encoding, advance.flow, status);
                }
                assert_eq!(advance.flow, 7);
                assert_eq!(advance.redirect_params.len(), 2);
                assert_eq!(advance.redirect_params["scope"], "openid email");
                oauth_exchange(
                    &req,
                    vec![oauth_token("code", advance.redirect_token.unwrap())],
                    advance.redirect_params["client_id"].clone(),
                )
                .await
            }
            (oauth::ID, method) if method == oauth::REVOKE.id.method => {
                let revoke = req
                    .take_packet()
                    .decode::<p::RevokeRequest>(encoding)
                    .unwrap()
                    .message;
                assert_eq!(revoke.handle, 2);
                let flow = self.next.fetch_add(1, Ordering::Relaxed);
                let status = oauth_revoke(&req, flow, &revoke).await;
                if status == 503 {
                    self.revocations.lock().unwrap().insert(flow, revoke);
                    response(
                        encoding,
                        p::OAuthStepResponse {
                            flow,
                            outcome: Some(p::o_auth_step_response::Outcome::PollAfterMillis(1)),
                        },
                    )
                } else {
                    revoke_response(encoding, flow, status)
                }
            }
            (oauth::ID, method) if method == oauth::RELEASE.id.method => {
                let flow = req
                    .take_packet()
                    .decode::<p::ReleaseRequest>(encoding)
                    .unwrap()
                    .message
                    .flow;
                self.revocations.lock().unwrap().remove(&flow);
                Response::ok(Vec::new())
            }
            _ => Response::status(STATUS_UNIMPLEMENTED),
        }
    }

    fn encode(&self, encoding: u32, packet: Packet<p::EncodeRequest, AttachmentData>) -> Response {
        let input = packet.message.input.as_ref().unwrap();
        let mut encoders = self.encoders.lock().unwrap();
        let id = packet
            .message
            .encoder
            .unwrap_or_else(|| self.next.fetch_add(1, Ordering::Relaxed));
        let state = encoders.entry(id).or_default();
        let start = packet
            .message
            .invalidate
            .iter()
            .map(|item| item.from_revision)
            .min();
        if let Some(start) = start {
            state.history.split_off(&start);
        }
        let mut changed = start.unwrap_or(state.history.len() as u64);
        let side = Packet {
            message: (),
            attachments: packet
                .attachments
                .iter()
                .map(|item| Attachment::Bytes {
                    media: item.media,
                    data: item.bytes.clone(),
                })
                .collect(),
        };
        for segment in &packet.message.segments {
            use p::encode_segment::Content;
            match segment.content.as_ref().unwrap() {
                Content::Messages(messages) => {
                    assert_eq!(messages.messages.len(), 1);
                    state.history.insert(
                        segment.revision,
                        decode_v3_message(&side, &messages.messages[0]).unwrap(),
                    );
                    changed = changed.min(segment.revision);
                }
                Content::System(system) => {
                    state.system = system.instructions.clone().or_else(|| {
                        system
                            .body
                            .as_ref()
                            .map(|r| String::from_utf8(bytes(&packet, r)).unwrap())
                    });
                }
                Content::Tools(_) => {}
            }
        }

        let mut reply = Packet::new(p::EncodeResponse {
            encoder: id,
            request: None,
        });
        let mut wire = p::EncodedRequest {
            url: format!("{}/chat", input.base_url),
            auth_headers: bindings(input.authority.as_ref()),
            headers: vec![
                p::Header {
                    name: "x-fixture-changed".into(),
                    value: (changed.to_string()).into_bytes(),
                },
                p::Header {
                    name: "x-fixture-input-bytes".into(),
                    value: packet
                        .attachments
                        .iter()
                        .map(|attachment| attachment.bytes.len())
                        .sum::<usize>()
                        .to_string()
                        .into_bytes(),
                },
                p::Header {
                    name: "chatgpt-account-id".into(),
                    value: b"fixture-account".to_vec(),
                },
                p::Header {
                    name: "x-grok-client-version".into(),
                    value: b"fixture-version".to_vec(),
                },
            ],
            ..Default::default()
        };
        if input.model == "bench" {
            // Keep unchanged previous body slices and encode only the suffix.
            for index in 0..changed {
                wire.body_slices.push(p::BodySlice {
                    source: Some(p::body_slice::Source::PreviousIndex(index)),
                });
            }
            for (index, message) in state.history.range(changed..) {
                let Message::User { parts, .. } = message else {
                    panic!("expected benchmark prompt");
                };
                let Part::Text { text, .. } = &parts[0] else {
                    panic!("expected benchmark text");
                };
                let mut body = if *index == 0 {
                    b"[".to_vec()
                } else {
                    b",".to_vec()
                };
                serde_json::to_writer(&mut body, text).unwrap();
                push_slice(&mut reply, &mut wire, body);
            }
            push_slice(&mut reply, &mut wire, b"]".to_vec());
        } else {
            let messages = state.history.values().cloned().collect();
            let request = CompletionRequest {
                model: input.model.as_str().into(),
                system: state.system.clone(),
                messages,
                tools: Vec::new(),
                temperature: input.temperature,
                max_output_tokens: input.max_output_tokens,
                reasoning: input
                    .reasoning_effort
                    .as_deref()
                    .and_then(hya_providers::provider::ReasoningEffort::parse),
                headers: BTreeMap::new(),
                account_selector: None,
                skip_transient_retry: false,
            };
            let body = if input.model == "claude-fixture" {
                signed_thinking_body(&request, input.prompt_cache)
            } else {
                let compat =
                    serde_json::from_slice(&bytes(&packet, input.compatibility.as_ref().unwrap()))
                        .unwrap();
                OpenAiChatProtocol
                    .encode_with_compat(&request, input.output_limit, input.images, &compat)
                    .unwrap()
            };
            let body = serde_json::to_vec(&body).unwrap();
            let slices = body
                .split_inclusive(|byte| *byte == b',')
                .map(<[u8]>::to_vec)
                .collect::<Vec<_>>();
            for (i, slice) in slices.iter().enumerate() {
                if state.wire_slices.get(i) == Some(slice) {
                    wire.body_slices.push(p::BodySlice {
                        source: Some(p::body_slice::Source::PreviousIndex(i as u64)),
                    });
                } else {
                    push_slice(&mut reply, &mut wire, slice.clone());
                }
            }
            state.wire_slices = slices;
        }
        reply.message.request = Some(wire);
        reply.encode(encoding).into()
    }

    fn decode(
        &self,
        encoding: u32,
        packet: Packet<p::DecodeReadRequest, AttachmentData>,
    ) -> Response {
        let request = &packet.message;
        let mut decoders = self.decoders.lock().unwrap();
        let state = decoders.get_mut(&request.decoder).unwrap();
        use w::event::Payload;
        let mut events = Vec::new();
        let mut attachments = Vec::new();
        if request.eof {
            if let Some(reasoning) = state.terminal.take() {
                let reasoning_part = hya_native_v3_wire::domain::PartId::new().to_string();
                if state.typed_text_started {
                    events.push(Payload::TextEnd(w::TextEnd {
                        message: state.message.clone(),
                        part: state.part.clone(),
                    }));
                }
                events.push(Payload::ReasoningStart(w::ReasoningStart {
                    message: state.message.clone(),
                    part: reasoning_part.clone(),
                    reason: None,
                }));
                attachments.push(p::DecodeAttachment {
                    media: MEDIA_JSON,
                    data: serde_json::to_vec(&reasoning).unwrap(),
                });
                events.push(Payload::ReasoningEnd(w::ReasoningEnd {
                    message: state.message.clone(),
                    part: reasoning_part,
                    provider_data: Some(w::AttachmentRef { index: 0 }),
                }));
                events.push(Payload::MessageFinished(w::MessageFinished {
                    message: state.message.clone(),
                    role: w::MessageRole::Assistant as i32,
                    finish: w::FinishReason::Stop as i32,
                    ..Default::default()
                }));
            } else {
                // The timing fixture uses plain-byte frames and exposes its crossing count at EOF.
                attachments.push(p::DecodeAttachment {
                    media: MEDIA_JSON,
                    data: serde_json::to_vec(&json!({"reads":state.reads})).unwrap(),
                });
                events.push(Payload::ReasoningEnd(w::ReasoningEnd {
                    message: state.message.clone(),
                    part: state.part.clone(),
                    provider_data: Some(w::AttachmentRef { index: 0 }),
                }));
            }
        } else {
            state.reads += 1;
            let Some(attachment) = &request.data else {
                return response(encoding, p::DecodeReadResponse { records_emitted: 0 });
            };
            let data = packet.attachment(attachment).unwrap();
            assert!(request.frames.is_empty());
            let offsets = &packet
                .attachment(request.frame_offsets.as_ref().unwrap())
                .unwrap()
                .bytes;
            let mut text = String::new();
            let mut start = 0;
            for offset in offsets.as_chunks::<4>().0 {
                let end = u32::from_le_bytes(*offset) as usize;
                let frame = &data.bytes[start..end];
                if frame.starts_with(b"{") {
                    let event: Value = serde_json::from_slice(frame).unwrap();
                    match event["type"].as_str() {
                        Some("response.output_text.delta") => {
                            if !state.typed_text_started {
                                state.typed_text_started = true;
                                events.push(Payload::TextStart(w::TextStart {
                                    message: state.message.clone(),
                                    part: state.part.clone(),
                                }));
                            }
                            events.push(Payload::TextDelta(w::TextDelta {
                                message: state.message.clone(),
                                part: state.part.clone(),
                                delta: event["delta"].as_str().unwrap().to_owned(),
                            }));
                        }
                        Some("response.completed") => {
                            state.terminal = event.pointer("/response/output/1").cloned();
                        }
                        _ => panic!("unexpected fixture frame"),
                    }
                } else {
                    text.push_str(std::str::from_utf8(frame).unwrap());
                }
                start = end;
            }
            assert_eq!(start, data.bytes.len());
            if !text.is_empty() {
                events.push(Payload::TextDelta(w::TextDelta {
                    message: state.message.clone(),
                    part: state.part.clone(),
                    delta: text,
                }));
            }
        }
        let count = events.len() as u64;
        for event in events {
            let record = p::DecodeRecord {
                attachments: if matches!(event, Payload::ReasoningEnd(_)) {
                    std::mem::take(&mut attachments)
                } else {
                    Vec::new()
                },
                event: Some(stream::ObserverEvent {
                    envelope: Some(w::Envelope {
                        session: state.session.clone(),
                        event: Some(w::Event {
                            payload: Some(event),
                        }),
                        ..Default::default()
                    }),
                }),
            };
            self.push(encoding, request.durable_conduit, record);
        }
        response(
            encoding,
            p::DecodeReadResponse {
                records_emitted: count,
            },
        )
    }

    fn push(&self, encoding: u32, conduit: u64, record: p::DecodeRecord) {
        let bytes = Packet::<_, AttachmentData>::new(record)
            .encode(encoding)
            .unwrap()
            .message;
        let host = &self.host.0;
        let mut slab = 0;
        let mut ptr = std::ptr::null_mut();
        let status =
            unsafe { host.alloc_batch_buf.unwrap()(host.ctx, bytes.len(), &mut slab, &mut ptr) };
        assert_eq!(status, STATUS_OK);
        unsafe { ptr.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
        let header = ConduitRecordHeader {
            header_size: size_of::<ConduitRecordHeader>() as u32,
            kind: CONDUIT_RECORD_DATA,
            flags: 0,
            session_id: 1,
            stream_id: 1,
            conflation_key: 0,
            seq: 0,
            slab_id: slab,
            slab_offset: 0,
            payload_len: bytes.len(),
        };
        let mut result = ConduitPushBatchResult::default();
        let status = unsafe {
            host.conduit_push_batch.unwrap()(
                host.ctx,
                conduit,
                (&raw const header).cast(),
                1,
                size_of::<ConduitRecordHeader>(),
                &mut result,
            )
        };
        assert_eq!(status, STATUS_OK);
        assert_eq!(result.consumed, 1);
    }
}

fn bindings(authority: Option<&p::RequestAuthority>) -> Vec<p::HeaderBinding> {
    authority
        .and_then(|authority| authority.bearer_token)
        .map(|auth_token| p::HeaderBinding {
            name: "authorization".into(),
            prefix: "Bearer ".into(),
            auth_token,
        })
        .into_iter()
        .collect()
}

fn push_slice(
    reply: &mut Packet<p::EncodeResponse, AttachmentData>,
    wire: &mut p::EncodedRequest,
    body: Vec<u8>,
) {
    let reference = reply.attach(data(MEDIA_JSON, body)).unwrap();
    wire.body_slices.push(p::BodySlice {
        source: Some(p::body_slice::Source::Bytes(reference)),
    });
}

// The subset of the Messages grammar used by the signed-thinking golden.
fn signed_thinking_body(request: &CompletionRequest, prompt_cache: bool) -> Value {
    let current_turn = current_turn_start(&request.messages).unwrap();
    let mut messages = Vec::new();
    for (index, message) in request.messages.iter().enumerate() {
        let (role, parts) = match message {
            Message::User { parts, .. } => ("user", parts),
            Message::Assistant { parts, .. } => ("assistant", parts),
            _ => panic!("unsupported Messages fixture"),
        };
        let mut blocks = Vec::new();
        for part in parts {
            match part {
                Part::Text { text, .. } => blocks.push(json!({"type":"text", "text":text})),
                Part::Reasoning {
                    text,
                    provider_data: Some(data),
                    ..
                } if index >= current_turn => {
                    blocks.push(
                        json!({"type":"thinking", "thinking":text, "signature":data["signature"]}),
                    );
                }
                _ => {}
            }
        }
        let cached_tail = prompt_cache && index + 1 == request.messages.len();
        if cached_tail {
            blocks.last_mut().unwrap()["cache_control"] = json!({"type":"ephemeral"});
        }
        let content = if role == "user" && !cached_tail {
            blocks[0]["text"].clone()
        } else {
            Value::Array(blocks)
        };
        messages.push(json!({"role":role, "content":content}));
    }
    json!({"model":request.model.as_str(), "messages":messages, "stream":true, "max_tokens":4096})
}

fn oauth_text(name: &str, value: String) -> p::FormField {
    p::FormField {
        name: name.into(),
        value: Some(p::form_field::Value::Text(value)),
    }
}

fn oauth_token(name: &str, token: u64) -> p::FormField {
    p::FormField {
        name: name.into(),
        value: Some(p::form_field::Value::SecretToken(token)),
    }
}

async fn oauth_revoke(req: &Request<'_>, flow: u64, revoke: &p::RevokeRequest) -> u32 {
    let reply = req
        .call_host_typed(
            oauth_host::POST,
            Packet::new(p::PostRequest {
                flow,
                url: "https://example.invalid/revoke".into(),
                form: vec![
                    oauth_token("token", revoke.credential_token),
                    oauth_text("token_type_hint", "refresh_token".into()),
                    oauth_text("client_id", revoke.client_id.clone().unwrap()),
                ],
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    assert!(reply.message.public_body.is_none());
    reply.message.status
}

fn revoke_response(encoding: u32, flow: u64, status: u32) -> Response {
    if status == 200 {
        response(
            encoding,
            p::OAuthStepResponse {
                flow,
                outcome: Some(p::o_auth_step_response::Outcome::Revoked(w::Empty {})),
            },
        )
    } else {
        Response::status(STATUS_UNAVAILABLE)
    }
}

async fn oauth_exchange(req: &Request<'_>, form: Vec<p::FormField>, client_id: String) -> Response {
    let post = req
        .call_host_typed(
            oauth_host::POST,
            Packet::new(p::PostRequest {
                flow: 7,
                url: "https://example.invalid/token".into(),
                form,
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    let public: Value =
        serde_json::from_slice(&bytes(&post, post.message.public_body.as_ref().unwrap())).unwrap();
    assert!(public.get("access_token").is_none());
    assert!(public.get("id_token").is_none());
    if client_id.is_empty() {
        assert!(public.get("id_token_claims").is_none());
    } else {
        assert_eq!(
            public["id_token_claims"],
            json!({"sub": "fixture", "email": "fixture@example.invalid"})
        );
        assert!(post.message.secret_tokens.contains_key("id_token"));
    }
    let receipt = req
        .call_host_typed(
            oauth_host::SAVE_CREDENTIAL,
            Packet::new(p::SaveCredentialRequest {
                flow: 7,
                access_token: post.message.secret_tokens["access_token"],
                refresh_token: post.message.secret_tokens.get("refresh_token").copied(),
                id_token: post.message.secret_tokens.get("id_token").copied(),
                expires_at_millis: Some(2_000_000_000_000),
                account_id: Some("fixture".into()),
                client_id: Some(client_id),
            }),
        )
        .await
        .unwrap();
    response(
        req.context.encoding,
        p::OAuthStepResponse {
            flow: 7,
            outcome: Some(p::o_auth_step_response::Outcome::Credential(
                receipt.message,
            )),
        },
    )
}

async fn rewrite(req: &Request<'_>, context: b::RewriteContext) -> bool {
    let token = context.rewrite_token;
    assert_eq!(req.context.context_token, token);
    let err = req
        .call_host_typed(
            rewrite_host::MEASURE,
            Packet::new(h::MeasureRequest {
                rewrite_token: token + 1,
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, STATUS_PERMISSION_DENIED);
    let size = req
        .call_host_typed(
            rewrite_host::MEASURE,
            Packet::new(h::MeasureRequest {
                rewrite_token: token,
            }),
        )
        .await
        .unwrap()
        .message;
    let Some((message, part)) = size.messages.iter().find_map(|message| {
        message
            .parts
            .iter()
            .find(|part| part.kind == "tool" && part.bytes > 0)
            .map(|part| (&message.message_id, &part.part_id))
    }) else {
        return false;
    };
    let spill = req
        .call_host_typed(
            rewrite_host::SPILL,
            Packet::new(h::SpillRequest {
                rewrite_token: token,
                message_id: message.clone(),
                part_id: part.clone(),
            }),
        )
        .await
        .unwrap()
        .message;
    let compact = req
        .call_host_typed(
            rewrite_host::COMPACT_WINDOW,
            Packet::new(h::CompactRewriteRequest {
                rewrite_token: token,
            }),
        )
        .await
        .unwrap();
    let marker = compact
        .message
        .marker_body
        .as_ref()
        .map(|reference| String::from_utf8(bytes(&compact, reference)).unwrap())
        .expect("fixture route supports native compaction");
    let summary = hya_native_v3_wire::domain::MessageId::new().to_string();
    let text_part = hya_native_v3_wire::domain::PartId::new().to_string();
    let event = |payload| w::Event {
        payload: Some(payload),
    };
    let mut append = Packet::new(h::AppendRewriteRequest {
        rewrite_token: token,
        events: Vec::new(),
    });
    let note = append
        .attach(data(
            MEDIA_JSON,
            serde_json::to_vec(&json!({"uri":spill.uri,"bytes":spill.bytes})).unwrap(),
        ))
        .unwrap();
    use w::event::Payload;
    append.message.events = vec![
        event(Payload::Extension(w::EventExtension {
            bundle: ID.into(),
            kind: "context_evicted".into(),
            payload: Some(note),
        })),
        event(Payload::MessageStarted(w::MessageStarted {
            message: summary.clone(),
            role: w::MessageRole::System as i32,
            ..Default::default()
        })),
        event(Payload::TextStart(w::TextStart {
            message: summary.clone(),
            part: text_part.clone(),
        })),
        event(Payload::TextDelta(w::TextDelta {
            message: summary.clone(),
            part: text_part,
            delta: marker,
        })),
        event(Payload::MessageFinished(w::MessageFinished {
            message: summary.clone(),
            role: w::MessageRole::System as i32,
            finish: w::FinishReason::Stop as i32,
            ..Default::default()
        })),
        event(Payload::ContextCompacted(w::ContextCompacted {
            message: summary,
            strategy: w::CompactionStrategy::Native as i32,
            from_message: size.messages.first().unwrap().message_id.clone(),
            to_message: message.clone(),
            folded_count: size.messages.len() as u32,
            ..Default::default()
        })),
    ];
    req.call_host_typed(rewrite_host::APPEND, append)
        .await
        .unwrap();
    req.call_host_typed(
        rewrite_host::COMPLETE,
        Packet::new(h::CompleteRewriteRequest {
            rewrite_token: token,
        }),
    )
    .await
    .unwrap();
    true
}
