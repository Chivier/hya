//! Provider-side request and stream codecs built on SDK domain types.
pub use catalog_discovery::{CatalogFailure, DiscoveredModel};
use hya_bus::{Event, Message, MessageId, ModelRef, SessionId, ToolSchema};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::Duration};
use thiserror::Error;

pub use hya_bus::context::{ReasoningReplayPolicy, current_turn_start};
pub use hya_bus::wire::provider::RequestPurpose;

/// Native provider interfaces.
pub mod abi;
/// Catalog metadata and pagination.
pub mod catalog_discovery;
/// Compaction marker support.
pub mod compact;
/// Image attachment encoding.
pub mod media;
/// Classification of upstream SSE errors.
pub mod stream_error;
/// Tool and message translation.
pub mod wire;
/// Failures from encoding, HTTP, routing, decoding, or auth refresh.
#[derive(Error, Debug)]
pub enum ProviderError {
    /// JSON body or frame (de)serialization failed.
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    /// Unclassified provider API error frame, malformed SSE, bad header, or
    /// HTTP client construction failure.
    #[error("http: {0}")]
    Http(String),
    /// Upstream returned a non-success HTTP response before the event stream
    /// began, or sent an in-stream error frame whose class (rate limit,
    /// overload, server error, invalid request, auth, …) maps onto that HTTP
    /// status; such messages start with `in-stream error`.
    #[error("http status {status}: {message}")]
    HttpStatus {
        /// Numeric HTTP status returned by the upstream provider.
        status: u16,
        /// Bounded response-body detail for diagnostics.
        message: String,
        /// Provider-requested delay parsed from `Retry-After`, when present.
        retry_after: Option<Duration>,
    },
    /// Preflight or protocol cannot serve this request (tools, media, etc.).
    #[error("incompatible route: {0}")]
    Incompatible(String),
    /// Malformed or truncated upstream stream / compact payload.
    #[error("decode: {0}")]
    Decode(String),
}

/// Reasoning / thinking effort requested on a completion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReasoningEffort {
    /// No reasoning parameter (alias wire `none` / `off`).
    Off,
    /// Lowest non-off effort where supported.
    Minimal,
    /// Low effort.
    Low,
    /// Medium effort (alias wire `med`).
    Medium,
    /// High effort.
    High,
    /// Extra-high effort.
    XHigh,
    /// Maximum effort where the provider advertises it.
    Max,
    /// Multi-agent task-delegation effort preset where supported.
    Ultra,
    /// Long-running persistent reasoning mode where supported (aliases `persist` / `presist`).
    Persistent,
}

impl ReasoningEffort {
    /// Parse config/UI effort strings (case-insensitive); unknown values → `None`.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" => Some(Self::Off),
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" | "med" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::XHigh),
            "max" => Some(Self::Max),
            "ultra" => Some(Self::Ultra),
            "persistent" | "persist" | "presist" => Some(Self::Persistent),
            _ => None,
        }
    }

    /// Canonical lowercase wire name (`none` for [`Self::Off`]).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
            Self::Ultra => "ultra",
            Self::Persistent => "persistent",
        }
    }
}

/// Normalized completion request shared by every protocol encoder and provider.
#[derive(Clone, Debug)]
pub struct CompletionRequest {
    /// Model ref to send upstream.
    pub model: ModelRef,
    /// Optional top-level system prompt (also may appear as system messages).
    pub system: Option<String>,
    /// Conversation messages in canonical `hya_proto` form.
    pub messages: Vec<Message>,
    /// Tool schemas offered for this turn.
    pub tools: Vec<ToolSchema>,
    /// Optional sampling temperature.
    pub temperature: Option<f32>,
    /// Optional max generation tokens.
    pub max_output_tokens: Option<u32>,
    /// Optional reasoning effort; stripped by the router when the route rejects it.
    pub reasoning: Option<ReasoningEffort>,
    /// Extra HTTP headers merged over route auth (sensitive values).
    pub headers: BTreeMap<String, String>,
}

/// A protocol's native context-compaction call (`/responses/compact`).
pub trait CompactWire: Send + Sync {
    /// Compaction URL for a trimmed API base.
    fn endpoint(&self, base: &str) -> String;
    /// Encode `messages` (and an explicit `system` prompt) for `model_id`;
    /// `images` as in [`Protocol::encode_for_model`].
    fn encode(
        &self,
        messages: &[Message],
        system: Option<&str>,
        model_id: &str,
        images: bool,
    ) -> Result<serde_json::Value, ProviderError>;
    /// The compacted input items of a successful reply.
    fn parse(&self, payload: &serde_json::Value) -> Result<Vec<serde_json::Value>, ProviderError>;
}

/// Encoder/decoder pair for one upstream API shape (HTTP body + stream grammar),
/// with the headers and model-list adapter that go with it.
///
/// [`Protocol::encode`] builds the request JSON. [`Protocol::decoder`] returns a
/// fresh stateful decoder; the transport (e.g. `HttpProvider`) owns SSE framing
/// and feeds frame data into [`Decoder::push`]. The catalog methods default to
/// the OpenAI-compatible `GET <base>/models` list.
pub trait Protocol: Send + Sync {
    /// Config `kind` label of this protocol, unique per process.
    fn kind(&self) -> &str;

    /// Other config labels accepted for this protocol.
    fn aliases(&self) -> &[&str] {
        &[]
    }

    /// One-line description shown when choosing a protocol.
    fn description(&self) -> &str;

    /// Completion URL for a trimmed API base and the upstream model ID.
    fn endpoint_url(&self, base: &str, _model: &str) -> String {
        base.to_owned()
    }

    /// Headers that authenticate one request. `model` is the served model id
    /// of a completion or compaction, `None` for a catalog request.
    fn auth_headers(
        &self,
        credential: Option<&RouteCredential>,
        _purpose: RequestPurpose,
        _model: Option<&str>,
    ) -> Vec<RequestHeader> {
        bearer_header(credential).into_iter().collect()
    }

    /// Headers that authenticate one request when this protocol runs as a
    /// mixed-protocol gateway partition (the provider's top-level `kind` and
    /// saved OAuth credential do not match this protocol).
    ///
    /// Protocols with provider-specific CLI/session headers (such as Grok
    /// `x-xai-*` / `x-grok-*`) override this to
    /// omit session headers on foreign gateway partitions.
    fn gateway_auth_headers(
        &self,
        credential: Option<&RouteCredential>,
        purpose: RequestPurpose,
        model: Option<&str>,
    ) -> Vec<RequestHeader> {
        self.auth_headers(credential, purpose, model)
    }

    /// Native context compaction, when the protocol has it.
    fn compaction(&self) -> Option<&dyn CompactWire> {
        None
    }

    /// Smallest `max_output_tokens` the upstream accepts (model probes).
    fn min_output_tokens(&self) -> u32 {
        1
    }

    /// Model-list URL for a configured API base. The caller checks the
    /// scheme, host and userinfo of the result.
    fn models_url(&self, base: &str) -> Result<String, CatalogFailure> {
        catalog_discovery::models_resource_url(base, None).map(String::from)
    }

    /// URL of one model-list page; `cursor` is the previous page's
    /// [`Protocol::models_next_cursor`].
    fn models_page_url(
        &self,
        endpoint: &str,
        cursor: Option<&str>,
    ) -> Result<String, CatalogFailure> {
        match cursor {
            Some(cursor) => catalog_discovery::append_query(endpoint, "after_id", cursor),
            None => Ok(endpoint.to_owned()),
        }
    }

    /// Cursor of the next model-list page, `None` on the last page.
    fn models_next_cursor(
        &self,
        _payload: &serde_json::Value,
    ) -> Result<Option<String>, CatalogFailure> {
        Ok(None)
    }

    /// Model rows of one model-list page.
    fn parse_models(
        &self,
        payload: &serde_json::Value,
    ) -> Result<Vec<DiscoveredModel>, CatalogFailure> {
        catalog_discovery::parse_rows(payload, &catalog_discovery::RowShape::DATA)
    }

    /// Whether this wire can add prompt-cache breakpoints; it is also the
    /// route's prompt-cache default.
    fn supports_prompt_cache(&self) -> bool {
        false
    }

    /// Apply protocol-specific changes to an encoded completion and its request headers.
    fn post_encode(
        &self,
        _body: &mut serde_json::Value,
        _headers: &mut BTreeMap<String, String>,
        _session: Option<&str>,
        _prompt_caching: bool,
    ) {
    }

    /// Whether the top-level system prompt belongs in the ordered input
    /// history instead of the Responses `instructions` field.
    fn system_in_input(&self) -> bool {
        false
    }

    /// Whether the protocol can attach tool-result images on image-capable models.
    fn supports_tool_images(&self) -> bool {
        true
    }

    /// How to replay prior reasoning for this wire protocol.
    fn reasoning_replay_policy(&self) -> ReasoningReplayPolicy {
        ReasoningReplayPolicy::None
    }

    /// Default reasoning effort labels, in the order shown to users.
    fn reasoning_variant_labels(&self) -> &'static [&'static str] {
        &[]
    }
    /// Top-level request fields, with an empty placeholder for history.
    fn encode_fields(
        &self,
        req: &CompletionRequest,
        output_limit: Option<u32>,
        replayed_thinking: bool,
    ) -> Result<serde_json::Value, ProviderError>;

    /// JSON field holding the ordered history rows.
    fn history_field(&self) -> &'static str;

    /// Encode one indexed message using its current replay policy.
    fn encode_message(
        &self,
        message: &Message,
        context: &MessageContext<'_>,
    ) -> Result<MessageRows, ProviderError>;

    /// Whether adjacent same-role rows must merge.
    fn coalesces_rows(&self) -> bool {
        false
    }

    /// Merge adjacent rows when the upstream combines same-role messages.
    fn push_row(&self, rows: &mut Vec<serde_json::Value>, row: serde_json::Value) {
        rows.push(row);
    }

    /// Encode a normalized request.
    fn encode(&self, req: &CompletionRequest) -> Result<serde_json::Value, ProviderError> {
        self.encode_for_model(req, None, false)
    }

    /// Encode with the route's output limit and image policy.
    fn encode_for_model(
        &self,
        req: &CompletionRequest,
        output_limit: Option<u32>,
        images: bool,
    ) -> Result<serde_json::Value, ProviderError> {
        let mut rows = Vec::new();
        let mut replayed_thinking = false;
        if self.system_in_input()
            && let Some(system) = req.system.as_deref().filter(|text| !text.is_empty())
        {
            rows.push(serde_json::json!({
                "role": "developer",
                "content": system,
            }));
        }
        let images = wire::ToolImages::new(&req.messages, images);
        let turn_start = current_turn_start(&req.messages);
        for (index, message) in req.messages.iter().enumerate() {
            let context = MessageContext {
                model: &req.model,
                images: &images,
                turn_start,
                index,
                last: index + 1 == req.messages.len(),
            };
            let encoded = self.encode_message(message, &context)?;
            replayed_thinking |= encoded.replayed_thinking;
            for row in encoded.rows {
                self.push_row(&mut rows, row);
            }
        }
        let mut body = self.encode_fields(req, output_limit, replayed_thinking)?;
        body[self.history_field()] = serde_json::Value::Array(rows);
        Ok(body)
    }
    /// Construct a decoder bound to this turn's ids and requested effort.
    fn decoder(
        &self,
        session: SessionId,
        message: MessageId,
        reasoning: Option<ReasoningEffort>,
    ) -> Box<dyn Decoder>;
}

/// Incremental converter from upstream stream fragments into canonical `Event`s.
///
/// Callers pass SSE **data** payloads (not full wire lines) into [`Decoder::push`].
/// [`Decoder::finish`] flushes open parts when the stream ends. Either method may
/// return an empty batch.
pub trait Decoder: Send {
    /// Consume one data fragment; return zero or more events.
    fn push(&mut self, data: &str) -> Result<Vec<Event>, ProviderError>;
    /// End of stream: close open parts and emit finish/usage as required.
    fn finish(&mut self) -> Result<Vec<Event>, ProviderError>;
}

/// Host-owned credentials made available as a request-scoped token.
pub struct RouteCredential {
    /// Token that the host can resolve while sending the request.
    pub token: u64,
    /// Provider account identifier, when present.
    pub account_id: Option<String>,
}

/// A literal header or a binding to a host-owned credential.
pub enum RequestHeader {
    /// Non-secret header.
    Literal(String, String),
    /// Resolve the token and prepend the supplied prefix.
    Binding(String, u64, &'static str),
}

impl RequestHeader {
    /// A literal header.
    pub fn new(name: &str, value: &str) -> Self {
        Self::Literal(name.into(), value.into())
    }
}

/// Bind an Authorization bearer header to the route credential.
pub fn bearer_header(credential: Option<&RouteCredential>) -> Option<RequestHeader> {
    credential.map(|credential| {
        RequestHeader::Binding("authorization".into(), credential.token, "Bearer ")
    })
}

/// Catalog model cost.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelCost {
    /// Input token price.
    pub input: f64,
    /// Output token price.
    pub output: f64,
    /// Price of cached input.
    pub cache_read: Option<f64>,
    /// Price of writing cache entries.
    pub cache_write: Option<f64>,
}

/// Request context that can change the wire form of an unchanged message.
pub struct MessageContext<'a> {
    /// Target model.
    pub model: &'a ModelRef,
    /// Tool image replay decisions for the entire transcript.
    pub images: &'a wire::ToolImages<'a>,
    /// First message of the active turn.
    pub turn_start: Option<usize>,
    /// Position in the ordered transcript.
    pub index: usize,
    /// Whether this is the final message.
    pub last: bool,
}

/// One message's contribution to the serialized history.
#[derive(Default)]
pub struct MessageRows {
    /// Provider-specific history rows, in order.
    pub rows: Vec<serde_json::Value>,
    /// A signed reasoning block requires Anthropic block binding.
    pub replayed_thinking: bool,
}
