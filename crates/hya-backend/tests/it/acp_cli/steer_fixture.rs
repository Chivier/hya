//! Black-box fixtures for the native steer ACP tests: a scripted
//! OpenAI-compatible model server, deterministic gates, daemon HTTP helpers,
//! and a gated Streamable-HTTP MCP server.
#![allow(dead_code)]

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub type BoxError = Box<dyn std::error::Error>;
pub type TestResult<T> = Result<T, BoxError>;

pub fn box_err(message: impl Into<String>) -> BoxError {
    Box::new(std::io::Error::other(message.into()))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A one-way event gate. Tests open it explicitly; nothing is timed.
#[derive(Default)]
pub struct Gate {
    open: Mutex<bool>,
    cv: Condvar,
}

impl Gate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn open(&self) {
        *lock(&self.open) = true;
        self.cv.notify_all();
    }

    pub fn is_open(&self) -> bool {
        *lock(&self.open)
    }

    /// Wait for `open` or the timeout. Returns whether the gate is open.
    pub fn wait(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = lock(&self.open);
        loop {
            if *guard {
                return true;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (next, _) = self
                .cv
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
    }
}

#[derive(Clone, Debug)]
pub struct ModelRequest {
    /// Arrival order across all model calls, including title generation.
    pub index: usize,
    pub body: Value,
    pub raw: String,
}

impl ModelRequest {
    pub fn messages(&self) -> Vec<Value> {
        self.body["messages"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    pub fn is_title(&self) -> bool {
        self.messages().iter().any(|m| {
            matches!(m["role"].as_str(), Some("system" | "developer"))
                && message_text(m).to_lowercase().contains("title generator")
        })
    }

    pub fn has_user_text(&self, needle: &str) -> bool {
        self.messages()
            .iter()
            .any(|m| m["role"] == "user" && message_text(m).contains(needle))
    }

    pub fn user_texts(&self) -> Vec<String> {
        self.messages()
            .iter()
            .filter(|m| m["role"] == "user")
            .map(message_text)
            .collect()
    }

    pub fn tool_results(&self, call_id: &str) -> Vec<String> {
        self.messages()
            .iter()
            .filter(|m| m["role"] == "tool" && m["tool_call_id"] == call_id)
            .map(message_text)
            .collect()
    }

    pub fn tool_result(&self, call_id: &str) -> Option<String> {
        self.tool_results(call_id).into_iter().next()
    }

    pub fn has_running_receipt(&self, call_id: &str) -> bool {
        self.tool_results(call_id)
            .iter()
            .any(|text| is_running_receipt(text))
    }

    pub fn running_execution_id(&self, call_id: &str) -> Option<String> {
        self.tool_results(call_id)
            .iter()
            .find_map(|text| json_string_field(text, "executionId"))
    }

    pub fn artifact_uri(&self) -> Option<String> {
        self.runtime_texts()
            .iter()
            .find_map(|text| find_artifact_uri(text))
    }

    /// Non-assistant/non-tool messages after the leading system/developer
    /// preamble: runtime notices (for example `[Execution updates]` or a
    /// background job notice) and ordinary user input.
    pub fn runtime_texts(&self) -> Vec<String> {
        let mut leading = true;
        let mut out = Vec::new();
        for message in self.messages() {
            let role = message["role"].as_str().unwrap_or_default();
            if leading && matches!(role, "system" | "developer") {
                continue;
            }
            leading = false;
            if role != "assistant" && role != "tool" {
                out.push(message_text(&message));
            }
        }
        out
    }
}

pub fn message_text(message: &Value) -> String {
    match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| {
                part["text"]
                    .as_str()
                    .or_else(|| part["content"].as_str())
                    .map(str::to_owned)
            })
            .collect::<Vec<_>>()
            .join(""),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

pub fn is_running_receipt(text: &str) -> bool {
    if let Ok(parsed) = serde_json::from_str::<Value>(text)
        && parsed["status"] == "running"
    {
        return true;
    }
    text.contains("\"status\":\"running\"") || text.contains("\"status\": \"running\"")
}

/// Read a JSON string field without requiring the payload to parse as one
/// object: the engine stores some tool output as a JSON *string* inside the
/// OpenAI tool message content.
pub fn json_string_field(text: &str, key: &str) -> Option<String> {
    if let Ok(parsed) = serde_json::from_str::<Value>(text) {
        if let Some(value) = parsed.get(key).and_then(Value::as_str) {
            return Some(value.to_owned());
        }
        if let Some(inner) = parsed.as_str()
            && let Ok(inner) = serde_json::from_str::<Value>(inner)
            && let Some(value) = inner.get(key).and_then(Value::as_str)
        {
            return Some(value.to_owned());
        }
    }
    let needle = format!("\"{key}\":\"");
    let start = text.find(&needle)? + needle.len();
    let rest = &text[start..];
    let end = rest.find('"')?;
    Some(rest[..end].replace("\\\"", "\""))
}

pub fn find_artifact_uri(text: &str) -> Option<String> {
    let mut rest = text;
    while let Some(at) = rest.find("artifact://") {
        let tail = &rest[at + "artifact://".len()..];
        let id: String = tail
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(*c, '-' | '_'))
            .collect();
        if !id.is_empty() {
            return Some(format!("artifact://{id}"));
        }
        rest = tail;
    }
    None
}

pub struct ModelLog {
    inner: Mutex<Vec<ModelRequest>>,
    cv: Condvar,
}

impl ModelLog {
    fn new() -> Self {
        Self {
            inner: Mutex::new(Vec::new()),
            cv: Condvar::new(),
        }
    }

    fn push(&self, body: Value, raw: String) -> usize {
        let mut guard = lock(&self.inner);
        let index = guard.len() + 1;
        guard.push(ModelRequest { index, body, raw });
        self.cv.notify_all();
        index
    }

    pub fn requests(&self) -> Vec<ModelRequest> {
        lock(&self.inner).clone()
    }

    pub fn scenario_requests(&self) -> Vec<ModelRequest> {
        self.requests()
            .into_iter()
            .filter(|request| !request.is_title())
            .collect()
    }

    pub fn wait_for<F>(&self, what: &str, timeout: Duration, pred: F) -> TestResult<ModelRequest>
    where
        F: Fn(&ModelRequest) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut guard = lock(&self.inner);
        loop {
            if let Some(found) = guard.iter().find(|request| pred(request)) {
                return Ok(found.clone());
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(box_err(format!(
                    "timed out waiting for model request: {what}; saw {} request(s): {}",
                    guard.len(),
                    serde_json::to_string(
                        &guard
                            .iter()
                            .map(|r| {
                                json!({
                                    "index": r.index,
                                    "title": r.is_title(),
                                    "users": r.user_texts(),
                                    "tools": r.messages().iter()
                                        .filter(|m| m["role"] == "tool")
                                        .map(|m| json!({"id": m["tool_call_id"], "text": message_text(m)}))
                                        .collect::<Vec<_>>(),
                                })
                            })
                            .collect::<Vec<_>>()
                    )
                    .unwrap_or_default()
                )));
            };
            let (next, _) = self
                .cv
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
    }

    pub fn wait_scenario<F>(
        &self,
        what: &str,
        timeout: Duration,
        pred: F,
    ) -> TestResult<ModelRequest>
    where
        F: Fn(&ModelRequest) -> bool,
    {
        self.wait_for(what, timeout, |request| {
            !request.is_title() && pred(request)
        })
    }
}

pub struct Responder {
    stream: TcpStream,
    started: bool,
    ended: bool,
}

impl Responder {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            started: false,
            ended: false,
        }
    }

    pub fn start(&mut self) -> std::io::Result<()> {
        if !self.started {
            self.started = true;
            self.stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )?;
            self.stream.flush()?;
        }
        Ok(())
    }

    fn send_event(&mut self, event: &Value) -> std::io::Result<()> {
        self.start()?;
        let data = format!("data: {event}\n\n");
        self.stream
            .write_all(format!("{:x}\r\n{data}\r\n", data.len()).as_bytes())?;
        self.stream.flush()
    }

    /// Write one OpenAI-compatible streaming chunk. The first call starts the
    /// SSE response; no fixed delay is used anywhere.
    pub fn delta(
        &mut self,
        delta: Value,
        finish: Option<&str>,
        usage: Option<(u64, u64)>,
    ) -> std::io::Result<()> {
        let mut chunk = json!({
            "id": "c1",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "test-model",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]
        });
        if let Some((prompt, completion)) = usage {
            chunk["usage"] = json!({
                "prompt_tokens": prompt,
                "completion_tokens": completion,
                "total_tokens": prompt + completion
            });
        }
        self.send_event(&chunk)
    }

    pub fn end(&mut self) -> std::io::Result<()> {
        if self.started && !self.ended {
            self.ended = true;
            self.stream.write_all(b"0\r\n\r\n")?;
            self.stream.flush()?;
        }
        Ok(())
    }

    /// A complete assistant text reply.
    pub fn text(&mut self, text: &str, usage: Option<(u64, u64)>) {
        let _ = self.delta(json!({"role": "assistant", "content": text}), None, None);
        let _ = self.delta(json!({}), Some("stop"), usage);
        let _ = self.end();
    }

    /// A complete assistant tool call.
    pub fn tool_call(
        &mut self,
        call_id: &str,
        name: &str,
        args: &Value,
        usage: Option<(u64, u64)>,
    ) {
        let arguments = args.to_string();
        let _ = self.delta(
            json!({
                "role": "assistant",
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": {"name": name, "arguments": arguments}
                }]
            }),
            None,
            None,
        );
        let _ = self.delta(json!({}), Some("tool_calls"), usage);
        let _ = self.end();
    }
}

impl Drop for Responder {
    fn drop(&mut self) {
        let _ = self.end();
    }
}

type Handler = Arc<dyn Fn(&ModelRequest, &mut Responder) + Send + Sync>;

pub struct ModelServer {
    pub url: String,
    pub log: Arc<ModelLog>,
    stop: Arc<AtomicBool>,
    addr: SocketAddr,
    accept: Option<JoinHandle<()>>,
}

impl ModelServer {
    pub fn start(
        handler: impl Fn(&ModelRequest, &mut Responder) + Send + Sync + 'static,
    ) -> TestResult<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let log = Arc::new(ModelLog::new());
        let stop = Arc::new(AtomicBool::new(false));
        let handler: Handler = Arc::new(handler);
        let accept = {
            let log = log.clone();
            let stop = stop.clone();
            thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(stream) = stream else { break };
                    let log = log.clone();
                    let handler = handler.clone();
                    thread::spawn(move || {
                        let _ = serve_model_connection(stream, &log, &handler);
                    });
                }
            })
        };
        Ok(Self {
            url: format!("http://{addr}/v1"),
            log,
            stop,
            addr,
            accept: Some(accept),
        })
    }
}

impl Drop for ModelServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
    }
}

fn serve_model_connection(
    stream: TcpStream,
    log: &ModelLog,
    handler: &Handler,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':')
            && key.eq_ignore_ascii_case("content-length")
        {
            content_len = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_len];
    reader.read_exact(&mut body)?;
    let raw = String::from_utf8_lossy(&body).into_owned();
    // Provider discovery precedes sampling and is not a completion request.
    if request_line.starts_with("GET /v1/models ") {
        let body = r#"{"object":"list","data":[{"id":"test-model","object":"model"}]}"#;
        return write!(
            reader.into_inner(),
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }
    let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let index = log.push(parsed.clone(), raw.clone());
    let request = ModelRequest {
        index,
        body: parsed,
        raw,
    };
    let stream = reader.into_inner();
    let mut responder = Responder::new(stream);
    if request_line.starts_with("POST ") {
        handler(&request, &mut responder);
    } else {
        responder.text("ok", None);
    }
    Ok(())
}

// --- Daemon HTTP helpers ---------------------------------------------------

fn authority(url: &str) -> TestResult<&str> {
    Ok(url
        .strip_prefix("http://")
        .ok_or_else(|| box_err(format!("not a loopback http url: {url}")))?
        .trim_end_matches('/'))
}

pub fn http_json(
    url: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> TestResult<(u16, Value)> {
    let mut stream = TcpStream::connect(authority(url)?)?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    let payload = body.map(serde_json::to_vec).transpose()?;
    let bytes = payload.as_deref().unwrap_or(&[]);
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    )?;
    if !bytes.is_empty() {
        stream.write_all(bytes)?;
    }
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw);
    let (head, rest) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| box_err("malformed HTTP response"))?;
    let status: u16 = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .ok_or_else(|| box_err("missing HTTP status"))?
        .parse()?;
    let value = if rest.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(rest).unwrap_or_else(|_| Value::String(rest.to_owned()))
    };
    Ok((status, value))
}

pub fn session_events(url: &str, session: &str) -> TestResult<Vec<Value>> {
    let (status, value) = http_json(url, "GET", &format!("/v2/sessions/{session}/events"), None)?;
    if status != 200 {
        return Err(box_err(format!("GET events failed ({status}): {value}")));
    }
    Ok(value["events"].as_array().cloned().unwrap_or_default())
}

pub fn session_messages(url: &str, session: &str) -> TestResult<Value> {
    let (status, value) = http_json(
        url,
        "GET",
        &format!("/v2/sessions/{session}/messages"),
        None,
    )?;
    if status != 200 {
        return Err(box_err(format!("GET messages failed ({status}): {value}")));
    }
    Ok(value)
}

pub fn wait_user_message_id(url: &str, session: &str, timeout: Duration) -> TestResult<String> {
    let deadline = Instant::now() + timeout;
    loop {
        let events = session_events(url, session)?;
        if let Some(id) = events.iter().find_map(|event| {
            let started = &event["messageStarted"];
            (started["role"] == "ROLE_USER")
                .then(|| started["message"].as_str())
                .flatten()
                .map(str::to_owned)
        }) {
            return Ok(id);
        }
        if Instant::now() >= deadline {
            return Err(box_err(format!(
                "timed out waiting for a user message in session {session}; events: {}",
                serde_json::to_string(&events).unwrap_or_default()
            )));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

pub fn wait_events_contain(
    url: &str,
    session: &str,
    needle: &str,
    timeout: Duration,
) -> TestResult<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let events = session_events(url, session)?;
        let text = serde_json::to_string(&events)?;
        if text.contains(needle) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(box_err(format!(
                "timed out waiting for `{needle}` in session events: {text}"
            )));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

pub fn wait_file(path: &Path, timeout: Duration) -> TestResult<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if path.exists() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(box_err(format!(
                "timed out waiting for file {}",
                path.display()
            )));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

pub fn read_text_or_empty(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

// --- Gated MCP fixture -----------------------------------------------------

pub struct McpFixture {
    child: Child,
    pub port: u16,
    pub work: PathBuf,
}

impl McpFixture {
    pub fn start(work: &Path) -> TestResult<Self> {
        let script =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/it/acp_cli/steer_mcp_fixture.py");
        let mut child = Command::new("python3")
            .arg(&script)
            .arg("0")
            .arg(work)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| box_err("MCP fixture has no stdout"))?;
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line)?;
        let port: u16 = line
            .trim()
            .parse()
            .map_err(|e| box_err(format!("MCP fixture port `{}`: {e}", line.trim())))?;
        Ok(Self {
            child,
            port,
            work: work.to_path_buf(),
        })
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.port)
    }
}

impl Drop for McpFixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
