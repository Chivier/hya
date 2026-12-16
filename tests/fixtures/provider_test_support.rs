#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex, atomic::*};
use std::time::Duration;

use async_trait::async_trait;
use futures::{future::ready, stream};
use hya_domain::domain::*;
use hya_tools::provider::*;
use serde_json::Value;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

pub use fake::{FakeProvider, FakeStep};

pub mod fake {
    use super::*;

    #[derive(Clone, Debug)]
    pub enum FakeStep {
        Text(String),
        Reasoning(String),
        ToolCall { name: String, input: Value },
        Usage(TokenUsage),
        Finish(FinishReason),
    }

    impl FakeStep {
        pub fn tool(name: impl Into<String>, input: Value) -> Self {
            Self::ToolCall {
                name: name.into(),
                input,
            }
        }

        /// One tool call followed by an explicit tool-calls finish.
        pub fn tool_round(name: impl Into<String>, input: Value) -> Vec<Self> {
            vec![
                Self::tool(name, input),
                Self::Finish(FinishReason::ToolCalls),
            ]
        }

        /// A complete text reply. Use separate steps for interrupted streams.
        pub fn text_round(text: impl Into<String>) -> Vec<Self> {
            vec![Self::Text(text.into()), Self::Finish(FinishReason::Stop)]
        }
    }

    #[derive(Default)]
    pub struct FakeProvider {
        scripts: Vec<Vec<FakeStep>>,
        turn: AtomicUsize,
        max_context: u32,
        tool_images: bool,
        priced_model: Option<(ModelRef, ModelCost)>,
        reasoning_default: Option<ReasoningEffort>,
        requests: Mutex<Vec<CompletionRequest>>,
    }

    macro_rules! ev {
        ($o:expr, $s:expr, $m:expr; $($v:ident { $($f:ident $(: $e:expr)?),* }),*) => {{
            $($o.push(Event::$v { session: $s, message: $m, $($f $(: $e)?),* });)*
        }};
    }

    impl FakeProvider {
        pub fn router(self) -> Arc<ProviderRouter> {
            Arc::new(ProviderRouter::new().with(Arc::new(self)))
        }

        pub fn scripted(script: Vec<FakeStep>) -> Self {
            Self::scripted_turns(vec![script])
        }
        pub fn scripted_turns(scripts: Vec<Vec<FakeStep>>) -> Self {
            Self {
                scripts,
                max_context: 200_000,
                ..Self::default()
            }
        }
        pub fn with_price(mut self, model: ModelRef, cost: ModelCost) -> Self {
            self.priced_model = Some((model, cost));
            self
        }
        pub fn with_max_context(mut self, n: u32) -> Self {
            self.max_context = n;
            self
        }
        pub fn with_tool_images(mut self) -> Self {
            self.tool_images = true;
            self
        }
        pub fn with_reasoning_default(mut self, e: ReasoningEffort) -> Self {
            self.reasoning_default = Some(e);
            self
        }
        pub fn requests(&self) -> Vec<CompletionRequest> {
            self.requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }

        pub fn materialize(script: &[FakeStep], s: SessionId, m: MessageId) -> Vec<Event> {
            let (mut out, mut tokens) = (Vec::new(), None::<TokenUsage>);
            for step in script {
                let p = PartId::new();
                match step {
                    FakeStep::Text(t) => {
                        ev!(out, s, m; TextStart { part: p }, TextDelta { part: p, delta: t.clone() }, TextEnd { part: p })
                    }
                    FakeStep::Reasoning(t) => {
                        ev!(out, s, m; ReasoningStart { part: p, reason: None }, ReasoningDelta { part: p, delta: t.clone() }, ReasoningEnd { part: p, provider_data: None })
                    }
                    FakeStep::ToolCall { name, input } => {
                        let (call, name) = (ToolCallId::new(), ToolName::new(name.clone()));
                        ev!(out, s, m; ToolInputStart { part: p, call, name: name.clone() }, ToolInputDelta { part: p, call, name: name.clone(), delta: input.to_string() }, ToolCallRequested { part: p, call, name, input: input.clone(), provider_data: None });
                    }
                    FakeStep::Usage(u) => tokens.get_or_insert_with(TokenUsage::default).merge(*u),
                    FakeStep::Finish(finish) => {
                        ev!(out, s, m; MessageFinished { role: Role::Assistant, finish: *finish, tokens, cause: None })
                    }
                }
            }
            out
        }
    }

    #[async_trait]
    impl Provider for FakeProvider {
        fn id(&self) -> &str {
            "fake"
        }
        fn reasoning_default(&self, _: &ModelRef) -> Option<ReasoningEffort> {
            self.reasoning_default
        }
        fn sends_tool_images(&self, c: &Capabilities) -> bool {
            c.image_input == Some(true)
        }
        fn capabilities(&self, model: &ModelRef) -> Option<Capabilities> {
            let mut c = Capabilities {
                cost: self
                    .priced_model
                    .as_ref()
                    .filter(|(id, _)| id == model)
                    .map(|(_, cost)| *cost),
                streaming_tool_calls: true,
                usage_reporting: true,
                max_context: self.max_context,
                ..Capabilities::default()
            };
            c.image_input = self.tool_images.then_some(true);
            c.reasoning_request = self.reasoning_default.is_some();
            Some(c)
        }

        async fn stream(
            &self,
            req: CompletionRequest,
            s_id: SessionId,
            m: MessageId,
        ) -> Result<EventStream, ProviderError> {
            self.requests.lock().unwrap().push(req);
            let i = self.turn.fetch_add(1, Ordering::Relaxed);
            let s = self
                .scripts
                .get(i)
                .map_or(&[FakeStep::Finish(FinishReason::Stop)][..], Vec::as_slice);
            let it = Self::materialize(s, s_id, m).into_iter().map(Ok);
            Ok(Box::pin(stream::iter(it)))
        }
    }
}

#[derive(Debug)]
pub struct CapturedRequest {
    pub raw: String,
    pub headers: String,
    pub body: String,
}

pub async fn start_scripted_server(
    responses: Vec<String>,
) -> (String, Arc<AtomicUsize>, Arc<Mutex<Vec<CapturedRequest>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (conns, reqs): (Arc<AtomicUsize>, Arc<Mutex<Vec<CapturedRequest>>>) = Default::default();
    let (sc, sr) = (Arc::clone(&conns), Arc::clone(&reqs));
    tokio::spawn(async move {
        for resp in responses {
            let Ok((mut s, _)) = listener.accept().await else {
                return;
            };
            sc.fetch_add(1, Ordering::SeqCst);
            let (mut buf, mut chunk, mut hdr, mut need) = (Vec::new(), [0_u8; 1024], 0, 0);
            while hdr == 0 || buf.len() < hdr + need {
                let n = s.read(&mut chunk).await.unwrap();
                assert!(n != 0, "socket closed early");
                buf.extend_from_slice(&chunk[..n]);
                if hdr == 0
                    && let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    hdr = p + 4;
                    need = String::from_utf8_lossy(&buf[..hdr])
                        .lines()
                        .find_map(|l| {
                            l.split_once(':')
                                .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                                .and_then(|(_, v)| v.trim().parse().ok())
                        })
                        .unwrap_or(0);
                }
            }
            let u = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
            let (headers, body) = (u(&buf[..hdr]), u(&buf[hdr..hdr + need]));
            let raw = format!("{headers}{body}");
            sr.lock()
                .unwrap()
                .push(CapturedRequest { raw, headers, body });
            let _ = s.write_all(resp.as_bytes()).await;
            let _ = s.shutdown().await;
        }
    });
    (format!("http://{addr}"), conns, reqs)
}

struct StubProtocol(String);
impl Protocol for StubProtocol {
    fn kind(&self) -> &str {
        &self.0
    }
    fn description(&self) -> &str {
        "stub protocol (OpenAI Chat wire)"
    }
    fn endpoint_url(&self, b: &str, m: &str) -> String {
        OpenAiChatProtocol.endpoint_url(b, m)
    }
    fn encode(&self, r: &CompletionRequest) -> Result<Value, ProviderError> {
        OpenAiChatProtocol.encode(r)
    }
    fn decoder(&self, s: SessionId, m: MessageId, r: Option<ReasoningEffort>) -> Box<dyn Decoder> {
        OpenAiChatProtocol.decoder(s, m, r)
    }
}

pub fn stub_protocol(label: &str) -> Arc<dyn Protocol> {
    Arc::new(StubProtocol(label.into()))
}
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
        account_selector: None,
        skip_transient_retry: false,
    }
}

pub async fn oauth_round_retry_route(m: &str) -> (HttpProvider, Arc<Mutex<Vec<CapturedRequest>>>) {
    let err = |st| format!("HTTP/1.1 {st}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    let ok = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: {\"choices\":[{\"delta\":{\"content\":\"recovered\"}}]}\n\ndata: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    let resps = [
        err("401 Unauthorized"),
        err("503 Service Unavailable"),
        ok.into(),
    ];
    let (url, _, reqs) = start_scripted_server(resps.into()).await;
    let (refreshed, ms) = (Arc::new(AtomicBool::new(false)), Duration::from_millis);
    let (r1, p) = (refreshed.clone(), stub_protocol("retry-fixture"));
    let retry = RetryConfig {
        max_attempts: 2,
        backoff_base: ms(1),
        backoff_max: ms(5),
    };
    let route = HttpProvider::new("retry", p, &url, None, [m.into()])
        .unwrap()
        .with_retry(retry)
        .with_bearer_resolver(Arc::new(move || {
            let tok = ["stale", "fresh"][usize::from(r1.load(Ordering::Relaxed))];
            Box::pin(ready(Ok(SecretString::new(tok.into()))))
        }))
        .with_auth_refresher(Arc::new(move |_| {
            refreshed.store(true, Ordering::Relaxed);
            Box::pin(ready(Ok(())))
        }));
    (route, reqs)
}
