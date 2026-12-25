use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::ExitStatus;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use hya_domain::domain::{Event, MessageId, Role, SessionId, ToolCallId};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

use crate::plugin::bus_stream::{
    BUS_STREAM_RECORD_BYTES, BusCallScope, BusScopeLease, BusScopes, BusStreamHandle, BusStreams,
    METHOD_BUS_DISCOVER, METHOD_BUS_INVOKE, METHOD_BUS_INVOKE_NEXT, METHOD_BUS_STREAM_CLOSE,
    METHOD_BUS_STREAM_CREDIT, METHOD_BUS_STREAM_FRAME, METHOD_BUS_STREAM_OPEN, OVERSIZED_RECORD,
    decode_frame, fail_stream, frame_line_bytes, register_stream,
};
use crate::plugin::child_io::codec::{FrameError, MAX_LINE_BYTES};
use crate::plugin::child_io::rpc::scope_reverse_rpc;
use crate::plugin::child_io::writer::WriterLane;
use crate::plugin::child_io::{ChildReaper, SpawnedHandler, StdioTransport, lock, spawn_child};
use crate::plugin::messages::{
    ActivationMetadata, ApiRequestParams, ApiRequestResult, BusInvokeParams, BusStreamOpenParams,
    BusStreamOpenResult, FULL_HISTORY_FRAME_BYTES, HostCapabilityParams, HostInfo,
    InitializeParams, InitializeResult, METHOD_API_REQUEST, METHOD_HOST_CAPABILITY,
    METHOD_INITIALIZE, METHOD_PROVIDER_MODELS, METHOD_PROVIDER_OAUTH_EXCHANGE,
    METHOD_PROVIDER_OAUTH_REFRESH, METHOD_PROVIDER_OAUTH_REVOKE, METHOD_PROVIDER_OAUTH_START,
    METHOD_PROVIDER_STREAM_CANCEL, METHOD_PROVIDER_STREAM_END, METHOD_PROVIDER_STREAM_EVENT,
    METHOD_PROVIDER_STREAM_START, METHOD_SHUTDOWN, METHOD_TOOL_CALL, PROTOCOL_VERSION,
    PROVIDER_NOTIFICATION_FRAME_BYTES, PROVIDER_REQUEST_FRAME_BYTES, ProviderModelsParams,
    ProviderModelsResult, ProviderOAuthExchangeParams, ProviderOAuthRefreshParams,
    ProviderOAuthResult, ProviderOAuthRevokeParams, ProviderOAuthRevokeResult,
    ProviderOAuthStartParams, ProviderOAuthStartResult, ProviderStreamCancelParams,
    ProviderStreamEndParams, ProviderStreamEventParams, ProviderStreamStartParams,
    ProviderStreamStartResult, ProviderWireError, ToolCallParams, ToolCallReply,
};
use crate::plugin::protocol::{
    Frame, JsonRpcError, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, codes,
};
use hya_plugin_wire::PluginError;

pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);
pub const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(5);
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

/// Reverse handler attached to a [`PluginClient`] for JS -> host `bus/*` requests.
#[async_trait]
pub trait BusReverseHandler: Send + Sync {
    async fn handle_bus(
        &self,
        method: &str,
        params: Value,
        scope: Option<BusCallScope>,
        client: &PluginClient,
    ) -> Result<Value, JsonRpcError>;
}

/// The child's reader must not wait for the child's input pipe.
fn notify_later(writer: &WriterLane, notice: JsonRpcNotification) -> Option<SpawnedHandler> {
    let writer = writer.clone();
    Some(Box::pin(async move {
        let _ = writer.reply(&notice).await;
    }))
}

type Capabilities = Arc<StdMutex<HashMap<String, RegisteredCapability>>>;
// Bound both bursts of small deltas and queued wire bytes. One extra channel
// slot is reserved for termination so the transport reader never waits on a stream.
const STREAM_BATCH_LIMIT: usize = 256;
const STREAM_BYTE_LIMIT: usize = 32 * 1024 * 1024;
type QueuedFrame = (ProviderStreamFrame, Option<OwnedSemaphorePermit>);
struct ActiveStream {
    session: SessionId,
    message: MessageId,
    tx: mpsc::Sender<QueuedFrame>,
    bytes: Arc<Semaphore>,
}

impl ActiveStream {
    fn enqueue(&self, events: Vec<Event>, size: u32) -> Result<(), &'static str> {
        for event in &events {
            let (session, message) = match event {
                Event::TextStart {
                    session, message, ..
                }
                | Event::TextDelta {
                    session, message, ..
                }
                | Event::TextEnd {
                    session, message, ..
                }
                | Event::ReasoningStart {
                    session, message, ..
                }
                | Event::ReasoningDelta {
                    session, message, ..
                }
                | Event::ReasoningEnd {
                    session, message, ..
                }
                | Event::ToolInputStart {
                    session, message, ..
                }
                | Event::ToolInputDelta {
                    session, message, ..
                }
                | Event::ToolCallRequested {
                    session, message, ..
                }
                | Event::MessageFinished {
                    session,
                    message,
                    role: Role::Assistant,
                    ..
                } => (session, message),
                _ => return Err("invalid provider output event"),
            };
            if (*session, *message) != (self.session, self.message) {
                return Err("provider output session or message mismatch");
            }
        }
        let overflow = "provider stream buffer overflow";
        if self.tx.capacity() <= 1 {
            return Err(overflow);
        }
        let permit = self
            .bytes
            .clone()
            .try_acquire_many_owned(size)
            .map_err(|_| overflow)?;
        self.tx
            .try_send((ProviderStreamFrame::Events(events), Some(permit)))
            .map_err(|_| overflow)
    }

    fn finish(self, frame: ProviderStreamFrame) {
        let _ = self.tx.try_send((frame, None));
    }
}

type ProviderStreams = Arc<StdMutex<Option<HashMap<String, ActiveStream>>>>;

pub use hya_plugin_wire::ProviderStreamFrame;

pub struct ProviderStreamHandle {
    stream_id: String,
    client: PluginClient,
    rx: mpsc::Receiver<QueuedFrame>,
}

impl ProviderStreamHandle {
    #[must_use]
    pub fn stream_id(&self) -> &str {
        &self.stream_id
    }

    pub async fn recv(&mut self) -> Option<ProviderStreamFrame> {
        self.rx.recv().await.map(|(frame, _)| frame)
    }
}

impl futures::Stream for ProviderStreamHandle {
    type Item = ProviderStreamFrame;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.rx
            .poll_recv(cx)
            .map(|frame| frame.map(|(event, _permit)| event))
    }
}

impl Drop for ProviderStreamHandle {
    fn drop(&mut self) {
        let active = lock(&self.client.provider_streams)
            .as_mut()
            .and_then(|streams| {
                if self.rx.is_closed() {
                    None
                } else {
                    streams.remove(&self.stream_id)
                }
            });
        if active.is_some() && !self.client.is_closed() {
            let params = json!({ "stream_id": self.stream_id });
            match self
                .client
                .io
                .try_notify(METHOD_PROVIDER_STREAM_CANCEL, params.clone())
            {
                Ok(()) | Err(FrameError::Closed) => {}
                Err(FrameError::ReplyQueueFull) => {
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        let client = self.client.clone();
                        handle.spawn(async move {
                            let _ = client.notify(METHOD_PROVIDER_STREAM_CANCEL, params).await;
                        });
                    }
                }
                Err(_) => {}
            }
        }
    }
}

#[async_trait]
pub trait HostCapabilityHandler: Send + Sync {
    async fn handle(&self, method: &str, params: Value) -> Result<Value, JsonRpcError>;
}

#[derive(Clone)]
struct RegisteredCapability {
    session: Option<SessionId>,
    call: ToolCallId,
    handler: Arc<dyn HostCapabilityHandler>,
    cancelled: CancellationToken,
}

struct CapabilityLease(Capabilities, String);
impl Drop for CapabilityLease {
    fn drop(&mut self) {
        if let Some(e) = lock(&self.0).remove(&self.1) {
            e.cancelled.cancel();
        }
    }
}

#[derive(Clone)]
pub struct PluginClient {
    io: Arc<StdioTransport<PluginError>>,
    capabilities: Capabilities,
    bus_scopes: BusScopes,
    provider_streams: ProviderStreams,
    bus_streams: BusStreams,
    bus_handler: Arc<StdMutex<Option<Arc<dyn BusReverseHandler>>>>,
}

pub struct ChildGuard {
    reaper: ChildReaper,
    client: PluginClient,
}

impl ChildGuard {
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        self.reaper.pid()
    }
    pub async fn shutdown(&mut self) -> Result<ExitStatus, PluginError> {
        self.stop(0).await
    }
    pub async fn terminate(&mut self) -> Result<ExitStatus, PluginError> {
        self.stop(1).await
    }
    pub async fn wait_for_exit(&mut self) -> Result<ExitStatus, PluginError> {
        self.stop(2).await
    }

    async fn stop(&mut self, mode: u8) -> Result<ExitStatus, PluginError> {
        let Some(mut child) = self.reaper.take() else {
            self.client.shutdown().await;
            return Err(PluginError::Closed);
        };
        let io = |e: std::io::Error| PluginError::Io(e.to_string());
        let (status, rpc) = match mode {
            0 => {
                let rpc = self
                    .client
                    .call(METHOD_SHUTDOWN, json!({}), SHUTDOWN_TIMEOUT)
                    .await;
                let st = match tokio::time::timeout(SHUTDOWN_TIMEOUT, child.wait()).await {
                    Ok(Ok(s)) => Ok(s),
                    _ => {
                        let _ = child.kill_group();
                        child.wait().await.map_err(io)
                    }
                };
                (st, rpc.map(drop))
            }
            1 => {
                let kill = child.kill_group().map_err(io);
                (child.wait().await.map_err(io), kill)
            }
            _ => (child.wait().await.map_err(io), Ok(())),
        };
        self.client.shutdown().await;
        let status = status?;
        rpc?;
        Ok(status)
    }

    pub(crate) fn stop_now(&mut self) {
        self.client.io.closer.close(PluginError::Closed);
        self.reaper.kill_now();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.client.io.closer.close(PluginError::Closed);
        let client = self.client.clone();
        self.reaper.drop_reap(|mut c| async move {
            let _ = c.wait().await;
            client.shutdown().await;
        });
    }
}

// Unary provider RPCs share one signature on PluginClient and PluginConn.
// Model discovery accepts larger replies than the other methods.
macro_rules! provider_requests {
    ($emit:ident) => {
        $emit! {
            call_provider_models(ProviderModelsParams) -> ProviderModelsResult
                = METHOD_PROVIDER_MODELS, FULL_HISTORY_FRAME_BYTES;
            call_provider_oauth_start(ProviderOAuthStartParams) -> ProviderOAuthStartResult
                = METHOD_PROVIDER_OAUTH_START, MAX_LINE_BYTES;
            call_provider_oauth_exchange(ProviderOAuthExchangeParams) -> ProviderOAuthResult
                = METHOD_PROVIDER_OAUTH_EXCHANGE, MAX_LINE_BYTES;
            call_provider_oauth_refresh(ProviderOAuthRefreshParams) -> ProviderOAuthResult
                = METHOD_PROVIDER_OAUTH_REFRESH, MAX_LINE_BYTES;
            call_provider_oauth_revoke(ProviderOAuthRevokeParams) -> ProviderOAuthRevokeResult
                = METHOD_PROVIDER_OAUTH_REVOKE, MAX_LINE_BYTES;
        }
    };
}
pub(super) use provider_requests;

macro_rules! provider_request {
    ($($name:ident($params:ty) -> $reply:ty = $method:ident, $limit:ident;)*) => {$(
        pub async fn $name(
            &self,
            params: $params,
            timeout: Duration,
        ) -> Result<$reply, PluginError> {
            let val = self
                .io
                .call_with_limits(
                    $method,
                    to_json(params)?,
                    timeout,
                    MAX_LINE_BYTES,
                    $limit,
                    false,
                )
                .await?;
            from_json(val)
        }
    )*};
}

impl PluginClient {
    pub fn new<R: AsyncRead + Send + Unpin + 'static, W: AsyncWrite + Send + Unpin + 'static>(
        r: R,
        w: W,
    ) -> Self {
        Self::new_with_protocol(r, w, false)
    }

    fn new_with_protocol<
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    >(
        r: R,
        w: W,
        strict: bool,
    ) -> Self {
        let capabilities: Capabilities = Arc::default();
        let caps = capabilities.clone();
        let bus_scopes: BusScopes = Arc::default();
        let bscopes = bus_scopes.clone();
        let close_bscopes = bus_scopes.clone();
        let provider_streams: ProviderStreams = Arc::new(StdMutex::new(Some(HashMap::new())));
        let streams = provider_streams.clone();
        let close_streams = provider_streams.clone();
        let bus_streams: BusStreams = Arc::new(StdMutex::new(Some(HashMap::new())));
        let bstreams = bus_streams.clone();
        let close_bstreams = bus_streams.clone();
        let oversized_bstreams = bus_streams.clone();
        let bus_handler: Arc<StdMutex<Option<Arc<dyn BusReverseHandler>>>> = Arc::default();
        let bhandler = bus_handler.clone();
        let io = StdioTransport::new_with_hooks(
            r,
            w,
            move |bytes, pri, closer, weak_io| {
                let line =
                    std::str::from_utf8(bytes).map_err(|e| PluginError::Json(e.to_string()))?;
                if line.is_empty() {
                    return if strict {
                        Err(PluginError::Json("blank child stdout".into()))
                    } else {
                        Ok(None)
                    };
                }
                let req = match Frame::parse(line).map_err(PluginError::Json)? {
                    Frame::Response(r) => {
                        closer.complete(r, true);
                        return Ok(None);
                    }
                    Frame::Notification(n) if n.method == METHOD_PROVIDER_STREAM_EVENT => {
                        let stream_id = n.params["stream_id"]
                            .as_str()
                            .ok_or_else(|| PluginError::Json("missing provider stream_id".into()))?
                            .to_owned();
                        let params = serde_json::from_value::<ProviderStreamEventParams>(n.params);
                        let mut guard = lock(&streams);
                        if let Some(map) = guard.as_mut()
                            && let Some(stream) = map.get(&stream_id)
                            && let Err(reason) = params
                                .map_err(|_| "invalid provider output event batch")
                                .and_then(|p| stream.enqueue(p.events, bytes.len() as u32))
                            && let Some(stream) = map.remove(&stream_id)
                        {
                            stream.finish(ProviderStreamFrame::End(Some(ProviderWireError {
                                kind: crate::plugin::messages::ProviderWireErrorKind::Decode,
                                message: reason.into(),
                                status: None,
                                retry_after_ms: None,
                            })));
                            let cancel = JsonRpcNotification::new(
                                METHOD_PROVIDER_STREAM_CANCEL,
                                json!({"stream_id": stream_id}),
                            );
                            let writer = pri.clone();
                            return Ok(Some(Box::pin(async move {
                                let _ = writer.reply(&cancel).await;
                            })));
                        }
                        return Ok(None);
                    }
                    Frame::Notification(n) if n.method == METHOD_PROVIDER_STREAM_END => {
                        let params: ProviderStreamEndParams = serde_json::from_value(n.params)
                            .map_err(|e| PluginError::Json(e.to_string()))?;
                        let tx = lock(&streams)
                            .as_mut()
                            .and_then(|m| m.remove(&params.stream_id));
                        if let Some(tx) = tx {
                            tx.finish(ProviderStreamFrame::End(params.error));
                        }
                        return Ok(None);
                    }
                    Frame::Notification(n) if n.method == METHOD_BUS_STREAM_FRAME => {
                        let stream_id = n.params["stream_id"]
                            .as_str()
                            .ok_or_else(|| PluginError::Json("missing bus stream_id".into()))?
                            .to_owned();
                        let (frame, end) = decode_frame(&n.params).map_err(PluginError::Json)?;
                        let delivered = lock(&bstreams)
                            .as_mut()
                            .and_then(|map| map.get_mut(&stream_id))
                            .map_or(Ok(()), |stream| stream.deliver_frame(frame, end));
                        return Ok(delivered.err().and_then(|reason| {
                            notify_later(pri, fail_stream(&bstreams, &stream_id, reason)?)
                        }));
                    }
                    Frame::Notification(n) if n.method == METHOD_BUS_STREAM_CREDIT => {
                        let stream_id = n.params["stream_id"]
                            .as_str()
                            .ok_or_else(|| PluginError::Json("missing bus stream_id".into()))?;
                        let credit = n.params["credit"]
                            .as_u64()
                            .and_then(|v| u32::try_from(v).ok())
                            .ok_or_else(|| PluginError::Json("invalid bus stream credit".into()))?;
                        let byte_credit = match n.params.get("byte_credit") {
                            None | Some(Value::Null) => None,
                            Some(v) => Some(v.as_u64().ok_or_else(|| {
                                PluginError::Json("invalid bus stream byte_credit".into())
                            })?),
                        };
                        if (credit > 0 || byte_credit.is_some_and(|b| b > 0))
                            && let Some(map) = lock(&bstreams).as_mut()
                            && let Some(stream) = map.get(stream_id)
                        {
                            stream.grant_send_credits(credit, byte_credit);
                        }
                        return Ok(None);
                    }
                    Frame::Notification(n) if n.method == METHOD_BUS_STREAM_CLOSE => {
                        let stream_id = n.params["stream_id"]
                            .as_str()
                            .ok_or_else(|| PluginError::Json("missing bus stream_id".into()))?;
                        let code = n.params["code"].as_i64().unwrap_or(0);
                        let reason = n.params["reason"].as_str().map(str::to_owned);
                        if let Some(stream) =
                            lock(&bstreams).as_mut().and_then(|m| m.remove(stream_id))
                        {
                            stream.close(code, reason);
                        }
                        return Ok(None);
                    }
                    Frame::Notification(_) => {
                        return Err(PluginError::Json("unexpected child notification".into()));
                    }
                    Frame::Request(r) if r.method == METHOD_HOST_CAPABILITY => r,
                    Frame::Request(r)
                        if matches!(
                            r.method.as_str(),
                            METHOD_BUS_DISCOVER
                                | METHOD_BUS_INVOKE
                                | METHOD_BUS_INVOKE_NEXT
                                | METHOD_BUS_STREAM_OPEN
                        ) =>
                    {
                        let (
                            pri,
                            bhandler,
                            closer,
                            bscopes,
                            caps_ref,
                            pstreams_ref,
                            bstreams_ref,
                            weak_io,
                        ) = (
                            pri.clone(),
                            bhandler.clone(),
                            closer.clone(),
                            bscopes.clone(),
                            caps.clone(),
                            streams.clone(),
                            bstreams.clone(),
                            weak_io.clone(),
                        );
                        return Ok(Some(Box::pin(async move {
                            let handler = lock(&bhandler).clone();
                            let resp = match handler {
                                Some(h) => {
                                    let token = r
                                        .params
                                        .get("host_capability")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty());
                                    let resolved_scope = match token {
                                        Some(tok) => match lock(&bscopes).get(tok).cloned() {
                                            Some(scope) if scope.cancel.is_cancelled() => {
                                                Err(JsonRpcError {
                                                    code: -32004,
                                                    message: "bus call cancelled".into(),
                                                    data: Some(json!({
                                                        "bus_status": 1,
                                                        "status_name": "CANCELLED",
                                                    })),
                                                })
                                            }
                                            Some(scope) => Ok(Some(scope)),
                                            None => Err(JsonRpcError {
                                                code: codes::PERMISSION_DENIED,
                                                message: "invalid or expired host_capability token"
                                                    .into(),
                                                data: Some(json!({
                                                    "bus_status": 7,
                                                    "status_name": "PERMISSION_DENIED",
                                                })),
                                            }),
                                        },
                                        None => Ok(None),
                                    };
                                    match resolved_scope {
                                        Err(err) => JsonRpcResponse::from_error(r.id, err),
                                        Ok(scope) => match weak_io.upgrade() {
                                            None => JsonRpcResponse::from_error(
                                                r.id,
                                                JsonRpcError {
                                                    code: -32014,
                                                    message: "plugin connection closed".into(),
                                                    data: Some(json!({
                                                        "bus_status": 14,
                                                        "status_name": "UNAVAILABLE",
                                                    })),
                                                },
                                            ),
                                            Some(io) => {
                                                let bus_client = PluginClient {
                                                    io,
                                                    capabilities: caps_ref,
                                                    bus_scopes: bscopes,
                                                    provider_streams: pstreams_ref,
                                                    bus_streams: bstreams_ref,
                                                    bus_handler: bhandler,
                                                };
                                                match scope_reverse_rpc(h.handle_bus(
                                                    &r.method,
                                                    r.params,
                                                    scope,
                                                    &bus_client,
                                                ))
                                                .await
                                                {
                                                    Ok(val) => JsonRpcResponse::ok(r.id, val),
                                                    Err(err) => {
                                                        JsonRpcResponse::from_error(r.id, err)
                                                    }
                                                }
                                            }
                                        },
                                    }
                                }
                                None => JsonRpcResponse::err(
                                    r.id,
                                    codes::METHOD_NOT_FOUND,
                                    format!("bus handler not attached for {}", r.method),
                                ),
                            };
                            if let Err(e) = pri.reply(&resp).await {
                                closer.close(e.into());
                            }
                        })));
                    }
                    Frame::Request(_) => {
                        return Err(PluginError::Json("unexpected child request".into()));
                    }
                };
                let (pri, caps, closer) = (pri.clone(), caps.clone(), closer.clone());
                Ok(Some(Box::pin(async move {
                    let resp = dispatch_host_capability(req, &caps, &closer.token).await;
                    if let Err(e) = pri.reply(&resp).await {
                        closer.close(e.into());
                    }
                })))
            },
            move |route, err, pri| match (route.method.as_deref(), route.stream_id) {
                (Some(METHOD_BUS_STREAM_FRAME), Some(id)) => {
                    let notice = fail_stream(&oversized_bstreams, &id, OVERSIZED_RECORD);
                    Ok(notice.and_then(|notice| notify_later(pri, notice)))
                }
                _ => Err(err),
            },
            move |err| {
                let reason = err.to_string();
                for (_, scope) in lock(&close_bscopes).drain() {
                    scope.cancel.cancel();
                }
                for (_, tx) in lock(&close_streams).take().into_iter().flatten() {
                    tx.finish(ProviderStreamFrame::Closed(reason.clone()));
                }
                for (_, tx) in lock(&close_bstreams).take().into_iter().flatten() {
                    tx.close(codes::INTERNAL_ERROR, Some(reason.clone()));
                }
            },
        );
        Self {
            io,
            capabilities,
            bus_scopes,
            provider_streams,
            bus_streams,
            bus_handler,
        }
    }

    pub async fn shutdown(&self) {
        self.io.shutdown().await;
    }

    pub fn spawn(
        command: &[String],
        cwd: Option<&Path>,
        env: Option<&BTreeMap<String, String>>,
        bundle: bool,
    ) -> Result<(Self, ChildGuard), PluginError> {
        let (reaper, stdout, stdin) =
            spawn_child::<PluginError>(command, cwd, env, bundle, !bundle)?;
        let client = Self::new_with_protocol(stdout, stdin, bundle);
        Ok((client.clone(), ChildGuard { reaper, client }))
    }

    pub async fn initialize(
        &self,
        host: HostInfo,
        activation: Option<ActivationMetadata>,
    ) -> Result<InitializeResult, PluginError> {
        #[derive(Serialize)]
        struct ActInit {
            #[serde(flatten)]
            init: InitializeParams,
            #[serde(flatten)]
            act: ActivationMetadata,
        }
        let init = InitializeParams {
            protocol_version: PROTOCOL_VERSION,
            host,
        };
        let params = match activation {
            Some(act) => to_json(ActInit { init, act })?,
            None => to_json(init)?,
        };
        let res: InitializeResult = from_json(
            self.call(METHOD_INITIALIZE, params, INITIALIZE_TIMEOUT)
                .await?,
        )?;
        res.contributions.validate(&res.plugin.id)?;
        Ok(res)
    }

    pub async fn call(&self, m: &str, p: Value, t: Duration) -> Result<Value, PluginError> {
        self.io
            .call_with_limit(m, p, t, MAX_LINE_BYTES, false)
            .await
    }
    pub(crate) async fn call_with_limit(
        &self,
        m: &str,
        p: Value,
        t: Duration,
        l: usize,
    ) -> Result<Value, PluginError> {
        self.io.call_with_limit(m, p, t, l, false).await
    }
    pub(crate) async fn call_observation(
        &self,
        m: &str,
        p: Value,
        t: Duration,
    ) -> Result<Value, PluginError> {
        self.io.call_with_limit(m, p, t, MAX_LINE_BYTES, true).await
    }

    pub async fn call_tool(
        &self,
        tool: &str,
        session: SessionId,
        call: ToolCallId,
        input: Value,
        capability: Option<Arc<dyn HostCapabilityHandler>>,
        timeout: Duration,
    ) -> Result<ToolCallReply, PluginError> {
        self.call_tool_scoped(tool, session, call, input, capability, None, timeout)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn call_tool_scoped(
        &self,
        tool: &str,
        session: SessionId,
        call: ToolCallId,
        input: Value,
        capability: Option<Arc<dyn HostCapabilityHandler>>,
        bus_scope: Option<BusCallScope>,
        timeout: Duration,
    ) -> Result<ToolCallReply, PluginError> {
        let lease = capability
            .map(|h| self.register_capability(Some(session), call, h))
            .transpose()?;
        let bus_lease = match (lease.as_ref(), bus_scope) {
            (Some(cap_lease), Some(scope)) => {
                Some(self.bind_bus_scope(cap_lease.1.clone(), scope, true))
            }
            (None, Some(scope)) => Some(self.register_bus_scope(scope)?),
            (_, None) => None,
        };
        let token = lease
            .as_ref()
            .map(|l| l.1.clone())
            .or_else(|| bus_lease.as_ref().map(|l| l.token().to_owned()));
        let params = to_json(ToolCallParams {
            tool: tool.into(),
            session,
            call,
            input,
            host_capability: token,
        })?;
        let val = self.call(METHOD_TOOL_CALL, params, timeout).await;
        drop(bus_lease);
        drop(lease);
        from_json(val?)
    }

    pub async fn request_api(
        &self,
        params: ApiRequestParams,
        handler: Arc<dyn HostCapabilityHandler>,
        timeout: Duration,
    ) -> Result<ApiRequestResult, PluginError> {
        self.request_api_scoped(params, handler, None, timeout)
            .await
    }

    pub async fn request_api_scoped(
        &self,
        mut params: ApiRequestParams,
        handler: Arc<dyn HostCapabilityHandler>,
        bus_scope: Option<BusCallScope>,
        timeout: Duration,
    ) -> Result<ApiRequestResult, PluginError> {
        let lease = self.register_capability(params.session, params.call, handler)?;
        let bus_lease = bus_scope.map(|scope| self.bind_bus_scope(lease.1.clone(), scope, true));
        params.host_capability = lease.1.clone();
        let res = self
            .call(METHOD_API_REQUEST, to_json(params)?, timeout)
            .await;
        drop(bus_lease);
        drop(lease);
        from_json(res?)
    }

    fn register_capability(
        &self,
        session: Option<SessionId>,
        call: ToolCallId,
        handler: Arc<dyn HostCapabilityHandler>,
    ) -> Result<CapabilityLease, PluginError> {
        if self.is_closed() {
            return Err(PluginError::Closed);
        }
        let mut caps = lock(&self.capabilities);
        let bscopes = lock(&self.bus_scopes);
        let token = loop {
            let c = ToolCallId::new().to_string();
            if !caps.contains_key(&c) && !bscopes.contains_key(&c) {
                break c;
            }
        };
        drop(bscopes);
        caps.insert(
            token.clone(),
            RegisteredCapability {
                session,
                call,
                handler,
                cancelled: CancellationToken::new(),
            },
        );
        Ok(CapabilityLease(self.capabilities.clone(), token))
    }

    /// Mint a fresh single-call scoped `host_capability` token bound to `scope`.
    pub fn register_bus_scope(&self, scope: BusCallScope) -> Result<BusScopeLease, PluginError> {
        if self.is_closed() {
            return Err(PluginError::Closed);
        }
        let caps = lock(&self.capabilities);
        let mut bscopes = lock(&self.bus_scopes);
        let token = loop {
            let c = ToolCallId::new().to_string();
            if !caps.contains_key(&c) && !bscopes.contains_key(&c) {
                break c;
            }
        };
        bscopes.insert(token.clone(), scope);
        Ok(BusScopeLease::new(
            Arc::clone(&self.bus_scopes),
            token,
            true,
        ))
    }

    fn bind_bus_scope(
        &self,
        token: String,
        scope: BusCallScope,
        cancel_on_drop: bool,
    ) -> BusScopeLease {
        lock(&self.bus_scopes).insert(token.clone(), scope);
        BusScopeLease::new(Arc::clone(&self.bus_scopes), token, cancel_on_drop)
    }

    pub async fn notify(&self, m: &str, p: Value) -> Result<(), PluginError> {
        self.io.notify(m, p).await
    }

    /// Attach a reverse `bus/*` dispatcher for JS `ProcessBus` v2 requests.
    pub fn set_bus_handler(&self, handler: Arc<dyn BusReverseHandler>) {
        *lock(&self.bus_handler) = Some(handler);
    }

    #[must_use]
    pub fn has_bus_handler(&self) -> bool {
        lock(&self.bus_handler).is_some()
    }

    /// Invoke a mount point on this JS `ProcessBus` v2 child.
    pub async fn bus_invoke(&self, params: Value, timeout: Duration) -> Result<Value, PluginError> {
        self.call(METHOD_BUS_INVOKE, params, timeout).await
    }

    /// Invoke a mount point on this JS `ProcessBus` v2 child with a scoped
    /// `host_capability` token bound for the duration of the call.
    pub async fn bus_invoke_scoped(
        &self,
        mut params: BusInvokeParams,
        scope: BusCallScope,
        timeout: Duration,
    ) -> Result<Value, PluginError> {
        let lease = self.register_bus_scope(scope)?;
        params.host_capability = Some(lease.token().to_owned());
        let res = self
            .call(METHOD_BUS_INVOKE, to_json(params)?, timeout)
            .await;
        drop(lease);
        res
    }

    /// Open a credit-windowed bidirectional bus stream with this JS child.
    /// Returns once the child has accepted it. A record with more than
    /// `record_bytes` of payload ends the stream and nothing else.
    pub async fn open_bus_stream(
        &self,
        params: BusStreamOpenParams,
        record_bytes: usize,
        timeout: Duration,
    ) -> Result<BusStreamHandle, PluginError> {
        let byte_window = params.initial_byte_credit;
        self.open_bus_stream_scoped(params, None, record_bytes, byte_window, timeout)
            .await
    }

    /// Open a credit-windowed bidirectional bus stream with optional scoped
    /// `host_capability` token (kept alive for the full stream lifetime) and
    /// dual frame + byte flow control.
    pub async fn open_bus_stream_scoped(
        &self,
        mut params: BusStreamOpenParams,
        scope: Option<BusCallScope>,
        record_bytes: usize,
        byte_window: Option<u64>,
        timeout: Duration,
    ) -> Result<BusStreamHandle, PluginError> {
        let record_bytes = record_bytes.min(BUS_STREAM_RECORD_BYTES);
        self.io
            .raise_notification_limit(frame_line_bytes(record_bytes));
        let window = params.initial_credit;
        let stream_id = params
            .stream_id
            .clone()
            .ok_or_else(|| PluginError::Json("missing bus stream_id".into()))?;
        let lease = scope.map(|s| self.register_bus_scope(s)).transpose()?;
        if let Some(ref l) = lease {
            params.host_capability = Some(l.token().to_owned());
        }
        let (handle, active) = BusStreamHandle::new(
            stream_id.clone(),
            Arc::clone(&self.io),
            Arc::clone(&self.bus_streams),
            window,
            byte_window,
            record_bytes,
            lease,
        );
        register_stream(&self.bus_streams, stream_id.clone(), active)?;
        let res = self
            .call(METHOD_BUS_STREAM_OPEN, to_json(params)?, timeout)
            .await
            .and_then(|reply| {
                let reply: BusStreamOpenResult = serde_json::from_value(reply)
                    .map_err(|e| PluginError::Json(format!("invalid bus stream reply: {e}")))?;
                if reply.stream_id == stream_id {
                    Ok((reply.initial_credit, reply.initial_byte_credit))
                } else {
                    Err(PluginError::Json(
                        "bus stream reply names another stream".into(),
                    ))
                }
            });
        // Dropping the handle on failure removes the stream and tells the child.
        let (peer_credit, peer_byte_credit) = res?;
        handle.grant_initial_send_credit(peer_credit, peer_byte_credit);
        Ok(handle)
    }

    /// Check whether a bus stream with `stream_id` is already active on this client.
    pub fn has_bus_stream(&self, stream_id: &str) -> bool {
        let guard = self
            .bus_streams
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .as_ref()
            .is_some_and(|map| map.contains_key(stream_id))
    }

    /// Register a caller-initiated `bus/stream_open` stream on this JS child
    /// before replying with `BusStreamOpenResult`.
    pub fn accept_incoming_bus_stream(
        &self,
        stream_id: String,
        host_frame_window: u32,
        host_byte_window: Option<u64>,
        peer_frame_credit: u32,
        peer_byte_credit: Option<u64>,
        record_bytes: usize,
    ) -> Result<BusStreamHandle, PluginError> {
        let record_bytes = record_bytes.min(BUS_STREAM_RECORD_BYTES);
        self.io
            .raise_notification_limit(frame_line_bytes(record_bytes));
        let (handle, active) = BusStreamHandle::new(
            stream_id.clone(),
            Arc::clone(&self.io),
            Arc::clone(&self.bus_streams),
            host_frame_window,
            host_byte_window,
            record_bytes,
            None,
        );
        register_stream(&self.bus_streams, stream_id, active)?;
        handle.grant_initial_send_credit(peer_frame_credit, peer_byte_credit);
        Ok(handle)
    }

    provider_requests!(provider_request);

    pub async fn start_provider_stream(
        &self,
        params: ProviderStreamStartParams,
        timeout: Duration,
    ) -> Result<ProviderStreamHandle, PluginError> {
        self.start_provider_stream_ref(&params, timeout).await
    }

    pub(crate) async fn start_provider_stream_ref(
        &self,
        params: &ProviderStreamStartParams,
        timeout: Duration,
    ) -> Result<ProviderStreamHandle, PluginError> {
        self.io
            .raise_notification_limit(PROVIDER_NOTIFICATION_FRAME_BYTES);
        let stream_id = params.stream_id.clone();
        let body = to_json(params)?;
        let (tx, rx) = mpsc::channel(STREAM_BATCH_LIMIT + 1);
        {
            let mut guard = lock(&self.provider_streams);
            let Some(streams) = guard.as_mut() else {
                return Err(PluginError::Closed);
            };
            if streams.contains_key(&stream_id) {
                return Err(PluginError::Json(format!(
                    "duplicate provider stream id `{stream_id}`"
                )));
            }
            streams.insert(
                stream_id.clone(),
                ActiveStream {
                    session: params.session,
                    message: params.message,
                    tx,
                    bytes: Arc::new(Semaphore::new(STREAM_BYTE_LIMIT)),
                },
            );
        }
        let handle = ProviderStreamHandle {
            stream_id,
            client: self.clone(),
            rx,
        };
        let reply = self
            .io
            .call_with_limits(
                METHOD_PROVIDER_STREAM_START,
                body,
                timeout,
                PROVIDER_REQUEST_FRAME_BYTES,
                MAX_LINE_BYTES,
                false,
            )
            .await
            .and_then(from_json::<ProviderStreamStartResult>);
        if reply?.ok {
            Ok(handle)
        } else {
            Err(PluginError::Json(
                "provider/stream_start returned ok=false".into(),
            ))
        }
    }

    pub async fn cancel_provider_stream(&self, stream_id: &str) -> Result<(), PluginError> {
        if let Some(streams) = lock(&self.provider_streams).as_mut() {
            streams.remove(stream_id);
        }
        self.notify(
            METHOD_PROVIDER_STREAM_CANCEL,
            to_json(ProviderStreamCancelParams {
                stream_id: stream_id.to_owned(),
            })?,
        )
        .await
    }
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.io.is_closed()
    }
    pub(crate) fn same_connection(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.io, &other.io)
    }
    #[must_use]
    pub fn closed_token(&self) -> CancellationToken {
        self.io.closer.token.clone()
    }
}

fn to_json(v: impl Serialize) -> Result<Value, PluginError> {
    serde_json::to_value(v).map_err(|e| PluginError::Json(e.to_string()))
}
fn from_json<T: serde::de::DeserializeOwned>(v: Value) -> Result<T, PluginError> {
    serde_json::from_value(v).map_err(|e| PluginError::Json(e.to_string()))
}

async fn dispatch_host_capability(
    req: JsonRpcRequest,
    capabilities: &Capabilities,
    closed: &CancellationToken,
) -> JsonRpcResponse {
    let params: HostCapabilityParams = match serde_json::from_value(req.params) {
        Ok(p) => p,
        Err(e) => return JsonRpcResponse::err(req.id, codes::INVALID_PARAMS, e.to_string()),
    };
    let Some(entry) = lock(capabilities)
        .get(&params.capability)
        .cloned()
        .filter(|e| e.session == params.session && e.call == params.call)
    else {
        return JsonRpcResponse::err(
            req.id,
            codes::CAPABILITY_DENIED,
            "capability is not active for this call",
        );
    };
    let denied = |m: &str| JsonRpcError {
        code: codes::CAPABILITY_DENIED,
        message: m.into(),
        data: None,
    };
    match tokio::select! {
        biased;
        () = entry.cancelled.cancelled() => Err(denied("capability expired")),
        () = closed.cancelled() => Err(denied("plugin connection closed")),
        r = scope_reverse_rpc(entry.handler.handle(&params.method, params.params)) => r,
    } {
        Ok(v) => JsonRpcResponse::ok(req.id, v),
        Err(e) => JsonRpcResponse {
            error: Some(e),
            ..JsonRpcResponse::err(req.id, 0, "")
        },
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use crate::plugin::stdio_tests::PendingReader;
    use hya_plugin_wire::PluginError;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex};

    use super::PluginClient;

    crate::plugin::stdio_tests::common_stdio_cases!(PluginClient, PluginError);

    async fn oversized_tail_id_fails_only_its_pipelined_plugin_call() {
        use std::time::{Duration, Instant};

        use crate::plugin::child_io::codec::{MAX_LINE_BYTES, write_frame};
        use crate::plugin::messages::FULL_HISTORY_FRAME_BYTES;
        use crate::plugin::protocol::JsonRpcRequest;

        for large_peer in [false, true] {
            let (client_io, server_io) = duplex(8192);
            let (read, write) = tokio::io::split(client_io);
            let client = PluginClient::new(read, write);
            let (peer_read, mut peer_write) = tokio::io::split(server_io);
            let server = tokio::spawn(async move {
                let mut lines = BufReader::new(peer_read).lines();
                let first: JsonRpcRequest =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let second: JsonRpcRequest =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let (big, peer) = if first.method == "big" {
                    (first, second)
                } else {
                    (second, first)
                };
                peer_write
                    .write_all(br#"{"jsonrpc":"2.0","result":{"id":9999,"text":""#)
                    .await
                    .unwrap();
                peer_write.write_all(&vec![b'x'; 2_410_000]).await.unwrap();
                peer_write
                    .write_all(format!("\"}},\"id\":{}}}\n", big.id).as_bytes())
                    .await
                    .unwrap();

                let result = if large_peer {
                    json!("x".repeat(2_410_000))
                } else {
                    json!(true)
                };
                write_frame(
                    &mut peer_write,
                    &json!({"jsonrpc":"2.0","id":peer.id,"result":result}),
                )
                .await
                .unwrap();

                let next: JsonRpcRequest =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                write_frame(
                    &mut peer_write,
                    &json!({"jsonrpc":"2.0","id":next.id,"result":true}),
                )
                .await
                .unwrap();
            });
            let start = Instant::now();
            let deadline = Duration::from_secs(30);
            let big = async {
                let result = client.call("big", json!({}), deadline).await;
                println!(
                    "plugin oversized tail-ID recovery (full-history peer={large_peer}): {:.2?}",
                    start.elapsed()
                );
                result
            };
            let limit = if large_peer {
                FULL_HISTORY_FRAME_BYTES
            } else {
                MAX_LINE_BYTES
            };
            let (big, peer) = tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(
                    big,
                    client.call_with_limit("peer", json!({}), deadline, limit)
                )
            })
            .await
            .unwrap();
            assert!(
                matches!(big, Err(PluginError::OversizedLine(MAX_LINE_BYTES))),
                "{big:?}"
            );
            let peer = peer.unwrap();
            if large_peer {
                assert_eq!(peer.as_str().unwrap().len(), 2_410_000);
            } else {
                assert_eq!(peer, json!(true));
            }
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
    }

    struct BlockingCapability {
        entered: tokio::sync::Notify,
        dropped: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    #[async_trait::async_trait]
    impl super::HostCapabilityHandler for BlockingCapability {
        async fn handle(
            &self,
            _method: &str,
            _params: serde_json::Value,
        ) -> Result<serde_json::Value, super::JsonRpcError> {
            let _probe = PendingReader(self.dropped.lock().unwrap().take());
            self.entered.notify_one();
            std::future::pending().await
        }
    }

    #[cfg(unix)]
    async fn completion_tracker_joins_dropped_unpublished_connection() {
        let tasks = tokio_util::task::TaskTracker::new();
        let (client, guard) =
            crate::plugin::child_io::io_tasks::scope(Some(tasks.clone()), async {
                PluginClient::spawn(
                    &["sh".into(), "-c".into(), "exec sleep 60".into()],
                    None,
                    None,
                    false,
                )
                .unwrap()
            })
            .await;
        assert!(!tasks.is_empty());
        let reader = client.io.tasks.lock().await[0].abort_handle();
        // Drop outside the scoped future: cleanup must use the captured tracker.
        drop(guard);
        tasks.close();
        tokio::time::timeout(std::time::Duration::from_secs(1), tasks.wait())
            .await
            .unwrap();
        assert!(reader.is_finished());
        assert!(client.is_closed());
    }

    /// The child speaks the field names of `bundle/shared/hya-bus-process/process.ts`.
    #[tokio::test]
    async fn bus_stream_replenishes_both_windows_and_unblocks_on_close() {
        use crate::plugin::bus_stream::{BusStreamClosed, BusStreamEvent, BusStreamFrame};
        use crate::plugin::messages::BusStreamOpenParams;
        use serde_json::Value;
        use std::time::Duration;

        const FRAMES: u64 = 9;
        let (client_io, server_io) = duplex(8192);
        let (read, write) = tokio::io::split(client_io);
        let client = PluginClient::new(read, write);
        let (peer_read, mut peer) = tokio::io::split(server_io);
        let child = tokio::spawn(async move {
            let mut lines = BufReader::new(peer_read).lines();
            let open: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(open["method"], "bus/stream_open");
            let mut window = open["params"]["initial_credit"].as_u64().unwrap();
            assert_eq!(window, 2);
            assert_eq!(open["params"]["metadata"], json!({ "tag": "m" }));
            let mut write = async |frame: Value| {
                peer.write_all(format!("{frame}\n").as_bytes())
                    .await
                    .unwrap();
            };
            // The child admits one frame at a time, less than the host's window.
            write(json!({"jsonrpc":"2.0","id":open["id"],
                "result":{"stream_id":"s","initial_credit":1}}))
            .await;
            for seq in 1..=FRAMES {
                while window == 0 {
                    let note: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    assert_eq!(note["method"], "bus/stream_credit");
                    window += note["params"]["credit"].as_u64().unwrap();
                }
                window -= 1;
                write(json!({"jsonrpc":"2.0","method":"bus/stream_frame",
                    "params":{"stream_id":"s","seq":seq,"payload":{"n":seq}}}))
                .await;
            }
            for seq in 1..=FRAMES {
                let frame = loop {
                    let note: Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    if note["method"] == "bus/stream_frame" {
                        break note;
                    }
                };
                assert_eq!(frame["params"]["seq"], seq);
                assert_eq!(frame["params"]["payload_base64"], "aGk=");
                if seq < FRAMES {
                    write(json!({"jsonrpc":"2.0","method":"bus/stream_credit",
                        "params":{"stream_id":"s","credit":1}}))
                    .await;
                }
            }
            write(json!({"jsonrpc":"2.0","method":"bus/stream_close",
                "params":{"stream_id":"s","code":-32603,"reason":"done"}}))
            .await;
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut stream = client
                .open_bus_stream(
                    BusStreamOpenParams {
                        stream_id: Some("s".into()),
                        mount_point: Some("demo.eval/verify".parse().unwrap()),
                        exact: None,
                        preferred_provider: None,
                        initial_credit: 2,
                        initial_byte_credit: None,
                        metadata: json!({ "tag": "m" }),
                        session: None,
                        host_capability: None,
                    },
                    1024,
                    Duration::from_secs(2),
                )
                .await
                .unwrap();
            for n in 1..=FRAMES {
                let want = serde_json::to_vec(&json!({ "n": n })).unwrap();
                let frame = BusStreamFrame {
                    seq: n,
                    flags: 0,
                    payload: want,
                };
                assert_eq!(stream.recv().await, Some(BusStreamEvent::Data(frame)));
            }
            let frame = |seq| BusStreamFrame {
                seq,
                flags: 0,
                payload: b"hi".to_vec(),
            };
            for seq in 1..=FRAMES {
                stream.send(&frame(seq)).await.unwrap();
            }
            // No credit is left. The peer's close must release this sender.
            assert!(stream.send(&frame(0)).await.is_err());
            assert_eq!(
                stream.recv().await,
                Some(BusStreamEvent::Closed(BusStreamClosed {
                    code: -32603,
                    reason: Some("done".into()),
                }))
            );
            child.await.unwrap();
        })
        .await
        .expect("neither credit window may stall");
    }

    /// The child reads nothing until the stream's owner is gone.
    #[tokio::test]
    async fn closing_a_bus_stream_never_waits_for_the_childs_pipe() {
        use crate::plugin::bus_stream::BusStreamFrame;
        use crate::plugin::messages::BusStreamOpenParams;
        use serde_json::Value;
        use std::time::Duration;

        let (client_io, server_io) = duplex(256);
        let (read, write) = tokio::io::split(client_io);
        let client = PluginClient::new(read, write);
        let (peer_read, mut peer) = tokio::io::split(server_io);
        let mut lines = BufReader::new(peer_read).lines();
        let params = BusStreamOpenParams {
            stream_id: Some("s".into()),
            mount_point: Some("demo.eval/verify".parse().unwrap()),
            exact: None,
            preferred_provider: None,
            initial_credit: 2,
            initial_byte_credit: None,
            metadata: Value::Null,
            session: None,
            host_capability: None,
        };
        let (stream, ()) = tokio::join!(
            client.open_bus_stream(params, 1024, Duration::from_secs(5)),
            async {
                let open: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let reply = json!({"jsonrpc":"2.0","id":open["id"],
                    "result":{"stream_id":"s","initial_credit":1000}});
                peer.write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
        );
        let stream = stream.unwrap();
        let frame = BusStreamFrame {
            seq: 1,
            flags: 0,
            payload: vec![0; 1024],
        };
        // Fill the pipe and the writer's queue.
        while tokio::time::timeout(Duration::from_millis(50), stream.send(&frame))
            .await
            .is_ok()
        {}
        stream.close(0, Some("over"));
        let close = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let note: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                if note["method"] == "bus/stream_close" {
                    break note;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(
            close["params"],
            json!({"stream_id":"s","code":0,"reason":"over"})
        );
    }

    /// A child that the test drives by hand.
    struct Child {
        lines: tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
        out: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    }

    impl Child {
        fn connect() -> (PluginClient, Self) {
            let (host, child) = duplex(1 << 16);
            let (read, write) = tokio::io::split(host);
            let (lines, out) = tokio::io::split(child);
            let lines = BufReader::new(lines).lines();
            (PluginClient::new(read, write), Self { lines, out })
        }

        async fn next(&mut self) -> serde_json::Value {
            let line = tokio::time::timeout(Duration::from_secs(10), self.lines.next_line());
            serde_json::from_str(&line.await.unwrap().unwrap().unwrap()).unwrap()
        }

        async fn write(&mut self, line: &str) {
            self.out.write_all(line.as_bytes()).await.unwrap();
            self.out.write_all(b"\n").await.unwrap();
        }

        /// Open a stream whose windows are `credit` frames both ways.
        async fn open(
            &mut self,
            client: &PluginClient,
            id: &str,
            credit: u32,
            record_bytes: usize,
        ) -> crate::plugin::BusStreamHandle {
            let accept = async {
                let open = self.next().await;
                let result = json!({ "stream_id": id, "initial_credit": credit });
                let reply = json!({ "jsonrpc": "2.0", "id": open["id"], "result": result });
                self.write(&reply.to_string()).await;
            };
            let open = client.open_bus_stream(
                bus_params(id, credit),
                record_bytes,
                Duration::from_secs(5),
            );
            tokio::join!(open, accept).0.unwrap()
        }
    }

    fn bus_params(id: &str, credit: u32) -> crate::plugin::messages::BusStreamOpenParams {
        crate::plugin::messages::BusStreamOpenParams {
            stream_id: Some(id.into()),
            mount_point: Some("demo.eval/verify".parse().unwrap()),
            exact: None,
            preferred_provider: None,
            initial_credit: credit,
            initial_byte_credit: None,
            metadata: serde_json::Value::Null,
            session: None,
            host_capability: None,
        }
    }

    fn bus_frame(seq: u64, bytes: usize) -> crate::plugin::BusStreamFrame {
        crate::plugin::BusStreamFrame {
            seq,
            flags: 0,
            payload: vec![b'x'; bytes],
        }
    }

    #[tokio::test]
    async fn reusing_a_bus_stream_id_leaves_the_open_stream_alone() {
        let (client, mut child) = Child::connect();
        let first = child.open(&client, "s", 1, 1024).await;
        first.send(&bus_frame(1, 1)).await.unwrap();
        assert_eq!(child.next().await["params"]["seq"], 1);
        let again = client.open_bus_stream(bus_params("s", 1), 1024, Duration::from_secs(5));
        assert!(matches!(again.await, Err(PluginError::Json(_))));

        // Credit still reaches the first stream, and so does its end.
        let credit = r#"{"jsonrpc":"2.0","method":"bus/stream_credit","params":{"stream_id":"s","credit":1}}"#;
        child.write(credit).await;
        tokio::time::timeout(Duration::from_secs(5), first.send(&bus_frame(2, 1)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(child.next().await["params"]["seq"], 2);
        let blocked = bus_frame(3, 1);
        let (blocked, ()) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(5), first.send(&blocked)),
            async {
                child
                    .write(r#"{"jsonrpc":"2.0","method":"bus/stream_close","params":{"stream_id":"s"}}"#)
                    .await;
            }
        );
        assert!(matches!(blocked.unwrap(), Err(PluginError::Closed)));

        // The ID is free again, and the ended stream's owner cannot close it.
        let second = child.open(&client, "s", 1, 1024).await;
        drop(first);
        second.send(&bus_frame(9, 1)).await.unwrap();
        assert_eq!(child.next().await["params"]["seq"], 9);
    }

    /// The child grants credit only after the host has taken many more frames.
    #[tokio::test]
    async fn a_bus_stream_receives_while_its_sender_waits_for_credit() {
        use crate::plugin::BusStreamEvent;
        let (client, mut child) = Child::connect();
        let (sender, mut receiver) = child.open(&client, "s", 2, 1024).await.split();
        let all = async {
            tokio::join!(
                async {
                    for seq in 1..=3 {
                        sender.send(&bus_frame(seq, 1)).await.unwrap();
                    }
                },
                async {
                    for seq in 1..=9 {
                        let event = receiver.recv().await;
                        assert_eq!(event, Some(BusStreamEvent::Data(bus_frame(seq, 1))));
                    }
                },
                async {
                    let (mut window, mut frames) = (2, 0);
                    for seq in 1..=9 {
                        while window == 0 {
                            let note = child.next().await;
                            match note["params"]["credit"].as_u64() {
                                Some(credit) => window += credit,
                                None => frames += 1,
                            }
                        }
                        window -= 1;
                        child
                            .write(&format!(
                                r#"{{"jsonrpc":"2.0","method":"bus/stream_frame","params":{{"stream_id":"s","seq":{seq},"payload_base64":"eA=="}}}}"#
                            ))
                            .await;
                    }
                    assert_eq!(frames, 2, "the third frame has no credit yet");
                    child
                        .write(r#"{"jsonrpc":"2.0","method":"bus/stream_credit","params":{"stream_id":"s","credit":1}}"#)
                        .await;
                }
            );
        };
        tokio::time::timeout(Duration::from_secs(10), all)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_oversized_bus_record_fails_only_its_stream() {
        use crate::plugin::{BUS_STREAM_RECORD_BYTES, BusStreamEvent};
        const RECORD: usize = 900_000;
        let (client, mut child) = Child::connect();
        let mut kept = child
            .open(&client, "kept", 4, BUS_STREAM_RECORD_BYTES)
            .await;
        let encoded = |bytes: usize| "eHh4".repeat(bytes / 3);
        // The parameters may come in any order.
        let frame = |id: &str, bytes: usize| {
            format!(
                r#"{{"params":{{"payload_base64":"{}","seq":1,"stream_id":"{id}"}},"method":"bus/stream_frame","jsonrpc":"2.0"}}"#,
                encoded(bytes)
            )
        };
        for (n, bytes) in [RECORD + 3, 2 * BUS_STREAM_RECORD_BYTES]
            .into_iter()
            .enumerate()
        {
            let id = format!("s{n}");
            let mut stream = child.open(&client, &id, 4, RECORD).await;
            let (within, over) = (frame(&id, RECORD), frame(&id, bytes));
            let (event, ()) = tokio::join!(stream.recv(), child.write(&within));
            assert_eq!(event, Some(BusStreamEvent::Data(bus_frame(1, RECORD))));
            let (event, ()) = tokio::join!(stream.recv(), child.write(&over));
            let Some(BusStreamEvent::Closed(end)) = event else {
                panic!("expected a close, got {event:?}");
            };
            assert_eq!(end.code, crate::plugin::protocol::codes::INTERNAL_ERROR);
            let note = child.next().await;
            assert_eq!(note["method"], "bus/stream_close");
            assert_eq!(note["params"]["stream_id"], id.as_str());
            // A late frame of the ended stream is dropped.
            child.write(&over).await;

            // The host does not write such a record either.
            let limited = child.open(&client, "limited", 4, RECORD).await;
            let sent = limited.send(&bus_frame(1, RECORD + 1)).await;
            assert!(matches!(sent, Err(PluginError::OversizedLine(_))));
            limited.close(0, None);
            assert_eq!(child.next().await["method"], "bus/stream_close");
        }
        // The largest record of all still fits, and the connection is intact.
        let most = BUS_STREAM_RECORD_BYTES / 3 * 3;
        let line = frame("kept", most);
        assert!(line.len() < 16 * 1024 * 1024);
        let (event, ()) = tokio::join!(kept.recv(), child.write(&line));
        assert_eq!(event, Some(BusStreamEvent::Data(bus_frame(1, most))));
        assert!(!client.is_closed());
        kept.send(&bus_frame(1, 1)).await.unwrap();
        assert_eq!(child.next().await["params"]["stream_id"], "kept");
    }

    #[tokio::test]
    async fn a_bus_stream_end_closes_only_its_senders_direction() {
        use crate::plugin::{BusStreamEvent, PluginError};
        let (client, mut child) = Child::connect();
        let frame = |id: &str, seq: u64, rest: &str| {
            format!(
                r#"{{"jsonrpc":"2.0","method":"bus/stream_frame","params":{{"stream_id":"{id}","seq":{seq},{rest}}}}}"#
            )
        };
        let data = r#""payload_base64":"eA==""#;
        let end = r#""end":true"#;

        // The end needs no credit, and fits behind a full window.
        let mut stream = child.open(&client, "s", 2, 1024).await;
        for (seq, rest) in [(1, data), (2, data), (3, end)] {
            child.write(&frame("s", seq, rest)).await;
        }
        for seq in 1..=2 {
            let event = stream.recv().await;
            assert_eq!(event, Some(BusStreamEvent::Data(bus_frame(seq, 1))));
        }
        assert_eq!(stream.recv().await, Some(BusStreamEvent::End));
        // The host may still send, and ends its direction without credit.
        let (sender, mut receiver) = stream.split();
        for seq in 1..=2 {
            sender.send(&bus_frame(seq, 1)).await.unwrap();
        }
        sender.end(3).await.unwrap();
        assert!(matches!(
            sender.send(&bus_frame(4, 1)).await,
            Err(PluginError::Closed)
        ));
        let sent = async {
            loop {
                let note = child.next().await;
                if note["method"] == "bus/stream_frame" && note["params"]["end"] == true {
                    break note;
                }
            }
        };
        assert_eq!(
            sent.await["params"],
            json!({ "stream_id": "s", "seq": 3, "end": true })
        );

        // Whatever follows the end fails this stream alone.
        let mut kept = child.open(&client, "kept", 2, 1024).await;
        child.write(&frame("s", 4, data)).await;
        assert!(matches!(
            receiver.recv().await,
            Some(BusStreamEvent::Closed(end)) if end.code != 0
        ));
        let note = child.next().await;
        assert_eq!(note["method"], "bus/stream_close");
        assert_eq!(note["params"]["stream_id"], "s");
        // So does an end that carries a record.
        let mut full = child.open(&client, "full", 2, 1024).await;
        child
            .write(&frame("full", 1, &format!("{data},{end}")))
            .await;
        assert!(matches!(
            full.recv().await,
            Some(BusStreamEvent::Closed(end)) if end.code != 0
        ));
        child.write(&frame("kept", 1, data)).await;
        assert_eq!(
            kept.recv().await,
            Some(BusStreamEvent::Data(bus_frame(1, 1)))
        );
        assert!(!client.is_closed());
    }

    #[tokio::test]
    async fn bus_stream_end_drains_blocked_send_and_aborts_on_close() {
        let (client, mut child) = Child::connect();

        // (a) Concurrent `end()` waits for an already-admitted `send()` blocked
        // on credit, rejects any later `send()`, and emits data before `end`.
        let (sender, _receiver) = child.open(&client, "drain", 1, 1024).await.split();
        sender.send(&bus_frame(1, 1)).await.unwrap();
        assert_eq!(child.next().await["params"]["seq"], 1);

        let frame2 = bus_frame(2, 1);
        let send2 = sender.send(&frame2);
        tokio::pin!(send2);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut send2)
                .await
                .is_err(),
            "send(seq=2) must block when frame credit is exhausted"
        );

        let end3 = sender.end(3);
        tokio::pin!(end3);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut end3)
                .await
                .is_err(),
            "end(3) must wait for in-flight send(seq=2) to finish"
        );

        assert!(
            matches!(
                sender.send(&bus_frame(4, 1)).await,
                Err(PluginError::Closed)
            ),
            "send(seq=4) after end(3) must fail immediately"
        );

        child
            .write(
                r#"{"jsonrpc":"2.0","method":"bus/stream_credit","params":{"stream_id":"drain","credit":1}}"#,
            )
            .await;

        let (send2_res, end3_res) =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(send2, end3) })
                .await
                .expect("granting credit must complete both send(seq=2) and end(3)");
        send2_res.expect("blocked send(seq=2) must succeed once credit arrives");
        end3_res.expect("end(3) must succeed after send(seq=2) flushes");

        let first = child.next().await;
        assert_eq!(first["method"], "bus/stream_frame");
        assert_eq!(first["params"]["stream_id"], "drain");
        assert_eq!(first["params"]["seq"], 2);
        assert_eq!(first["params"]["payload_base64"], "eA==");
        assert!(first["params"].get("end").is_none());

        let second = child.next().await;
        assert_eq!(second["method"], "bus/stream_frame");
        assert_eq!(
            second["params"],
            json!({ "stream_id": "drain", "seq": 3, "end": true })
        );

        // (b) Local `close()` aborts both a blocked `send()` and waiting `end()`
        // promptly without granting credit or emitting `end: true`.
        let (sender_b, _receiver_b) = child.open(&client, "abort", 1, 1024).await.split();
        sender_b.send(&bus_frame(1, 1)).await.unwrap();
        assert_eq!(child.next().await["params"]["seq"], 1);

        let frame_b2 = bus_frame(2, 1);
        let send_b2 = sender_b.send(&frame_b2);
        tokio::pin!(send_b2);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut send_b2)
                .await
                .is_err()
        );

        let end_b3 = sender_b.end(3);
        tokio::pin!(end_b3);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut end_b3)
                .await
                .is_err()
        );

        sender_b.close(0, None);
        let (send_b2_res, end_b3_res) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(send_b2, end_b3)
        })
        .await
        .expect("close() must abort blocked send() and waiting end() promptly");
        assert!(matches!(send_b2_res, Err(PluginError::Closed)));
        assert!(matches!(end_b3_res, Err(PluginError::Closed)));

        let close_note = child.next().await;
        assert_eq!(close_note["method"], "bus/stream_close");
        assert_eq!(close_note["params"]["stream_id"], "abort");

        // (c) Peer `bus/stream_close` (dropping ActiveBusStream) also aborts
        // both blocked `send()` and waiting `end()` promptly.
        let (sender_c, _receiver_c) = child.open(&client, "peer-abort", 1, 1024).await.split();
        sender_c.send(&bus_frame(1, 1)).await.unwrap();
        assert_eq!(child.next().await["params"]["seq"], 1);

        let frame_c2 = bus_frame(2, 1);
        let send_c2 = sender_c.send(&frame_c2);
        tokio::pin!(send_c2);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut send_c2)
                .await
                .is_err()
        );

        let end_c3 = sender_c.end(3);
        tokio::pin!(end_c3);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut end_c3)
                .await
                .is_err()
        );

        child
            .write(
                r#"{"jsonrpc":"2.0","method":"bus/stream_close","params":{"stream_id":"peer-abort","code":0}}"#,
            )
            .await;
        let (send_c2_res, end_c3_res) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(send_c2, end_c3)
        })
        .await
        .expect("peer close must abort blocked send() and waiting end() promptly");
        assert!(matches!(send_c2_res, Err(PluginError::Closed)));
        assert!(matches!(end_c3_res, Err(PluginError::Closed)));

        client.shutdown().await;
    }

    async fn shutdown_joins_child_host_capability_requests() {
        let (reader, mut server) = duplex(4096);
        let client = PluginClient::new(reader, tokio::io::sink());
        let (dropped, mut observed) = tokio::sync::oneshot::channel();
        let capability = std::sync::Arc::new(BlockingCapability {
            entered: tokio::sync::Notify::new(),
            dropped: std::sync::Mutex::new(Some(dropped)),
        });
        let session = hya_domain::domain::SessionId::new();
        let call = hya_domain::domain::ToolCallId::new();
        let _lease = client
            .register_capability(Some(session), call, capability.clone())
            .unwrap();
        let request = json!({
            "jsonrpc":"2.0", "id":7, "method":"host/capability",
            "params": {"capability":_lease.1,"session":session,"call":call,"method":"context.describe","params":{}}
        });
        server
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            capability.entered.notified(),
        )
        .await
        .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), client.shutdown())
            .await
            .unwrap();
        assert!(
            observed.try_recv().is_ok(),
            "host request task must be destroyed before shutdown returns"
        );
    }

    async fn saturated_client_admits_controls_and_validated_reverse_rpc() {
        use crate::plugin::child_io::rpc::REQUEST_CAPACITY;
        use crate::plugin::messages::{METHOD_INITIALIZE, METHOD_SHUTDOWN};
        use serde_json::Value;
        use std::sync::Arc;
        use std::time::Duration;

        struct NestedCall(PluginClient);

        #[async_trait::async_trait]
        impl super::HostCapabilityHandler for NestedCall {
            async fn handle(
                &self,
                _method: &str,
                _params: Value,
            ) -> Result<Value, crate::plugin::protocol::JsonRpcError> {
                self.0
                    .call("nested", json!({}), Duration::from_secs(2))
                    .await
                    .map_err(|error| crate::plugin::protocol::JsonRpcError {
                        code: crate::plugin::protocol::codes::INTERNAL_ERROR,
                        message: error.to_string(),
                        data: None,
                    })
            }
        }

        tokio::time::timeout(Duration::from_secs(5), async {
            let (mut server_writer, client_reader) = duplex(4096);
            let (client_writer, server_reader) = duplex(4096);
            let client = PluginClient::new(client_reader, client_writer);
            let mut lines = BufReader::new(server_reader).lines();

            let session = hya_domain::domain::SessionId::new();
            let call = hya_domain::domain::ToolCallId::new();
            let outer = tokio::spawn({
                let client = client.clone();
                async move {
                    client.call_tool(
                        "outer", session, call, json!({}), Some(Arc::new(NestedCall(client.clone()))), super::DEFAULT_CALL_TIMEOUT
                    ).await
                }
            });
            let outer_request: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let mut ordinary = Vec::new();
            for _ in 1..REQUEST_CAPACITY {
                ordinary.push(tokio::spawn({
                    let client = client.clone();
                    async move { client.call("regular", json!({}), Duration::from_secs(60)).await }
                }));
                let request: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(request["method"], "regular");
            }
            assert_eq!(client.io.closer.pending.pending_count(), REQUEST_CAPACITY);
            assert!(matches!(
                client.call("excess", json!({}), Duration::from_secs(60)).await,
                Err(PluginError::Overloaded)
            ));

            for method in [METHOD_INITIALIZE, METHOD_SHUTDOWN] {
                let control = client.call(method, json!({}), Duration::from_secs(2));
                let peer = async {
                    let req: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    assert_eq!(req["method"], method);
                    let reply = json!({"jsonrpc":"2.0","id":req["id"],"result":true});
                    server_writer.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
                };
                assert_eq!(tokio::join!(control, peer).0.unwrap(), json!(true));
            }

            let reverse_request = json!({
                "jsonrpc":"2.0", "id":9000, "method":"host/capability",
                "params":{
                    "capability":outer_request["params"]["host_capability"],"session":session,
                    "call":call,"method":"tools.call","params":{}
                }
            });
            server_writer.write_all(format!("{reverse_request}\n").as_bytes()).await.unwrap();
            let nested: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(nested["method"], "nested");
            let reply = json!({"jsonrpc":"2.0","id":nested["id"],"result":42});
            server_writer.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            let host_reply: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(host_reply["id"], 9000);
            assert_eq!(host_reply["result"], 42);
            assert_eq!(client.io.closer.pending.pending_count(), REQUEST_CAPACITY);

            for task in ordinary {
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
            }
            assert_eq!(client.io.closer.pending.pending_count(), 1);
            let reply = json!({"jsonrpc":"2.0","id":outer_request["id"],"result":{"ok":true,"output":null}});
            server_writer.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            assert!(outer.await.unwrap().unwrap().ok);
            assert_eq!(client.io.closer.pending.pending_count(), 0);

            let call = client.call("reused slot", json!({}), Duration::from_millis(1));
            assert!(matches!(call.await, Err(PluginError::Timeout { .. })));
            assert_eq!(client.io.closer.pending.pending_count(), 0);
            assert!(client.io.admission.try_acquire("regular").unwrap().is_some());
        }).await.unwrap();
    }

    async fn close_signal_fires_after_successful_reply_followed_by_eof() {
        let (mut server_writer, client_reader) = duplex(1024);
        let (client_writer, server_reader) = duplex(1024);
        let client = PluginClient::new(client_reader, client_writer);
        let call_client = client.clone();
        let call_task = tokio::spawn(async move {
            call_client
                .call("test/method", json!({}), std::time::Duration::from_secs(60))
                .await
        });

        let mut lines = BufReader::new(server_reader).lines();
        let line = lines.next_line().await.unwrap().unwrap();
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        let response = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": {"ok": true},
        }))
        .unwrap();
        server_writer.write_all(&response).await.unwrap();
        server_writer.write_all(b"\n").await.unwrap();
        server_writer.shutdown().await.unwrap();

        let result = call_task.await.unwrap().unwrap();
        assert_eq!(result, json!({"ok": true}));

        let closed = client.closed_token();
        tokio::time::timeout(std::time::Duration::from_millis(250), closed.cancelled())
            .await
            .unwrap();
    }

    async fn lifecycle_timeout_closes_bundle_during_blocked_write() {
        let (_reader_peer, client_reader) = duplex(1);
        let (client_writer, _writer_peer) = duplex(1);
        let client = PluginClient::new_with_protocol(client_reader, client_writer, true);
        let method = super::METHOD_INITIALIZE;
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            client.call(
                method,
                json!({"payload": "x".repeat(4096)}),
                std::time::Duration::from_millis(20),
            ),
        )
        .await
        .unwrap();

        assert!(matches!(
            result,
            Err(PluginError::Timeout { method: timed_out_method })
                if timed_out_method == method
        ));
        assert!(client.is_closed());
    }

    async fn bundle_timeout_revokes_capability_and_preserves_in_flight_sibling() {
        use std::{sync::Arc, time::Duration};

        let command = [
            "python3",
            "-u",
            "-c",
            r#"
import json, sys

def send(**frame):
    print(json.dumps(dict(jsonrpc="2.0", **frame)))

slow = sibling = None
for line in sys.stdin:
    req = json.loads(line)
    method = req.get("method")
    if method == "initialize":
        send(id=req["id"], result={
            "protocol_version": 1,
            "plugin": {"id": "timeout-fixture", "version": "0.1.0", "kind": "rust"},
            "hooks": [], "tools": []
        })
    elif method == "tool/call":
        slow = req["id"]
        p = req["params"]
        send(id=9000, method="host/capability", params={
            "capability": p["host_capability"], "session": p["session"],
            "call": p["call"], "method": "context.describe", "params": {}
        })
    elif method == "sibling":
        sibling = req["id"]
    elif req.get("id") == 9000:
        assert req["error"]["code"] == -32001 and slow is not None and sibling is not None
        send(id=slow, result={"ok": True, "output": "late"})
        send(id=sibling, result={"done": True})
    elif method == "shutdown":
        send(id=req["id"], result={})
        break
"#,
        ]
        .map(str::to_owned);
        let cwd = std::env::current_dir().unwrap();
        let (client, mut guard) = PluginClient::spawn(&command, Some(&cwd), None, true).unwrap();
        client
            .initialize(
                super::HostInfo {
                    name: "hya".into(),
                    version: "test".into(),
                },
                None,
            )
            .await
            .unwrap();

        let (dropped, mut observed) = tokio::sync::oneshot::channel();
        let capability = Arc::new(BlockingCapability {
            entered: tokio::sync::Notify::new(),
            dropped: std::sync::Mutex::new(Some(dropped)),
        });
        let slow = client.call_tool(
            "slow",
            hya_domain::domain::SessionId::new(),
            hya_domain::domain::ToolCallId::new(),
            json!({}),
            Some(capability.clone()),
            Duration::from_millis(500),
        );
        let sibling = client.call("sibling", json!({}), Duration::from_secs(3));
        let inspect = async {
            tokio::time::timeout(Duration::from_secs(2), capability.entered.notified())
                .await
                .unwrap();
            assert_eq!(client.io.closer.pending.pending_count(), 2);
            assert_eq!(super::lock(&client.capabilities).len(), 1);
        };
        let (slow, sibling, ()) = tokio::join!(slow, sibling, inspect);
        assert!(matches!(slow, Err(PluginError::Timeout { .. })));
        assert_eq!(sibling.unwrap(), json!({"done": true}));
        assert!(!client.is_closed());
        assert_eq!(client.io.closer.pending.pending_count(), 0);
        assert!(super::lock(&client.capabilities).is_empty());
        assert!(
            observed.try_recv().is_ok(),
            "expired host operation must be dropped"
        );
        guard.shutdown().await.unwrap();
    }

    async fn tool_waves_receive_priority_replies_with_a_full_request_lane() {
        use crate::plugin::child_io::rpc::REQUEST_CAPACITY;
        use serde_json::Value;
        use std::{sync::Arc, time::Duration};

        struct Echo(tokio::sync::mpsc::UnboundedSender<()>);

        #[async_trait::async_trait]
        impl super::HostCapabilityHandler for Echo {
            async fn handle(
                &self,
                _method: &str,
                params: Value,
            ) -> Result<Value, super::JsonRpcError> {
                self.0.send(()).unwrap();
                Ok(params)
            }
        }

        tokio::time::timeout(Duration::from_secs(5), async {
            let (client_write, child_read) = duplex(1024);
            let (mut child_write, client_read) = duplex(4096);
            let client = PluginClient::new_with_protocol(client_read, client_write, true);
            let mut lines = BufReader::new(child_read);
            let (handled, mut observed) = tokio::sync::mpsc::unbounded_channel();
            let handler = Arc::new(Echo(handled));
            for _ in 0..2 {
                let calls = (0..4)
                    .map(|_| {
                        tokio::spawn({
                            let client = client.clone();
                            let handler = handler.clone();
                            async move {
                                client
                                    .call_tool(
                                        "outer",
                                        hya_domain::domain::SessionId::new(),
                                        hya_domain::domain::ToolCallId::new(),
                                        json!({}),
                                        Some(handler),
                                        super::DEFAULT_CALL_TIMEOUT,
                                    )
                                    .await
                            }
                        })
                    })
                    .collect::<Vec<_>>();

                let mut tool_ids = Vec::new();
                let mut reverses = String::new();
                let mut line = String::new();
                for reverse_id in 9000..9004 {
                    line.clear();
                    lines.read_line(&mut line).await.unwrap();
                    let tool: Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(tool["method"], "tool/call");
                    tool_ids.push(tool["id"].clone());
                    let p = &tool["params"];
                    let reverse = json!({
                        "jsonrpc": "2.0", "id": reverse_id, "method": "host/capability",
                        "params": {"capability": p["host_capability"], "call": p["call"],
                            "session": p["session"], "method": "echo", "params": reverse_id}
                    });
                    reverses.push_str(&format!("{reverse}\n"));
                }

                let blocking = tokio::spawn({
                    let client = client.clone();
                    async move { client.notify("block", json!("x".repeat(16384))).await }
                });
                // Wait until the writer is stuck in the large frame on the 1 KiB pipe.
                assert_eq!(
                    tokio::io::AsyncReadExt::read_u8(&mut lines).await.unwrap(),
                    b'{'
                );
                let params = json!({});
                let mut queued = (0..REQUEST_CAPACITY)
                    .map(|_| Box::pin(client.notify("queued", params.clone())))
                    .collect::<Vec<_>>();
                // Poll each producer once while the writer is blocked. Each queues a
                // frame and waits for its flush, occupying every request-lane slot.
                for call in &mut queued {
                    tokio::select! {
                        biased;
                        result = call => panic!("queued frame completed early: {result:?}"),
                        () = std::future::ready(()) => {}
                    }
                }
                child_write.write_all(reverses.as_bytes()).await.unwrap();
                for _ in 0..4 {
                    observed.recv().await.unwrap();
                }

                line.clear();
                lines.read_line(&mut line).await.unwrap(); // finish the active large frame
                blocking.await.unwrap().unwrap();
                let mut ids = Vec::new();
                for _ in 0..4 {
                    line.clear();
                    lines.read_line(&mut line).await.unwrap();
                    let reply: Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(reply["id"], reply["result"]);
                    ids.push(reply["id"].as_u64().unwrap());
                }
                ids.sort_unstable();
                assert_eq!(ids, [9000, 9001, 9002, 9003]);

                for id in tool_ids {
                    let reply =
                        json!({"jsonrpc": "2.0", "id": id, "result": {"ok": true, "output": null}});
                    child_write
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .unwrap();
                }
                for call in calls {
                    assert!(call.await.unwrap().unwrap().ok);
                }
                for _ in 0..REQUEST_CAPACITY {
                    line.clear();
                    lines.read_line(&mut line).await.unwrap();
                    let request: Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(request["method"], "queued");
                }
                for call in queued {
                    call.await.unwrap();
                }
            }
        })
        .await
        .unwrap();
    }

    async fn bundle_transport_rejects_child_originated_request() {
        let (mut server_writer, client_reader) = duplex(1024);
        let (client_writer, _server_reader) = duplex(1024);
        let client = PluginClient::new_with_protocol(client_reader, client_writer, true);
        let request = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "child/request",
            "params": {"value": true},
        }))
        .unwrap();

        server_writer.write_all(&request).await.unwrap();
        server_writer.write_all(b"\n").await.unwrap();

        let closed = client.closed_token();
        tokio::time::timeout(std::time::Duration::from_millis(250), closed.cancelled())
            .await
            .unwrap();
        assert!(client.is_closed());
    }

    async fn bundle_transport_rejects_child_originated_notification() {
        let (mut server_writer, client_reader) = duplex(1024);
        let (client_writer, _server_reader) = duplex(1024);
        let client = PluginClient::new_with_protocol(client_reader, client_writer, true);
        let notification = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "method": "child/notification",
            "params": {"value": true},
        }))
        .unwrap();

        server_writer.write_all(&notification).await.unwrap();
        server_writer.write_all(b"\n").await.unwrap();

        let closed = client.closed_token();
        tokio::time::timeout(std::time::Duration::from_millis(250), closed.cancelled())
            .await
            .unwrap();
        assert!(client.is_closed());
    }

    async fn bundle_transport_rejects_blank_stdout_frame() {
        let (mut server_writer, client_reader) = duplex(1024);
        let (client_writer, _server_reader) = duplex(1024);
        let client = PluginClient::new_with_protocol(client_reader, client_writer, true);

        server_writer.write_all(b"\n").await.unwrap();

        let closed = client.closed_token();
        tokio::time::timeout(std::time::Duration::from_millis(250), closed.cancelled())
            .await
            .unwrap();
        assert!(client.is_closed());
    }

    #[tokio::test]
    async fn plugin_stdio_oversized_stalled_and_close_semantics() {
        oversized_tail_id_fails_only_its_pipelined_plugin_call().await;
        response_wins_over_a_stalled_batch_flush().await;
        notifications_preserve_broken_pipe_errors().await;
        close_signal_fires_after_successful_reply_followed_by_eof().await;
    }

    #[tokio::test]
    async fn plugin_stdio_strict_protocol_and_lifecycle_timeout() {
        bundle_transport_rejects_child_originated_request().await;
        bundle_transport_rejects_child_originated_notification().await;
        bundle_transport_rejects_blank_stdout_frame().await;
        lifecycle_timeout_closes_bundle_during_blocked_write().await;
    }

    #[tokio::test]
    async fn plugin_stdio_shutdown_and_completion_tracker() {
        completion_tracker_joins_dropped_unpublished_connection().await;
        shutdown_joins_child_host_capability_requests().await;
        shutdown_joins_idle_reader_while_client_clones_survive().await;
    }

    #[tokio::test]
    async fn plugin_stdio_backpressure_reverse_rpc_and_capability_timeout() {
        saturated_client_admits_controls_and_validated_reverse_rpc().await;
        bundle_timeout_revokes_capability_and_preserves_in_flight_sibling().await;
        tool_waves_receive_priority_replies_with_a_full_request_lane().await;
    }

    use super::ProviderStreamFrame;
    use crate::plugin::messages::ProviderStreamStartParams;
    use hya_domain::domain::{Event, MessageId, PartId, SessionId};
    use std::collections::BTreeMap;
    use std::time::Duration;

    fn make_start(stream_id: &str) -> ProviderStreamStartParams {
        ProviderStreamStartParams {
            stream_id: stream_id.into(),
            kind: "mock".into(),
            provider_id: "mock".into(),
            base_url: "https://example.invalid/v1".into(),
            credential: None,
            session: SessionId::new(),
            message: MessageId::new(),
            model: "mock-1".into(),
            system: None,
            messages: Vec::new(),
            tools: Vec::new(),
            temperature: None,
            max_output_tokens: None,
            output_limit: None,
            reasoning_effort: None,
            images: true,
            prompt_cache: false,
            headers: BTreeMap::new(),
            compat: json!({}),
            proxy: None,
        }
    }

    #[tokio::test]
    async fn provider_cancels_start_before_ack() {
        for abort in [true, false] {
            let (reader, mut peer) = duplex(8192);
            let (writer, peer_reader) = duplex(8192);
            let client = PluginClient::new(reader, writer);
            let mut lines = BufReader::new(peer_reader).lines();
            let task = tokio::spawn({
                let client = client.clone();
                async move {
                    client
                        .start_provider_stream(
                            make_start("pending"),
                            if abort {
                                Duration::from_secs(5)
                            } else {
                                Duration::from_millis(50)
                            },
                        )
                        .await
                }
            });
            let start: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(start["method"], "provider/stream_start");
            if abort {
                task.abort();
                assert!(task.await.err().unwrap().is_cancelled());
            } else {
                assert!(matches!(
                    task.await.unwrap(),
                    Err(PluginError::Timeout { .. })
                ));
            }
            let cancel: serde_json::Value = serde_json::from_str(
                &tokio::time::timeout(Duration::from_secs(2), lines.next_line())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(cancel["method"], "provider/stream_cancel");
            assert_eq!(cancel["params"]["stream_id"], "pending");
            assert!(
                super::lock(&client.provider_streams)
                    .as_ref()
                    .unwrap()
                    .is_empty()
            );
            peer.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn provider_rejects_entire_batch_and_isolates_failed_stream() {
        for mode in ["variant", "session", "message", "overflow"] {
            let (reader, mut peer) = duplex(65536);
            let (writer, peer_reader) = duplex(65536);
            let client = PluginClient::new(reader, writer);
            let mut lines = BufReader::new(peer_reader).lines();
            let start = make_start("failed");
            let event = json!({"type":"text_end", "part":PartId::new(), "session":start.session, "message":start.message});
            let requests = async {
                tokio::join!(
                    client.start_provider_stream(start, Duration::from_secs(2)),
                    client.start_provider_stream(make_start("sibling"), Duration::from_secs(2))
                )
            };
            let ack = async {
                for _ in 0..2 {
                    let req: serde_json::Value =
                        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                    let ack = json!({"jsonrpc":"2.0","id":req["id"],"result":{"ok":true}});
                    peer.write_all(format!("{ack}\n").as_bytes()).await.unwrap();
                }
            };
            let ((failed, sibling), ()) = tokio::join!(requests, ack);
            let (mut failed, mut sibling) = (failed.unwrap(), sibling.unwrap());
            let mut bad = event.clone();
            match mode {
                "variant" => bad = json!({"type":"session_unarchived", "session":event["session"]}),
                "session" => bad["session"] = json!(SessionId::new()),
                "message" => bad["message"] = json!(MessageId::new()),
                _ => {}
            }
            let count = if mode == "overflow" {
                super::STREAM_BATCH_LIMIT + 1
            } else {
                1
            };
            let batch = json!({"jsonrpc":"2.0","method":"provider/stream_event","params":{"stream_id":"failed","events":[event, bad]}});
            for _ in 0..count {
                peer.write_all(format!("{batch}\n").as_bytes())
                    .await
                    .unwrap();
            }
            let end = json!({"jsonrpc":"2.0","method":"provider/stream_end","params":{"stream_id":"sibling","error":null}});
            peer.write_all(format!("{end}\n").as_bytes()).await.unwrap();
            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(2), sibling.recv())
                    .await
                    .unwrap(),
                Some(ProviderStreamFrame::End(None))
            ));
            let cancel: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(cancel["method"], "provider/stream_cancel");
            assert_eq!(cancel["params"]["stream_id"], "failed");
            for _ in 1..count {
                assert!(matches!(
                    failed.recv().await,
                    Some(ProviderStreamFrame::Events(_))
                ));
            }
            assert!(
                matches!(failed.recv().await, Some(ProviderStreamFrame::End(Some(e))) if e.message.contains(match mode {"overflow" => "overflow", "variant" => "invalid", _ => "mismatch"}))
            );
            assert!(failed.recv().await.is_none());
        }
    }

    #[tokio::test]
    async fn provider_stream_multiplexing_cancel_large_frame_and_close() {
        use crate::plugin::messages::{
            METHOD_PROVIDER_STREAM_CANCEL, METHOD_PROVIDER_STREAM_END,
            METHOD_PROVIDER_STREAM_EVENT, METHOD_PROVIDER_STREAM_START, ProviderWireError,
            ProviderWireErrorKind,
        };

        // 1. Concurrent multiplexing + >1 MiB notification frame + structured RPC error data.
        let (client_write, server_read) = duplex(64 * 1024);
        let (mut server_write, client_read) = duplex(64 * 1024);
        let client = PluginClient::new_with_protocol(client_read, client_write, true);
        let mut lines = BufReader::new(server_read).lines();

        let s1_params = make_start("s1");
        let s2_params = make_start("s2");
        let (s1_sess, s1_msg, s1_part) = (s1_params.session, s1_params.message, PartId::new());
        let (s2_sess, s2_msg, s2_part) = (s2_params.session, s2_params.message, PartId::new());

        let big_delta = "x".repeat(1_300_000);
        let big_delta_clone = big_delta.clone();
        let server = tokio::spawn(async move {
            let mut started = Vec::new();
            for _ in 0..2 {
                let req: serde_json::Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(req["method"], METHOD_PROVIDER_STREAM_START);
                started.push((
                    req["id"].as_u64().unwrap(),
                    req["params"]["stream_id"].as_str().unwrap().to_owned(),
                ));
            }
            for (id, _) in &started {
                let rep = json!({"jsonrpc":"2.0","id":id,"result":{"ok":true}});
                server_write
                    .write_all(format!("{rep}\n").as_bytes())
                    .await
                    .unwrap();
            }
            let ev_s1_a = Event::TextDelta {
                session: s1_sess,
                message: s1_msg,
                part: s1_part,
                delta: big_delta_clone,
            };
            let ev_s2 = Event::TextDelta {
                session: s2_sess,
                message: s2_msg,
                part: s2_part,
                delta: "second".into(),
            };
            for notif in [
                json!({"jsonrpc":"2.0","method":METHOD_PROVIDER_STREAM_EVENT,"params":{"stream_id":"s2","events":[ev_s2]}}),
                json!({"jsonrpc":"2.0","method":METHOD_PROVIDER_STREAM_EVENT,"params":{"stream_id":"s1","events":[ev_s1_a]}}),
                json!({"jsonrpc":"2.0","method":METHOD_PROVIDER_STREAM_END,"params":{"stream_id":"s1","error":null}}),
                json!({"jsonrpc":"2.0","method":METHOD_PROVIDER_STREAM_END,"params":{"stream_id":"s2","error":{"kind":"http_status","status":429,"message":"slow down","retry_after_ms":250}}}),
            ] {
                server_write
                    .write_all(format!("{notif}\n").as_bytes())
                    .await
                    .unwrap();
            }
            // 2. Test start_provider_stream RPC error with structured data.
            let err_req: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let err_rep = json!({
                "jsonrpc": "2.0",
                "id": err_req["id"],
                "error": {
                    "code": -32000,
                    "message": "bad auth",
                    "data": {"kind": "auth_expired", "message": "sign in again"}
                }
            });
            server_write
                .write_all(format!("{err_rep}\n").as_bytes())
                .await
                .unwrap();

            let cancelled: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(cancelled["params"]["stream_id"], "s-err");
            // 3. Test drop-cancel notification.
            let c_req: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(c_req["params"]["stream_id"], "s-cancel");
            server_write
                .write_all(
                    format!(
                        "{}\n",
                        json!({"jsonrpc":"2.0","id":c_req["id"],"result":{"ok":true}})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let cancel_notif: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(cancel_notif["method"], METHOD_PROVIDER_STREAM_CANCEL);
            assert_eq!(cancel_notif["params"]["stream_id"], "s-cancel");
            assert!(cancel_notif.get("id").is_none());

            // 4. Test transport close fails all active streams.
            for _ in 0..2 {
                let req: serde_json::Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                server_write
                    .write_all(
                        format!(
                            "{}\n",
                            json!({"jsonrpc":"2.0","id":req["id"],"result":{"ok":true}})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
            drop(server_write);
        });

        let (h1, h2) = tokio::join!(
            client.start_provider_stream(s1_params, Duration::from_secs(5)),
            client.start_provider_stream(s2_params, Duration::from_secs(5)),
        );
        let (mut h1, mut h2) = (h1.unwrap(), h2.unwrap());
        match h1.recv().await.unwrap() {
            ProviderStreamFrame::Events(evs) => {
                assert_eq!(evs.len(), 1);
                match &evs[0] {
                    Event::TextDelta { delta, .. } => assert_eq!(delta.len(), big_delta.len()),
                    other => panic!("unexpected event: {other:?}"),
                }
            }
            other => panic!("unexpected frame: {other:?}"),
        }
        assert!(matches!(
            h1.recv().await,
            Some(ProviderStreamFrame::End(None))
        ));

        match h2.recv().await.unwrap() {
            ProviderStreamFrame::Events(evs) => {
                assert!(matches!(&evs[0], Event::TextDelta { delta, .. } if delta == "second"));
            }
            other => panic!("unexpected frame: {other:?}"),
        }
        match h2.recv().await.unwrap() {
            ProviderStreamFrame::End(Some(ProviderWireError {
                kind: ProviderWireErrorKind::HttpStatus,
                status: Some(429),
                retry_after_ms: Some(250),
                ..
            })) => {}
            other => panic!("unexpected end frame: {other:?}"),
        }

        let err = client
            .start_provider_stream(make_start("s-err"), Duration::from_secs(5))
            .await
            .err()
            .unwrap();
        match err {
            PluginError::Rpc {
                data: Some(data), ..
            } => {
                let wire: ProviderWireError = serde_json::from_value(data).unwrap();
                assert_eq!(wire.kind, ProviderWireErrorKind::AuthExpired);
                assert_eq!(wire.message, "sign in again");
            }
            other => panic!("expected Rpc with data, got {other:?}"),
        }

        let cancel_handle = client
            .start_provider_stream(make_start("s-cancel"), Duration::from_secs(5))
            .await
            .unwrap();
        drop(cancel_handle);

        let mut close_a = client
            .start_provider_stream(make_start("s-close-a"), Duration::from_secs(5))
            .await
            .unwrap();
        let mut close_b = client
            .start_provider_stream(make_start("s-close-b"), Duration::from_secs(5))
            .await
            .unwrap();
        server.await.unwrap();
        assert!(matches!(
            close_a.recv().await,
            Some(ProviderStreamFrame::Closed(_))
        ));
        assert!(matches!(
            close_b.recv().await,
            Some(ProviderStreamFrame::Closed(_))
        ));
        client.shutdown().await;
    }

    #[tokio::test]
    async fn oversized_provider_notification_closes_transport_and_fails_active_stream() {
        use crate::plugin::messages::{
            METHOD_PROVIDER_STREAM_END, METHOD_PROVIDER_STREAM_EVENT, METHOD_PROVIDER_STREAM_START,
            PROVIDER_NOTIFICATION_FRAME_BYTES,
        };
        let (client_side, server_side) = duplex(128 * 1024);
        let (cr, cw) = tokio::io::split(client_side);
        let (sr, mut sw) = tokio::io::split(server_side);
        let client = PluginClient::new(cr, cw);
        let session = SessionId::new();
        let message = MessageId::new();

        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(sr).lines();
            let req: serde_json::Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(req["method"], METHOD_PROVIDER_STREAM_START);
            sw.write_all(
                format!(
                    "{}\n",
                    json!({"jsonrpc":"2.0","id":req["id"],"result":{"ok":true}})
                )
                .as_bytes(),
            )
            .await
            .unwrap();

            // Emit an oversized `provider/stream_event` notification (> PROVIDER_NOTIFICATION_FRAME_BYTES)
            // followed by a normal `provider/stream_end` (error: null).
            // The host MUST fail the active stream explicitly rather than silently dropping the
            // oversized delta and treating stream_end as a successful completion.
            let huge_delta = "x".repeat(PROVIDER_NOTIFICATION_FRAME_BYTES + 1024);
            let oversized = json!({
                "jsonrpc": "2.0",
                "method": METHOD_PROVIDER_STREAM_EVENT,
                "params": {
                    "stream_id": "s-oversize",
                    "events": [Event::TextDelta { session, message, part: PartId::new(), delta: huge_delta }]
                }
            });
            let _ = sw.write_all(format!("{oversized}\n").as_bytes()).await;
            let end = json!({
                "jsonrpc": "2.0",
                "method": METHOD_PROVIDER_STREAM_END,
                "params": { "stream_id": "s-oversize", "error": null }
            });
            let _ = sw.write_all(format!("{end}\n").as_bytes()).await;
            let _ = sw.flush().await;
        });

        let mut handle = client
            .start_provider_stream(
                ProviderStreamStartParams {
                    stream_id: "s-oversize".into(),
                    kind: "anthropic".into(),
                    provider_id: "anthropic".into(),
                    base_url: "https://api.example.invalid/v1".into(),
                    credential: None,
                    session,
                    message,
                    model: "claude-sonnet-4-6".into(),
                    system: None,
                    messages: Vec::new(),
                    tools: Vec::new(),
                    temperature: None,
                    max_output_tokens: None,
                    output_limit: None,
                    reasoning_effort: None,
                    images: false,
                    prompt_cache: false,
                    headers: BTreeMap::new(),
                    compat: json!({}),
                    proxy: None,
                },
                Duration::from_secs(5),
            )
            .await
            .unwrap();

        match handle.recv().await {
            Some(ProviderStreamFrame::Closed(reason)) => {
                assert!(
                    reason.contains("exceeded"),
                    "expected oversized-line close reason, got: {reason}"
                );
            }
            other => panic!(
                "expected ProviderStreamFrame::Closed on oversized notification, got: {other:?}"
            ),
        }
        assert!(
            client.is_closed(),
            "transport must close on unroutable oversized notification"
        );
        server.await.unwrap();
        client.shutdown().await;
    }

    #[tokio::test]
    async fn reverse_bus_requests_accept_string_ids_and_preserve_error_data() {
        use crate::plugin::bus_stream::BusCallScope;
        use crate::plugin::client::BusReverseHandler;
        use crate::plugin::protocol::{JsonRpcError, JsonRpcResponse};
        use crate::tool::call_chain::CallChain;
        use std::sync::Arc;
        use std::time::Duration;
        use tokio_util::sync::CancellationToken;

        struct EchoBus;
        #[async_trait::async_trait]
        impl BusReverseHandler for EchoBus {
            async fn handle_bus(
                &self,
                method: &str,
                params: serde_json::Value,
                scope: Option<BusCallScope>,
                _client: &PluginClient,
            ) -> Result<serde_json::Value, JsonRpcError> {
                if params.get("fail").is_some() {
                    return Err(JsonRpcError {
                        code: -32002,
                        message: "denied".into(),
                        data: Some(json!({ "bus_status": 7, "status_name": "PERMISSION_DENIED" })),
                    });
                }
                Ok(json!({
                    "method": method,
                    "echo": params,
                    "has_scope": scope.is_some(),
                    "bound_session": scope.and_then(|s| s.session),
                }))
            }
        }

        let (client_io, server_io) = duplex(8192);
        let (read, write) = tokio::io::split(client_io);
        let client = PluginClient::new(read, write);
        client.set_bus_handler(Arc::new(EchoBus));
        let (peer_read, mut peer_write) = tokio::io::split(server_io);
        let mut lines = BufReader::new(peer_read).lines();

        let session = hya_domain::domain::SessionId::new();
        let lease = client
            .register_bus_scope(BusCallScope {
                session: Some(session),
                call_chain: CallChain::new(),
                layer: None,
                deadline_mono_ns: 0,
                cancel: CancellationToken::new(),
            })
            .unwrap();
        let token = lease.token().to_owned();

        let requests = format!(
            "{}\n{}\n{}\n",
            json!({"jsonrpc":"2.0","id":"bus:1","method":"bus/invoke","params":{"ok":true,"host_capability":token}}),
            json!({"jsonrpc":"2.0","id":"bus:2","method":"bus/discover","params":{"fail":true}}),
            json!({"jsonrpc":"2.0","id":"bus:3","method":"bus/invoke","params":{"host_capability":"forged-token"}}),
        );
        peer_write.write_all(requests.as_bytes()).await.unwrap();
        peer_write.flush().await.unwrap();

        let mut replies = std::collections::HashMap::new();
        for _ in 0..3 {
            let line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let resp: JsonRpcResponse = serde_json::from_str(&line).unwrap();
            replies.insert(resp.id.as_str().unwrap().to_owned(), resp);
        }
        assert_eq!(replies["bus:1"].result.as_ref().unwrap()["has_scope"], true);
        assert_eq!(
            replies["bus:1"].result.as_ref().unwrap()["bound_session"],
            json!(session)
        );
        let err = replies["bus:2"].error.as_ref().unwrap();
        assert_eq!(err.code, -32002);
        assert_eq!(
            err.data,
            Some(json!({ "bus_status": 7, "status_name": "PERMISSION_DENIED" }))
        );
        let forged = replies["bus:3"].error.as_ref().unwrap();
        assert_eq!(forged.code, -32002);
        assert_eq!(forged.data.as_ref().unwrap()["bus_status"], 7);

        // Once the lease drops, the same token must be rejected.
        drop(lease);
        let expired_req = format!(
            "{}\n",
            json!({"jsonrpc":"2.0","id":"bus:4","method":"bus/invoke","params":{"host_capability":token}})
        );
        peer_write.write_all(expired_req.as_bytes()).await.unwrap();
        peer_write.flush().await.unwrap();
        let line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let resp: JsonRpcResponse = serde_json::from_str(&line).unwrap();
        assert_eq!(resp.id, "bus:4");
        assert_eq!(resp.error.as_ref().unwrap().code, -32002);
        client.shutdown().await;
    }

    #[tokio::test]
    async fn dual_byte_and_frame_credit_allows_64_small_frames_and_bounds_large_bytes() {
        use crate::plugin::bus_stream::{BUS_STREAM_CREDIT_WINDOW, BusStreamEvent, BusStreamFrame};
        use crate::plugin::messages::BusStreamOpenParams;
        use serde_json::Value;
        use std::time::Duration;

        let (client_io, server_io) = duplex(256 * 1024);
        let (read, write) = tokio::io::split(client_io);
        let client = PluginClient::new(read, write);
        let (peer_read, mut peer) = tokio::io::split(server_io);
        let mut lines = BufReader::new(peer_read).lines();

        // Host offers 64 frames / 2048 bytes; child offers 64 frames / 2048 bytes.
        let params = BusStreamOpenParams {
            stream_id: Some("dual".into()),
            mount_point: Some("demo.eval/verify".parse().unwrap()),
            exact: None,
            preferred_provider: None,
            initial_credit: BUS_STREAM_CREDIT_WINDOW,
            initial_byte_credit: Some(2048),
            metadata: Value::Null,
            session: None,
            host_capability: None,
        };
        let (stream, ()) = tokio::join!(
            client.open_bus_stream_scoped(params, None, 1024, Some(2048), Duration::from_secs(5),),
            async {
                let open: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(open["params"]["initial_credit"], 64);
                assert_eq!(open["params"]["initial_byte_credit"], 2048);
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": open["id"],
                    "result": {
                        "stream_id": "dual",
                        "initial_credit": 64,
                        "initial_byte_credit": 2048
                    }
                });
                peer.write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
        );
        let mut stream = stream.unwrap();

        // 1) All 64 small (8-byte) frames send without waiting for any credit replenish.
        for seq in 1..=64u64 {
            let note = json!({
                "jsonrpc": "2.0",
                "method": "bus/stream_frame",
                "params": { "stream_id": "dual", "seq": seq, "payload_base64": "MTIzNDU2Nzg=" }
            });
            peer.write_all(format!("{note}\n").as_bytes())
                .await
                .unwrap();
        }
        peer.flush().await.unwrap();
        for seq in 1..=64u64 {
            let ev = stream.recv().await;
            assert_eq!(
                ev,
                Some(BusStreamEvent::Data(BusStreamFrame {
                    seq,
                    flags: 0,
                    payload: b"12345678".to_vec(),
                }))
            );
        }

        // 2) Host -> child sending 2 x 1024-byte frames succeeds immediately,
        //    and the 3rd blocks on byte credit even though 62 frame credits remain!
        let large = |seq| BusStreamFrame {
            seq,
            flags: 0,
            payload: vec![b'a'; 1024],
        };
        stream.send(&large(1)).await.unwrap();
        stream.send(&large(2)).await.unwrap();
        let blocked = tokio::time::timeout(Duration::from_millis(60), stream.send(&large(3))).await;
        assert!(
            blocked.is_err(),
            "3rd 1024-byte frame must wait on 2048 byte window"
        );

        // Granting byte_credit unblocks the 3rd large frame.
        let grant = json!({
            "jsonrpc": "2.0",
            "method": "bus/stream_credit",
            "params": { "stream_id": "dual", "credit": 1, "byte_credit": 1024 }
        });
        peer.write_all(format!("{grant}\n").as_bytes())
            .await
            .unwrap();
        peer.flush().await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), stream.send(&large(3)))
            .await
            .unwrap()
            .unwrap();
        assert!(client.has_bus_stream("dual"));
        stream.close(0, None);
        assert!(!client.has_bus_stream("dual"));
        client.shutdown().await;
    }

    #[tokio::test]
    async fn bus_stream_flushes_sub_threshold_byte_credit_before_parking_on_empty_queue() {
        use crate::plugin::bus_stream::{BUS_STREAM_CREDIT_WINDOW, BusStreamEvent};
        use hya_plugin_wire::messages::BusStreamOpenParams;
        use serde_json::Value;

        let (client_io, server_io) = duplex(256 * 1024);
        let (read, write) = tokio::io::split(client_io);
        let client = PluginClient::new(read, write);
        let (peer_read, mut peer) = tokio::io::split(server_io);
        let mut lines = BufReader::new(peer_read).lines();

        let params = BusStreamOpenParams {
            stream_id: Some("var-byte".into()),
            mount_point: Some("demo.eval/verify".parse().unwrap()),
            exact: None,
            preferred_provider: None,
            initial_credit: BUS_STREAM_CREDIT_WINDOW,
            initial_byte_credit: Some(4096),
            metadata: Value::Null,
            session: None,
            host_capability: None,
        };
        let (stream, ()) = tokio::join!(
            client.open_bus_stream_scoped(params, None, 4096, Some(4096), Duration::from_secs(5)),
            async {
                let open: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": open["id"],
                    "result": {
                        "stream_id": "var-byte",
                        "initial_credit": 64,
                        "initial_byte_credit": 4096
                    }
                });
                peer.write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
                peer.flush().await.unwrap();
            }
        );
        let mut stream = stream.unwrap();

        // Send a 900-byte Frame 1 (< 4096 / 4 = 1024 threshold).
        let b1 = "A".repeat(1200); // 1200 base64 chars == 900 raw bytes.
        let note1 = json!({
            "jsonrpc": "2.0",
            "method": "bus/stream_frame",
            "params": { "stream_id": "var-byte", "seq": 1, "payload_base64": b1 }
        });
        peer.write_all(format!("{note1}\n").as_bytes())
            .await
            .unwrap();
        peer.flush().await.unwrap();

        let ev1 = stream.recv().await.unwrap();
        assert!(matches!(ev1, BusStreamEvent::Data(ref f) if f.payload.len() == 900));

        // Now recv() for Frame 2 while the inbound queue is empty: it MUST flush
        // credit for the 900 consumed bytes so Frame 2 (3500 bytes <= 4096) can be sent.
        let (ev2, ()) = tokio::join!(stream.recv(), async {
            let line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
                .await
                .expect("receiver must flush pending byte credit before parking")
                .unwrap()
                .unwrap();
            let credit: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(credit["method"], "bus/stream_credit");
            assert_eq!(credit["params"]["stream_id"], "var-byte");
            assert_eq!(credit["params"]["credit"], 1);
            assert_eq!(credit["params"]["byte_credit"], 900);

            // 3500 bytes (1166 * 3 + 2 -> 4667 base64 chars + 1 '=' pad = 4668).
            let b2 = format!("{}=", "Q".repeat(4667));
            let note2 = json!({
                "jsonrpc": "2.0",
                "method": "bus/stream_frame",
                "params": { "stream_id": "var-byte", "seq": 2, "payload_base64": b2 }
            });
            peer.write_all(format!("{note2}\n").as_bytes())
                .await
                .unwrap();
            peer.flush().await.unwrap();
        });
        assert!(matches!(ev2, Some(BusStreamEvent::Data(ref f)) if f.payload.len() == 3500));

        stream.close(0, None);
        client.shutdown().await;
    }

    #[tokio::test]
    async fn call_tool_scoped_cancels_detached_reverse_bus_call_on_completion() {
        use crate::plugin::bus_stream::BusCallScope;
        use crate::plugin::client::{BusReverseHandler, HostCapabilityHandler};
        use crate::plugin::protocol::{JsonRpcError, JsonRpcResponse};
        use crate::tool::call_chain::CallChain;
        use async_trait::async_trait;
        use hya_domain::domain::{SessionId, ToolCallId};
        use serde_json::Value;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        use std::time::Duration;
        use tokio::sync::Notify;
        use tokio_util::sync::CancellationToken;

        struct NoopCap;
        #[async_trait]
        impl HostCapabilityHandler for NoopCap {
            async fn handle(&self, _method: &str, _params: Value) -> Result<Value, JsonRpcError> {
                Ok(Value::Null)
            }
        }

        struct SlowReverseBus {
            started: Arc<Notify>,
            cancelled: Arc<AtomicBool>,
        }
        #[async_trait]
        impl BusReverseHandler for SlowReverseBus {
            async fn handle_bus(
                &self,
                _method: &str,
                _params: Value,
                scope: Option<BusCallScope>,
                _client: &PluginClient,
            ) -> Result<Value, JsonRpcError> {
                let scope = scope.expect("tool reverse bus call must carry scope");
                self.started.notify_one();
                scope.cancel.cancelled().await;
                self.cancelled.store(true, Ordering::SeqCst);
                Err(JsonRpcError {
                    code: -32004,
                    message: "bus call cancelled".into(),
                    data: Some(json!({ "bus_status": 1, "status_name": "CANCELLED" })),
                })
            }
        }

        let (client_io, server_io) = duplex(64 * 1024);
        let (read, write) = tokio::io::split(client_io);
        let client = PluginClient::new(read, write);
        let started = Arc::new(Notify::new());
        let cancelled = Arc::new(AtomicBool::new(false));
        client.set_bus_handler(Arc::new(SlowReverseBus {
            started: Arc::clone(&started),
            cancelled: Arc::clone(&cancelled),
        }));

        let (peer_read, mut peer_write) = tokio::io::split(server_io);
        let mut lines = BufReader::new(peer_read).lines();

        let session = SessionId::new();
        let call_id = ToolCallId::new();
        let parent_cancel = CancellationToken::new();
        let scope = BusCallScope {
            session: Some(session),
            call_chain: CallChain::new(),
            layer: None,
            deadline_mono_ns: 0,
            cancel: parent_cancel.child_token(),
        };

        let (tool_res, reverse_resp) = tokio::join!(
            client.call_tool_scoped(
                "detached_tool",
                session,
                call_id,
                json!({}),
                Some(Arc::new(NoopCap)),
                Some(scope),
                Duration::from_secs(5),
            ),
            async {
                let req_line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                let req: Value = serde_json::from_str(&req_line).unwrap();
                assert_eq!(req["method"], "tool/call");
                let token = req["params"]["host_capability"]
                    .as_str()
                    .expect("tool/call must include host_capability")
                    .to_owned();

                // Launch a detached reverse bus/invoke with the tool's scoped token.
                let bus_req = json!({
                    "jsonrpc": "2.0",
                    "id": "detached:1",
                    "method": "bus/invoke",
                    "params": {
                        "mount_point": "demo.js/slow",
                        "host_capability": token,
                    }
                });
                peer_write
                    .write_all(format!("{bus_req}\n").as_bytes())
                    .await
                    .unwrap();
                peer_write.flush().await.unwrap();

                // Wait until the host accepts the reverse call before finishing tool/call.
                tokio::time::timeout(Duration::from_secs(2), started.notified())
                    .await
                    .expect("reverse bus call should enter handler");

                // Complete tool/call normally while the detached reverse call is still running.
                let tool_reply = json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": { "ok": true, "output": { "finished": true } }
                });
                peer_write
                    .write_all(format!("{tool_reply}\n").as_bytes())
                    .await
                    .unwrap();
                peer_write.flush().await.unwrap();

                // The detached reverse bus call must be cancelled promptly on tool completion.
                let bus_reply_line =
                    tokio::time::timeout(Duration::from_secs(2), lines.next_line())
                        .await
                        .expect("detached reverse bus call must terminate on tool/call completion")
                        .unwrap()
                        .unwrap();
                serde_json::from_str::<JsonRpcResponse>(&bus_reply_line).unwrap()
            }
        );

        let reply = tool_res.expect("tool/call must succeed");
        assert!(reply.ok);
        assert!(
            !parent_cancel.is_cancelled(),
            "parent token must stay uncancelled when only the per-call child token drops"
        );
        assert!(
            cancelled.load(Ordering::SeqCst),
            "detached reverse bus call scope must be cancelled on tool/call completion"
        );
        assert_eq!(reverse_resp.id, "detached:1");
        let err = reverse_resp
            .error
            .expect("detached reverse bus call must fail with CANCELLED");
        assert_eq!(err.code, -32004);
        assert_eq!(err.data.as_ref().unwrap()["bus_status"], 1);
        client.shutdown().await;
    }
}
