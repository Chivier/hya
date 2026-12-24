//! Lazy peer lifetime, bounded RPC calls and attachment codecs.
use crate::app::lock_unpoison as lock;
use crate::bundle::RuntimeBundle;
use crate::tool::host_runtime::HostError;
use crate::tool_loader::{
    Attachment, Call, CallOptions, EventStager, HOST_MESSAGE_BYTES, HostRpc, Incoming, LoadedV3,
    Payload, Reply, Slab, V3Client,
};
use hya_domain::domain::{Event, SessionId};
use hya_native_v3_wire::{
    ffi::*,
    rpc::{CallError, Encoded, Method, Packet, WireMessage},
    wire::{self as w},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    future::Future,
    sync::{Arc, Mutex, OnceLock},
};
use tokio_util::sync::CancellationToken;

macro_rules! box_async {
    ($self:ident; $($name:ident ( $($arg:ident : $ty:ty),* ) -> $ret:ty { $($body:tt)* })*) => {
        $(fn $name<'a>(&'a $self, $($arg: $ty),*) -> BoxFuture<'a, $ret> { Box::pin(async move { $($body)* }) })*
    };
    (mut $self:ident; $($name:ident ( $($arg:ident : $ty:ty),* ) -> $ret:ty { $($body:tt)* })*) => {
        $(fn $name<'a>(&'a mut $self, $($arg: $ty),*) -> BoxFuture<'a, $ret> { Box::pin(async move { $($body)* }) })*
    };
}
pub(super) use box_async;

macro_rules! rpc_handler {
    ($self:ident; $($name:ident ( $in_pat:ident : $req:ty ) -> $res:ty { $($body:tt)* })*) => {
        $(async fn $name(&$self, _: &Incoming, $in_pat: Packet<$req, Attachment>) -> Result<Packet<$res, Attachment>, CallError> { $($body)* })*
    };
}
pub(super) use rpc_handler;

macro_rules! offer_dispatch {
    ($rpc:expr, $iface:expr, $mod:ident, $handler:expr) => {{
        let h = Arc::new($handler);
        offer_host_rpc($rpc, $iface, $mod::ID, true, move |call, pkt| {
            let h = Arc::clone(&h);
            async move {
                let o = call.options;
                Reply::from(
                    $mod::dispatch(&*h, &call, $mod::REVISION, o.method_id, o.encoding, pkt).await,
                )
            }
        })
    }};
}
pub(super) use offer_dispatch;

fn format_rpc_target(interface_id: u32, method_id: u32, method_name: Option<&str>) -> String {
    let iface = hya_native_v3_wire::dispatch::INTERFACES
        .iter()
        .find_map(|&(name, id)| (id == interface_id).then_some(name))
        .unwrap_or("unknown");
    match method_name {
        Some(m) => format!("{iface}.{m} (interface {interface_id}, method {method_id})"),
        None => format!("{iface} (interface {interface_id}, method {method_id})"),
    }
}

pub(super) fn envelope_overflow_error(
    phase: &str,
    interface_id: u32,
    method_id: u32,
    method_name: Option<&str>,
    encoded_bytes: usize,
    limit_bytes: usize,
) -> CallError {
    let target = format_rpc_target(interface_id, method_id, method_name);
    CallError {
        code: STATUS_RESOURCE_EXHAUSTED,
        message: format!(
            "native RPC {phase} envelope for {target} exceeded limit: {encoded_bytes} bytes > {limit_bytes} bytes"
        ),
        detail: Vec::new(),
    }
}

fn peer_resource_exhausted_error(
    phase: &str,
    interface_id: u32,
    method_id: u32,
    method_name: Option<&str>,
) -> CallError {
    let target = format_rpc_target(interface_id, method_id, method_name);
    CallError {
        code: STATUS_RESOURCE_EXHAUSTED,
        message: format!(
            "native RPC {phase} for {target} rejected by peer with status {STATUS_RESOURCE_EXHAUSTED} (resource exhausted)"
        ),
        detail: Vec::new(),
    }
}

pub(super) fn offer_host_rpc<F, Fut>(
    mut rpc: HostRpc,
    iface: Option<(&'static str, u32, u32)>,
    id: u32,
    cap_msg: bool,
    handler: F,
) -> HostRpc
where
    F: Fn(Incoming, Payload) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Reply> + Send + 'static,
{
    if let Some(entry) = iface {
        rpc.interfaces.push(entry);
    }
    let next = rpc.dispatch.take();
    let handler = Arc::new(handler);
    rpc.dispatch = Some(Arc::new(move |call, packet| {
        let (next, handler) = (next.clone(), Arc::clone(&handler));
        Box::pin(async move {
            if call.options.interface_id != id {
                return match next {
                    Some(n) => n(call, packet).await,
                    None => Reply::new(STATUS_UNIMPLEMENTED, Vec::new()),
                };
            }
            if cap_msg && packet.message.len() > HOST_MESSAGE_BYTES {
                return Reply::from(Err(envelope_overflow_error(
                    "request",
                    call.options.interface_id,
                    call.options.method_id,
                    None,
                    packet.message.len(),
                    HOST_MESSAGE_BYTES,
                )));
            }
            handler(call, packet).await
        })
    }));
    rpc
}

pub(super) fn load_raw(source: &RuntimeBundle, rpc: HostRpc) -> anyhow::Result<LoadedV3> {
    let loaded = crate::tool_loader::load_runtime_bundle_v3_with_host(source, rpc)?;
    loaded.manage_services_externally();
    Ok(loaded)
}

mod instance;

type Activate = dyn Fn(&LazyLoaded) -> Result<LoadedV3, String> + Send + Sync;

pub(crate) struct LazyLoaded {
    pub(crate) description: Arc<w::handshake::DescribeResponse>,
    pub(crate) bus: instance::Instance,
    granted_interfaces: Vec<u32>,
    activate: Box<Activate>,
    loaded: OnceLock<Arc<LoadedV3>>,
    // Serialises loads; a failed load is not cached, so the next use retries it.
    load_gate: Mutex<()>,
    services_ready: OnceLock<tokio::sync::watch::Receiver<bool>>,
}

impl LazyLoaded {
    pub(super) fn new(
        description: Arc<w::handshake::DescribeResponse>,
        granted_interfaces: Vec<u32>,
        eager: Option<Arc<LoadedV3>>,
        activate: impl Fn(&Self) -> Result<LoadedV3, String> + Send + Sync + 'static,
    ) -> Self {
        let loaded = OnceLock::new();
        if let Some(raw) = eager {
            let _ = loaded.set(raw);
        }
        Self {
            description,
            bus: instance::Instance::default(),
            granted_interfaces,
            activate: Box::new(activate),
            loaded,
            load_gate: Mutex::new(()),
            services_ready: OnceLock::new(),
        }
    }

    pub(crate) fn set_services_ready_rx(&self, rx: tokio::sync::watch::Receiver<bool>) {
        let _ = self.services_ready.set(rx);
    }

    pub(crate) async fn wait_services_ready(&self) {
        let Some(rx) = self.services_ready.get().filter(|r| !*r.borrow()) else {
            return;
        };
        let mut rx = rx.clone();
        while !*rx.borrow_and_update() && rx.changed().await.is_ok() {}
    }

    #[cfg(test)]
    pub(super) fn loaded_for_test(&mut self) -> Option<&mut LoadedV3> {
        Arc::get_mut(self.loaded.get_mut()?)
    }

    pub(crate) fn get_if_loaded(&self) -> Option<&Arc<LoadedV3>> {
        self.loaded.get()
    }

    pub(crate) fn get_or_load_sync(&self) -> Result<Arc<LoadedV3>, String> {
        let _gate = lock(&self.load_gate);
        if let Some(l) = self.loaded.get() {
            return Ok(Arc::clone(l));
        }
        let raw = (self.activate)(self)?;
        Ok(Arc::clone(self.loaded.get_or_init(|| Arc::new(raw))))
    }

    pub(super) async fn load_for_bus(
        self: &Arc<Self>,
    ) -> Result<Arc<LoadedV3>, crate::engine::hya_bus::Error> {
        if self.bus.closed() {
            return Err(crate::engine::hya_bus::Error::Unavailable);
        }
        if let Some(loaded) = self.get_if_loaded() {
            return Ok(loaded.clone());
        }
        let this = self.clone();
        self.bus
            .load(async move { this.get_or_load_async().await })
            .await
    }

    pub(crate) async fn get_or_load_async(self: &Arc<Self>) -> Result<Arc<LoadedV3>, String> {
        if let Some(l) = self.loaded.get() {
            return Ok(Arc::clone(l));
        }
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || this.get_or_load_sync())
            .await
            .map_err(|e| format!("join native v3 load task: {e}"))?
    }

    pub(crate) fn granted(&self, id: u32) -> bool {
        self.get_if_loaded()
            .map_or_else(|| self.granted_interfaces.contains(&id), |l| l.granted(id))
    }

    pub(crate) async fn shutdown(&self) -> crate::tool_loader::ShutdownReport {
        match self.get_if_loaded() {
            Some(l) => l.shutdown().await,
            None => crate::tool_loader::ShutdownReport {
                finish_status: Some(STATUS_OK),
                service_errors: Vec::new(),
                leaked_handles: 0,
                leaked_slabs: 0,
            },
        }
    }
}

impl crate::tool_loader::LazyV3Loader for LazyLoaded {
    fn load_v3(&self) -> Result<Arc<LoadedV3>, String> {
        self.get_or_load_sync()
    }
}

pub(super) type StageBinding<I> = (Arc<EventStager>, fn(&mut I, u64));

/// The lazy peer itself pins the generation, including during asynchronous cleanup.
#[derive(Clone)]
pub(crate) enum Peer {
    Eager(V3Client, u32, String),
    Lazy(Arc<LazyLoaded>),
}

impl Peer {
    pub(super) fn bundle(&self) -> &str {
        match self {
            Self::Eager(_, _, id) => id,
            Self::Lazy(l) => &l.description.bundle_id,
        }
    }

    pub(super) async fn resolve(&self, wait_services: bool) -> Result<(V3Client, u32), HostError> {
        match self {
            Self::Eager(c, e, _) => Ok((c.clone(), *e)),
            Self::Lazy(lazy) => {
                if wait_services {
                    lazy.wait_services_ready().await;
                }
                let l = lazy
                    .get_or_load_async()
                    .await
                    .map_err(HostError::Unavailable)?;
                Ok((l.client(), l.encoding as u32))
            }
        }
    }

    pub(super) fn try_resolved(&self) -> Option<(V3Client, u32)> {
        match self {
            Self::Eager(c, e, _) => Some((c.clone(), *e)),
            Self::Lazy(l) => l.get_if_loaded().map(|x| (x.client(), x.encoding as u32)),
        }
    }

    fn start_raw<I: WireMessage, O>(
        client: &V3Client,
        encoding: u32,
        method: Method<I, O>,
        req: Packet<I, Attachment>,
        session: Option<SessionId>,
        context_token: u64,
        stage: Option<StageBinding<I>>,
    ) -> Result<Call, CallError> {
        Self::start_raw_bounded(
            client,
            encoding,
            method,
            req,
            session,
            context_token,
            stage,
            HOST_MESSAGE_BYTES,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_raw_bounded<I: WireMessage, O>(
        client: &V3Client,
        encoding: u32,
        method: Method<I, O>,
        mut req: Packet<I, Attachment>,
        session: Option<SessionId>,
        context_token: u64,
        stage: Option<StageBinding<I>>,
        max_bytes: usize,
    ) -> Result<Call, CallError> {
        let opts = CallOptions {
            interface_id: method.id.interface,
            method_id: method.id.method,
            encoding,
            deadline_mono_ns: 0,
            budget_ns: 0,
            context_token,
        };
        let encode = |p: Packet<I, Attachment>| -> Result<Payload, CallError> {
            let enc = p.encode(encoding)?;
            if enc.message.len() > max_bytes {
                return Err(envelope_overflow_error(
                    "request",
                    method.id.interface,
                    method.id.method,
                    Some(method.name()),
                    enc.message.len(),
                    max_bytes,
                ));
            }
            Ok(enc)
        };
        match (session, stage) {
            (Some(s), Some((st, set))) => {
                let mut encode_err = None;
                client
                    .invoke_with_staging_token(s, opts, st, |tok| {
                        set(&mut req.message, tok);
                        match encode(req) {
                            Ok(enc) => Ok(enc),
                            Err(err) => {
                                let code = err.code;
                                encode_err = Some(err);
                                Err(code)
                            }
                        }
                    })
                    .map_err(|code| encode_err.unwrap_or_else(|| CallError::from(code)))
            }
            (Some(s), None) => client
                .invoke_for_session(s, opts, encode(req)?, None)
                .map_err(CallError::from),
            (None, _) => client
                .invoke(opts, encode(req)?, None)
                .map_err(CallError::from),
        }
    }

    pub(super) async fn start_async<I: WireMessage, O>(
        &self,
        method: Method<I, O>,
        req: Packet<I, Attachment>,
        session: Option<SessionId>,
        ctx: u64,
    ) -> Result<(Call, V3Client, u32), HostError> {
        self.start_async_bounded(method, req, session, ctx, HOST_MESSAGE_BYTES)
            .await
    }

    async fn start_async_bounded<I: WireMessage, O>(
        &self,
        method: Method<I, O>,
        req: Packet<I, Attachment>,
        session: Option<SessionId>,
        ctx: u64,
        max_bytes: usize,
    ) -> Result<(Call, V3Client, u32), HostError> {
        let (c, e) = self.resolve(true).await?;
        let call = Self::start_raw_bounded(&c, e, method, req, session, ctx, None, max_bytes)
            .map_err(rpc_error)?;
        Ok((call, c, e))
    }

    pub(super) fn start_if_loaded<I: WireMessage, O>(
        &self,
        method: Method<I, O>,
        req: Packet<I, Attachment>,
        session: Option<SessionId>,
        ctx: u64,
    ) -> Option<Result<Call, HostError>> {
        let (c, e) = self.try_resolved()?;
        Some(Self::start_raw(&c, e, method, req, session, ctx, None).map_err(rpc_error))
    }

    pub(super) async fn wait_with(
        client: &V3Client,
        call: Call,
        cancel: Option<&CancellationToken>,
    ) -> Reply {
        struct CancelGuard<'a>(&'a V3Client, Option<u64>);
        impl Drop for CancelGuard<'_> {
            fn drop(&mut self) {
                if let Some(id) = self.1 {
                    self.0.cancel(id);
                }
            }
        }
        let mut g = CancelGuard(client, Some(call.id()));
        let r = match cancel {
            None => call.wait().await,
            Some(c) => call.wait_cancellable(c).await,
        };
        g.1 = None;
        r
    }

    pub(super) fn decode_reply_raw<I, O: WireMessage>(
        encoding: u32,
        method: Method<I, O>,
        reply: Reply,
    ) -> Result<Packet<O, Attachment>, CallError> {
        Self::decode_reply_raw_bounded(encoding, method, reply, HOST_MESSAGE_BYTES)
    }

    fn decode_reply_raw_bounded<I, O: WireMessage>(
        encoding: u32,
        method: Method<I, O>,
        reply: Reply,
        max_bytes: usize,
    ) -> Result<Packet<O, Attachment>, CallError> {
        if reply.code == STATUS_RESOURCE_EXHAUSTED {
            return Err(peer_resource_exhausted_error(
                "reply",
                method.id.interface,
                method.id.method,
                Some(method.name()),
            ));
        }
        let enc = Result::<Encoded<Attachment>, CallError>::from(reply)?;
        if enc.message.len() > max_bytes {
            return Err(envelope_overflow_error(
                "reply",
                method.id.interface,
                method.id.method,
                Some(method.name()),
                enc.message.len(),
                max_bytes,
            ));
        }
        enc.decode(encoding)
    }

    async fn finish_with<I, O: WireMessage>(
        &self,
        c: &V3Client,
        enc: u32,
        method: Method<I, O>,
        call: Call,
        cancel: Option<&CancellationToken>,
        max_bytes: usize,
    ) -> Result<Packet<O, Attachment>, HostError> {
        Self::decode_reply_raw_bounded(
            enc,
            method,
            Self::wait_with(c, call, cancel).await,
            max_bytes,
        )
        .map_err(rpc_error)
    }

    pub(super) async fn call<I: WireMessage, O: WireMessage>(
        &self,
        method: Method<I, O>,
        req: Packet<I, Attachment>,
        session: Option<SessionId>,
        cancel: Option<&CancellationToken>,
    ) -> Result<Packet<O, Attachment>, HostError> {
        self.call_bounded(method, req, session, cancel, HOST_MESSAGE_BYTES)
            .await
    }

    pub(super) async fn call_bounded<I: WireMessage, O: WireMessage>(
        &self,
        method: Method<I, O>,
        req: Packet<I, Attachment>,
        session: Option<SessionId>,
        cancel: Option<&CancellationToken>,
        max_bytes: usize,
    ) -> Result<Packet<O, Attachment>, HostError> {
        let (call, c, e) = self
            .start_async_bounded(method, req, session, 0, max_bytes)
            .await?;
        self.finish_with(&c, e, method, call, cancel, max_bytes)
            .await
    }

    pub(super) async fn call_ctx<I: WireMessage, O: WireMessage>(
        &self,
        method: Method<I, O>,
        req: I,
        ctx: u64,
    ) -> Result<Packet<O, Attachment>, HostError> {
        let (call, c, e) = self
            .start_async(method, Packet::new(req), None, ctx)
            .await?;
        self.finish_with(&c, e, method, call, None, HOST_MESSAGE_BYTES)
            .await
    }

    pub(super) async fn call_lifecycle<I: WireMessage, O: WireMessage>(
        &self,
        method: Method<I, O>,
        req: Packet<I, Attachment>,
    ) -> Result<Packet<O, Attachment>, HostError> {
        let (c, e) = self.resolve(false).await?;
        let call = Self::start_raw(&c, e, method, req, None, 0, None).map_err(rpc_error)?;
        self.finish_with(&c, e, method, call, None, HOST_MESSAGE_BYTES)
            .await
    }

    pub(super) async fn call_optional<I: WireMessage, O: WireMessage>(
        &self,
        method: Method<I, O>,
        req: Packet<I, Attachment>,
        session: Option<SessionId>,
    ) -> Result<Option<Packet<O, Attachment>>, HostError> {
        let (call, c, e) = self.start_async(method, req, session, 0).await?;
        let reply = Self::wait_with(&c, call, None).await;
        if reply.code == STATUS_UNIMPLEMENTED {
            Ok(None)
        } else {
            Self::decode_reply_raw(e, method, reply)
                .map_err(rpc_error)
                .map(Some)
        }
    }

    pub(super) async fn call_staged<I: WireMessage, O: WireMessage>(
        &self,
        method: Method<I, O>,
        session: Option<SessionId>,
        pkt: Packet<I, Attachment>,
        stage: Option<StageBinding<I>>,
        map_err: fn(CallError) -> HostError,
    ) -> Result<Packet<O, Attachment>, HostError> {
        let (c, e) = self.resolve(true).await?;
        let call = Self::start_raw(&c, e, method, pkt, session, 0, stage).map_err(map_err)?;
        Self::decode_reply_raw(e, method, Self::wait_with(&c, call, None).await).map_err(map_err)
    }
}

#[allow(
    clippy::expect_used,
    reason = "the process cannot issue u64::MAX scope tokens"
)]
pub(super) fn scope_token() -> u64 {
    crate::tool_loader::reserve_v3_scope_token().expect("native v3 scope token space exhausted")
}

pub(super) fn rpc_error(e: CallError) -> HostError {
    let m = if e.message.is_empty() {
        match e.code {
            STATUS_RESOURCE_EXHAUSTED => {
                format!("native status {} (resource exhausted)", e.code)
            }
            code => format!("native status {code}"),
        }
    } else {
        e.to_string()
    };
    match e.code {
        STATUS_NOT_FOUND => HostError::NotFound(m),
        STATUS_INVALID_ARGUMENT => HostError::InvalidInput(m),
        STATUS_PERMISSION_DENIED => HostError::PermissionDenied(m),
        STATUS_CANCELLED => HostError::Cancelled,
        STATUS_UNAVAILABLE => HostError::Unavailable(m),
        _ => HostError::Internal(m),
    }
}

pub(super) fn attach_json_val<M>(
    pkt: &mut Packet<M, Attachment>,
    body: &impl Serialize,
    map_err: fn(CallError) -> HostError,
) -> Result<w::AttachmentRef, HostError> {
    let bytes = serde_json::to_vec(body).map_err(|e| HostError::InvalidInput(e.to_string()))?;
    pkt.attach(Attachment::Slab(Slab::new(
        MEDIA_JSON,
        bytes.into_boxed_slice(),
    )))
    .map_err(map_err)
}
pub(super) fn attach_json<M>(
    pkt: &mut Packet<M, Attachment>,
    body: &Value,
) -> Result<Option<w::AttachmentRef>, HostError> {
    if body.is_null() {
        Ok(None)
    } else {
        attach_json_val(pkt, body, rpc_error).map(Some)
    }
}
pub(super) fn attachment<'a, M>(
    pkt: &'a Packet<M, Attachment>,
    r: &w::AttachmentRef,
    map_err: fn(CallError) -> HostError,
) -> Result<(u32, &'a [u8]), HostError> {
    Ok(match pkt.attachment(r).map_err(map_err)? {
        Attachment::Bytes { media, data } => (*media, data),
        Attachment::Slab(s) => (s.media(), s.bytes()),
    })
}
pub(super) fn decode_json_as<M, T: DeserializeOwned>(
    pkt: &Packet<M, Attachment>,
    r: &w::AttachmentRef,
    map_err: fn(CallError) -> HostError,
) -> Result<T, HostError> {
    let (media, bytes) = attachment(pkt, r, map_err)?;
    if media != MEDIA_JSON {
        return Err(HostError::InvalidInput("expected JSON attachment".into()));
    }
    serde_json::from_slice(bytes).map_err(|e| HostError::InvalidInput(e.to_string()))
}
pub(super) fn decode_json<M>(
    pkt: &Packet<M, Attachment>,
    r: Option<&w::AttachmentRef>,
) -> Result<Option<Value>, HostError> {
    r.map(|r| decode_json_as(pkt, r, rpc_error)).transpose()
}

/// Events that `bundle` offers with a reply. They always carry its own ID.
pub(super) fn offered_events<M>(
    reply: &Packet<M, Attachment>,
    offers: &[w::PreparedEventOffer],
    bundle: &str,
) -> Result<Vec<Event>, String> {
    offers
        .iter()
        .map(|offer| {
            let payload = decode_json(reply, offer.payload.as_ref()).map_err(|e| e.to_string())?;
            Ok(Event::Extension {
                session: offer
                    .session
                    .parse::<SessionId>()
                    .map_err(|e| e.to_string())?,
                bundle: bundle.to_owned(),
                kind: offer.kind.clone(),
                payload: payload.unwrap_or(Value::Null),
            })
        })
        .collect()
}
