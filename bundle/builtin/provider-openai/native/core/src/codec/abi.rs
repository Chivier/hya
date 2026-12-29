//! ABI v3 provider sessions and request translation.
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use hya_bus::{
    AttachmentData, BundleAuthor, CallContext, CallError, Message, MessageId, ModelRef,
    NegotiateContext, Packet, Router, SessionId, ToolName, ToolSchema,
    conduit::{ConduitBatch, ConduitConfig, ConduitRecord},
    context::wire_model_id,
    conversion,
    dispatch::provider::protocol,
    status::*,
    wire::{self as w, handshake as h, provider as p},
};
use hya_bus_transport::media::{
    BUNDLE_TO_HOST, CONDUIT_RECORD_DATA, DELIVERY_LOSSLESS_ORDERED, MEDIA_JSON, MEDIA_OPAQUE,
    MEDIA_TEXT,
};
use serde_json::Value;

use super::{
    CompletionRequest, Decoder, MessageContext, Protocol, ReasoningEffort, ReasoningReplayPolicy,
    RequestHeader, RouteCredential, current_turn_start, wire::ToolImages,
};

type WirePacket<M> = Packet<M, AttachmentData>;
type Reply<M> = Result<WirePacket<M>, CallError>;

const MAP_SHARDS: usize = 16;

struct ShardedMap<V>([Mutex<HashMap<u64, V>>; MAP_SHARDS]);

impl<V> ShardedMap<V> {
    fn new() -> Self {
        Self(std::array::from_fn(|_| Mutex::new(HashMap::new())))
    }

    fn shard(&self, key: u64) -> &Mutex<HashMap<u64, V>> {
        &self.0[(key as usize) & (MAP_SHARDS - 1)]
    }

    fn insert(&self, key: u64, value: V) {
        lock(self.shard(key)).insert(key, value);
    }

    fn remove(&self, key: u64) -> Option<V> {
        lock(self.shard(key)).remove(&key)
    }
}

impl<V: Clone> ShardedMap<V> {
    fn get(&self, key: u64) -> Option<V> {
        lock(self.shard(key)).get(&key).cloned()
    }
}

/// Choose the providers exported by a native bundle.
pub trait Providers: Send + Sync + 'static {
    /// Control-plane OAuth state for this bundle.
    type Auth: Auth;

    /// Construct the protocols in stable handle order.
    fn protocols(host_version: &str) -> Vec<Arc<dyn Protocol>>;
}

/// Generation-local state, released by the matching ABI calls.
pub struct ProviderBundle<P: Providers> {
    protocols: RwLock<Vec<Arc<dyn Protocol>>>,
    encoders: ShardedMap<Arc<Mutex<Encoder>>>,
    decoders: ShardedMap<Arc<Mutex<DecodeSession>>>,
    next: AtomicU64,
    flows: Mutex<HashMap<u64, P::Auth>>,
}

impl<P: Providers> BundleAuthor for ProviderBundle<P> {
    fn new() -> Self {
        Self {
            protocols: RwLock::new(P::protocols("")),
            encoders: ShardedMap::new(),
            decoders: ShardedMap::new(),
            next: AtomicU64::new(1),
            flows: Mutex::default(),
        }
    }

    fn describe(&self) -> h::DescribeResponse {
        let mut description = h::DescribeResponse {
            concurrency: h::Concurrency::Concurrent as i32,
            ..Default::default()
        };
        for (index, codec) in read_lock(&self.protocols).iter().enumerate() {
            let handle = index as u64 + 1;
            description.exports.push(export(
                "hya.native.v3.provider.Protocol",
                protocol::ID,
                handle,
                codec.kind(),
            ));
            description.registrations.push(h::Registration {
                handle,
                interface_id: protocol::ID,
                descriptor: Some(h::registration::Descriptor::Protocol(
                    p::ProtocolRegistration {
                        kind: codec.kind().into(),
                        aliases: codec
                            .aliases()
                            .iter()
                            .map(|alias| (*alias).into())
                            .collect(),
                        description: codec.description().into(),
                        min_output_tokens: codec.min_output_tokens(),
                        prompt_cache: codec.supports_prompt_cache(),
                        tool_images: codec.supports_tool_images(),
                        reasoning_replay: match codec.reasoning_replay_policy() {
                            ReasoningReplayPolicy::None => w::ReasoningReplay::None,
                            ReasoningReplayPolicy::ProviderData => w::ReasoningReplay::ProviderData,
                            ReasoningReplayPolicy::SignedCurrentTurn => {
                                w::ReasoningReplay::SignedCurrentTurn
                            }
                            ReasoningReplayPolicy::ReasoningContent => {
                                w::ReasoningReplay::ReasoningContent
                            }
                            ReasoningReplayPolicy::GoogleThought => {
                                w::ReasoningReplay::GoogleThought
                            }
                        } as i32,
                        reasoning_variant_labels: codec
                            .reasoning_variant_labels()
                            .iter()
                            .map(|label| (*label).into())
                            .collect(),
                        compact: codec.compaction().is_some(),
                    },
                )),
            });
        }
        if let Some(oauth) = P::Auth::registration() {
            description.exports.push(h::Export {
                revision: P::Auth::REVISION,
                ..export(
                    "hya.native.v3.provider.OAuth",
                    oauth::ID,
                    OAUTH_HANDLE,
                    &oauth.oauth_type,
                )
            });
            description.requires.push(h::InterfaceRequirement {
                interface: "hya.native.v3.provider.OAuthHost".into(),
                min_revision: P::Auth::HOST_REVISION,
                ..Default::default()
            });
            description.registrations.push(h::Registration {
                handle: OAUTH_HANDLE,
                interface_id: oauth::ID,
                descriptor: Some(h::registration::Descriptor::Oauth(oauth)),
            });
        }
        description
    }

    fn negotiate(&self, context: &NegotiateContext) -> Result<(), CallError> {
        *write_lock(&self.protocols) = P::protocols(&context.host_version);
        Ok(())
    }

    fn route(router: &mut Router<Self>) {
        hya_bus::register_interface!(router, protocol);
        if P::Auth::registration().is_some() {
            hya_bus::register_interface!(router, oauth);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn read_lock<T>(lock: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write_lock<T>(lock: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn export(interface: &str, interface_id: u32, handle: u64, name: &str) -> h::Export {
    h::Export {
        interface: interface.into(),
        interface_id,
        revision: 1,
        handle,
        name: name.into(),
        ..Default::default()
    }
}

impl<P: Providers> ProviderBundle<P> {
    fn protocol(&self, handle: u64) -> Result<Arc<dyn Protocol>, CallError> {
        let index = handle.checked_sub(1).ok_or(STATUS_INVALID_ARGUMENT)?;
        read_lock(&self.protocols)
            .get(index as usize)
            .cloned()
            .ok_or_else(|| STATUS_NOT_FOUND.into())
    }

    fn next(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }
}

fn codec_error(error: impl std::fmt::Display) -> CallError {
    CallError {
        code: STATUS_DATA_LOSS,
        message: error.to_string(),
        detail: Vec::new(),
    }
}

fn provider_error(error: super::ProviderError) -> CallError {
    match error {
        super::ProviderError::Incompatible(message) => CallError {
            code: STATUS_INVALID_ARGUMENT,
            message,
            detail: Vec::new(),
        },
        other => codec_error(other),
    }
}

fn parse_wire_reasoning(raw: Option<&str>) -> Result<Option<ReasoningEffort>, CallError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(effort) => ReasoningEffort::parse(effort)
            .map(Some)
            .ok_or_else(|| CallError {
                code: STATUS_INVALID_ARGUMENT,
                message: format!("unsupported reasoning effort `{effort}`"),
                detail: Vec::new(),
            }),
        None => Ok(None),
    }
}

fn required<T>(value: Option<T>) -> Result<T, CallError> {
    value.ok_or_else(|| STATUS_INVALID_ARGUMENT.into())
}

fn attachment<'a, M>(
    packet: &'a WirePacket<M>,
    reference: &w::AttachmentRef,
    media: u32,
) -> Result<&'a [u8], CallError> {
    let data = packet.attachment(reference)?;
    if data.media != media {
        return Err(STATUS_INVALID_ARGUMENT.into());
    }
    Ok(&data.bytes)
}

fn json_attachment<M>(
    packet: &WirePacket<M>,
    reference: Option<&w::AttachmentRef>,
) -> Result<Value, CallError> {
    serde_json::from_slice(attachment(packet, required(reference)?, MEDIA_JSON)?)
        .map_err(codec_error)
}

fn instructions<M>(
    packet: &WirePacket<M>,
    value: Option<&str>,
    body: Option<&w::AttachmentRef>,
) -> Result<Option<String>, CallError> {
    match (value, body) {
        (Some(text), None) => Ok(Some(text.into())),
        (None, Some(reference)) => Ok(Some(
            std::str::from_utf8(attachment(packet, reference, MEDIA_TEXT)?)
                .map_err(codec_error)?
                .into(),
        )),
        (None, None) => Ok(None),
        (Some(_), Some(_)) => Err(STATUS_INVALID_ARGUMENT.into()),
    }
}

fn add_headers(
    request: &mut p::EncodedRequest,
    codec: &dyn Protocol,
    authority: &p::RequestAuthority,
    model: Option<&str>,
) {
    let credential = authority.bearer_token.map(|token| RouteCredential {
        token,
        account_id: authority.account_id.clone(),
    });
    let purpose = match authority.purpose() {
        p::RequestPurpose::Compaction => p::RequestPurpose::Completion,
        purpose => purpose,
    };
    let headers = if authority.gateway_partition {
        codec.gateway_auth_headers(credential.as_ref(), purpose, model)
    } else {
        codec.auth_headers(credential.as_ref(), purpose, model)
    };
    for header in headers {
        match header {
            RequestHeader::Literal(name, value) => request.headers.push(p::Header {
                name,
                value: value.into_bytes(),
            }),
            RequestHeader::Binding(name, auth_token, prefix) => {
                request.auth_headers.push(p::HeaderBinding {
                    name,
                    auth_token,
                    prefix: prefix.into(),
                })
            }
        }
    }
}

#[derive(Default)]
struct Encoder {
    protocol: u64,
    system: Option<(u64, Option<String>)>,
    tools: Option<(u64, Vec<ToolSchema>)>,
    history: BTreeMap<u64, Vec<IndexedMessage>>,
    tail: BTreeMap<u64, Vec<IndexedMessage>>,
    body: Vec<Arc<[u8]>>,
    grouped: HashMap<Vec<u64>, Arc<Row>>,
    next_row: u64,
    system_row: Option<Arc<Row>>,
    cache_breakpoint: Option<Arc<Row>>,
    route: Option<(ModelRef, bool)>,
}

struct IndexedMessage {
    message: Message,
    replay: Option<Replay>,
    rows: Vec<Arc<Row>>,
    replayed_thinking: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Replay {
    active_turn: bool,
    last: bool,
    newest_assistant: bool,
}

struct Row {
    id: u64,
    value: Value,
    bytes: Arc<[u8]>,
}

impl Row {
    fn new(id: u64, value: Value) -> Result<Self, CallError> {
        let bytes = serde_json::to_vec(&value).map_err(codec_error)?.into();
        Ok(Self { id, value, bytes })
    }
}

impl Encoder {
    // The host translates rewind(turn_seq) into a history-suffix invalidation.
    fn rewind(&mut self, from_revision: u64) {
        self.history.split_off(&from_revision);
    }

    fn update(&mut self, request: &WirePacket<p::EncodeRequest>) -> Result<(), CallError> {
        for invalidation in &request.message.invalidate {
            match invalidation.kind() {
                p::SegmentKind::History => self.rewind(invalidation.from_revision),
                p::SegmentKind::Tail => {
                    self.tail.split_off(&invalidation.from_revision);
                }
                p::SegmentKind::System => {
                    if self
                        .system
                        .as_ref()
                        .is_some_and(|(rev, _)| *rev >= invalidation.from_revision)
                    {
                        self.system = None;
                        self.system_row = None;
                    }
                }
                p::SegmentKind::Tools => {
                    if self
                        .tools
                        .as_ref()
                        .is_some_and(|(rev, _)| *rev >= invalidation.from_revision)
                    {
                        self.tools = None;
                    }
                }
                _ => return Err(STATUS_INVALID_ARGUMENT.into()),
            }
        }
        use p::encode_segment::Content;
        for segment in &request.message.segments {
            match (segment.kind(), required(segment.content.as_ref())?) {
                (p::SegmentKind::System, Content::System(system)) => {
                    let instructions = instructions(
                        request,
                        system.instructions.as_deref(),
                        system.body.as_ref(),
                    )?;
                    self.system = Some((segment.revision, instructions));
                }
                (p::SegmentKind::Tools, Content::Tools(tools)) => {
                    let tools = tools
                        .tools
                        .iter()
                        .map(|tool| {
                            Ok(ToolSchema {
                                name: ToolName::new(&tool.name),
                                description: tool.description.clone(),
                                input_schema: json_attachment(request, tool.input_schema.as_ref())?,
                                output_schema: tool
                                    .output_schema
                                    .as_ref()
                                    .map(|schema| json_attachment(request, Some(schema)))
                                    .transpose()?,
                            })
                        })
                        .collect::<Result<_, CallError>>()?;
                    self.tools = Some((segment.revision, tools));
                }
                (p::SegmentKind::History | p::SegmentKind::Tail, Content::Messages(messages)) => {
                    let entries = messages
                        .messages
                        .iter()
                        .map(|message| {
                            Ok(IndexedMessage {
                                message: conversion::decode_message(request, message)?,
                                replay: None,
                                rows: Vec::new(),
                                replayed_thinking: false,
                            })
                        })
                        .collect::<Result<_, CallError>>()?;
                    let slots = if segment.kind() == p::SegmentKind::History {
                        &mut self.history
                    } else {
                        &mut self.tail
                    };
                    slots.insert(segment.revision, entries);
                }
                _ => return Err(STATUS_INVALID_ARGUMENT.into()),
            }
        }
        Ok(())
    }

    fn render(
        &mut self,
        codec: &dyn Protocol,
        input: &p::EncodeInput,
        fields: &CompletionRequest,
    ) -> Result<WirePacket<p::EncodedRequest>, CallError> {
        let same_route = self
            .route
            .as_ref()
            .is_some_and(|(model, images)| *model == fields.model && *images == input.images);
        self.route = Some((fields.model.clone(), input.images));
        let mut entries: Vec<_> = self
            .history
            .values_mut()
            .chain(self.tail.values_mut())
            .flatten()
            .collect();
        let newest = entries
            .iter()
            .rposition(|entry| matches!(entry.message, Message::Assistant { .. }));
        let turn_start = (codec.reasoning_replay_policy()
            == ReasoningReplayPolicy::SignedCurrentTurn)
            .then(|| {
                entries.iter().rposition(|entry| {
                    current_turn_start(std::slice::from_ref(&entry.message)).is_some()
                })
            })
            .flatten();
        let last = entries.len().checked_sub(1);
        let mut groups: Vec<Vec<&Arc<Row>>> = Vec::new();
        let mut replayed_thinking = false;
        if codec.system_in_input()
            && let Some(system) = fields.system.as_deref().filter(|text| !text.is_empty())
        {
            let needs_update = self
                .system_row
                .as_ref()
                .is_none_or(|row| row.value["content"] != system);
            if needs_update {
                self.next_row += 1;
                self.system_row = Some(Arc::new(Row::new(
                    self.next_row,
                    serde_json::json!({"role": "developer", "content": system}),
                )?));
            }
            groups.push(vec![self.system_row.as_ref().ok_or(STATUS_INTERNAL)?]);
        }
        for (index, entry) in entries.iter_mut().enumerate() {
            let assistant = matches!(entry.message, Message::Assistant { .. });
            let replay = Replay {
                active_turn: assistant && turn_start.is_some_and(|turn| index > turn),
                last: assistant && codec.supports_prompt_cache() && Some(index) == last,
                newest_assistant: input.images && assistant && Some(index) == newest,
            };
            if !same_route || entry.replay != Some(replay) {
                let images = if replay.newest_assistant {
                    std::slice::from_ref(&entry.message)
                } else {
                    &[]
                };
                let images = ToolImages::new(images, input.images);
                let encoded = codec
                    .encode_message(
                        &entry.message,
                        &MessageContext {
                            model: &fields.model,
                            images: &images,
                            turn_start,
                            index,
                            last: Some(index) == last,
                        },
                    )
                    .map_err(provider_error)?;
                entry.rows = encoded
                    .rows
                    .into_iter()
                    .map(|value| {
                        self.next_row += 1;
                        Row::new(self.next_row, value).map(Arc::new)
                    })
                    .collect::<Result<_, _>>()?;
                entry.replayed_thinking = encoded.replayed_thinking;
                entry.replay = Some(replay);
            }
            replayed_thinking |= entry.replayed_thinking;
            for row in &entry.rows {
                if let Some(group) = groups.last_mut()
                    && codec.coalesces_rows()
                    && group[0].value.get("role") == row.value.get("role")
                {
                    group.push(row);
                } else {
                    groups.push(vec![row]);
                }
            }
        }
        let mut previous_groups = std::mem::take(&mut self.grouped);
        let mut rows = Vec::with_capacity(groups.len());
        for group in groups {
            if let [row] = group.as_slice() {
                rows.push((*row).clone());
                continue;
            }
            let key: Vec<_> = group.iter().map(|row| row.id).collect();
            let row = match previous_groups.remove(&key) {
                Some(row) => row,
                None => {
                    let mut merged = Vec::with_capacity(1);
                    for row in group {
                        codec.push_row(&mut merged, row.value.clone());
                    }
                    self.next_row += 1;
                    Arc::new(Row::new(
                        self.next_row,
                        merged.pop().ok_or(STATUS_INTERNAL)?,
                    )?)
                }
            };
            rows.push(row.clone());
            self.grouped.insert(key, row);
        }
        let history = codec.history_field();
        let mut body = codec
            .encode_fields(fields, input.output_limit, replayed_thinking)
            .map_err(provider_error)?;
        let mut headers = fields.headers.clone();
        if codec.supports_prompt_cache()
            && input.prompt_cache
            && let Some(row) = rows.last_mut()
        {
            if let Some(patched) = self
                .cache_breakpoint
                .as_ref()
                .filter(|patched| patched.id == row.id)
            {
                codec.post_encode(&mut body, &mut headers, input.session.as_deref(), true);
                *row = patched.clone();
            } else {
                body[history] = Value::Array(vec![row.value.clone()]);
                codec.post_encode(&mut body, &mut headers, input.session.as_deref(), true);
                let patched = body[history]
                    .as_array_mut()
                    .and_then(Vec::pop)
                    .ok_or(STATUS_INTERNAL)?;
                *row = Arc::new(Row::new(row.id, patched)?);
                self.cache_breakpoint = Some(row.clone());
            }
        } else {
            codec.post_encode(
                &mut body,
                &mut headers,
                input.session.as_deref(),
                input.prompt_cache,
            );
        }
        let mut reply = Packet::new(p::EncodedRequest {
            url: codec.endpoint_url(
                input.base_url.trim_end_matches('/'),
                wire_model_id(&fields.model),
            ),
            ..Default::default()
        });
        add_headers(
            &mut reply.message,
            codec,
            required(input.authority.as_ref())?,
            Some(wire_model_id(&fields.model)),
        );
        reply
            .message
            .headers
            .extend(headers.into_iter().map(|(name, value)| p::Header {
                name,
                value: value.into_bytes(),
            }));

        let mut next = Vec::new();
        let mut decoration = Vec::new();
        decoration.push(b'{');
        let fields = body.as_object().ok_or(STATUS_INTERNAL)?;
        for (index, (key, value)) in fields.iter().enumerate() {
            if index != 0 {
                decoration.push(b',');
            }
            serde_json::to_writer(&mut decoration, key).map_err(codec_error)?;
            decoration.push(b':');
            if key == history {
                decoration.push(b'[');
                next.push(std::mem::take(&mut decoration).into());
                let comma = self
                    .body
                    .get(2)
                    .filter(|bytes| bytes.as_ref() == b",")
                    .cloned()
                    .unwrap_or_else(|| Arc::<[u8]>::from(&b","[..]));
                for (index, row) in rows.iter().enumerate() {
                    if index != 0 {
                        next.push(comma.clone());
                    }
                    next.push(row.bytes.clone());
                }
                decoration.push(b']');
            } else {
                serde_json::to_writer(&mut decoration, value).map_err(codec_error)?;
            }
        }
        decoration.push(b'}');
        next.push(decoration.into());
        let previous: HashMap<_, _> = self
            .body
            .iter()
            .enumerate()
            .map(|(index, bytes)| (bytes.as_ptr(), index as u64))
            .collect();
        use p::body_slice::Source;
        for (position, bytes) in next.iter().enumerate() {
            let index = previous.get(&bytes.as_ptr()).copied().or_else(|| {
                self.body
                    .get(position)
                    .filter(|previous| previous.as_ref() == bytes.as_ref())
                    .map(|_| position as u64)
            });
            let source = match index {
                Some(index) => Source::PreviousIndex(index),
                None => Source::Bytes(reply.attach(AttachmentData {
                    media: MEDIA_JSON,
                    bytes: bytes.to_vec(),
                })?),
            };
            reply.message.body_slices.push(p::BodySlice {
                source: Some(source),
            });
        }
        self.body = next;
        Ok(reply)
    }
}

struct DecodeSession {
    decoder: Box<dyn Decoder>,
    session: SessionId,
    session_str: String,
    conduit: u64,
    seq: u64,
}

fn push_coalesced(events: &mut Vec<hya_bus::Event>, incoming: Vec<hya_bus::Event>) {
    use hya_bus::Event;
    for event in incoming {
        match (events.last_mut(), &event) {
            (
                Some(Event::TextDelta {
                    session: prev_s,
                    message: prev_m,
                    part: prev_p,
                    delta: prev_d,
                }),
                Event::TextDelta {
                    session,
                    message,
                    part,
                    delta,
                },
            ) if prev_s == session && prev_m == message && prev_p == part => {
                prev_d.push_str(delta);
                continue;
            }
            (
                Some(Event::ReasoningDelta {
                    session: prev_s,
                    message: prev_m,
                    part: prev_p,
                    delta: prev_d,
                }),
                Event::ReasoningDelta {
                    session,
                    message,
                    part,
                    delta,
                },
            ) if prev_s == session && prev_m == message && prev_p == part => {
                prev_d.push_str(delta);
                continue;
            }
            (
                Some(Event::ToolInputDelta {
                    session: prev_s,
                    message: prev_m,
                    part: prev_p,
                    call: prev_c,
                    name: prev_n,
                    delta: prev_d,
                }),
                Event::ToolInputDelta {
                    session,
                    message,
                    part,
                    call,
                    name,
                    delta,
                },
            ) if prev_s == session
                && prev_m == message
                && prev_p == part
                && prev_c == call
                && prev_n == name =>
            {
                prev_d.push_str(delta);
                continue;
            }
            _ => {}
        }
        events.push(event);
    }
}

fn frames(
    request: &WirePacket<p::DecodeReadRequest>,
    decoder: &mut dyn Decoder,
    events: &mut Vec<hya_bus::Event>,
) -> Result<(), CallError> {
    let input = &request.message;
    let mut push = |bytes: &[u8]| -> Result<(), CallError> {
        let data = std::str::from_utf8(bytes).map_err(codec_error)?;
        push_coalesced(events, decoder.push(data).map_err(codec_error)?);
        Ok(())
    };
    match (&input.data, &input.frame_offsets) {
        (Some(data), Some(offsets)) if input.frames.is_empty() => {
            let data = attachment(request, data, MEDIA_TEXT)?;
            let offsets = attachment(request, offsets, MEDIA_OPAQUE)?;
            let mut start = 0;
            let (ends, remainder) = offsets.as_chunks::<4>();
            if !remainder.is_empty() {
                return Err(STATUS_INVALID_ARGUMENT.into());
            }
            for end in ends {
                let end = u32::from_le_bytes(*end) as usize;
                push(required(data.get(start..end))?)?;
                start = end;
            }
            if start != data.len() {
                return Err(STATUS_INVALID_ARGUMENT.into());
            }
        }
        (None, None) => {
            for frame in &input.frames {
                push(attachment(
                    request,
                    required(frame.data.as_ref())?,
                    MEDIA_TEXT,
                )?)?;
            }
        }
        _ => return Err(STATUS_INVALID_ARGUMENT.into()),
    }
    if input.eof {
        push_coalesced(events, decoder.finish().map_err(codec_error)?);
    }
    Ok(())
}

impl<P: Providers> protocol::Handler<CallContext<'_>, AttachmentData> for ProviderBundle<P> {
    async fn encode(
        &self,
        _: &CallContext<'_>,
        request: WirePacket<p::EncodeRequest>,
    ) -> Reply<p::EncodeResponse> {
        let input = required(request.message.input.as_ref())?;
        let codec = self.protocol(input.handle)?;
        let existing = request.message.encoder;
        let handle = existing.unwrap_or_else(|| self.next());
        let entry = match existing {
            Some(handle) => self.encoders.get(handle).ok_or(STATUS_NOT_FOUND)?,
            None => Arc::new(Mutex::new(Encoder {
                protocol: input.handle,
                ..Default::default()
            })),
        };
        let mut encoder = lock(&entry);
        if encoder.protocol != input.handle {
            return Err(STATUS_INVALID_ARGUMENT.into());
        }
        encoder.update(&request)?;
        let fields = CompletionRequest {
            model: ModelRef::new(&input.model),
            system: encoder
                .system
                .as_ref()
                .and_then(|(_, system)| system.clone()),
            messages: Vec::new(),
            tools: encoder
                .tools
                .as_ref()
                .map(|(_, tools)| tools.clone())
                .unwrap_or_default(),
            temperature: input.temperature,
            max_output_tokens: input.max_output_tokens,
            reasoning: parse_wire_reasoning(input.reasoning_effort.as_deref())?,
            headers: input
                .headers
                .iter()
                .map(|header| {
                    Ok((
                        header.name.clone(),
                        std::str::from_utf8(&header.value)
                            .map_err(codec_error)?
                            .to_owned(),
                    ))
                })
                .collect::<Result<_, CallError>>()?,
        };
        let result = encoder.render(codec.as_ref(), input, &fields)?;
        drop(encoder);
        if existing.is_none() {
            self.encoders.insert(handle, entry);
        }
        Ok(Packet {
            message: p::EncodeResponse {
                request: Some(result.message),
                encoder: handle,
            },
            attachments: result.attachments,
        })
    }

    async fn release_encoder(
        &self,
        _: &CallContext<'_>,
        request: WirePacket<p::ReleaseEncoderRequest>,
    ) -> Reply<w::Empty> {
        self.encoders.remove(request.message.encoder);
        Ok(Packet::new(w::Empty {}))
    }

    async fn open_decoder(
        &self,
        context: &CallContext<'_>,
        request: WirePacket<p::OpenDecoderRequest>,
    ) -> Reply<p::OpenDecoderResponse> {
        let input = request.message;
        let codec = self.protocol(input.handle)?;
        let session = input.session.parse::<SessionId>().map_err(codec_error)?;
        let session_str = session.to_string();
        let decoder = codec.decoder(
            session,
            input.message_id.parse::<MessageId>().map_err(codec_error)?,
            parse_wire_reasoning(input.reasoning_effort.as_deref())?,
        );
        let conduit = context
            .open_conduit(ConduitConfig {
                direction: BUNDLE_TO_HOST,
                delivery_class: DELIVERY_LOSSLESS_ORDERED,
                record_kind: CONDUIT_RECORD_DATA,
                session_byte_cap: 4 * 1024 * 1024,
                global_byte_cap: 8 * 1024 * 1024,
                session_record_cap: 256,
                global_record_cap: 512,
            })?
            .id();
        let handle = self.next();
        self.decoders.insert(
            handle,
            Arc::new(Mutex::new(DecodeSession {
                decoder,
                session,
                session_str,
                conduit,
                seq: 0,
            })),
        );
        Ok(Packet::new(p::OpenDecoderResponse {
            decoder: handle,
            durable_conduit: conduit,
        }))
    }

    async fn decode_read(
        &self,
        context: &CallContext<'_>,
        request: WirePacket<p::DecodeReadRequest>,
    ) -> Reply<p::DecodeReadResponse> {
        let handle = request.message.decoder;
        let entry = self.decoders.get(handle).ok_or(STATUS_NOT_FOUND)?;
        let (conduit, mut batch, decoded) = {
            let mut session = lock(&entry);
            if session.conduit != request.message.durable_conduit {
                return Err(STATUS_INVALID_ARGUMENT.into());
            }
            let mut event_batch = Vec::new();
            let decoded = frames(&request, session.decoder.as_mut(), &mut event_batch);
            let mut batch = ConduitBatch::new();
            for event in event_batch {
                session.seq += 1;
                let bound = required(event.session())?;
                let mut output = Packet::new(());
                let event = conversion::encode_event(&mut output, &event)?;
                let envelope = w::Envelope {
                    session: if bound == session.session {
                        session.session_str.clone()
                    } else {
                        bound.to_string()
                    },
                    event: Some(event),
                    ..Default::default()
                };
                let record = Packet::<_, AttachmentData>::new(p::DecodeRecord {
                    event: Some(w::stream::ObserverEvent {
                        envelope: Some(envelope),
                    }),
                    attachments: output
                        .attachments
                        .into_iter()
                        .map(|data| p::DecodeAttachment {
                            media: data.media,
                            data: data.bytes,
                        })
                        .collect(),
                })
                .encode(context.encoding() as u32)?;
                batch.push_back(ConduitRecord {
                    kind: CONDUIT_RECORD_DATA,
                    session_id: handle,
                    seq: session.seq,
                    payload: record.message,
                    ..Default::default()
                });
            }
            (session.conduit, batch, decoded)
        };
        let records_emitted = batch.len() as u64;
        if records_emitted != 0 {
            context.conduit(conduit)?.push(&mut batch).await?;
        }
        decoded?;
        Ok(Packet::new(p::DecodeReadResponse { records_emitted }))
    }

    async fn release_decoder(
        &self,
        context: &CallContext<'_>,
        request: WirePacket<p::ReleaseDecoderRequest>,
    ) -> Reply<w::Empty> {
        let session = self.decoders.remove(request.message.decoder);
        if let Some(session) = session {
            context.conduit(lock(&session).conduit)?.close()?;
        }
        Ok(Packet::new(w::Empty {}))
    }

    async fn catalog_request(
        &self,
        _: &CallContext<'_>,
        request: WirePacket<p::CatalogPageRequest>,
    ) -> Reply<p::CatalogPageResponse> {
        let input = request.message;
        let codec = self.protocol(input.handle)?;
        let base = input
            .endpoint
            .map(Ok)
            .unwrap_or_else(|| codec.models_url(&input.base_url))
            .map_err(codec_error)?;
        let mut encoded = p::EncodedRequest {
            url: codec
                .models_page_url(&base, input.cursor.as_deref())
                .map_err(codec_error)?,
            ..Default::default()
        };
        add_headers(
            &mut encoded,
            codec.as_ref(),
            required(input.authority.as_ref())?,
            None,
        );
        Ok(Packet::new(p::CatalogPageResponse {
            request: Some(encoded),
        }))
    }

    async fn catalog_parse(
        &self,
        _: &CallContext<'_>,
        request: WirePacket<p::CatalogParseRequest>,
    ) -> Reply<p::CatalogParseResponse> {
        let codec = self.protocol(request.message.handle)?;
        let payload = json_attachment(&request, request.message.payload.as_ref())?;
        let models = super::catalog_discovery::parse_catalog_payload(codec.as_ref(), &payload)
            .map_err(codec_error)?
            .into_iter()
            .map(|row| p::ModelDescriptor {
                model: row.id,
                display_name: row.display_name,
                reasoning_variants: row.reasoning_variants,
                reasoning_default: row.reasoning_default,
                tools: row.tools,
                capabilities: Some(p::ModelCapabilities {
                    max_context: row.context_limit.unwrap_or_default(),
                    max_output: row.output_limit.unwrap_or_default(),
                    image_input: row.image_input,
                    cost: row.cost.map(|cost| p::ModelCost {
                        input: cost.input,
                        output: cost.output,
                        cache_read: cost.cache_read,
                        cache_write: cost.cache_write,
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .collect();
        Ok(Packet::new(p::CatalogParseResponse {
            models,
            next_cursor: codec.models_next_cursor(&payload).map_err(codec_error)?,
        }))
    }

    async fn compact_request(
        &self,
        _: &CallContext<'_>,
        request: WirePacket<p::CompactEncodeRequest>,
    ) -> Reply<p::CompactEncodeResponse> {
        let input = required(request.message.input.as_ref())?;
        let codec = self.protocol(input.handle)?;
        let compact = codec.compaction().ok_or(STATUS_UNIMPLEMENTED)?;
        let window = request
            .message
            .messages
            .iter()
            .map(|message| conversion::decode_message(&request, message))
            .collect::<Result<Vec<_>, _>>()?;
        let system = instructions(
            &request,
            request.message.system.as_deref(),
            request.message.system_body.as_ref(),
        )?;
        let model = ModelRef::new(&input.model);
        let body = compact
            .encode(
                &window,
                system.as_deref(),
                wire_model_id(&model),
                input.images,
            )
            .map_err(provider_error)?;
        let mut encoded = p::EncodedRequest {
            url: compact.endpoint(input.base_url.trim_end_matches('/')),
            ..Default::default()
        };
        add_headers(
            &mut encoded,
            codec.as_ref(),
            required(input.authority.as_ref())?,
            Some(wire_model_id(&model)),
        );
        let mut reply = Packet::new(p::CompactEncodeResponse::default());
        encoded.json_body = Some(conversion::json(&mut reply, &body)?);
        reply.message.request = Some(encoded);
        Ok(reply)
    }

    async fn compact_reply(
        &self,
        _: &CallContext<'_>,
        request: WirePacket<p::CompactReplyRequest>,
    ) -> Reply<p::CompactReplyResponse> {
        let codec = self.protocol(request.message.handle)?;
        let compact = codec.compaction().ok_or(STATUS_UNIMPLEMENTED)?;
        let body = json_attachment(&request, request.message.payload.as_ref())?;
        let items = compact.parse(&body).map_err(codec_error)?;
        let mut reply = Packet::new(p::CompactReplyResponse::default());
        reply.message.marker = Some(conversion::json(&mut reply, &items)?);
        Ok(reply)
    }
}

use hya_bus::dispatch::provider::oauth;
use std::future::Future;

/// Bundle-supplied control-plane flow. The host owns I/O, credentials and waits.
pub trait Auth: Send + Sync + Sized + 'static {
    /// Revision of the bundle's `OAuth` export.
    const REVISION: u32 = 1;

    /// Lowest `OAuthHost` revision the flow needs; must match `bundle.yaml`.
    const HOST_REVISION: u32 = 1;

    /// Where the host should route login and refresh requests.
    fn registration() -> Option<p::OAuthRegistration> {
        None
    }

    /// Open a flow or complete a refresh using the granted credential token.
    fn start(
        context: &CallContext<'_>,
        flow: u64,
        input: p::StartRequest,
    ) -> impl Future<Output = Result<(Option<Self>, p::o_auth_step_response::Outcome), CallError>> + Send
    {
        let _ = (context, flow, input);
        async { Err(STATUS_UNIMPLEMENTED.into()) }
    }

    /// Begin revoking the credential referenced by the host's refresh token handle.
    fn revoke(
        context: &CallContext<'_>,
        flow: u64,
        input: p::RevokeRequest,
    ) -> impl Future<Output = Result<(Option<Self>, p::o_auth_step_response::Outcome), CallError>> + Send
    {
        let _ = (context, flow, input);
        async { Err(STATUS_UNIMPLEMENTED.into()) }
    }

    /// Continue a pending login or revocation.
    fn advance(
        &mut self,
        context: &CallContext<'_>,
        input: p::AdvanceRequest,
    ) -> impl Future<Output = Result<p::o_auth_step_response::Outcome, CallError>> + Send {
        let _ = (context, input);
        async { Err(STATUS_UNIMPLEMENTED.into()) }
    }
}

/// Provider bundle without an OAuth export.
pub struct NoAuth;
impl Auth for NoAuth {}

impl<P: Providers> oauth::Handler<CallContext<'_>, AttachmentData> for ProviderBundle<P> {
    async fn start(
        &self,
        context: &CallContext<'_>,
        request: WirePacket<p::StartRequest>,
    ) -> Reply<p::OAuthStepResponse> {
        if request.message.handle != OAUTH_HANDLE || P::Auth::registration().is_none() {
            return Err(STATUS_NOT_FOUND.into());
        }
        let flow = self.next();
        let (state, outcome) = P::Auth::start(context, flow, request.message).await?;
        if let Some(state) = state {
            lock(&self.flows).insert(flow, state);
        }
        Ok(Packet::new(p::OAuthStepResponse {
            flow,
            outcome: Some(outcome),
        }))
    }

    async fn advance(
        &self,
        context: &CallContext<'_>,
        request: WirePacket<p::AdvanceRequest>,
    ) -> Reply<p::OAuthStepResponse> {
        let flow = request.message.flow;
        let mut state = lock(&self.flows).remove(&flow).ok_or(STATUS_NOT_FOUND)?;
        let outcome = state.advance(context, request.message).await?;
        if !matches!(
            outcome,
            p::o_auth_step_response::Outcome::Credential(_)
                | p::o_auth_step_response::Outcome::Revoked(_)
        ) {
            lock(&self.flows).insert(flow, state);
        }
        Ok(Packet::new(p::OAuthStepResponse {
            flow,
            outcome: Some(outcome),
        }))
    }

    async fn revoke(
        &self,
        context: &CallContext<'_>,
        request: WirePacket<p::RevokeRequest>,
    ) -> Reply<p::OAuthStepResponse> {
        if request.message.handle != OAUTH_HANDLE || P::Auth::registration().is_none() {
            return Err(STATUS_NOT_FOUND.into());
        }
        let flow = self.next();
        let (state, outcome) = P::Auth::revoke(context, flow, request.message).await?;
        if let Some(state) = state {
            lock(&self.flows).insert(flow, state);
        }
        Ok(Packet::new(p::OAuthStepResponse {
            flow,
            outcome: Some(outcome),
        }))
    }

    async fn release(
        &self,
        _: &CallContext<'_>,
        request: WirePacket<p::ReleaseRequest>,
    ) -> Reply<w::Empty> {
        lock(&self.flows).remove(&request.message.flow);
        Ok(Packet::new(w::Empty {}))
    }
}

const OAUTH_HANDLE: u64 = u64::MAX;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use hya_bus::{dispatch::provider::protocol::Handler, test_host::TestHost};

    struct Responses;

    impl Providers for Responses {
        type Auth = NoAuth;

        fn protocols(_: &str) -> Vec<Arc<dyn Protocol>> {
            vec![Arc::new(crate::OpenAiResponsesProtocol)]
        }
    }

    #[tokio::test]
    async fn decode_read_keeps_the_accepted_frames_before_an_error() {
        let bundle = ProviderBundle::<Responses>::new();
        let host = TestHost::new("hya/provider-openai");
        let context = host.context();
        let decoder = bundle
            .open_decoder(
                &context,
                Packet::new(p::OpenDecoderRequest {
                    handle: 1,
                    session: SessionId::new().to_string(),
                    message_id: MessageId::new().to_string(),
                    ..Default::default()
                }),
            )
            .await
            .unwrap()
            .message;
        let mut request = Packet::new(p::DecodeReadRequest {
            decoder: decoder.decoder,
            durable_conduit: decoder.durable_conduit,
            ..Default::default()
        });
        let valid = br#"{"type":"response.output_text.delta","delta":"valid prefix"}"#;
        let invalid = b"{not-json}";
        let mut offsets = (valid.len() as u32).to_le_bytes().to_vec();
        offsets.extend_from_slice(&((valid.len() + invalid.len()) as u32).to_le_bytes());
        request.message.data = Some(
            request
                .attach(AttachmentData {
                    media: MEDIA_TEXT,
                    bytes: [valid.as_slice(), invalid.as_slice()].concat(),
                })
                .unwrap(),
        );
        request.message.frame_offsets = Some(
            request
                .attach(AttachmentData {
                    media: MEDIA_OPAQUE,
                    bytes: offsets,
                })
                .unwrap(),
        );
        let error = bundle.decode_read(&context, request).await.unwrap_err();
        assert_eq!(error.code, STATUS_DATA_LOSS);
        let events = host
            .receive_stream(decoder.durable_conduit, decoder.decoder, 2)
            .await
            .unwrap();
        assert_eq!(events.len(), 2);
        assert!(
            events[1]
                .payload
                .windows(b"valid prefix".len())
                .any(|part| part == b"valid prefix")
        );
    }

    #[test]
    fn describe_declares_concurrent_execution() {
        let bundle = ProviderBundle::<Responses>::new();
        assert_eq!(
            bundle.describe().concurrency,
            h::Concurrency::Concurrent as i32
        );
    }

    #[tokio::test]
    async fn decode_read_coalesces_consecutive_text_deltas() {
        let bundle = ProviderBundle::<Responses>::new();
        let host = TestHost::new("hya/provider-openai");
        let context = host.context();
        let decoder = bundle
            .open_decoder(
                &context,
                Packet::new(p::OpenDecoderRequest {
                    handle: 1,
                    session: SessionId::new().to_string(),
                    message_id: MessageId::new().to_string(),
                    ..Default::default()
                }),
            )
            .await
            .unwrap()
            .message;
        let mut request = Packet::new(p::DecodeReadRequest {
            decoder: decoder.decoder,
            durable_conduit: decoder.durable_conduit,
            ..Default::default()
        });
        let f1 = br#"{"type":"response.output_text.delta","delta":"hello "}"#;
        let f2 = br#"{"type":"response.output_text.delta","delta":"world"}"#;
        let f3 = br#"{"type":"response.output_text.delta","delta":"!"}"#;
        let mut data = Vec::new();
        let mut offsets = Vec::new();
        for frame in [f1.as_slice(), f2.as_slice(), f3.as_slice()] {
            data.extend_from_slice(frame);
            offsets.extend_from_slice(&(data.len() as u32).to_le_bytes());
        }
        request.message.data = Some(
            request
                .attach(AttachmentData {
                    media: MEDIA_TEXT,
                    bytes: data,
                })
                .unwrap(),
        );
        request.message.frame_offsets = Some(
            request
                .attach(AttachmentData {
                    media: MEDIA_OPAQUE,
                    bytes: offsets,
                })
                .unwrap(),
        );
        let reply = bundle.decode_read(&context, request).await.unwrap().message;
        // TextStart + 1 coalesced TextDelta (instead of 3 separate TextDeltas).
        assert_eq!(reply.records_emitted, 2);
        let events = host
            .receive_stream(decoder.durable_conduit, decoder.decoder, 2)
            .await
            .unwrap();
        assert_eq!(events.len(), 2);
        assert!(
            events[1]
                .payload
                .windows(b"hello world!".len())
                .any(|part| part == b"hello world!")
        );
    }
}
