#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex, atomic::*};
use std::time::Duration;

use futures::future::ready;
use hya_domain::domain::*;
use hya_providers::provider::*;
use serde_json::Value;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

pub use fake::{FakeProvider, FakeStep};

#[path = "fake_provider.rs"]
pub mod fake;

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
