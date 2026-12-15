use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use eventsource_stream::Eventsource;
use futures::StreamExt;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Mutex, oneshot};

use crate::plugin::child_io::rpc::{METHOD_INITIALIZE, PendingReplies, RequestAdmission};
use crate::plugin::child_io::{
    ChildReaper, StdioTransport, io_tasks, lock, response_result, spawn_child,
};
use crate::plugin::protocol::{JsonRpcRequest, JsonRpcResponse};

pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ERROR_BODY_BYTES: usize = 512;
/// Holds a 10 MiB resource blob (`bridge::MAX_RESOURCE_BLOB_BYTES`) after base64.
const MAX_REPLY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Error, Debug, Clone)]
pub enum McpError {
    #[error("mcp command is empty")]
    EmptyCommand,
    #[error("mcp stdio unavailable: {0}")]
    MissingPipe(&'static str),
    #[error("io: {0}")]
    Io(String),
    #[error("json: {0}")]
    Json(String),
    #[error("rpc error {code}: {message}")]
    Rpc { code: i64, message: String },
    #[error("mcp connection overloaded: too many pending requests")]
    Overloaded,
    #[error("mcp call timed out: {method}")]
    Timeout { method: String },
    #[error("mcp connection closed")]
    Closed,
    #[error("mcp message exceeded the size limit")]
    OversizedLine,
    #[error("mcp http status {status}: {detail}")]
    Http { status: u16, detail: String },
}

crate::plugin::child_io::impl_rpc_error!(
    McpError,
    FrameError::OversizedLine { .. } => Self::OversizedLine,
    |_| Self::OversizedLine
);

#[derive(Clone)]
pub struct McpClient {
    transport: Transport,
    closed: Arc<AtomicBool>,
    admission: Arc<RequestAdmission>,
}

#[derive(Clone)]
enum Transport {
    Stdio(Arc<StdioTransport<McpError>>),
    Http(Arc<HttpTransport>),
}

pub struct ChildGuard {
    reaper: ChildReaper,
    client: McpClient,
}
impl ChildGuard {
    pub async fn shutdown(&self) {
        self.client.shutdown().await;
        if let Some(mut c) = self.reaper.take() {
            let _ = c.kill_group();
            let _ = c.wait().await;
        }
    }
}
impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.client.stop_now();
        let client = self.client.clone();
        self.reaper.drop_reap(|mut c| async move {
            client.shutdown().await;
            let _ = c.kill_group();
            let _ = c.wait().await;
        });
    }
}

impl McpClient {
    fn wrap(transport: Transport) -> Self {
        Self {
            transport,
            closed: Arc::default(),
            admission: Arc::default(),
        }
    }

    pub fn new<R: AsyncRead + Send + Unpin + 'static, W: AsyncWrite + Send + Unpin + 'static>(
        r: R,
        w: W,
    ) -> Self {
        let io = StdioTransport::new(r, w, |bytes, pri, closer| {
            if bytes.is_empty() {
                return Ok(None);
            }
            let val: Value = match serde_json::from_slice(bytes) {
                Ok(val) => val,
                Err(e) => {
                    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(200)]);
                    tracing::warn!(error = %e, line = %head, "mcp stdio: skipping non-JSON line");
                    return Ok(None);
                }
            };
            if let Some(method) = val.get("method") {
                if let Some(id) = val.get("id") {
                    if !id.is_string() && !id.is_i64() && !id.is_u64() {
                        return Err(McpError::Json("invalid server request id".into()));
                    }
                    let reply = if method == "ping" {
                        json!({"jsonrpc": "2.0", "id": id, "result": {}})
                    } else {
                        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}})
                    };
                    pri.try_reply(&reply)?;
                }
                return Ok(None);
            }
            if let Some(r) = response_frame(val) {
                closer.complete(r, false);
            }
            Ok(None)
        });
        Self::wrap(Transport::Stdio(io))
    }

    pub fn connect_streamable_http(
        url: String,
        headers: &[(String, String)],
    ) -> Result<Self, McpError> {
        Ok(Self::wrap(Transport::Http(Arc::new(
            HttpTransport::streamable(url, headers)?,
        ))))
    }
    pub async fn connect_classic_sse(
        url: &str,
        headers: &[(String, String)],
    ) -> Result<Self, McpError> {
        Ok(Self::wrap(Transport::Http(Arc::new(
            HttpTransport::classic_sse(url, headers).await?,
        ))))
    }

    pub fn spawn(
        command: &[String],
        env: Option<&BTreeMap<String, String>>,
        bundle_root: Option<&Path>,
    ) -> Result<(Self, ChildGuard), McpError> {
        let (reaper, stdout, stdin) =
            spawn_child::<McpError>(command, bundle_root, env, bundle_root.is_some(), false)?;
        let client = Self::new(stdout, stdin);
        Ok((client.clone(), ChildGuard { reaper, client }))
    }

    pub async fn shutdown(&self) {
        self.closed.store(true, Ordering::Release);
        match &self.transport {
            Transport::Stdio(io) => io.shutdown().await,
            Transport::Http(t) => t.shutdown().await,
        }
    }
    pub(crate) fn stop_now(&self) {
        self.closed.store(true, Ordering::Release);
        match &self.transport {
            Transport::Stdio(io) => io.closer.close(McpError::Closed),
            Transport::Http(t) => t.stop_now(),
        }
    }

    pub async fn initialize(&self, timeout: Duration) -> Result<Value, McpError> {
        self.call(
            METHOD_INITIALIZE,
            json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "hya", "version": crate::version::BACKEND_VERSION } }),
            timeout,
        ).await
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(McpError::Closed);
        }
        match &self.transport {
            Transport::Stdio(io) => io.notify(method, params).await,
            Transport::Http(t) => t.notify(method, params).await,
        }
    }

    pub async fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        let op = async {
            if self.closed.load(Ordering::Acquire) {
                return Err(McpError::Closed);
            }
            let _p = self
                .admission
                .try_acquire(method)
                .map_err(|_| McpError::Overloaded)?;
            match &self.transport {
                Transport::Stdio(io) => {
                    io.request_once(method, params, usize::MAX, MAX_REPLY_BYTES)
                        .await
                }
                Transport::Http(t) => t.call(method, params).await,
            }
        };
        tokio::time::timeout(timeout, op)
            .await
            .map_err(|_| McpError::Timeout {
                method: method.into(),
            })?
    }
}

fn same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    (a.scheme(), a.host_str(), a.port_or_known_default())
        == (b.scheme(), b.host_str(), b.port_or_known_default())
}

/// The url can carry credentials, so transport errors drop it.
fn http_io(e: reqwest::Error) -> McpError {
    let e = e.without_url();
    let mut msg = e.to_string();
    let mut src = std::error::Error::source(&e);
    while let Some(s) = src {
        msg = format!("{msg}: {s}");
        src = s.source();
    }
    McpError::Io(msg)
}

/// Reads at most `cap` bytes of the body; the flag is set when the body is longer.
async fn read_capped(mut resp: reqwest::Response, cap: usize) -> Result<(Vec<u8>, bool), McpError> {
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(http_io)? {
        if body.len() + chunk.len() > cap {
            body.extend_from_slice(&chunk[..cap - body.len()]);
            return Ok((body, true));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((body, false))
}

async fn check_http(
    sent: reqwest::Result<reqwest::Response>,
) -> Result<reqwest::Response, McpError> {
    let resp = sent.map_err(http_io)?;
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let (body, cut) = read_capped(resp, MAX_ERROR_BODY_BYTES)
        .await
        .unwrap_or_default();
    let mut detail = String::from_utf8_lossy(&body).into_owned();
    if cut {
        detail.push('…');
    }
    Err(McpError::Http {
        status: status.as_u16(),
        detail: detail.trim().into(),
    })
}

fn http_client(
    base: &reqwest::Url,
    headers: &[(String, String)],
) -> Result<reqwest::Client, McpError> {
    let mut map = reqwest::header::HeaderMap::new();
    for (k, v) in headers {
        let name = reqwest::header::HeaderName::try_from(k.as_str())
            .map_err(|e| McpError::Io(format!("invalid header name `{k}`: {e}")))?;
        let val = reqwest::header::HeaderValue::try_from(v.as_str())
            .map_err(|e| McpError::Io(format!("invalid value for header `{k}`: {e}")))?;
        map.append(name, val);
    }
    let base = base.clone();
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::custom(move |a| {
            if !same_origin(&base, a.url()) {
                a.error("cross-origin redirect refused for MCP HTTP transport")
            } else if a.previous().len() > 10 {
                a.error("too many redirects for MCP HTTP transport")
            } else {
                a.follow()
            }
        }))
        .connect_timeout(Duration::from_secs(10))
        .default_headers(map)
        .build()
        .map_err(|e| McpError::Io(e.to_string()))
}

enum HttpMode {
    Streamable(StdMutex<(Option<String>, Option<String>)>),
    ClassicSse {
        pending: Arc<PendingReplies<Result<Value, McpError>>>,
        reader_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    },
}

struct HttpTransport {
    http: reqwest::Client,
    url: String,
    next_id: AtomicU64,
    mode: HttpMode,
}

impl Drop for HttpTransport {
    fn drop(&mut self) {
        if let HttpMode::ClassicSse { reader_task, .. } = &mut self.mode
            && let Some(t) = reader_task.get_mut()
        {
            t.abort();
        }
    }
}

/// The frame as a response to one of our calls: no `method`, a numeric id, and
/// a `result` or `error`. Server requests and notifications give `None`.
fn response_frame(v: Value) -> Option<JsonRpcResponse> {
    if v.get("method").is_some() || (v.get("result").is_none() && v.get("error").is_none()) {
        return None;
    }
    serde_json::from_value(v).ok()
}

fn sse_response(ev: &eventsource_stream::Event) -> Option<JsonRpcResponse> {
    let data = ev.data.trim();
    if data.is_empty() || !(ev.event.is_empty() || ev.event == "message") {
        return None;
    }
    response_frame(serde_json::from_str(data).ok()?)
}

impl HttpTransport {
    fn streamable(url: String, headers: &[(String, String)]) -> Result<Self, McpError> {
        let base = reqwest::Url::parse(&url)
            .map_err(|e| McpError::Io(format!("invalid MCP HTTP url: {e}")))?;
        Ok(Self {
            http: http_client(&base, headers)?,
            url: base.into(),
            next_id: AtomicU64::new(1),
            mode: HttpMode::Streamable(StdMutex::new((None, None))),
        })
    }

    async fn classic_sse(url: &str, headers: &[(String, String)]) -> Result<Self, McpError> {
        let base =
            reqwest::Url::parse(url).map_err(|e| McpError::Io(format!("invalid SSE url: {e}")))?;
        let http = http_client(&base, headers)?;
        // One deadline covers the GET's response headers and the endpoint event.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let timed_out = |_| McpError::Timeout {
            method: "sse endpoint".into(),
        };
        let get = http
            .get(base.clone())
            .header("Accept", "text/event-stream")
            .send();
        let resp = tokio::time::timeout_at(deadline, async { check_http(get.await).await })
            .await
            .map_err(timed_out)??;
        let (pending, (ep_tx, ep_rx)) = (Arc::new(PendingReplies::default()), oneshot::channel());
        let (resp_url, stream_pending) = (resp.url().clone(), pending.clone());
        let reader_task = io_tasks::spawn(async move {
            let (mut ep_tx, mut events) = (Some(ep_tx), resp.bytes_stream().eventsource());
            while let Some(Ok(ev)) = events.next().await {
                if ev.event == "endpoint" {
                    let data = ev.data.trim();
                    if !data.is_empty()
                        && let Some(tx) = ep_tx.take()
                    {
                        let ep = resp_url
                            .join(data)
                            .map_err(|e| McpError::Io(format!("invalid SSE endpoint: {e}")))
                            .and_then(|u| {
                                same_origin(&base, &u)
                                    .then(|| u.to_string())
                                    .ok_or_else(|| {
                                        McpError::Io("cross-origin SSE endpoint rejected".into())
                                    })
                            });
                        let err = ep.is_err();
                        let _ = tx.send(ep);
                        if err {
                            break;
                        }
                    }
                } else if let Some(parsed) = sse_response(&ev)
                    && let Some(tx) = stream_pending.take(parsed.id)
                {
                    let _ = tx.send(response_result(parsed, false));
                }
            }
            stream_pending.close(Err(McpError::Closed));
        });
        let mut t = Self {
            http,
            url: String::new(),
            next_id: AtomicU64::new(1),
            mode: HttpMode::ClassicSse {
                pending,
                reader_task: Mutex::new(Some(reader_task)),
            },
        };
        t.url = tokio::time::timeout_at(deadline, ep_rx)
            .await
            .map_err(timed_out)?
            .map_err(|_| McpError::Closed)??;
        Ok(t)
    }

    fn stop_now(&self) {
        if let HttpMode::ClassicSse { reader_task, .. } = &self.mode
            && let Ok(t) = reader_task.try_lock()
            && let Some(t) = t.as_ref()
        {
            t.abort();
        }
    }

    async fn shutdown(&self) {
        if let HttpMode::ClassicSse {
            pending,
            reader_task,
        } = &self.mode
        {
            let mut task = reader_task.lock().await;
            if let Some(t) = task.as_mut() {
                t.abort();
                let _ = t.await;
            }
            task.take();
            pending.close(Err(McpError::Closed));
        }
    }

    async fn post(&self, body: &impl serde::Serialize) -> Result<reqwest::Response, McpError> {
        let mut req = self.http.post(&self.url).json(body);
        if let HttpMode::Streamable(state) = &self.mode {
            req = req.header("Accept", "application/json, text/event-stream");
            let (session, version) = lock(state).clone();
            if let Some(s) = session {
                req = req.header("Mcp-Session-Id", s);
            }
            if let Some(v) = version {
                req = req.header("MCP-Protocol-Version", v);
            }
        }
        check_http(req.send().await).await
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let body = JsonRpcRequest::new(id, method, params);
        match &self.mode {
            HttpMode::ClassicSse { pending, .. } => {
                let (tx, rx) = oneshot::channel();
                let _p = pending.register(id, tx).ok_or(McpError::Closed)?;
                self.post(&body).await?;
                rx.await.map_err(|_| McpError::Closed)?
            }
            HttpMode::Streamable(state) => {
                let resp = self.post(&body).await?;
                let init = (method == METHOD_INITIALIZE).then(|| {
                    let header = |n| Some(resp.headers().get(n)?.to_str().ok()?.to_owned());
                    (header("mcp-session-id"), header("mcp-protocol-version"))
                });
                let result = Self::streamable_result(resp, id).await?;
                if let Some((session, legacy_version)) = init {
                    // Commit the negotiated pair together, only after a successful
                    // initialize response (JSON or SSE). Older peers use a header.
                    let version = result
                        .get("protocolVersion")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .or(legacy_version);
                    *lock(state) = (session, version);
                }
                Ok(result)
            }
        }
    }

    async fn streamable_result(resp: reqwest::Response, id: u64) -> Result<Value, McpError> {
        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if ct.contains("text/event-stream") {
            let mut seen = 0;
            let mut events = resp
                .bytes_stream()
                .map(move |chunk| {
                    let chunk = chunk.map_err(http_io)?;
                    seen += chunk.len();
                    if seen > MAX_REPLY_BYTES {
                        return Err(McpError::OversizedLine);
                    }
                    Ok(chunk)
                })
                .eventsource();
            while let Some(ev) = events.next().await {
                let ev = ev.map_err(|e| match e {
                    eventsource_stream::EventStreamError::Transport(e) => e,
                    other => McpError::Io(other.to_string()),
                })?;
                if let Some(parsed) = sse_response(&ev)
                    && parsed.id == id
                {
                    return response_result(parsed, false);
                }
            }
            Err(McpError::Closed)
        } else {
            let (bytes, cut) = read_capped(resp, MAX_REPLY_BYTES).await?;
            if cut {
                return Err(McpError::OversizedLine);
            }
            response_result(
                serde_json::from_slice(&bytes).map_err(|e| McpError::Json(e.to_string()))?,
                false,
            )
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        self.post(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
            .await
            .map(drop)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::plugin::child_io::codec;
    use crate::plugin::protocol::JsonRpcRequest;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex};

    #[cfg(unix)]
    struct PendingReader(Option<tokio::sync::oneshot::Sender<()>>);

    impl tokio::io::AsyncRead for PendingReader {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
    }

    impl Drop for PendingReader {
        fn drop(&mut self) {
            if let Some(sender) = self.0.take() {
                let _ = sender.send(());
            }
        }
    }

    async fn shutdown_joins_idle_reader_while_client_clones_survive() {
        let (dropped, mut observed) = tokio::sync::oneshot::channel();
        let client = McpClient::new(PendingReader(Some(dropped)), tokio::io::sink());
        let retained = client.clone();
        tokio::time::timeout(std::time::Duration::from_secs(2), client.shutdown())
            .await
            .unwrap();
        assert!(
            observed.try_recv().is_ok(),
            "reader must be destroyed before shutdown returns"
        );
        assert!(matches!(
            retained
                .call("after-stop", json!({}), std::time::Duration::from_secs(1))
                .await,
            Err(McpError::Closed)
        ));
        tokio::time::timeout(std::time::Duration::from_secs(2), client.shutdown())
            .await
            .unwrap();
    }

    async fn stopping_guard_kills_wrapper_descendants() {
        use tokio::io::AsyncReadExt;
        for shutdown in [true, false] {
            // The background `sleep` shares the wrapper's stdout: EOF means it died too.
            let cmd = ["sh", "-c", "sleep 60 & echo up; wait"].map(String::from);
            let (reaper, stdout, _stdin) =
                spawn_child::<McpError>(&cmd, None, None, false, false).unwrap();
            let mut stdout = BufReader::new(stdout);
            let mut line = String::new();
            stdout.read_line(&mut line).await.unwrap();
            let guard = ChildGuard {
                reaper,
                client: McpClient::new(tokio::io::empty(), tokio::io::sink()),
            };
            if shutdown {
                guard.shutdown().await;
            } else {
                drop(guard);
            }
            tokio::time::timeout(Duration::from_secs(3), stdout.read_to_end(&mut Vec::new()))
                .await
                .unwrap()
                .unwrap();
        }
    }

    async fn notifications_do_not_disconnect() {
        let (client_io, server_io) = duplex(4096);
        let (r, w) = tokio::io::split(client_io);
        let (sr, mut sw) = tokio::io::split(server_io);
        let client = McpClient::new(r, w);
        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(sr).lines();
            for _ in 0..2 {
                let request: JsonRpcRequest =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                sw.write_all(
                    format!(
                        "{}\n{}\n",
                        json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}),
                        json!({"jsonrpc":"2.0","id":request.id,"result":true})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            }
        });
        for _ in 0..2 {
            assert_eq!(
                client
                    .call("test", json!({}), Duration::from_secs(1))
                    .await
                    .unwrap(),
                json!(true)
            );
        }
        server.await.unwrap();
    }

    async fn stray_lines_do_not_disconnect() {
        let (client_io, server_io) = duplex(4096);
        let (r, w) = tokio::io::split(client_io);
        let (sr, mut sw) = tokio::io::split(server_io);
        let client = McpClient::new(r, w);
        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(sr).lines();
            for _ in 0..2 {
                let request: JsonRpcRequest =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                sw.write_all(
                    format!(
                        "\nINFO: server listening on stdio\n{}\n{}\n{}\n",
                        json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}),
                        json!({"jsonrpc":"2.0","id":"abc","result":{}}),
                        json!({"jsonrpc":"2.0","id":request.id,"result":true})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            }
        });
        for _ in 0..2 {
            assert_eq!(
                client
                    .call("test", json!({}), Duration::from_secs(1))
                    .await
                    .unwrap(),
                json!(true)
            );
        }
        server.await.unwrap();
    }

    async fn image_reply_over_one_mib_arrives() {
        let (client_io, server_io) = duplex(1 << 16);
        let (r, w) = tokio::io::split(client_io);
        let (sr, mut sw) = tokio::io::split(server_io);
        let client = McpClient::new(r, w);
        let image =
            json!({"content":[{"type":"image","mimeType":"image/png","data":"A".repeat(2 << 20)}]});
        let server = tokio::spawn({
            let image = image.clone();
            async move {
                let mut lines = BufReader::new(sr).lines();
                let request: JsonRpcRequest =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let reply = json!({"jsonrpc":"2.0","id":request.id,"result":image});
                codec::write_frame(&mut sw, &reply).await.unwrap();
            }
        });
        assert_eq!(
            client
                .call("tools/call", json!({}), Duration::from_secs(5))
                .await
                .unwrap(),
            image
        );
        server.await.unwrap();
    }

    async fn oversized_tail_id_fails_only_its_pipelined_mcp_call() {
        let (client_io, server_io) = duplex(8192);
        let (r, w) = tokio::io::split(client_io);
        let (sr, mut sw) = tokio::io::split(server_io);
        let client = McpClient::new(r, w);
        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(sr).lines();
            let first: crate::plugin::protocol::JsonRpcRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let second: crate::plugin::protocol::JsonRpcRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let (big, peer) = if first.method == "big" {
                (first, second)
            } else {
                (second, first)
            };

            sw.write_all(br#"{"jsonrpc":"2.0","result":{"id":9999,"text":""#)
                .await
                .unwrap();
            sw.write_all(&vec![b'x'; MAX_REPLY_BYTES + 100_000])
                .await
                .unwrap();
            let (lb, rb) = ('{', '}');
            let _ = lb;
            let tail_bytes = format!(r#"\"id\":99"{rb},"\u0069d":{}{rb}"#, big.id);
            sw.write_all(tail_bytes.as_bytes()).await.unwrap();
            sw.write_all(b"\n").await.unwrap();
            codec::write_frame(
                &mut sw,
                &json!({"jsonrpc":"2.0","id":peer.id,"result":true}),
            )
            .await
            .unwrap();

            let next: crate::plugin::protocol::JsonRpcRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            codec::write_frame(
                &mut sw,
                &json!({"jsonrpc":"2.0","id":next.id,"result":true}),
            )
            .await
            .unwrap();
        });
        let deadline = Duration::from_secs(30);
        let start = std::time::Instant::now();
        let big = async {
            let result = client.call("big", json!({}), deadline).await;
            println!("MCP oversized tail-ID recovery: {:.2?}", start.elapsed());
            result
        };
        let (big, peer) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(big, client.call("peer", json!({}), deadline))
        })
        .await
        .unwrap();
        assert!(matches!(big, Err(McpError::OversizedLine)), "{big:?}");
        assert_eq!(peer.unwrap(), json!(true));
        assert_eq!(
            client
                .call("next", json!({}), Duration::from_secs(3))
                .await
                .unwrap(),
            json!(true)
        );
        server.await.unwrap();
        client.shutdown().await;
    }

    async fn demuxes_responses_by_id_during_server_requests() {
        let (client_io, server_io) = duplex(4096);
        let (client_read, client_write) = tokio::io::split(client_io);
        let (server_read, mut server_write) = tokio::io::split(server_io);
        let client = McpClient::new(client_read, client_write);
        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();
            let first = lines.next_line().await.unwrap().unwrap();
            let second = lines.next_line().await.unwrap().unwrap();
            let first_req: JsonRpcRequest = serde_json::from_str(&first).unwrap();
            let second_req: JsonRpcRequest = serde_json::from_str(&second).unwrap();
            // A server request may reuse a numeric ID of an in-flight client call.
            let requests = [
                ("ping", json!(first_req.id), json!({"result": {}})),
                ("ping", json!("ping-id"), json!({"result": {}})),
                (
                    "roots/list",
                    json!(second_req.id),
                    json!({
                        "error": {"code": -32601, "message": "Method not found"}
                    }),
                ),
                (
                    "roots/list",
                    json!("roots-id"),
                    json!({
                        "error": {"code": -32601, "message": "Method not found"}
                    }),
                ),
            ];
            for (method, id, _) in &requests {
                let request = json!({"jsonrpc":"2.0", "method":method, "id":id});
                server_write
                    .write_all(format!("{request}\n").as_bytes())
                    .await
                    .unwrap();
            }
            for (_, id, fields) in requests {
                let response: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let mut expected = json!({"jsonrpc":"2.0", "id":id});
                expected
                    .as_object_mut()
                    .unwrap()
                    .extend(fields.as_object().unwrap().clone());
                assert_eq!(response, expected);
            }
            let second_response =
                json!({"jsonrpc":"2.0","id":second_req.id,"result":{"second":true}});
            let first_response = json!({"jsonrpc":"2.0","id":first_req.id,"result":{"first":true}});
            server_write
                .write_all(format!("{second_response}\n{first_response}\n").as_bytes())
                .await
                .unwrap();
        });

        let first = client.call("first", json!({}), DEFAULT_CALL_TIMEOUT);
        let second = client.call("second", json!({}), DEFAULT_CALL_TIMEOUT);
        let (first, second) = tokio::join!(first, second);
        assert_eq!(first.unwrap(), json!({"first": true}));
        assert_eq!(second.unwrap(), json!({"second": true}));
        server.await.unwrap();
    }

    async fn response_wins_over_a_stalled_batch_flush() {
        use std::time::Duration;

        let (writer, peer_read) = duplex(256);
        let (mut peer_write, reader) = duplex(256);
        let client = McpClient::new(reader, writer);
        let call = client.call("first", json!({}), Duration::from_secs(1));
        let later = client.notify("later", json!("x".repeat(4096)));
        let mut later = std::pin::pin!(later);
        let mut call = std::pin::pin!(call);

        // Poll both producers before the writer can form its batch.
        tokio::select! {
            biased;
            result = &mut call => panic!("request completed early: {result:?}"),
            () = std::future::ready(()) => {}
        }
        tokio::select! {
            biased;
            result = &mut later => panic!("notification completed early: {result:?}"),
            () = std::future::ready(()) => {}
        }

        let peer = async {
            let mut lines = BufReader::new(peer_read).lines();
            let request: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(request["method"], "first");
            let reply = json!({"jsonrpc":"2.0", "id":request["id"], "result":true});
            peer_write
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
            // Keep the peer alive without reading the rest of the larger frame.
            lines
        };
        let (result, _unread) = tokio::join!(call, peer);
        assert_eq!(result.unwrap(), json!(true));
        tokio::select! {
            biased;
            result = &mut later => panic!("later frame should still be blocked: {result:?}"),
            () = std::future::ready(()) => {}
        }
    }

    async fn notifications_preserve_broken_pipe_errors() {
        let (writer, peer_read) = duplex(256);
        let (_peer_write, reader) = duplex(256);
        drop(peer_read);
        let client = McpClient::new(reader, writer);
        let (first, second) = tokio::join!(
            client.notify("first", json!({})),
            client.notify("second", json!("x".repeat(8192))),
        );
        for result in [first, second] {
            assert!(
                matches!(result, Err(McpError::Io(message)) if message.contains("broken pipe"))
            );
        }
    }

    async fn full_reply_queue_fails_pending_calls_without_waiting_for_stdin() {
        use crate::plugin::child_io::rpc::REQUEST_CAPACITY;
        use tokio::io::AsyncReadExt;

        let (writer, peer_read) = duplex(256);
        let (mut peer_write, reader) = duplex(8192);
        let client = McpClient::new(reader, writer);
        let call = client.call("in-flight", json!({}), Duration::from_secs(1));
        let mut peer_read = BufReader::new(peer_read);
        let peer = async {
            let mut line = String::new();
            peer_read.read_line(&mut line).await.unwrap();
            let request: JsonRpcRequest = serde_json::from_str(&line).unwrap();
            let blocking = client.notify("block", json!("x".repeat(16_384)));
            let mut blocking = std::pin::pin!(blocking);
            tokio::select! {
                biased;
                result = &mut blocking => panic!("notification completed early: {result:?}"),
                byte = peer_read.read_u8() => assert_eq!(byte.unwrap(), b'{'),
            }

            let mut burst = String::new();
            for id in 0..=REQUEST_CAPACITY {
                let ping = json!({"jsonrpc":"2.0", "method":"ping", "id":id});
                burst.push_str(&format!("{ping}\n"));
            }
            let reply = json!({"jsonrpc":"2.0", "id":request.id, "result":true});
            burst.push_str(&format!("{reply}\n"));
            peer_write.write_all(burst.as_bytes()).await.unwrap();
        };
        let (result, ()) = tokio::join!(call, peer);
        assert!(
            matches!(result, Err(McpError::Io(message)) if message == "stdio reply queue full")
        );
        let Transport::Stdio(inner) = &client.transport else {
            unreachable!()
        };
        assert_eq!(inner.closer.pending.pending_count(), 0);
    }

    async fn notify_sends_notification_without_id() {
        let (client_io, server_io) = duplex(4096);
        let (client_read, client_write) = tokio::io::split(client_io);
        let (server_read, _server_write) = tokio::io::split(server_io);
        let client = McpClient::new(client_read, client_write);
        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();
            lines.next_line().await.unwrap().unwrap()
        });
        client
            .notify("notifications/initialized", json!({}))
            .await
            .unwrap();
        let line = server.await.unwrap();
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["method"], "notifications/initialized");
        assert_eq!(value["jsonrpc"], "2.0");
        assert!(value.get("id").is_none(), "notifications carry no id");
    }

    async fn saturated_client_admits_controls_and_reclaims_cancelled_requests() {
        use crate::plugin::child_io::rpc::{METHOD_SHUTDOWN, REQUEST_CAPACITY, scope_reverse_rpc};

        tokio::time::timeout(Duration::from_secs(5), async {
            let (client_io, server_io) = duplex(4096);
            let (r, w) = tokio::io::split(client_io);
            let (sr, mut sw) = tokio::io::split(server_io);
            let mut lines = BufReader::new(sr).lines();
            let client = McpClient::new(r, w);
            let Transport::Stdio(inner) = &client.transport else {
                unreachable!()
            };
            let mut ordinary = Vec::new();
            for _ in 0..REQUEST_CAPACITY {
                let task = tokio::spawn({
                    let client = client.clone();
                    async move {
                        client
                            .call("regular", json!({}), Duration::from_secs(60))
                            .await
                    }
                });
                let request: JsonRpcRequest =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(request.method, "regular");
                ordinary.push(task);
            }
            assert_eq!(inner.closer.pending.pending_count(), REQUEST_CAPACITY);
            assert!(matches!(
                client
                    .call("excess", json!({}), Duration::from_secs(60))
                    .await,
                Err(McpError::Overloaded)
            ));

            for method in [METHOD_INITIALIZE, METHOD_SHUTDOWN, "nested"] {
                let call = async {
                    let request = client.call(method, json!({}), Duration::from_secs(2));
                    if method == "nested" {
                        scope_reverse_rpc(request).await
                    } else {
                        request.await
                    }
                };
                let peer = async {
                    let request: JsonRpcRequest =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    assert_eq!(request.method, method);
                    let reply = json!({"jsonrpc":"2.0","id":request.id,"result":true});
                    sw.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                };
                assert_eq!(tokio::join!(call, peer).0.unwrap(), json!(true));
            }

            // Join the cancelled future before reusing its request slot.
            for task in ordinary {
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
            }
            assert_eq!(inner.closer.pending.pending_count(), 0);
            assert!(matches!(
                client
                    .call("replacement", json!({}), Duration::from_millis(1))
                    .await,
                Err(McpError::Timeout { .. })
            ));
            assert_eq!(inner.closer.pending.pending_count(), 0);
        })
        .await
        .unwrap();
    }

    async fn slower_child_has_bounded_backpressure_and_cancellation_reclaims_pending() {
        use crate::plugin::child_io::rpc::REQUEST_CAPACITY;

        tokio::time::pause();
        let (client_io, peer_io) = duplex(1024);
        let (reader, writer) = tokio::io::split(client_io);
        let (peer_read, mut peer_write) = tokio::io::split(peer_io);
        let client = McpClient::new(reader, writer);
        let Transport::Stdio(inner) = &client.transport else {
            unreachable!()
        };
        let child = tokio::spawn(async move {
            let mut lines = BufReader::new(peer_read).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                let request: JsonRpcRequest = serde_json::from_str(&line).unwrap();
                tokio::time::sleep(Duration::from_millis(3)).await;
                let response = json!({"jsonrpc":"2.0", "id":request.id, "result":true});
                if peer_write
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });

        let mut calls = tokio::task::JoinSet::new();
        let mut overloaded = 0;
        let mut peak = 0;
        let mut arrivals = tokio::time::interval(Duration::from_millis(1));
        for _ in 0..(REQUEST_CAPACITY * 12) {
            arrivals.tick().await;
            let client = client.clone();
            calls.spawn(async move {
                client
                    .call(
                        "work",
                        json!({"input":"x".repeat(512)}),
                        DEFAULT_CALL_TIMEOUT,
                    )
                    .await
            });
            tokio::task::yield_now().await;
            let pending = inner.closer.pending.pending_count();
            assert!(pending <= REQUEST_CAPACITY);
            peak = peak.max(pending);
            while let Some(result) = calls.try_join_next() {
                match result.unwrap() {
                    Ok(value) => assert_eq!(value, json!(true)),
                    Err(McpError::Overloaded) => overloaded += 1,
                    Err(other) => panic!("unexpected error: {other}"),
                }
            }
            assert!(calls.len() <= REQUEST_CAPACITY);
        }
        assert!(overloaded > REQUEST_CAPACITY);
        calls.shutdown().await;
        let remaining = inner.closer.pending.pending_count();
        assert_eq!(remaining, 0);
        println!(
            "3x slowdown: offered={}, overloaded={overloaded}, peak_pending={peak}, pending_after_cancel={remaining}",
            REQUEST_CAPACITY * 12
        );
        assert_eq!(
            client
                .call("reclaimed", json!({}), DEFAULT_CALL_TIMEOUT)
                .await
                .unwrap(),
            json!(true)
        );
        client.shutdown().await;
        child.await.unwrap();
        tokio::time::resume();
    }

    #[tokio::test(start_paused = true)]
    async fn request_timeout_covers_a_partial_stdio_write() {
        let (peer, io) = duplex(1);
        let (peer_read, mut peer_write) = tokio::io::split(peer);
        let (reader, writer) = tokio::io::split(io);
        let client = McpClient::new(reader, writer);
        let Transport::Stdio(inner) = &client.transport else {
            unreachable!()
        };
        let timeout = Duration::from_secs(1);
        let started = tokio::time::Instant::now();
        assert!(matches!(
            tokio::time::timeout(timeout * 2, client.call("blocked", json!({}), timeout))
                .await
                .unwrap(),
            Err(McpError::Timeout { .. })
        ));
        assert_eq!(started.elapsed(), timeout);
        assert_eq!(inner.closer.pending.pending_count(), 0);
        assert!(client.admission.try_acquire("next").is_ok());
        let peer = async {
            let mut lines = BufReader::new(peer_read).lines();
            for method in ["blocked", "next"] {
                let request: JsonRpcRequest =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(request.method, method);
                let reply = json!({"jsonrpc":"2.0", "id":request.id, "result":true});
                peer_write
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
        };
        let (next, ()) = tokio::join!(client.call("next", json!({}), timeout), peer);
        assert_eq!(next.unwrap(), json!(true));
        assert_eq!(inner.closer.pending.pending_count(), 0);
    }

    async fn returns_timeout_errors() {
        let (client_io, _server_io) = duplex(4096);
        let (client_read, client_write) = tokio::io::split(client_io);
        let client = McpClient::new(client_read, client_write);
        let result = client
            .call("slow", json!({}), Duration::from_millis(10))
            .await;
        assert!(matches!(result, Err(McpError::Timeout { method }) if method == "slow"));
    }

    #[tokio::test]
    async fn mcp_stdio_demux_notify_timeout_and_guard_drop() {
        demuxes_responses_by_id_during_server_requests().await;
        notify_sends_notification_without_id().await;
        notifications_do_not_disconnect().await;
        stray_lines_do_not_disconnect().await;
        notifications_preserve_broken_pipe_errors().await;
        returns_timeout_errors().await;
        stopping_guard_kills_wrapper_descendants().await;
    }

    #[tokio::test]
    async fn mcp_stdio_oversized_stalled_partial_and_reply_queue() {
        image_reply_over_one_mib_arrives().await;
        oversized_tail_id_fails_only_its_pipelined_mcp_call().await;
        response_wins_over_a_stalled_batch_flush().await;
        full_reply_queue_fails_pending_calls_without_waiting_for_stdin().await;
    }

    #[tokio::test]
    async fn mcp_stdio_admission_backpressure_and_shutdown() {
        saturated_client_admits_controls_and_reclaims_cancelled_requests().await;
        slower_child_has_bounded_backpressure_and_cancellation_reclaims_pending().await;
        shutdown_joins_idle_reader_while_client_clones_survive().await;
    }

    #[tokio::test]
    async fn mcp_classic_sse_ownership_cancellation_and_shutdown() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        tokio::time::timeout(Duration::from_secs(5), async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let pending: Arc<PendingReplies<Result<Value, McpError>>> = Arc::default();
            let transport = Arc::new(HttpTransport {
                http: reqwest::Client::builder().no_proxy().build().unwrap(),
                url: format!("http://{}/messages", listener.local_addr().unwrap()),
                next_id: AtomicU64::new(1),
                mode: HttpMode::ClassicSse {
                    pending: pending.clone(),
                    reader_task: Mutex::new(None),
                },
            });
            for cancel in [true, false] {
                let post = tokio::spawn({
                    let transport = transport.clone();
                    async move {
                        tokio::time::timeout(
                            Duration::from_secs(2),
                            transport.call("tools/list", json!({})),
                        )
                        .await
                    }
                });
                let (_socket, _) = listener.accept().await.unwrap();
                assert_eq!(pending.pending_count(), 1);
                if cancel {
                    post.abort();
                    assert!(post.await.unwrap_err().is_cancelled());
                } else {
                    tokio::time::pause();
                    tokio::time::advance(Duration::from_secs(2)).await;
                    assert!(post.await.unwrap().is_err());
                    tokio::time::resume();
                }
                assert_eq!(pending.pending_count(), 0);
            }
        })
        .await
        .unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut req = Vec::new();
            while !req.ends_with(b"\r\n\r\n") {
                let mut b = [0];
                assert_eq!(s.read(&mut b).await.unwrap(), 1);
                req.push(b[0]);
            }
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\nevent: endpoint\ndata: /messages\n\n").await.unwrap();
            let mut buf = [0; 64];
            assert_eq!(s.read(&mut buf).await.unwrap(), 0);
        });
        let transport = HttpTransport::classic_sse(&format!("http://{addr}/sse"), &[])
            .await
            .unwrap();
        let HttpMode::ClassicSse { reader_task, .. } = &transport.mode else {
            unreachable!()
        };
        let reader = reader_task.lock().await.as_ref().unwrap().abort_handle();
        assert!(!reader.is_finished());
        tokio::time::timeout(Duration::from_secs(2), transport.shutdown())
            .await
            .unwrap();
        assert!(reader.is_finished());
        tokio::time::timeout(Duration::from_secs(2), transport.shutdown())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }
}
