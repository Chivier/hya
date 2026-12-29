use hya_domain::domain::tool_error::{FailureKind, ToolFailure};
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, Instant};

use crate::plugin::bus_stream::{
    BusCallLayer, BusCallScope, BusStreamHandle, ProcessBusFrame, current_deadline_mono_ns,
};
use crate::plugin::child_io::{io_tasks, lock};
use crate::plugin::client::{
    BusReverseHandler, ChildGuard, DEFAULT_CALL_TIMEOUT, HostCapabilityHandler, PluginClient,
    ProviderStreamHandle,
};
use crate::plugin::config::{PluginSpec, ProcessLaunch};
use crate::plugin::messages::{
    ApiInfo, ApiRequestParams, ApiRequestResult, BusInvokeParams, BusStreamOpenParams,
    ChatParamsScope, EventNotificationParams, FULL_HISTORY_FRAME_BYTES, HookId, HookName, HostInfo,
    InitializeResult, METHOD_EVENT, PROTOCOL_VERSION, PluginContributionSet, PluginKindWire,
    ProviderKindInfo, ProviderModelsParams, ProviderModelsResult, ProviderOAuthExchangeParams,
    ProviderOAuthRefreshParams, ProviderOAuthResult, ProviderOAuthRevokeParams,
    ProviderOAuthRevokeResult, ProviderOAuthStartParams, ProviderOAuthStartResult,
    ProviderStreamStartParams, ToolCallReply, ToolInfo,
};
use crate::plugin::native_capability::{BundleCapability, SessionUsageReader};
use crate::tool::{Action, Resource, Tool, ToolCtx, ToolError};
use futures::future::BoxFuture;
use hya_domain::domain::{Envelope, SessionId, ToolCallId, ToolName, ToolSchema};
use hya_plugin_wire::PluginError;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;
use tokio_util::task::{TaskTracker, task_tracker::TaskTrackerToken};

const EVENT_QUEUE_CAP: usize = 256;
const EVENT_DROP_WARN_EVERY: u64 = 256;
const MAX_RESTARTS: usize = 3;
const RESTART_WINDOW: Duration = Duration::from_secs(60);

macro_rules! fwd {
    ($($vis:vis fn $name:ident(&$self:ident $(, $a:ident: $at:ty)*) -> $ret:ty { $($body:tt)* })*) => {
        $($vis fn $name(&$self $(, $a: $at)*) -> $ret { $($body)* })*
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginStatus {
    Alive,
    Dead,
    DeclarationDrift,
    Disabled,
}

pub struct PluginHost {
    plugins: Vec<Arc<PluginConn>>,
}
pub type PreparedPlugin = Arc<PluginConn>;
struct LiveClient {
    client: PluginClient,
    guard: ChildGuard,
}

pub struct PluginConn {
    io_tasks: Option<TaskTracker>,
    pub(crate) id: String,
    pub(crate) hooks: HashSet<HookId>,
    pub(crate) contributions: PluginContributionSet,
    canonical_declaration: Arc<[u8]>,
    pub(crate) timeout: Duration,
    spec: PluginSpec,
    host_info: HostInfo,
    live: StdMutex<Option<LiveClient>>,
    connecting: Mutex<()>,
    restarts: Mutex<Vec<Instant>>,
    disabled: AtomicBool,
    stopped: AtomicBool,
    activation_loss: Option<CancellationToken>,
    declaration_drift: AtomicBool,
    tool_observations: StdMutex<TaskTracker>,
    event_tx: mpsc::Sender<Envelope>,
    event_drops: AtomicU64,
    #[cfg(test)]
    event_clones: AtomicU64,
    event_task: StdMutex<Option<tokio::task::JoinHandle<()>>>,
    host_reads: Option<SessionUsageReader>,
    bus_binding: StdMutex<Option<(String, Arc<dyn BusReverseHandler>)>>,
}

impl Drop for PluginConn {
    fn drop(&mut self) {
        if let Some(t) = self
            .event_task
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            t.abort();
        }
        if let Some(l) = self
            .live
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
        {
            l.guard.stop_now();
        }
    }
}

async fn reap(live: Option<LiveClient>, force: bool, ctx: &str) -> Result<(), PluginError> {
    let Some(mut l) = live else {
        return Ok(());
    };
    let res = if force || l.client.is_closed() {
        l.guard.terminate().await
    } else {
        l.guard.shutdown().await
    };
    if let Err(e) = &res
        && !ctx.is_empty()
    {
        tracing::warn!(%e, "{ctx}");
    }
    res.map(drop)
}

macro_rules! forward_provider_request {
    ($($name:ident($params:ty) -> $reply:ty = $method:ident, $limit:ident;)*) => {$(
        pub async fn $name(
            &self,
            params: $params,
            timeout: Duration,
        ) -> Result<$reply, PluginError> {
            self.with_client(|c| async move { c.$name(params, timeout).await })
                .await
        }
    )*};
}

macro_rules! provider_connection {
    ($($name:ident($params:ty) -> $reply:ty = $method:ident, $limit:ident;)*) => {$(
        fn $name(&self, params:$params, timeout: Duration) -> futures::future::BoxFuture<'_,Result<$reply,PluginError>> {
            Box::pin(PluginConn::$name(self,params,timeout))
        }
    )*};
}

impl hya_plugin_wire::ProviderConnection for PluginConn {
    super::client::provider_requests!(provider_connection);

    fn start_provider_stream_ref<'a>(
        &'a self,
        params: &'a ProviderStreamStartParams,
        timeout: Duration,
    ) -> futures::future::BoxFuture<'a, Result<hya_plugin_wire::ProviderStream, PluginError>> {
        Box::pin(async move {
            let handle = PluginConn::start_provider_stream_ref(self, params, timeout).await?;
            Ok(Box::pin(handle) as hya_plugin_wire::ProviderStream)
        })
    }
}

impl PluginConn {
    fwd! {
        pub fn hook_ids(&self) -> impl Iterator<Item = &HookId> { self.hooks.iter() }
        pub fn id(&self) -> &str { &self.id }
        pub fn canonical_declaration(&self) -> &[u8] { &self.canonical_declaration }
        pub fn contributions(&self) -> &PluginContributionSet { &self.contributions }
        pub fn providers(&self) -> &[ProviderKindInfo] { &self.contributions.providers }
        pub fn loss_token(&self) -> Option<CancellationToken> { self.activation_loss.clone() }
        pub fn is_activation(&self) -> bool { self.spec.is_activation() }
        pub fn has_hook(&self, hook: HookName) -> bool { self.hooks.contains(&HookId::Core(hook)) }
        pub fn declares(&self, point: &str) -> bool { self.hooks.contains(&HookId::Declared(point.into())) }
        pub fn track_observation(&self) -> Option<TaskTrackerToken> { let o = lock(&self.tool_observations); (!o.is_closed()).then(|| o.token()) }
        pub fn chat_params_scope(&self) -> ChatParamsScope { self.contributions.hooks.iter().find(|h| h.name == HookName::ChatParams.into()).map_or_else(Default::default, |h| h.scope) }
        fn lock_live(&self) -> std::sync::MutexGuard<'_, Option<LiveClient>> { lock(&self.live) }
        fn close_tool_observations(&self) -> TaskTracker { let o = lock(&self.tool_observations); o.close(); o.clone() }
        fn activation_is_lost(&self) -> bool { !self.stopped.load(Ordering::Relaxed) && self.activation_loss.as_ref().is_some_and(CancellationToken::is_cancelled) }
    }

    #[must_use]
    pub fn tool(self: &Arc<Self>, local: &str, canonical: &str) -> Option<Arc<dyn Tool>> {
        self.contributions
            .tools
            .iter()
            .find(|t| t.name == local)
            .map(|i| bind_tool(Arc::clone(self), i.clone(), canonical))
    }
    #[must_use]
    pub fn tools(self: &Arc<Self>) -> Vec<Arc<dyn Tool>> {
        self.contributions
            .tools
            .iter()
            .map(|t| bind_tool(Arc::clone(self), t.clone(), &t.name))
            .collect()
    }

    pub async fn shutdown(&self) -> Result<(), PluginError> {
        self.close(false).await
    }

    pub async fn call_declared(&self, point: &str, params: Value) -> Result<Value, String> {
        self.call_hook_value(HookId::Declared(point.into()), params)
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn call_hook<P: Serialize, O: DeserializeOwned>(
        &self,
        hook: HookName,
        params: P,
    ) -> Result<O, String> {
        let p = serde_json::to_value(params).map_err(|e| e.to_string())?;
        let r = self
            .call_hook_value(hook, p)
            .await
            .map_err(|e| e.to_string())?;
        serde_json::from_value(r).map_err(|e| e.to_string())
    }

    pub async fn observe_hook(&self, hook: HookName, params: impl Serialize) -> Result<(), String> {
        let client = self
            .lock_live()
            .as_ref()
            .map(|l| l.client.clone())
            .ok_or_else(|| PluginError::Closed.to_string())?;
        let mut p = serde_json::to_value(params).map_err(|e| e.to_string())?;
        let lease = self.hook_bus_lease(&client, &mut p);
        let res = client
            .call_observation(&hook.method(), p, self.timeout)
            .await
            .map(drop)
            .map_err(|e| e.to_string());
        drop(lease);
        res
    }

    pub async fn notify_hook(&self, hook: HookName, params: impl Serialize) {
        if let Ok(v) = serde_json::to_value(params).map_err(|e| tracing::warn!(plugin = %self.id, hook = hook.as_str(), "hook serialize failed: {e}"))
            && let Err(e) = self.call_hook_value(hook, v).await
        {
            tracing::warn!(plugin = %self.id, hook = hook.as_str(), "notification hook failed: {e}");
        }
    }

    async fn close(&self, force: bool) -> Result<(), PluginError> {
        self.stopped.store(true, Ordering::Relaxed);
        let obs = self.close_tool_observations();
        if !force {
            obs.wait().await;
        }
        let _c = self.connecting.lock().await;
        let task = lock(&self.event_task).take();
        if let Some(t) = task {
            t.abort();
            let _ = t.await;
        }
        let live = self.lock_live().take();
        reap(live, force, "").await
    }

    async fn with_client<T, Fut: std::future::Future<Output = Result<T, PluginError>>>(
        &self,
        f: impl FnOnce(PluginClient) -> Fut,
    ) -> Result<T, PluginError> {
        let c = self.ensure_client().await?;
        let res = f(c.clone()).await;
        if res.is_err() && c.is_closed() {
            let _c = self.connecting.lock().await;
            let prev = {
                let mut l = self.lock_live();
                l.as_ref()
                    .is_some_and(|cur| cur.client.same_connection(&c))
                    .then(|| l.take())
                    .flatten()
            };
            let _ = reap(prev, true, "reap closed plugin connection").await;
        }
        res
    }

    /// Attach a reverse `bus/*` dispatcher and canonical provider ID (e.g.
    /// `acme/bundle`) to this process connection and any future restarts.
    pub fn set_bus_handler(&self, provider_id: String, handler: Arc<dyn BusReverseHandler>) {
        *lock(&self.bus_binding) = Some((provider_id, Arc::clone(&handler)));
        if let Some(live) = self.lock_live().as_ref() {
            live.client.set_bus_handler(handler);
        }
    }

    fn hook_bus_lease(
        &self,
        client: &PluginClient,
        params: &mut Value,
    ) -> Option<crate::plugin::bus_stream::BusScopeLease> {
        if !client.has_bus_handler() && !self.spec.has_capabilities() {
            return None;
        }
        let frame = ProcessBusFrame::current();
        let session = frame.as_ref().and_then(|f| f.session).or_else(|| {
            params
                .get("session")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<SessionId>().ok())
        });
        let scope = BusCallScope {
            session,
            call_chain: frame
                .as_ref()
                .map_or_else(Default::default, |f| f.call_chain.clone()),
            layer: None,
            deadline_mono_ns: frame.map_or_else(current_deadline_mono_ns, |f| f.deadline_mono_ns),
            cancel: CancellationToken::new(),
        };
        let lease = client.register_bus_scope(scope).ok()?;
        if let Some(obj) = params.as_object_mut() {
            obj.entry("host_capability".to_owned())
                .or_insert_with(|| Value::String(lease.token().to_owned()));
        }
        Some(lease)
    }

    pub(crate) async fn call_hook_value(
        &self,
        hook: impl Into<HookId>,
        mut params: Value,
    ) -> Result<Value, PluginError> {
        let hook = hook.into();
        let lim = if hook == HookName::ChatParams.into()
            && self.chat_params_scope() == ChatParamsScope::FullHistory
        {
            FULL_HISTORY_FRAME_BYTES
        } else {
            crate::plugin::child_io::codec::MAX_LINE_BYTES
        };
        self.with_client(|c| async move {
            let lease = self.hook_bus_lease(&c, &mut params);
            let res = c
                .call_with_limit(&hook.method(), params, self.timeout, lim)
                .await;
            drop(lease);
            res
        })
        .await
    }

    async fn call_tool(
        &self,
        ctx: &ToolCtx,
        tool: &str,
        session: SessionId,
        call: ToolCallId,
        input: Value,
    ) -> Result<ToolCallReply, PluginError> {
        let cap = self.spec.has_capabilities().then(|| {
            Arc::new(BundleCapability::tool_call(ctx, self.host_reads.clone()))
                as Arc<dyn HostCapabilityHandler>
        });
        let frame = ProcessBusFrame::current();
        let bus_scope = self.spec.has_capabilities().then(|| BusCallScope {
            session: Some(session),
            call_chain: frame
                .as_ref()
                .map_or_else(Default::default, |f| f.call_chain.clone()),
            layer: Some(BusCallLayer::Tool {
                nested: ctx.nested.clone(),
            }),
            deadline_mono_ns: frame.map_or_else(current_deadline_mono_ns, |f| f.deadline_mono_ns),
            cancel: ctx.cancel.child_token(),
        });
        self.with_client(|c| async move {
            c.call_tool_scoped(tool, session, call, input, cap, bus_scope, self.timeout)
                .await
        })
        .await
    }

    super::client::provider_requests!(forward_provider_request);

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
        self.with_client(|c| async move { c.start_provider_stream_ref(params, timeout).await })
            .await
    }

    pub async fn cancel_provider_stream(&self, stream_id: &str) -> Result<(), PluginError> {
        let client = self
            .lock_live()
            .as_ref()
            .map(|l| l.client.clone())
            .ok_or(PluginError::Closed)?;
        client.cancel_provider_stream(stream_id).await
    }

    /// Invoke a bus mount point or typed contract on this process with a
    /// scoped `host_capability` token bound for the call duration.
    pub async fn bus_invoke(
        &self,
        params: BusInvokeParams,
        scope: BusCallScope,
        timeout: Duration,
    ) -> Result<Value, PluginError> {
        self.with_client(|c| async move { c.bus_invoke_scoped(params, scope, timeout).await })
            .await
    }

    /// Ask this process to accept a bus stream. The stream ends with the
    /// connection that accepted it.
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

    /// Ask this process to accept a bus stream with a scoped `host_capability`
    /// token (kept alive for the full stream lifetime) and dual frame + byte
    /// flow control.
    pub async fn open_bus_stream_scoped(
        &self,
        params: BusStreamOpenParams,
        scope: Option<BusCallScope>,
        record_bytes: usize,
        byte_window: Option<u64>,
        timeout: Duration,
    ) -> Result<BusStreamHandle, PluginError> {
        self.with_client(|c| async move {
            c.open_bus_stream_scoped(params, scope, record_bytes, byte_window, timeout)
                .await
        })
        .await
    }

    async fn request_api(&self, req: ApiRequestParams) -> Result<ApiRequestResult, PluginError> {
        if !self.spec.has_capabilities() {
            return Err(PluginError::Json(
                "only bundle processes serve API endpoints".into(),
            ));
        }
        let cap = Arc::new(BundleCapability::api(
            &req.api,
            req.session,
            req.call,
            self.host_reads.clone(),
        ));
        let frame = ProcessBusFrame::current();
        let provider_id = lock(&self.bus_binding).as_ref().map(|(id, _)| id.clone());
        let (layer, session, call_chain, deadline_mono_ns) = match frame {
            Some(f) => {
                let matched = match (&f.api_layer, provider_id.as_deref()) {
                    (Some((id, layer)), Some(own)) if id == own => Some(layer.clone()),
                    _ => None,
                };
                let session = if matched.is_some() {
                    req.session.or(f.session)
                } else {
                    req.session
                };
                (matched, session, f.call_chain, f.deadline_mono_ns)
            }
            None => (
                None,
                req.session,
                Default::default(),
                current_deadline_mono_ns(),
            ),
        };
        let bus_scope = Some(BusCallScope {
            session,
            call_chain,
            layer,
            deadline_mono_ns,
            cancel: CancellationToken::new(),
        });
        self.with_client(|c| async move {
            c.request_api_scoped(req, cap, bus_scope, self.timeout)
                .await
        })
        .await
    }

    async fn status(&self) -> PluginStatus {
        if self.disabled.load(Ordering::Relaxed) {
            PluginStatus::Disabled
        } else if self.declaration_drift.load(Ordering::Relaxed) {
            PluginStatus::DeclarationDrift
        } else if self
            .lock_live()
            .as_ref()
            .is_some_and(|l| !l.client.is_closed())
        {
            PluginStatus::Alive
        } else {
            PluginStatus::Dead
        }
    }

    async fn ensure_client(&self) -> Result<PluginClient, PluginError> {
        let _c = self.connecting.lock().await;
        if self.disabled.load(Ordering::Relaxed) {
            return Err(PluginError::Disabled);
        }
        if self.declaration_drift.load(Ordering::Relaxed) {
            return Err(PluginError::DeclarationDrift {
                plugin: self.id.clone(),
            });
        }
        let prev = {
            let mut l = self.lock_live();
            if self.stopped.load(Ordering::Relaxed) {
                return Err(PluginError::Closed);
            }
            if let Some(cur) = l.as_ref()
                && !cur.client.is_closed()
            {
                return Ok(cur.client.clone());
            }
            l.take()
        };
        let _ = reap(prev, true, "reap previous plugin connection").await;
        if self.spec.is_activation() {
            return Err(PluginError::Closed);
        }
        {
            let (mut r, now) = (self.restarts.lock().await, Instant::now());
            r.retain(|t| now.duration_since(*t) < RESTART_WINDOW);
            if r.len() >= MAX_RESTARTS {
                self.disabled.store(true, Ordering::Relaxed);
                tracing::warn!(plugin = %self.id, "plugin disabled after exceeding restart budget");
                return Err(PluginError::Disabled);
            }
            r.push(now);
        }
        let (mut started, init) = io_tasks::scope(
            self.io_tasks.clone(),
            start_client(&self.spec, &self.host_info),
        )
        .await?;
        if canonical_initialize(&init)?.as_slice() != self.canonical_declaration.as_ref() {
            self.declaration_drift.store(true, Ordering::Relaxed);
            let _ = started.guard.shutdown().await;
            return Err(PluginError::DeclarationDrift {
                plugin: self.id.clone(),
            });
        }
        if self.stopped.load(Ordering::Relaxed) {
            let _ = started.guard.terminate().await;
            return Err(PluginError::Closed);
        }
        if let Some((_, handler)) = lock(&self.bus_binding).as_ref() {
            started.client.set_bus_handler(Arc::clone(handler));
        }
        let client = started.client.clone();
        *self.lock_live() = Some(started);
        Ok(client)
    }

    fn enqueue_event(&self, envelope: &Envelope) {
        if let Ok(permit) = self.event_tx.try_reserve() {
            #[cfg(test)]
            self.event_clones.fetch_add(1, Ordering::Relaxed);
            permit.send(envelope.clone());
        } else if (self.event_drops.fetch_add(1, Ordering::Relaxed) + 1) % EVENT_DROP_WARN_EVERY
            == 1
        {
            tracing::warn!(plugin = %self.id, "event backpressure; dropping notification");
        }
    }
}

struct PluginTool(Arc<PluginConn>, String, ToolSchema);

fn bind_tool(conn: Arc<PluginConn>, info: ToolInfo, name: &str) -> Arc<dyn Tool> {
    Arc::new(PluginTool(
        conn,
        info.name,
        ToolSchema {
            name: ToolName::new(name),
            description: info.description,
            input_schema: info.input_schema,
            output_schema: None,
        },
    ))
}

fn tool_error(e: PluginError) -> ToolError {
    match e {
        PluginError::Timeout { .. } => {
            ToolFailure::new(FailureKind::Timeout, "TOOL_TIMEOUT", e.to_string()).into()
        }
        PluginError::Overloaded => {
            ToolFailure::new(FailureKind::Overloaded, "PLUGIN_OVERLOADED", e.to_string()).into()
        }
        PluginError::Io(m) => ToolFailure::new(FailureKind::Io, "PLUGIN_IO_ERROR", m).into(),
        PluginError::Json(m) => {
            ToolFailure::new(FailureKind::Execution, "PLUGIN_INVALID_RESPONSE", m).into()
        }
        _ => ToolFailure::new(FailureKind::Execution, "PLUGIN_CALL_FAILED", e.to_string()).into(),
    }
}

impl Tool for PluginTool {
    fn name(&self) -> &str {
        self.2.name.as_str()
    }
    fn schema(&self) -> ToolSchema {
        self.2.clone()
    }
    fn ready(&self) -> BoxFuture<'_, Result<(), ToolError>> {
        Box::pin(async move { self.0.ensure_client().await.map(drop).map_err(tool_error) })
    }
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            let act = self.0.is_activation();
            if act && ctx.cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let session = ctx.session.ok_or_else(|| {
                ToolError::Other(
                    if act {
                        "bundle sidecar tool requires a session"
                    } else {
                        "plugin tool requires a session"
                    }
                    .into(),
                )
            })?;
            if act {
                ctx.permission
                    .assert(Action::Tool, Resource::Tool(self.name().into()))
                    .await?;
            }
            let call = if act {
                ctx.operation.source_tool_call_id()
            } else {
                ToolCallId::new()
            };
            let req = self.0.call_tool(ctx, &self.1, session, call, input);
            let res = if act {
                tokio::select! { _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled), r = req => r }
            } else {
                req.await
            };
            let reply = res.map_err(|e| {
                if act && self.0.activation_is_lost() {
                    ctx.cancel.cancel();
                    ToolError::Cancelled
                } else {
                    tool_error(e)
                }
            })?;
            if !reply.ok {
                let message = reply
                    .output
                    .pointer("/error/message")
                    .or_else(|| reply.output.get("message"))
                    .and_then(Value::as_str)
                    .or_else(|| reply.output.as_str())
                    .map_or_else(|| reply.output.to_string(), str::to_owned);
                return Err(
                    ToolFailure::new(FailureKind::Execution, "PLUGIN_TOOL_ERROR", message).into(),
                );
            }
            Ok(reply.output)
        })
    }
}

async fn connect_one(
    spec: PluginSpec,
    host: HostInfo,
    host_reads: Option<SessionUsageReader>,
) -> Result<Arc<PluginConn>, PluginError> {
    let timeout = spec
        .timeout_ms
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_CALL_TIMEOUT);
    let (live, init) = start_client(&spec, &host).await?;
    let canonical_declaration = Arc::<[u8]>::from(canonical_initialize(&init)?);
    let hooks: HashSet<_> = init
        .contributions
        .hooks
        .iter()
        .map(|h| h.name.clone())
        .collect();
    let has_event = hooks.contains(&HookId::Core(HookName::Event));
    let (event_tx, mut event_rx) = mpsc::channel(EVENT_QUEUE_CAP);
    let conn = Arc::new(PluginConn {
        io_tasks: io_tasks::current(),
        id: spec.id.clone(),
        hooks,
        contributions: init.contributions,
        canonical_declaration,
        timeout,
        host_reads: spec.has_capabilities().then_some(host_reads).flatten(),
        activation_loss: spec.is_activation().then(|| live.client.closed_token()),
        spec,
        host_info: host,
        live: StdMutex::new(Some(live)),
        connecting: Mutex::new(()),
        restarts: Mutex::new(Vec::new()),
        disabled: AtomicBool::new(false),
        stopped: AtomicBool::new(false),
        declaration_drift: AtomicBool::new(false),
        tool_observations: Default::default(),
        event_tx,
        event_drops: AtomicU64::new(0),
        #[cfg(test)]
        event_clones: AtomicU64::new(0),
        event_task: StdMutex::new(None),
        bus_binding: StdMutex::new(None),
    });
    if has_event {
        let weak: Weak<PluginConn> = Arc::downgrade(&conn);
        *lock(&conn.event_task) = Some(io_tasks::spawn(async move {
            while let Some(envelope) = event_rx.recv().await {
                let Some(conn) = weak.upgrade() else {
                    break;
                };
                let live = conn.lock_live().as_ref().map(|l| l.client.clone());
                drop(conn);
                // No live client during a reap or restart window: drop this envelope only.
                let Some(c) = live else {
                    continue;
                };
                if let Ok(p) = serde_json::to_value(EventNotificationParams { envelope }) {
                    let _ = c.notify(METHOD_EVENT, p).await;
                }
            }
        }));
    }
    Ok(conn)
}

async fn start_client(
    spec: &PluginSpec,
    host: &HostInfo,
) -> Result<(LiveClient, InitializeResult), PluginError> {
    let mut env = spec.env.clone();
    if !spec.config.is_empty() {
        env.insert(
            "HYA_PLUGIN_CONFIG_JSON".into(),
            serde_json::to_string(&spec.config).map_err(|e| PluginError::Json(e.to_string()))?,
        );
    }
    let (cwd, bundle, act) = match &spec.launch {
        ProcessLaunch::Config => (None, false, None),
        ProcessLaunch::Project(r) => (Some(r.as_path()), false, None),
        ProcessLaunch::Bundle { root, activation } => {
            (Some(root.as_path()), true, activation.clone())
        }
    };
    let (client, mut guard) = PluginClient::spawn(
        &spec.command,
        cwd,
        (!env.is_empty()).then_some(&env),
        bundle,
    )?;
    let init = client.initialize(host.clone(), act).await.and_then(|init| {
        if init.protocol_version != PROTOCOL_VERSION {
            return Err(PluginError::ProtocolMismatch {
                expected: PROTOCOL_VERSION,
                got: init.protocol_version,
            });
        }
        if !spec.is_activation() && init.plugin.id != spec.id {
            return Err(PluginError::IdentityMismatch {
                expected: spec.id.clone(),
                got: init.plugin.id.clone(),
            });
        }
        if spec.is_activation() && init.plugin.kind != PluginKindWire::Bun {
            return Err(PluginError::Json(
                "bundle sidecar initialize declaration is incompatible".into(),
            ));
        }
        init.contributions.validate(&spec.id)?;
        Ok(init)
    });
    match init {
        Ok(init) => Ok((LiveClient { client, guard }, init)),
        Err(e) => {
            let _ = guard.terminate().await;
            Err(e)
        }
    }
}

fn canonical_initialize(init: &InitializeResult) -> Result<Vec<u8>, PluginError> {
    let mut val =
        canonical_json(&serde_json::to_value(init).map_err(|e| PluginError::Json(e.to_string()))?);
    if let Value::Object(ref mut o) = val {
        for k in ["hooks", "tools", "skills", "apis", "providers"] {
            if let Some(Value::Array(arr)) = o.get_mut(k) {
                arr.sort_by_cached_key(Value::to_string);
            }
        }
    }
    serde_json::to_vec(&val).map_err(|e| PluginError::Json(e.to_string()))
}

fn canonical_json(v: &Value) -> Value {
    match v {
        Value::Object(o) => {
            let mut e: Vec<_> = o.iter().collect();
            e.sort_by_key(|(k, _)| *k);
            Value::Object(
                e.into_iter()
                    .map(|(k, v)| (k.clone(), canonical_json(v)))
                    .collect(),
            )
        }
        Value::Array(a) => Value::Array(a.iter().map(canonical_json).collect()),
        s => s.clone(),
    }
}

impl PluginHost {
    fwd! {
        pub fn is_empty(&self) -> bool { self.plugins.is_empty() }
        pub fn len(&self) -> usize { self.plugins.len() }
        pub fn is_healthy(&self) -> bool { self.plugins.iter().all(|c| !c.stopped.load(Ordering::Relaxed) && c.activation_loss.as_ref().is_none_or(|t| !t.is_cancelled())) }
        pub fn declared_apis(&self) -> Vec<ApiInfo> { self.plugins.iter().flat_map(|c| c.contributions.apis.iter().cloned()).collect() }
        pub fn declared_providers(&self) -> Vec<ProviderKindInfo> { self.plugins.iter().flat_map(|c| c.contributions.providers.iter().cloned()).collect() }
        pub fn providers(&self) -> Vec<(Arc<PluginConn>, ProviderKindInfo)> { self.plugins.iter().flat_map(|c| c.contributions.providers.iter().cloned().map(|p| (Arc::clone(c), p))).collect() }
        pub fn contributions(&self) -> Vec<(&str, &PluginContributionSet)> { self.plugins.iter().map(|c| (c.id.as_str(), &c.contributions)).collect() }
        pub fn tools(&self) -> Vec<Arc<dyn Tool>> { self.plugins.iter().flat_map(PluginConn::tools).collect() }
        pub fn prepared_plugins(&self) -> Vec<PreparedPlugin> { self.plugins.clone() }
        pub fn plugins(&self) -> &[Arc<PluginConn>] { &self.plugins }
    }

    /// Attach a reverse `bus/*` dispatcher to every process connection in this host.
    pub fn set_bus_handler(&self, provider_id: &str, handler: Arc<dyn BusReverseHandler>) {
        for c in &self.plugins {
            c.set_bus_handler(provider_id.to_owned(), Arc::clone(&handler));
        }
    }

    /// Whether a process will not be started again: its restart budget is spent
    /// or its declaration changed.
    #[must_use]
    pub fn is_disabled(&self) -> bool {
        self.plugins.iter().any(|c| {
            c.disabled.load(Ordering::Relaxed) || c.declaration_drift.load(Ordering::Relaxed)
        })
    }
    pub fn stop_now(&self) {
        for c in &self.plugins {
            c.stopped.store(true, Ordering::Relaxed);
            c.close_tool_observations();
            if let Some(t) = lock(&c.event_task).as_ref() {
                t.abort();
            }
            if let Some(l) = c.lock_live().as_mut() {
                l.guard.stop_now();
            }
        }
    }
    pub async fn shutdown(&self) -> Result<(), PluginError> {
        self.stop(false).await
    }
    pub async fn terminate(&self) -> Result<(), PluginError> {
        self.stop(true).await
    }
    async fn stop(&self, force: bool) -> Result<(), PluginError> {
        let mut first = None;
        for c in &self.plugins {
            if let Err(e) = c.close(force).await {
                first.get_or_insert(e);
            }
        }
        first.map_or(Ok(()), Err)
    }
    pub async fn connect(
        spec: PluginSpec,
        host: HostInfo,
        reads: Option<SessionUsageReader>,
    ) -> Result<Self, PluginError> {
        Ok(Self {
            plugins: vec![connect_one(spec, host, reads).await?],
        })
    }
    pub async fn connect_all(specs: Vec<PluginSpec>, host: HostInfo) -> Self {
        Self::connect_all_observed(specs, host).await.0
    }
    pub async fn connect_all_observed(
        specs: Vec<PluginSpec>,
        host: HostInfo,
    ) -> (Self, BTreeMap<String, PluginError>) {
        let mut set = tokio::task::JoinSet::new();
        for (idx, spec) in specs.into_iter().enumerate() {
            let (host, id) = (host.clone(), spec.id.clone());
            set.spawn(io_tasks::scope(io_tasks::current(), async move {
                (idx, id, connect_one(spec, host, None).await)
            }));
        }
        let (mut ok, mut fail) = (Vec::new(), BTreeMap::new());
        while let Some(j) = set.join_next().await {
            match j {
                Ok((idx, _, Ok(c))) => ok.push((idx, c)),
                Ok((idx, id, Err(e))) => {
                    tracing::warn!(%e, idx, "plugin unavailable");
                    fail.insert(id, e);
                }
                Err(e) => tracing::warn!(%e, "plugin connect task failed"),
            }
        }
        ok.sort_by_key(|(idx, _)| *idx);
        (
            Self {
                plugins: ok.into_iter().map(|(_, c)| c).collect(),
            },
            fail,
        )
    }
    pub async fn plugin_status(&self, id: &str) -> Option<PluginStatus> {
        for c in &self.plugins {
            if c.id == id {
                return Some(c.status().await);
            }
        }
        None
    }
    pub fn fan_out_event(&self, envelope: &Envelope) {
        for c in &self.plugins {
            if c.has_hook(HookName::Event) {
                c.enqueue_event(envelope);
            }
        }
    }
    pub async fn request_api(&self, request: ApiRequestParams) -> Result<ApiRequestResult, String> {
        let conn = self
            .plugins
            .iter()
            .find(|c| {
                c.spec.has_capabilities()
                    && c.contributions.apis.iter().any(|a| a.name == request.api)
            })
            .ok_or_else(|| format!("no bundle process declares API endpoint `{}`", request.api))?;
        conn.request_api(request).await.map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::future::{Future, poll_fn};
    use std::task::Poll;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    use serde_json::json;

    use super::canonical_initialize;
    use crate::plugin::messages::{
        HookName, HookRegistration, InitializeResult, PROTOCOL_VERSION, PluginContributionSet,
        PluginInfo, PluginKindWire, ToolInfo,
    };

    async fn control(listener: &TcpListener, mode: &str) -> BufReader<TcpStream> {
        let (mut socket, _) = listener.accept().await.unwrap();
        socket
            .write_all(format!("{mode}\n").as_bytes())
            .await
            .unwrap();
        BufReader::new(socket)
    }

    async fn controlled_connection(
        timeout_ms: u64,
    ) -> (
        std::sync::Arc<super::PluginConn>,
        TcpListener,
        BufReader<TcpStream>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let script = r#"
import json, socket, sys, os, threading
control = socket.create_connection(('127.0.0.1', int(sys.argv[1]))).makefile('rw')
mode = control.readline().strip()
threading.Thread(target=lambda: (control.readline(), os._exit(1)), daemon=True).start()
for line in sys.stdin:
    req = json.loads(line)
    if req.get('method') == 'initialize':
        result = {'protocol_version': 1, 'plugin': {'id': 'controlled', 'version': '1', 'kind': 'rust'}, 'hooks': [{'name': 'tool.execute.before'}]}
    elif req.get('method') == 'shutdown' and not req.get('params', {}).get('hold'):
        print(json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': {}}), flush=True)
        break
    elif mode == 'hold' and not req.get('params', {}).get('ready'):
        control.write('call\n')
        control.flush()
        continue
    else:
        result = {}
    print(json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': result}), flush=True)
"#;
        let spec = crate::plugin::config::PluginSpec {
            id: "controlled".into(),
            kind: PluginKindWire::Rust,
            command: vec![
                "python3".into(),
                "-c".into(),
                script.into(),
                listener.local_addr().unwrap().port().to_string(),
            ],
            timeout_ms: Some(timeout_ms),
            env: Default::default(),
            config: Default::default(),
            plugin_dir: None,
            launch: crate::plugin::config::ProcessLaunch::Bundle {
                root: std::env::current_dir().unwrap(),
                activation: None,
            },
        };
        let (conn, control) = tokio::join!(
            super::connect_one(
                spec,
                crate::plugin::messages::HostInfo {
                    name: "test".into(),
                    version: "1".into()
                },
                None
            ),
            control(&listener, "hold"),
        );
        (conn.unwrap(), listener, control)
    }

    async fn full_event_queue_skips_clones_and_worker_joins_on_shutdown() {
        let spec = crate::plugin::config::PluginSpec {
            id: "events".into(), kind: PluginKindWire::Rust,
            command: vec!["python3".into(), "-c".into(), r#"
import json,sys
for line in sys.stdin:
 r=json.loads(line)
 if 'id' not in r: continue
 if r['method']=='initialize':
  result={'protocol_version':1,'plugin':{'id':'events','version':'1','kind':'rust'},'hooks':[{'name':'event'}]}
 else: result={}
 print(json.dumps({'jsonrpc':'2.0','id':r['id'],'result':result}),flush=True)
"#.into()],
            timeout_ms: Some(1000), env: Default::default(), config: Default::default(), plugin_dir: None, launch: Default::default(),
        };
        let conn = super::connect_one(
            spec,
            crate::plugin::messages::HostInfo {
                name: "test".into(),
                version: "1".into(),
            },
            None,
        )
        .await
        .unwrap();
        let envelope = hya_domain::domain::Envelope {
            seq: hya_domain::domain::EventSeq(0),
            ts_millis: 0,
            event: hya_domain::domain::Event::SessionTitled {
                session: hya_domain::domain::SessionId::new(),
                title: "queued".into(),
            },
        };
        // The drain task cannot run during this burst on the current-thread runtime.
        for _ in 0..super::EVENT_QUEUE_CAP + 16 {
            conn.enqueue_event(&envelope);
        }
        assert_eq!(conn.event_tx.capacity(), 0);
        assert_eq!(
            conn.event_clones.load(std::sync::atomic::Ordering::Relaxed),
            super::EVENT_QUEUE_CAP as u64
        );
        assert_eq!(
            conn.event_drops.load(std::sync::atomic::Ordering::Relaxed),
            16
        );

        let event = conn
            .event_task
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .abort_handle();
        let retained = conn.clone();
        let host = super::PluginHost {
            plugins: vec![conn.clone()],
        };
        host.stop_now();
        tokio::time::timeout(std::time::Duration::from_secs(5), host.shutdown())
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), retained.shutdown())
            .await
            .unwrap()
            .unwrap();
        assert!(event.is_finished());
        assert!(conn.lock_live().is_none());
        tokio::time::timeout(std::time::Duration::from_secs(5), retained.shutdown())
            .await
            .unwrap()
            .unwrap();
    }

    async fn event_delivery_survives_plugin_restart() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("events.log");
        let spec = crate::plugin::config::PluginSpec {
            id: "events".into(), kind: PluginKindWire::Rust,
            command: vec!["python3".into(), "-c".into(), r#"
import json,os,sys
for line in sys.stdin:
 r=json.loads(line)
 if 'id' not in r:
  if r['method']=='event': open(sys.argv[1],'a').write(json.dumps(r)+'\n')
  continue
 if r['method']=='initialize':
  result={'protocol_version':1,'plugin':{'id':'events','version':'1','kind':'rust'},'hooks':[{'name':'event'},{'name':'tool.execute.before'}]}
 elif r['params'].get('crash'): os._exit(1)
 else: result={}
 print(json.dumps({'jsonrpc':'2.0','id':r['id'],'result':result}),flush=True)
"#.into(), log.to_string_lossy().into_owned()],
            timeout_ms: Some(2000), env: Default::default(), config: Default::default(), plugin_dir: None, launch: Default::default(),
        };
        let conn = super::connect_one(
            spec,
            crate::plugin::messages::HostInfo {
                name: "test".into(),
                version: "1".into(),
            },
            None,
        )
        .await
        .unwrap();
        let envelope = |title: &str| hya_domain::domain::Envelope {
            seq: hya_domain::domain::EventSeq(0),
            ts_millis: 0,
            event: hya_domain::domain::Event::SessionTitled {
                session: hya_domain::domain::SessionId::new(),
                title: title.into(),
            },
        };
        let delivered = async |title: &str| {
            for _ in 0..40 {
                if std::fs::read_to_string(&log).is_ok_and(|l| l.contains(title)) {
                    return true;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            false
        };
        assert!(
            conn.call_hook_value(HookName::ToolExecuteBefore, json!({"crash": true}))
                .await
                .is_err()
        );
        assert!(conn.lock_live().is_none());
        conn.enqueue_event(&envelope("while-down"));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        conn.call_hook_value(HookName::ToolExecuteBefore, json!({}))
            .await
            .unwrap();
        conn.enqueue_event(&envelope("after-restart"));
        let ok = delivered("after-restart").await;
        super::PluginHost {
            plugins: vec![conn],
        }
        .terminate()
        .await
        .unwrap();
        assert!(
            ok,
            "an event sent while the plugin is down must not stop later delivery"
        );
    }

    async fn concurrent_old_failures_do_not_invalidate_replacement() {
        let (conn, listener, mut child) = controlled_connection(5000).await;
        let mut calls = (0..8)
            .map(|_| Box::pin(conn.call_hook_value(HookName::ToolExecuteBefore, json!({}))))
            .collect::<Vec<_>>();
        for call in &mut calls {
            poll_fn(|cx| {
                assert!(call.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
        }
        let mut line = String::new();
        for _ in 0..8 {
            child.read_line(&mut line).await.unwrap();
        }
        child.get_mut().write_all(b"exit\n").await.unwrap();
        assert!(matches!(
            calls.remove(0).await,
            Err(crate::plugin::PluginError::Closed)
        ));
        let (fresh, _child) = tokio::join!(
            conn.call_hook_value(HookName::ToolExecuteBefore, json!({})),
            control(&listener, "reply"),
        );
        fresh.unwrap();
        for call in calls {
            assert!(matches!(
                call.await,
                Err(crate::plugin::PluginError::Closed)
            ));
        }
        let status = conn.status().await;
        let restarts = conn.restarts.lock().await.len();
        let host = super::PluginHost {
            plugins: vec![conn],
        };
        host.terminate().await.unwrap();
        assert_eq!(
            status,
            super::PluginStatus::Alive,
            "stale failures must leave the replacement alive"
        );
        assert_eq!(restarts, 1, "one crash must cost one restart");
    }

    async fn ordinary_hook_timeout_reuses_the_live_sidecar() {
        let (conn, _listener, mut child) = controlled_connection(100).await;
        let old = conn.ensure_client().await.unwrap();
        let call = conn.call_hook_value(HookName::ToolExecuteBefore, json!({}));
        let mut line = String::new();
        let (result, received) = tokio::join!(call, child.read_line(&mut line));
        assert!(received.unwrap() > 0);
        assert!(matches!(
            result,
            Err(crate::plugin::PluginError::Timeout { .. })
        ));
        assert!(!old.is_closed());
        let current = conn.ensure_client().await.unwrap();
        assert!(old.same_connection(&current));
        assert_eq!(
            conn.call_hook_value(HookName::ToolExecuteBefore, json!({"ready": true}))
                .await
                .unwrap(),
            json!({})
        );
        assert!(conn.restarts.lock().await.is_empty());
        super::PluginHost {
            plugins: vec![conn],
        }
        .terminate()
        .await
        .unwrap();
    }

    async fn ensure_client_replaces_sidecar_after_shutdown_timeout() {
        let (conn, listener, mut child) = controlled_connection(100).await;
        let old = conn.ensure_client().await.unwrap();
        let mut call = Box::pin(old.call(
            crate::plugin::messages::METHOD_SHUTDOWN,
            json!({"hold": true}),
            std::time::Duration::from_millis(100),
        ));
        poll_fn(|cx| {
            assert!(call.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        child.read_line(&mut String::new()).await.unwrap();
        assert!(matches!(
            call.await,
            Err(crate::plugin::PluginError::Timeout { .. })
        ));
        assert!(old.is_closed());
        let replacement = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            tokio::join!(conn.ensure_client(), control(&listener, "reply"))
        })
        .await;
        let closed = replacement
            .as_ref()
            .map(|(client, _)| client.as_ref().unwrap().is_closed())
            .unwrap_or(true);
        let host = super::PluginHost {
            plugins: vec![conn],
        };
        host.terminate().await.unwrap();
        assert!(
            !closed,
            "ensure_client must replace the sidecar after a shutdown timeout"
        );
    }

    /// A tool is not ready while its process cannot start, and says so before
    /// anything of a call is sent.
    #[tokio::test]
    async fn a_tool_is_ready_only_while_its_process_can_start() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("peer.py");
        let calls = dir.path().join("calls");
        let source = r#"
import json,sys
for line in sys.stdin:
 r=json.loads(line)
 if r.get('method')=='initialize':
  result={'protocol_version':1,'plugin':{'id':'peer','version':'1','kind':'rust'},'hooks':[],'tools':[{'name':'peek','description':'','inputSchema':{'type':'object'}}]}
 elif r.get('method')=='shutdown': result={}
 else:
  open(sys.argv[1],'a').write('call\n'); sys.exit(1)
 if 'id' in r: print(json.dumps({'jsonrpc':'2.0','id':r['id'],'result':result}),flush=True)
"#;
        std::fs::write(&script, source).unwrap();
        let spec = crate::plugin::config::PluginSpec {
            id: "peer".into(),
            kind: PluginKindWire::Rust,
            command: ["python3", script.to_str().unwrap(), calls.to_str().unwrap()]
                .map(str::to_owned)
                .to_vec(),
            timeout_ms: Some(5000),
            env: Default::default(),
            config: Default::default(),
            plugin_dir: None,
            launch: Default::default(),
        };
        let info = crate::plugin::messages::HostInfo {
            name: "test".into(),
            version: "1".into(),
        };
        let conn = super::connect_one(spec, info, None).await.unwrap();
        let tool = conn.tool("peek", "peek").unwrap();
        tool.ready().await.unwrap();
        // The process ends with the call, after it got it.
        let client = conn.ensure_client().await.unwrap();
        let limit = std::time::Duration::from_secs(5);
        client
            .call("tool.call", json!({}), limit)
            .await
            .unwrap_err();
        assert_eq!(std::fs::read_to_string(&calls).unwrap(), "call\n");
        // It starts again, until it cannot.
        tool.ready().await.unwrap();
        client.closed_token().cancelled().await;
        std::fs::write(&script, "raise SystemExit(1)").unwrap();
        let client = conn.ensure_client().await.unwrap();
        client
            .call("tool.call", json!({}), limit)
            .await
            .unwrap_err();
        for _ in 0..=super::MAX_RESTARTS {
            tool.ready().await.unwrap_err();
        }
        assert_eq!(std::fs::read_to_string(&calls).unwrap(), "call\ncall\n");
        let host = super::PluginHost {
            plugins: vec![conn],
        };
        assert!(host.is_disabled(), "the restart budget is spent");
        host.terminate().await.unwrap();
    }

    fn declaration() -> InitializeResult {
        InitializeResult {
            protocol_version: PROTOCOL_VERSION,
            plugin: PluginInfo {
                id: "complete-declaration".to_string(),
                version: "1.0.0".to_string(),
                kind: PluginKindWire::Rust,
            },
            contributions: PluginContributionSet {
                hooks: vec![
                    HookRegistration {
                        scope: Default::default(),
                        name: HookName::PermissionAsk.into(),
                        mode: None,
                        matcher: None,
                        cache_grants: None,
                        registration_id: None,
                        parallel: None,
                    },
                    HookRegistration {
                        scope: Default::default(),
                        name: HookName::CommandExecuteBefore.into(),
                        mode: None,
                        matcher: None,
                        cache_grants: None,
                        registration_id: None,
                        parallel: None,
                    },
                ],
                tools: vec![
                    ToolInfo {
                        effects: None,
                        name: "zeta".to_string(),
                        description: "zeta tool".to_string(),
                        input_schema: json!({
                            "properties": { "second": { "type": "string" }, "first": { "type": "boolean" } },
                            "type": "object"
                        }),
                    },
                    ToolInfo {
                        effects: None,
                        name: "alpha".to_string(),
                        description: "alpha tool".to_string(),
                        input_schema: json!({ "type": "object" }),
                    },
                ],
                skills: Vec::new(),
                apis: Vec::new(),
                providers: Vec::new(),
                mounts: Vec::new(),
            },
        }
    }

    fn initialize_declaration_is_order_independent_and_complete() {
        let original = declaration();
        let mut reordered = original.clone();
        reordered.contributions.hooks.reverse();
        reordered.contributions.tools.reverse();

        reordered.contributions.tools[1].input_schema = json!({
            "type": "object",
            "properties": { "first": { "type": "boolean" }, "second": { "type": "string" } }
        });

        let canonical = canonical_initialize(&original).unwrap_or_default();
        assert_eq!(
            canonical,
            canonical_initialize(&reordered).unwrap_or_default()
        );

        let mut changed_hook = original.clone();
        changed_hook.contributions.hooks[0].name = HookName::SessionEnd.into();

        assert_ne!(
            canonical,
            canonical_initialize(&changed_hook).unwrap_or_default()
        );

        let mut changed_tool = original;
        changed_tool.contributions.tools[0].description = "changed".to_string();

        assert_ne!(
            canonical,
            canonical_initialize(&changed_tool).unwrap_or_default()
        );
    }

    #[tokio::test]
    async fn sidecar_supervision_respawn_and_timeout_reuse() {
        concurrent_old_failures_do_not_invalidate_replacement().await;
        ordinary_hook_timeout_reuses_the_live_sidecar().await;
        ensure_client_replaces_sidecar_after_shutdown_timeout().await;
    }

    #[tokio::test]
    async fn event_queue_backpressure_and_canonical_declaration() {
        initialize_declaration_is_order_independent_and_complete();
        full_event_queue_skips_clones_and_worker_joins_on_shutdown().await;
        event_delivery_survives_plugin_restart().await;
    }
}
