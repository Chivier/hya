//! Original protocol fixture assertions and loopback HTTP capture.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use hya_bus::{
    AgentName, Event, FinishReason, Message, MessageId, ModelRef, Part, PartId, SessionId,
    TokenUsage, ToolCallId, ToolName, ToolPartState,
};
use hya_provider_openai_core::codec::{
    CompletionRequest, Protocol, ProviderError, RequestHeader, RequestPurpose, RouteCredential,
    stream_error::classify_error_frame,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

#[path = "tool_images.rs"]
pub mod tool_images;

/// One HTTP request a test server received.
#[derive(Debug)]
pub struct CapturedRequest {
    /// Request line, headers, and body as received.
    pub raw: String,
    /// Request line and headers (up to and including the blank line).
    pub headers: String,
    /// Request body.
    pub body: String,
}

fn content_length(headers: &str) -> usize {
    headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap())
        })
        .unwrap_or(0)
}

/// Read one request (headers and `content-length` body) from `socket`.
pub async fn read_full_request(socket: &mut TcpStream) -> CapturedRequest {
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 1024];
    let header_end = loop {
        let n = socket.read(&mut chunk).await.unwrap();
        assert!(n != 0, "socket closed before request headers");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let body_len = content_length(&headers);
    while buf.len() < header_end + body_len {
        let n = socket.read(&mut chunk).await.unwrap();
        assert!(n != 0, "socket closed before request body");
        buf.extend_from_slice(&chunk[..n]);
    }
    let body_end = header_end + body_len;
    CapturedRequest {
        raw: String::from_utf8_lossy(&buf[..body_end]).to_string(),
        headers,
        body: String::from_utf8_lossy(&buf[header_end..body_end]).to_string(),
    }
}

/// Wait (at most 3s) for the request a [`start_sse_server`] captured.
pub async fn captured_request(request_rx: oneshot::Receiver<CapturedRequest>) -> CapturedRequest {
    tokio::time::timeout(Duration::from_secs(3), request_rx)
        .await
        .unwrap()
        .unwrap()
}

/// Serve one request with an SSE `200 OK` whose body is `response`; returns
/// the base URL and the captured request.
pub async fn start_sse_server(response: String) -> (String, oneshot::Receiver<CapturedRequest>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let captured = read_full_request(&mut socket).await;
        let _ = tx.send(captured);
        let _ = socket
            .write_all(
                format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{response}")
                    .as_bytes(),
            )
            .await;
    });
    (format!("http://{addr}"), rx)
}

/// Serve one connection per entry of `responses` (raw HTTP responses), in
/// order; returns the base URL, the connection count, and the captured requests.
pub async fn start_scripted_server(
    responses: Vec<String>,
) -> (String, Arc<AtomicUsize>, Arc<Mutex<Vec<CapturedRequest>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let connections = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let sc = Arc::clone(&connections);
    let sr = Arc::clone(&requests);
    tokio::spawn(async move {
        for response in responses {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            sc.fetch_add(1, Ordering::SeqCst);
            let captured = read_full_request(&mut socket).await;
            sr.lock().unwrap().push(captured);
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });
    (format!("http://{addr}"), connections, requests)
}
/// Decode SSE data `frames` with a fresh decoder of `protocol`.
pub fn decode_frames(protocol: &dyn Protocol, frames: &[&str]) -> Vec<Event> {
    let mut decoder = protocol.decoder(SessionId::new(), MessageId::new(), None);
    let mut out = Vec::new();
    for frame in frames {
        out.extend(decoder.push(frame).unwrap());
    }
    out.extend(decoder.finish().unwrap());
    out
}

/// One line per event: the shape canonical decoding is compared on.
#[must_use]
pub fn summarize(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .map(|e| match e {
            Event::TextStart { .. } => "text_start".to_string(),
            Event::TextDelta { delta, .. } => format!("text_delta:{delta}"),
            Event::TextEnd { .. } => "text_end".to_string(),
            Event::ReasoningStart { .. } => "reasoning_start".to_string(),
            Event::ReasoningDelta { delta, .. } => format!("reasoning_delta:{delta}"),
            Event::ReasoningEnd { .. } => "reasoning_end".to_string(),
            Event::ToolInputStart { name, .. } => format!("tool_start:{name}"),
            Event::ToolInputDelta { .. } => "tool_input_delta".to_string(),
            Event::ToolCallRequested { name, input, .. } => format!("tool_call:{name}:{input}"),
            Event::MessageFinished { finish, .. } => format!("finish:{finish:?}"),
            other => format!("other:{other:?}"),
        })
        .collect()
}

/// Assert that `protocol` decodes into the canonical event shapes:
/// `text_frames` answer "Hello world" and stop, `tool_frames` call `read`
/// with `{"path":"/tmp/a"}`, and `usage_frames` finish with `usage`.
pub fn assert_canonical_text_tool_usage(
    protocol: &dyn Protocol,
    text_frames: &[&str],
    tool_frames: &[&str],
    usage_frames: &[&str],
    usage: TokenUsage,
) {
    let kind = protocol.kind();
    let text = summarize(&decode_frames(protocol, text_frames));
    let answer: String = text
        .iter()
        .filter_map(|line| line.strip_prefix("text_delta:"))
        .collect();
    assert_eq!(answer, "Hello world", "{kind} text");
    assert_eq!(
        text.first().map(String::as_str),
        Some("text_start"),
        "{kind}"
    );
    assert_eq!(
        text.iter()
            .rev()
            .take(2)
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["finish:Stop", "text_end"],
        "{kind} text"
    );

    let tool = summarize(&decode_frames(protocol, tool_frames));
    assert_eq!(
        tool.first().map(String::as_str),
        Some("tool_start:read"),
        "{kind}"
    );
    assert_eq!(
        tool.iter()
            .rev()
            .take(2)
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["finish:ToolCalls", "tool_call:read:{\"path\":\"/tmp/a\"}"],
        "{kind} tool"
    );

    let finished =
        decode_frames(protocol, usage_frames)
            .into_iter()
            .find_map(|event| match event {
                Event::MessageFinished { tokens, .. } => tokens,
                _ => None,
            });
    assert_eq!(finished, Some(usage), "{kind} usage");
}

/// An empty request for `model`.
#[must_use]
pub fn request(model: &str) -> CompletionRequest {
    CompletionRequest {
        model: ModelRef::new(model),
        system: None,
        messages: Vec::new(),
        tools: Vec::new(),
        temperature: None,
        max_output_tokens: None,
        reasoning: None,
        headers: Default::default(),
    }
}

/// The token usage of the first `MessageFinished` in `events`.
#[must_use]
pub fn finished_tokens(events: &[Event]) -> Option<TokenUsage> {
    events.iter().find_map(|event| match event {
        Event::MessageFinished { tokens, .. } => *tokens,
        _ => None,
    })
}

/// A user prompt followed by an assistant message with text `ok` and one
/// completed `read` call with `input` and output `hello`.
#[must_use]
pub fn assistant_tool_request(input: Value) -> CompletionRequest {
    CompletionRequest {
        messages: vec![
            Message::User {
                id: MessageId::new(),
                parts: vec![Part::Text {
                    id: PartId::new(),
                    text: "read it".to_string(),
                }],
            },
            Message::Assistant {
                id: MessageId::new(),
                agent: AgentName::new("build"),
                model: ModelRef::new("m"),
                parts: vec![
                    Part::Text {
                        id: PartId::new(),
                        text: "ok".to_string(),
                    },
                    Part::Tool {
                        id: PartId::new(),
                        call_id: ToolCallId::new(),
                        name: ToolName::new("read"),
                        state: ToolPartState::Completed {
                            input,
                            output: json!("hello"),
                            time_ms: 3,
                        },
                        provider_data: None,
                    },
                ],
                finish: None,
                tokens: None,
                last_round: None,
                last_step_start: None,
            },
        ],
        ..request("m")
    }
}

/// The input of the requested tool call and the finish reason in `events`.
#[must_use]
pub fn requested_call(events: &[Event]) -> (Value, FinishReason) {
    let input = events
        .iter()
        .find_map(|event| match event {
            Event::ToolCallRequested { input, .. } => Some(input.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool call in {:?}", summarize(events)));
    let finish = events
        .iter()
        .find_map(|event| match event {
            Event::MessageFinished { finish, .. } => Some(*finish),
            _ => None,
        })
        .unwrap();
    (input, finish)
}

/// A `200 text/event-stream` response carrying `frames` (each a full SSE
/// line such as `data: {...}`), closed after the body.
#[must_use]
pub fn sse_ok(frames: &[&str]) -> String {
    let body: String = frames.iter().map(|f| format!("{f}\n\n")).collect();
    format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{body}")
}

/// A `200 application/json` response carrying `body`.
#[must_use]
pub fn json_ok(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// The header lines of a captured catalog request other than the request
/// line, `host`, and `accept: application/json`.
#[must_use]
pub fn catalog_headers(request: &CapturedRequest) -> Vec<&str> {
    request
        .headers
        .lines()
        .filter(|line| {
            !line.starts_with("GET ")
                && !line.starts_with("host: ")
                && *line != "accept: application/json"
                && !line.is_empty()
        })
        .collect()
}

pub struct Credential {
    raw: String,
    scoped: hya_provider_openai_core::codec::RouteCredential,
}

impl Credential {
    pub fn new(raw: impl Into<String>, account_id: Option<String>) -> Self {
        Self {
            raw: raw.into(),
            scoped: RouteCredential {
                token: 1,
                account_id,
            },
        }
    }
}

pub fn credential(token: &str, account: Option<&str>) -> Option<Credential> {
    Some(Credential::new(token, account.map(str::to_owned)))
}

fn header_pairs(
    protocol: &dyn Protocol,
    credential: Option<&Credential>,
    purpose: RequestPurpose,
    model: Option<&str>,
) -> Vec<(String, String)> {
    protocol
        .auth_headers(credential.map(|auth| &auth.scoped), purpose, model)
        .into_iter()
        .map(|header| match header {
            RequestHeader::Literal(name, value) => (name, value),
            RequestHeader::Binding(name, token, prefix) => {
                let credential = credential.unwrap();
                assert_eq!(token, credential.scoped.token);
                (name, format!("{prefix}{}", credential.raw))
            }
        })
        .collect()
}

pub struct CatalogDiscoveryRequest<'a> {
    protocol: Arc<dyn Protocol>,
    base: &'a str,
    credential: Option<Credential>,
}

impl<'a> CatalogDiscoveryRequest<'a> {
    pub fn new(
        _: &str,
        protocol: Arc<dyn Protocol>,
        base: &'a str,
        credential: Option<Credential>,
    ) -> Self {
        Self {
            protocol,
            base,
            credential,
        }
    }
}

pub async fn discover_models(request: CatalogDiscoveryRequest<'_>) {
    let codec = request.protocol.as_ref();
    let endpoint = codec.models_url(request.base).unwrap();
    let endpoint = codec.models_page_url(&endpoint, None).unwrap();
    let mut get = reqwest::Client::new()
        .get(endpoint)
        .header("accept", "application/json");
    for (name, value) in header_pairs(
        codec,
        request.credential.as_ref(),
        RequestPurpose::Catalog,
        None,
    ) {
        get = get.header(name, value);
    }
    get.send().await.unwrap();
}

pub struct ModelLimitOverride {
    pub context: u32,
    pub output: u32,
}

pub struct RouteCapabilities {
    pub prompt_caching: bool,
}

pub struct HttpProvider {
    protocol: Arc<dyn Protocol>,
    base: String,
    credential: Option<Credential>,
    models: Vec<String>,
    limits: HashMap<String, ModelLimitOverride>,
    images: HashMap<String, bool>,
    cache: bool,
    attempts: usize,
}

pub fn fast_retry(attempts: usize) -> usize {
    attempts
}

impl HttpProvider {
    pub fn new(
        _: &str,
        protocol: Arc<dyn Protocol>,
        base: &str,
        credential: Option<Credential>,
        models: impl IntoIterator<Item = String>,
    ) -> Result<Self, ProviderError> {
        let cache = protocol.supports_prompt_cache();
        Ok(Self {
            protocol,
            base: base.trim_end_matches('/').into(),
            credential,
            models: models.into_iter().collect(),
            limits: HashMap::new(),
            images: HashMap::new(),
            cache,
            attempts: 1,
        })
    }

    pub fn with_model_limits(
        mut self,
        limits: impl IntoIterator<Item = (String, ModelLimitOverride)>,
    ) -> Self {
        self.limits.extend(limits);
        self
    }

    pub fn with_model_image_input(
        mut self,
        images: impl IntoIterator<Item = (String, bool)>,
    ) -> Self {
        self.images.extend(images);
        self
    }

    pub fn with_prompt_cache(mut self, enabled: bool) -> Self {
        self.cache = enabled && self.protocol.supports_prompt_cache();
        self
    }

    pub fn with_retry(mut self, attempts: usize) -> Self {
        self.attempts = attempts;
        self
    }

    pub fn reasoning_replay_policy(
        &self,
    ) -> hya_provider_openai_core::codec::ReasoningReplayPolicy {
        self.protocol.reasoning_replay_policy()
    }

    pub fn capabilities(&self, model: &ModelRef) -> Option<RouteCapabilities> {
        self.models
            .iter()
            .any(|name| name == hya_bus::context::wire_model_id(model))
            .then_some(RouteCapabilities {
                prompt_caching: self.cache,
            })
    }

    fn encode(
        &self,
        mut request: CompletionRequest,
    ) -> Result<(Value, BTreeMap<String, String>), ProviderError> {
        let model = hya_bus::context::wire_model_id(&request.model);
        let limit = self
            .limits
            .get(model)
            .map(|limits| limits.output)
            .filter(|limit| *limit > 0);
        let images = self.images.get(model) == Some(&true) && self.protocol.supports_tool_images();
        request.model = ModelRef::new(model);
        if let Some(limit) = limit {
            request.max_output_tokens = Some(
                request
                    .max_output_tokens
                    .map_or(limit, |requested| requested.min(limit)),
            );
        }
        let mut body = self.protocol.encode_for_model(&request, limit, images)?;
        self.protocol
            .post_encode(&mut body, &mut request.headers, None, self.cache);
        Ok((body, request.headers))
    }

    pub fn encoded_body(&self, request: CompletionRequest) -> Result<Value, ProviderError> {
        self.encode(request).map(|(body, _)| body)
    }

    async fn post(
        &self,
        url: &str,
        model: &str,
        body: &Value,
        headers: BTreeMap<String, String>,
    ) -> reqwest::Response {
        let client = reqwest::Client::new();
        let binding = header_pairs(
            self.protocol.as_ref(),
            self.credential.as_ref(),
            RequestPurpose::Completion,
            Some(model),
        );
        let mut remaining = self.attempts;
        loop {
            let mut request = client.post(url).json(body);
            for (name, value) in &binding {
                request = request.header(name, value);
            }
            for (name, value) in &headers {
                request = request.header(name, value);
            }
            let response = request.send().await.unwrap();
            remaining -= 1;
            if remaining == 0 || !(response.status().is_server_error() || response.status() == 429)
            {
                return response;
            }
        }
    }

    pub async fn stream(
        &self,
        request: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<impl futures::Stream<Item = Result<Event, ProviderError>>, ProviderError> {
        let model = hya_bus::context::wire_model_id(&request.model).to_owned();
        let reasoning = request.reasoning;
        let (body, headers) = self.encode(request)?;
        let response = self
            .post(
                &self.protocol.endpoint_url(&self.base, &model),
                &model,
                &body,
                headers,
            )
            .await;
        let sse = response.text().await.unwrap().replace("\r\n", "\n");
        let mut decoder = self.protocol.decoder(session, message, reasoning);
        let mut events = Vec::new();
        for frame in sse.split("\n\n") {
            let payload = frame
                .lines()
                .filter_map(|line| {
                    line.strip_prefix("data:")
                        .map(|data| data.strip_prefix(' ').unwrap_or(data))
                })
                .collect::<Vec<_>>()
                .join("\n");
            if payload.is_empty() {
                continue;
            }
            let decoded = if let Ok(value) = serde_json::from_str::<Value>(&payload)
                && let Some(error) = value
                    .get("error")
                    .filter(|error| error.is_object() || error.is_string())
            {
                Err(classify_error_frame(
                    error,
                    &value,
                    "provider returned an error",
                ))
            } else {
                decoder.push(&payload)
            };
            match decoded {
                Ok(batch) => events.extend(batch.into_iter().map(Ok)),
                Err(error) => {
                    events.push(Err(error));
                    return Ok(futures::stream::iter(events));
                }
            }
        }
        match decoder.finish() {
            Ok(batch) => events.extend(batch.into_iter().map(Ok)),
            Err(error) => events.push(Err(error)),
        }
        Ok(futures::stream::iter(events))
    }

    pub async fn compact_responses(
        &self,
        model: &ModelRef,
        messages: &[Message],
        system: Option<&str>,
    ) -> Result<Option<CompactedWindow>, ProviderError> {
        let Some(compact) = self.protocol.compaction() else {
            return Ok(None);
        };
        let model = hya_bus::context::wire_model_id(model);
        let body = compact.encode(
            messages,
            system,
            model,
            self.images.get(model) == Some(&true),
        )?;
        let response = self
            .post(&compact.endpoint(&self.base), model, &body, BTreeMap::new())
            .await;
        let value = response.json::<Value>().await.unwrap();
        Ok(Some(CompactedWindow {
            items: compact.parse(&value)?,
        }))
    }
}

pub struct CompactedWindow {
    pub items: Vec<Value>,
}
