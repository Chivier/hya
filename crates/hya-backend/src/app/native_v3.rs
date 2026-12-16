//! Native ABI v3 reverse services, scope-routed APIs, exports, descriptor cache, and governor.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::bundle::{Bundle, PreparedNativeCapability as Cap};
use crate::core_kernel::CoreError;
use crate::engine::{
    ApiMethod, ApiPathTemplate, ApiScope, BundleApiProvider, BundleApiReply, BundleApiRequest,
    PushService, ServiceLease, SourceApi,
};
use crate::tool::handle::{DynamicUriContent, DynamicUriCtx, DynamicUriHandler, HandleError};
use crate::tool::host_runtime::{
    BinaryDriverReport, BinaryDriverRequest, DriverReport, DriverRequest, HostError, NativeDriver,
};
use crate::tool_loader::{
    Attachment, Call, CallOptions, EventStager, HOST_MESSAGE_BYTES, HostRpc, Incoming, LoadedV3,
    Payload, RUNTIME_HOST_INTERFACES, Reply, Slab, V3Client, V3LoadError, wire_finish_cause,
};
use futures::future::BoxFuture;
use hya_native_v3_wire::domain::{Event, FinishCause, SessionId};
use hya_native_v3_wire::{
    dispatch::{
        bundle::{bundle_api, driver, post_write, rewriter, service, uri_handler},
        host::{self, busy_leases, stream_governor},
        provider::oauth_host,
    },
    ffi::*,
    rpc::{CallError, Encoded, Method, Packet, WireMessage},
    wire::{self as w, bundle as b, host as h},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::app::host_runtime::AppHostRuntime;

pub(crate) mod bus;
mod driver_args;
mod hooks;
pub(crate) mod model_provider;
mod rewrite;

use super::governor;
pub(super) use super::lock_unpoison as lock;

#[macro_export]
#[doc(hidden)]
macro_rules! __v3_box_async {
    ($self:ident; $($name:ident ( $($arg:ident : $ty:ty),* ) -> $ret:ty { $($body:tt)* })*) => {
        $(fn $name<'a>(&'a $self, $($arg: $ty),*) -> BoxFuture<'a, $ret> { Box::pin(async move { $($body)* }) })*
    };
    (mut $self:ident; $($name:ident ( $($arg:ident : $ty:ty),* ) -> $ret:ty { $($body:tt)* })*) => {
        $(fn $name<'a>(&'a mut $self, $($arg: $ty),*) -> BoxFuture<'a, $ret> { Box::pin(async move { $($body)* }) })*
    };
}
pub(super) use __v3_box_async as box_async;

#[macro_export]
#[doc(hidden)]
macro_rules! __v3_rpc_handler {
    ($self:ident; $($name:ident ( $in_pat:ident : $req:ty ) -> $res:ty { $($body:tt)* })*) => {
        $(async fn $name(&$self, _: &Incoming, $in_pat: Packet<$req, Attachment>) -> Result<Packet<$res, Attachment>, CallError> { $($body)* })*
    };
}
pub(super) use __v3_rpc_handler as rpc_handler;

#[macro_export]
#[doc(hidden)]
macro_rules! __v3_offer_dispatch {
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
pub(super) use __v3_offer_dispatch as offer_dispatch;

/// Maximum encoded control message size for large provider codec RPCs
/// (`Protocol.Encode`, `Protocol.CompactRequest`, and their replies).
pub(super) const PROVIDER_PROTOCOL_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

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

fn envelope_overflow_error(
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

pub(crate) struct LazyLoaded {
    pub(crate) description: Arc<w::handshake::DescribeResponse>,
    bundle: Bundle,
    official: bool,
    granted_interfaces: Vec<u32>,
    oauth: Arc<model_provider::Flows>,
    runtime: Arc<OnceLock<HostRpc>>,
    loaded: OnceLock<Arc<LoadedV3>>,
    pub(crate) bus: bus::Instance,
    // Serialises loads; a failed load is not cached, so the next use retries it.
    load_gate: Mutex<()>,
    services_ready: OnceLock<tokio::sync::watch::Receiver<bool>>,
}

impl LazyLoaded {
    fn new(
        bundle: &Bundle,
        official: bool,
        description: Arc<w::handshake::DescribeResponse>,
        granted_interfaces: Vec<u32>,
        eager: Option<Arc<LoadedV3>>,
        oauth: Arc<model_provider::Flows>,
        runtime: Arc<OnceLock<HostRpc>>,
    ) -> Self {
        let loaded = OnceLock::new();
        if let Some(raw) = eager {
            let _ = loaded.set(raw);
        }
        Self {
            description,
            bundle: bundle.clone(),
            official,
            granted_interfaces,
            oauth,
            runtime,
            loaded,
            load_gate: Mutex::new(()),
            services_ready: OnceLock::new(),
            bus: Default::default(),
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

    pub(crate) fn get_if_loaded(&self) -> Option<&Arc<LoadedV3>> {
        self.loaded.get()
    }

    pub(crate) fn get_or_load_sync(&self) -> Result<Arc<LoadedV3>, String> {
        let _gate = lock(&self.load_gate);
        if let Some(l) = self.loaded.get() {
            return Ok(Arc::clone(l));
        }
        let offer_bus = self.runtime.get().is_some_and(|rpc| {
            rpc.interfaces
                .iter()
                .any(|&(_, id, _)| id == crate::tool_loader::BUS_INTERFACE.1)
        });
        let raw = load_raw(
            &self.bundle,
            self.official,
            &self.oauth,
            &self.runtime,
            offer_bus,
        )
        .map_err(|e| e.to_string())?;
        if raw.description.capability_offers != self.description.capability_offers
            || (!self.description.capability_offers.is_empty()
                && (raw.description.exports != self.description.exports
                    || raw.description.requires != self.description.requires
                    || raw.description.optional != self.description.optional))
        {
            self.bus.invalidate();
            if let Some(pending) = descriptor_cache::prepare_entry(
                &self.bundle,
                self.official,
                &raw.description,
                granted_of(&raw),
            ) {
                descriptor_cache::store_batch(vec![pending]);
            }
            return Err("hya-bus descriptor changed during activation".into());
        }
        Ok(Arc::clone(self.loaded.get_or_init(|| Arc::new(raw))))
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

fn granted_of(loaded: &LoadedV3) -> Vec<u32> {
    [
        host::stream_governor::ID,
        host::bundle_storage::ID,
        host::event_bus::ID,
        host::rewrite_host::ID,
    ]
    .into_iter()
    .filter(|&id| loaded.granted(id))
    .collect()
}

// OAuth has an independent lifetime. An unmounted runtime must never
// intercept OAuth calls or accept session operations.
fn reverse_route<'a>(
    interface: u32,
    oauth: &'a HostRpc,
    runtime: &'a OnceLock<HostRpc>,
) -> Result<&'a HostRpc, StatusCode> {
    let rpc = if interface == oauth_host::ID {
        Some(oauth)
    } else {
        runtime.get()
    };
    rpc.filter(|rpc| rpc.dispatch.is_some())
        .ok_or(STATUS_UNAVAILABLE)
}

fn load_raw(
    bundle: &Bundle,
    official: bool,
    oauth: &Arc<model_provider::Flows>,
    runtime: &Arc<OnceLock<HostRpc>>,
    offer_bus: bool,
) -> anyhow::Result<LoadedV3> {
    let rt = Arc::clone(runtime);
    let mut interfaces = RUNTIME_HOST_INTERFACES.to_vec();
    if offer_bus {
        interfaces.push(crate::tool_loader::BUS_INTERFACE);
    }
    interfaces.push((
        "hya.native.v3.host.RewriteHost",
        host::rewrite_host::ID,
        host::rewrite_host::REVISION,
    ));
    if official {
        interfaces.push(GOVERNOR_INTERFACE);
    }
    let mut oauth_rpc = if declares_providers(bundle) {
        oauth.offer()
    } else {
        HostRpc::default()
    };
    interfaces.append(&mut oauth_rpc.interfaces);
    let rpc = HostRpc {
        interfaces,
        dispatch: Some(Arc::new(move |call, packet| {
            match reverse_route(call.options.interface_id, &oauth_rpc, &rt) {
                Ok(HostRpc {
                    dispatch: Some(d), ..
                }) => d(call, packet),
                _ => Box::pin(async { Reply::new(STATUS_UNAVAILABLE, vec![]) }),
            }
        })),
    };
    let loaded = crate::tool_loader::load_bundle_v3_with_host(bundle, rpc)?;
    loaded.manage_services_externally();
    Ok(loaded)
}

/// Offline callers can supply a catalog only. Use the normal unconfigured
/// behavior for all other capabilities, including extension dispatch.
pub(super) fn offline_ports(
    host: impl crate::tool::host_runtime::ports::OfflineCatalogRead + 'static,
) -> crate::tool::host_runtime::ports::HostPorts {
    use crate::tool::host_runtime::{NoHost, ports::HostPorts};
    HostPorts {
        catalog: Arc::new(host),
        ..HostPorts::from_runtime(Arc::new(NoHost))
    }
}

pub(super) fn load_read_only(
    bundle: &Bundle,
    host: impl crate::tool::host_runtime::ports::OfflineCatalogRead + 'static,
) -> Result<LoadedV3, V3LoadError> {
    let loaded = crate::tool_loader::load_bundle_v3_with_host(
        bundle,
        crate::tool_loader::runtime_host_rpc_with_ports(
            &bundle.identity().id,
            offline_ports(host),
            None,
            None,
        ),
    )?;
    loaded.manage_services_externally();
    Ok(loaded)
}

pub(crate) struct Negotiated {
    pub(crate) loaded: Arc<LazyLoaded>,
    pub(crate) kinds: Vec<crate::app::provider_kinds::NativeKind>,
    pub(crate) runtime: Arc<OnceLock<HostRpc>>,
}

impl Negotiated {
    fn assemble(
        bundle: &Bundle,
        official: bool,
        desc: Arc<w::handshake::DescribeResponse>,
        granted: Vec<u32>,
        eager: Option<Arc<LoadedV3>>,
        oauth: Arc<model_provider::Flows>,
        runtime: Arc<OnceLock<HostRpc>>,
    ) -> anyhow::Result<Self> {
        bus::validate(
            &desc,
            bundle
                .runtime()
                .is_some_and(|r| r.capabilities.contains(&Cap::Apis)),
        )?;
        let loaded = Arc::new(LazyLoaded::new(
            bundle,
            official,
            desc,
            granted,
            eager,
            Arc::clone(&oauth),
            Arc::clone(&runtime),
        ));
        let kinds = model_provider::registrations(bundle, &loaded, &oauth)?;
        Ok(Self {
            loaded,
            kinds,
            runtime,
        })
    }

    #[cfg(test)]
    pub(crate) fn load(bundle: &Bundle, official: bool) -> anyhow::Result<Self> {
        Self::load_for_host(bundle, official, false)
    }

    fn load_for_host(bundle: &Bundle, official: bool, offer_bus: bool) -> anyhow::Result<Self> {
        let (neg, pending) = Self::load_eager_with_pending(bundle, official, offer_bus)?;
        if let Some(p) = pending {
            descriptor_cache::store_batch(vec![p]);
        }
        Ok(neg)
    }

    pub(crate) fn load_eager_with_pending(
        bundle: &Bundle,
        official: bool,
        offer_bus: bool,
    ) -> anyhow::Result<(Self, Option<descriptor_cache::PendingDescriptor>)> {
        let (rt, oauth) = (
            Arc::new(OnceLock::new()),
            Arc::new(model_provider::Flows::default()),
        );
        let raw = Arc::new(load_raw(bundle, official, &oauth, &rt, offer_bus)?);
        let granted = granted_of(&raw);
        let pending =
            descriptor_cache::prepare_entry(bundle, official, &raw.description, granted.clone());
        let desc = Arc::new(raw.description.clone());
        Ok((
            Self::assemble(bundle, official, desc, granted, Some(raw), oauth, rt)?,
            pending,
        ))
    }

    pub(crate) fn try_load_cached(bundle: &Bundle, official: bool) -> anyhow::Result<Option<Self>> {
        crate::tool_loader::check_bundle_v3_compatibility(bundle)?;
        if !crate::tool_loader::has_v3_library_available(bundle) {
            return Ok(None);
        }
        let Some(c) = descriptor_cache::lookup(bundle, official) else {
            return Ok(None);
        };
        let (rt, oauth) = (
            Arc::new(OnceLock::new()),
            Arc::new(model_provider::Flows::default()),
        );
        Ok(Some(Self::assemble(
            bundle,
            official,
            c.description,
            c.granted_interfaces,
            None,
            oauth,
            rt,
        )?))
    }
}

#[cfg(test)]
pub(crate) fn load(
    bundle: &Bundle,
    host: &Arc<AppHostRuntime>,
) -> anyhow::Result<(Arc<LoadedV3>, Registrations, Vec<Arc<Service>>)> {
    let (neg, regs, svcs) = load_generation(bundle, host, false, None)?;
    Ok((
        neg.loaded
            .get_or_load_sync()
            .map_err(|e| anyhow::anyhow!("{e}"))?,
        regs,
        svcs,
    ))
}

#[cfg(test)]
pub(crate) fn load_generation(
    bundle: &Bundle,
    host: &Arc<AppHostRuntime>,
    official: bool,
    preload: Option<Arc<Negotiated>>,
) -> anyhow::Result<(Arc<Negotiated>, Registrations, Vec<Arc<Service>>)> {
    let g = match preload {
        Some(g) => g,
        None => Arc::new(Negotiated::load(bundle, official)?),
    };
    attach_generation(bundle, host, official, g, false)
}

pub(crate) async fn load_generation_async(
    bundle: &Bundle,
    host: &Arc<AppHostRuntime>,
    official: bool,
    preload: Option<Arc<Negotiated>>,
    defer_cached_services: bool,
    skip_services: bool,
) -> anyhow::Result<(Arc<Negotiated>, Registrations, Vec<Arc<Service>>)> {
    let gen_ = match preload {
        Some(g) => g,
        None => match Negotiated::try_load_cached(bundle, official)? {
            Some(c) => Arc::new(c),
            None => {
                let b = bundle.clone();
                let offer_bus = host.bus_enabled();
                tokio::task::spawn_blocking(move || {
                    Negotiated::load_for_host(&b, official, offer_bus)
                })
                .await
                .map_err(|e| anyhow::anyhow!("join native v3 load task: {e}"))??
                .into()
            }
        },
    };
    let (gen_, regs, svcs) = attach_generation(bundle, host, official, gen_, skip_services)?;
    let deferred = defer_cached_services
        && gen_.loaded.get_if_loaded().is_none()
        && !hooks::needs_eager_start(&gen_.loaded.description, &svcs);
    if !deferred && (!svcs.is_empty() || gen_.loaded.granted(host::stream_governor::ID)) {
        gen_.loaded
            .get_or_load_async()
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
    }
    Ok((gen_, regs, svcs))
}

fn attach_generation(
    bundle: &Bundle,
    host: &Arc<AppHostRuntime>,
    official: bool,
    gen_: Arc<Negotiated>,
    skip_services: bool,
) -> anyhow::Result<(Arc<Negotiated>, Registrations, Vec<Arc<Service>>)> {
    let (leases, rewrites, ev) = (
        Arc::new(Leases::default()),
        Arc::new(rewrite::Scopes::default()),
        Arc::clone(host),
    );
    let rpc = crate::tool_loader::runtime_host_rpc_with_ports(
        &bundle.identity().id,
        host.ports(),
        Some(host.clone()),
        Some(Arc::new(move |i| ev.subscribe_native_events(i))),
    );
    anyhow::ensure!(
        host.bus_enabled()
            || !gen_
                .loaded
                .description
                .requires
                .iter()
                .any(|r| r.interface == crate::tool_loader::BUS_INTERFACE.0),
        "required hya-bus interface is disabled"
    );
    let directory = (gen_
        .loaded
        .description
        .requires
        .iter()
        .chain(&gen_.loaded.description.optional)
        .any(|r| r.interface == crate::tool_loader::BUS_INTERFACE.0)
        && host.bus_enabled())
    .then(|| {
        Arc::new(bus::Directory {
            host: host.clone(),
            caller: Arc::downgrade(&gen_.loaded),
        })
    });
    let rpc = if let Some(directory) = &directory {
        crate::tool_loader::with_bus(rpc, directory.clone())
    } else {
        rpc
    };
    let rpc = rewrites.offer(leases.offer(rpc, host.clone()));
    let (rpc, governor) = if official {
        let inst = governor::Instance::for_bundle(&bundle.identity().id);
        let r = offer_dispatch!(
            rpc,
            Some(GOVERNOR_INTERFACE),
            stream_governor,
            GovHandler(host.governor().clone(), Arc::clone(&inst))
        );
        (r, Some(inst))
    } else {
        (rpc, None)
    };
    let (mut regs, svcs) = collect_exports(
        bundle,
        &gen_.loaded,
        &leases,
        &rewrites,
        skip_services,
        directory.as_ref(),
    )?;
    gen_.runtime
        .set(rpc)
        .map_err(|_| anyhow::anyhow!("runtime already attached for {}", bundle.identity().id))?;
    regs.governor = governor;
    Ok((gen_, regs, svcs))
}

pub(crate) fn is_stateful(bundle: &Bundle, loaded: &LazyLoaded) -> bool {
    let stateful_exp = loaded.description.exports.iter().any(|e| {
        matches!(
            e.interface.as_str(),
            "hya.native.v3.bundle.Service" | "hya.native.v3.bundle.Driver"
        )
    }) || loaded.description.registrations.iter().any(|r| {
        matches!(
            r.descriptor,
            Some(w::handshake::registration::Descriptor::Reducer(_))
        )
    });
    declares_providers(bundle)
        || stateful_exp
        || [
            host::stream_governor::ID,
            host::bundle_storage::ID,
            host::event_bus::ID,
        ]
        .into_iter()
        .any(|id| loaded.granted(id))
}

pub(crate) fn declares_providers(bundle: &Bundle) -> bool {
    bundle
        .runtime()
        .is_some_and(|r| r.capabilities.contains(&Cap::Providers))
}

fn require(bundle: &Bundle, cap: Cap) -> Result<(), HostError> {
    if bundle
        .runtime()
        .is_some_and(|r| r.capabilities.contains(&cap))
    {
        return Ok(());
    }
    Err(HostError::InvalidInput(format!(
        "{} registers an export without the {cap:?} capability",
        bundle.identity().id
    )))
}

#[derive(Clone, Copy)]
pub(crate) enum PeerSource<'a> {
    Eager(&'a LoadedV3),
    Lazy(&'a Arc<LazyLoaded>),
}

impl<'a> PeerSource<'a> {
    fn desc(self) -> &'a w::handshake::DescribeResponse {
        match self {
            Self::Eager(l) => &l.description,
            Self::Lazy(l) => &l.description,
        }
    }

    fn peer(self) -> Peer {
        match self {
            Self::Eager(l) => Peer::Eager(
                l.client(),
                l.encoding as u32,
                l.description.bundle_id.clone(),
            ),
            Self::Lazy(l) => Peer::Lazy(Arc::clone(l)),
        }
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
    fn bundle(&self) -> &str {
        match self {
            Self::Eager(_, _, id) => id,
            Self::Lazy(l) => &l.description.bundle_id,
        }
    }

    async fn resolve(&self, wait_services: bool) -> Result<(V3Client, u32), HostError> {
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

    fn try_resolved(&self) -> Option<(V3Client, u32)> {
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

    async fn start_async<I: WireMessage, O>(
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

    fn start_if_loaded<I: WireMessage, O>(
        &self,
        method: Method<I, O>,
        req: Packet<I, Attachment>,
        session: Option<SessionId>,
        ctx: u64,
    ) -> Option<Result<Call, HostError>> {
        let (c, e) = self.try_resolved()?;
        Some(Self::start_raw(&c, e, method, req, session, ctx, None).map_err(rpc_error))
    }

    async fn wait_with(client: &V3Client, call: Call, cancel: Option<&CancellationToken>) -> Reply {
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

    fn decode_reply_raw<I, O: WireMessage>(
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

    async fn call<I: WireMessage, O: WireMessage>(
        &self,
        method: Method<I, O>,
        req: Packet<I, Attachment>,
        session: Option<SessionId>,
        cancel: Option<&CancellationToken>,
    ) -> Result<Packet<O, Attachment>, HostError> {
        self.call_bounded(method, req, session, cancel, HOST_MESSAGE_BYTES)
            .await
    }

    async fn call_bounded<I: WireMessage, O: WireMessage>(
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

    async fn call_lifecycle<I: WireMessage, O: WireMessage>(
        &self,
        method: Method<I, O>,
        req: Packet<I, Attachment>,
    ) -> Result<Packet<O, Attachment>, HostError> {
        let (c, e) = self.resolve(false).await?;
        let call = Self::start_raw(&c, e, method, req, None, 0, None).map_err(rpc_error)?;
        self.finish_with(&c, e, method, call, None, HOST_MESSAGE_BYTES)
            .await
    }

    async fn call_optional<I: WireMessage, O: WireMessage>(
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
fn scope_token() -> u64 {
    crate::tool_loader::reserve_v3_scope_token().expect("native v3 scope token space exhausted")
}

fn rpc_error(e: CallError) -> HostError {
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
fn attach_json<M>(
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
fn decode_json<M>(
    pkt: &Packet<M, Attachment>,
    r: Option<&w::AttachmentRef>,
) -> Result<Option<Value>, HostError> {
    r.map(|r| decode_json_as(pkt, r, rpc_error)).transpose()
}

// --- Bundle APIs ---

struct Provider {
    bundle: String,
    peer: Peer,
    handles: BTreeMap<String, u64>,
}
type BundleApis = (Vec<SourceApi>, Arc<dyn BundleApiProvider>);

impl PeerSource<'_> {
    pub(crate) fn apis(self, bundle: &Bundle) -> Result<Option<BundleApis>, CoreError> {
        let declares = bundle
            .runtime()
            .is_some_and(|r| r.capabilities.contains(&Cap::Apis));
        let id = &bundle.identity().id;
        let inv = |m: String| CoreError::Invalid(format!("bundle `{id}` native API: {m}"));
        let (mut apis, mut handles) = (Vec::<SourceApi>::new(), BTreeMap::new());
        for reg in &self.desc().registrations {
            let Some(w::handshake::registration::Descriptor::Api(desc)) = &reg.descriptor else {
                continue;
            };
            for ep in &desc.endpoints {
                if handles.insert(ep.id.clone(), reg.handle).is_some() || ep.id.is_empty() {
                    return Err(inv(format!("duplicate or empty endpoint id {:?}", ep.id)));
                }
                let method = match w::HttpMethod::try_from(ep.method) {
                    Ok(w::HttpMethod::Get) => ApiMethod::Get,
                    Ok(w::HttpMethod::Post) => ApiMethod::Post,
                    Ok(w::HttpMethod::Put) => ApiMethod::Put,
                    Ok(w::HttpMethod::Patch) => ApiMethod::Patch,
                    Ok(w::HttpMethod::Delete) => ApiMethod::Delete,
                    _ => return Err(inv(format!("unsupported method for {}", ep.id))),
                };
                let scope = match b::ApiScope::try_from(ep.scope) {
                    Ok(b::ApiScope::Session) => ApiScope::Session,
                    Ok(b::ApiScope::Global) => ApiScope::Global,
                    _ => return Err(inv(format!("missing scope for {}", ep.id))),
                };
                let path = ApiPathTemplate::parse(&ep.path).map_err(|r| inv(r.to_string()))?;
                if apis
                    .iter()
                    .any(|e| e.scope == scope && e.method == method && e.path.overlaps(&path))
                {
                    return Err(inv(format!("overlapping endpoint path {}", ep.path)));
                }
                apis.push(SourceApi {
                    id: ep.id.clone(),
                    method,
                    scope,
                    path,
                    description: ep.description.clone(),
                    request_schema: None,
                    response_schema: None,
                });
            }
        }
        if apis.is_empty() {
            return Ok(None);
        }
        if !declares {
            return Err(inv("registration requires the apis capability".into()));
        }
        apis.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(Some((
            apis,
            Arc::new(Provider {
                bundle: id.clone(),
                peer: self.peer(),
                handles,
            }),
        )))
    }
}
impl BundleApiProvider for Provider {
    box_async! { self;
        request(req: BundleApiRequest) -> Result<BundleApiReply, String> { self.request_with_offers(req).await.map(|(r, _)| r) }
        request_with_offers(req: BundleApiRequest) -> Result<(BundleApiReply, Vec<Event>), String> {
            let method = match req.method { ApiMethod::Get => w::HttpMethod::Get, ApiMethod::Post => w::HttpMethod::Post, ApiMethod::Put => w::HttpMethod::Put, ApiMethod::Patch => w::HttpMethod::Patch, ApiMethod::Delete => w::HttpMethod::Delete } as i32;
            let scope = if req.session.is_some() { b::ApiScope::Session } else { b::ApiScope::Global } as i32;
            let mut pkt = Packet::new(b::HandleRequest {
                handle: self.handles[&req.api], api: req.api, method, scope, path: req.path,
                path_params: req.path_params.into_iter().collect(), query: req.query.into_iter().collect(),
                session: req.session.map(|id| id.to_string()), body: None,
            });
            pkt.message.body = attach_json(&mut pkt, &req.body).map_err(|e| e.to_string())?;
            let res = self.peer.call(bundle_api::HANDLE, pkt, req.session, None).await.map_err(|e| e.to_string())?;
            let dec = |r: Option<&w::AttachmentRef>| decode_json(&res, r).map(|v| v.unwrap_or(Value::Null)).map_err(|e| e.to_string());
            let status = u16::try_from(res.message.status).map_err(|e| e.to_string())?;
            let body = dec(res.message.body.as_ref())?;
            let mut events = Vec::new();
            if (200..300).contains(&status) {
                for ev in &res.message.prepared_event_offers {
                    events.push(Event::Extension {
                        session: ev.session.parse::<SessionId>().map_err(|e| e.to_string())?,
                        bundle: self.bundle.clone(), kind: ev.kind.clone(), payload: dec(ev.payload.as_ref())?,
                    });
                }
            }
            Ok((BundleApiReply { status, body }, events))
        }
    }
}

// --- Exports: Services, Busy Leases, Drivers, URI Handlers ---

#[derive(Default)]
struct Leases(Mutex<LeaseState>);
#[derive(Default)]
struct LeaseState {
    live: HashSet<u64>,
    next: u64,
    held: HashMap<u64, (u64, ServiceLease, crate::store::ProjectionPinGuard)>,
}

impl Leases {
    fn offer(self: &Arc<Self>, rpc: HostRpc, host: Arc<AppHostRuntime>) -> HostRpc {
        offer_dispatch!(rpc, None, busy_leases, BusyHost(Arc::clone(self), host))
    }
    fn retire(&self, handle: u64) {
        let mut s = lock(&self.0);
        s.live.remove(&handle);
        s.held.retain(|_, (owner, _, _)| *owner != handle);
    }
}

struct BusyHost(Arc<Leases>, Arc<AppHostRuntime>);
impl busy_leases::Handler<Incoming, Attachment> for BusyHost {
    rpc_handler! { self;
        acquire(input: h::AcquireRequest) -> h::AcquireResponse {
            let session: SessionId = input.message.session.parse().map_err(|_| STATUS_INVALID_ARGUMENT)?;
            let engine = self.1.engine().map_err(|_| STATUS_FAILED_PRECONDITION)?;
            if !engine.store().session_exists(session).await.map_err(|_| STATUS_INTERNAL)? { return Err(STATUS_NOT_FOUND.into()); }
            let act = engine.acquire_service_lease(session).await.map_err(|_| STATUS_INTERNAL)?;
            let mut s = lock(&self.0.0);
            let h = input.message.service_handle;
            if !s.live.contains(&h) { return Err(STATUS_FAILED_PRECONDITION.into()); }
            s.next += 1;
            let lease = s.next;
            s.held.insert(lease, (h, act, engine.store().pin_projection(session)));
            Ok(Packet::new(h::AcquireResponse { lease }))
        }
        release(input: h::ReleaseRequest) -> w::Empty {
            drop(lock(&self.0.0).held.remove(&input.message.lease).ok_or(STATUS_NOT_FOUND)?);
            Ok(Packet::default())
        }
    }
}

pub(crate) struct Service {
    name: String,
    handle: u64,
    peer: Peer,
    leases: Weak<Leases>,
    lifecycle: tokio::sync::Mutex<bool>,
}

impl Service {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }
    pub(crate) async fn start(&self, retired: &AtomicBool) -> Result<(), HostError> {
        let mut started = self.lifecycle.lock().await;
        // Retirement can happen after the generation checks its flag.
        if *started || retired.load(Ordering::Acquire) {
            return Ok(());
        }
        let leases = self
            .leases
            .upgrade()
            .ok_or_else(|| HostError::Unavailable("service generation is closed".into()))?;
        lock(&leases.0).live.insert(self.handle);
        if let Err(e) = self
            .peer
            .call_lifecycle(
                service::START,
                Packet::new(b::ExportRef {
                    handle: self.handle,
                }),
            )
            .await
        {
            leases.retire(self.handle);
            return Err(e);
        }
        if let Some((c, _)) = self.peer.try_resolved() {
            c.record_service_running(self.handle, true);
        }
        *started = true;
        // Retired while Start was in flight: `stop` may have given up on the lifecycle lock.
        if retired.load(Ordering::Acquire) {
            drop(started);
            let deadline = tokio::time::Instant::now() + crate::tool_loader::TEARDOWN_DEADLINE;
            return self.stop(FinishCause::Shutdown, deadline).await;
        }
        Ok(())
    }
    pub(crate) async fn stop(
        &self,
        cause: FinishCause,
        deadline: tokio::time::Instant,
    ) -> Result<(), HostError> {
        let mut started = tokio::time::timeout_at(deadline, self.lifecycle.lock())
            .await
            .map_err(|e| HostError::Unavailable(e.to_string()))?;
        if !*started {
            return Ok(());
        }
        let reply = tokio::time::timeout_at(
            deadline,
            self.peer.call_lifecycle(
                service::STOP,
                Packet::new(b::StopRequest {
                    handle: self.handle,
                    cause: Some(wire_finish_cause(cause)),
                }),
            ),
        )
        .await
        .unwrap_or_else(|e| Err(HostError::Unavailable(e.to_string())));
        if let Some(l) = self.leases.upgrade() {
            l.retire(self.handle);
        }
        *started = false;
        if reply.is_ok()
            && let Some((c, _)) = self.peer.try_resolved()
        {
            c.record_service_running(self.handle, false);
        }
        reply.map(|_| ())
    }
}

impl PushService for Service {
    box_async! { self;
        cancel_session(s: SessionId) -> Result<bool, HostError> {
            let p = Packet::new(b::ServiceSession { handle: self.handle, session: s.to_string() });
            Ok(self.peer.call_optional(service::CANCEL_SESSION, p, Some(s)).await?.is_some_and(|r| r.message.signalled))
        }
        wait_session_idle(s: SessionId) -> Result<(), HostError> {
            let p = Packet::new(b::ServiceSession { handle: self.handle, session: s.to_string() });
            self.peer.call_optional(service::WAIT_SESSION_IDLE, p, Some(s)).await?;
            Ok(())
        }
    }
}

struct Driver {
    directory: Option<Arc<bus::Directory>>,
    peer: Peer,
    handle: u64,
    name: String,
}
impl NativeDriver for Driver {
    fn name(&self) -> &str {
        &self.name
    }
    box_async! { self;
        run_binary(req: BinaryDriverRequest, cancel: CancellationToken) -> Result<BinaryDriverReport, HostError> {
            let directory = self.directory.as_ref().ok_or_else(|| HostError::Unavailable("hya-bus disabled".into()))?;
            directory.run_binary(&self.peer, self.handle, req, cancel).await
        }
        run(req: DriverRequest, cancel: CancellationToken) -> Result<DriverReport, HostError> {
            let model = req.model.as_ref().map(|m| {
                let (p, n) = m.as_str().split_once('/').filter(|(p, n)| !p.is_empty() && !n.is_empty())
                    .ok_or_else(|| HostError::InvalidInput(format!("driver model `{m}` must have the form provider/model")))?;
                Ok::<_, HostError>(w::ModelRef { provider: p.into(), model: n.into(), reasoning: None })
            }).transpose()?;
            let mut pkt = Packet::new(b::RunRequest {
                handle: self.handle, session: req.session.to_string(), agent: req.agent.map(|a| a.to_string()),
                model, workdir: req.workdir.into_os_string().into_vec(), args: None, read_only: false,
            });
            pkt.message.args = driver_args::attach(&mut pkt, req.args)?;
            let r = self.peer.call(driver::RUN, pkt, Some(req.session), Some(&cancel)).await?.message;
            Ok(DriverReport { stdout: r.stdout, stderr: r.stderr, exit_code: r.exit_code })
        }
    }
}

struct Uri {
    peer: Peer,
    handle: u64,
    desc: b::UriRegistration,
}
fn uri_ctx(ctx: &DynamicUriCtx<'_>, bundle: &str) -> b::UriContext {
    b::UriContext {
        session: ctx.session.map(|id| id.to_string()),
        fence: ctx
            .actor_claim
            .map(|c| crate::tool_loader::wire_actor_claim(c, bundle)),
        workdir: ctx.workdir.as_os_str().as_bytes().to_vec(),
    }
}
fn handle_err(e: HostError) -> HandleError {
    match e {
        HostError::NotFound(m) => HandleError::NotFound(m),
        HostError::InvalidInput(m) => HandleError::MalformedPath(m),
        HostError::PermissionDenied(m) => HandleError::PermissionDenied(m),
        other => HandleError::Handler(other.to_string()),
    }
}
impl DynamicUriHandler for Uri {
    fn scheme(&self) -> &str {
        &self.desc.scheme
    }
    fn writable(&self) -> bool {
        self.desc.writable
    }
    box_async! { self;
        read(ctx: DynamicUriCtx<'a>, uri: &'a str) -> Result<DynamicUriContent, HandleError> {
            let req = Packet::new(b::UriReadRequest { handle: self.handle, context: Some(uri_ctx(&ctx, self.peer.bundle())), uri: uri.into() });
            let r = self.peer.call(uri_handler::READ, req, ctx.session, None).await.map_err(handle_err)?;
            let bref = r.message.body.as_ref().ok_or_else(|| HandleError::MalformedPath("missing URI body".into()))?;
            let (_, data) = attachment(&r, bref, rpc_error).map_err(handle_err)?;
            let body = std::str::from_utf8(data).map_err(|e| HandleError::MalformedPath(e.to_string()))?.into();
            Ok(DynamicUriContent { body, media_type: r.message.media_type.clone(), metadata: decode_json(&r, r.message.metadata.as_ref()).map_err(handle_err)? })
        }
        write(ctx: DynamicUriCtx<'a>, uri: &'a str, content: &'a str) -> Result<Value, HandleError> {
            if !self.desc.writable { return Err(HandleError::PermissionDenied(format!("{uri} is read-only"))); }
            let mut pkt = Packet::new(b::WriteRequest { handle: self.handle, context: Some(uri_ctx(&ctx, self.peer.bundle())), uri: uri.into(), content: None });
            pkt.message.content = Some(pkt.attach(Attachment::Bytes { media: MEDIA_TEXT, data: content.as_bytes().to_vec() }).map_err(|e| handle_err(rpc_error(e)))?);
            let r = self.peer.call(uri_handler::WRITE, pkt, ctx.session, None).await.map_err(handle_err)?;
            Ok(decode_json(&r, r.message.result.as_ref()).map_err(handle_err)?.unwrap_or(Value::Null))
        }
    }
}

fn collect_exports(
    bundle: &Bundle,
    loaded: &Arc<LazyLoaded>,
    leases: &Arc<Leases>,
    rewrites: &Arc<rewrite::Scopes>,
    skip_services: bool,
    directory: Option<&Arc<bus::Directory>>,
) -> Result<(Registrations, Vec<Arc<Service>>), HostError> {
    let (mut regs, mut svcs, mut names, peer) = (
        Registrations::default(),
        Vec::new(),
        HashSet::new(),
        Peer::Lazy(Arc::clone(loaded)),
    );
    for exp in &loaded.description.exports {
        let (iface, cap) = match exp.interface.as_str() {
            "hya.native.v3.bundle.Service" => (service::ID, Cap::Services),
            "hya.native.v3.bundle.Driver" => (driver::ID, Cap::Drivers),
            "hya.native.v3.bundle.Rewriter" => (rewriter::ID, Cap::Rewriters),
            "hya.native.v3.bundle.PostWrite" => (post_write::ID, Cap::Tools),
            _ => continue,
        };
        require(bundle, cap)?;
        if exp.name.trim().is_empty() || !names.insert((iface, &exp.name)) {
            return Err(HostError::InvalidInput(format!(
                "invalid or repeated {iface} export name {:?}",
                exp.name
            )));
        }
        match iface {
            service::ID if skip_services => {}
            service::ID => svcs.push(Arc::new(Service {
                name: exp.name.clone(),
                handle: exp.handle,
                peer: peer.clone(),
                leases: Arc::downgrade(leases),
                lifecycle: tokio::sync::Mutex::new(false),
            })),
            rewriter::ID => regs.rewriters.push(Arc::new(rewrite::NativeRewriter {
                peer: peer.clone(),
                handle: exp.handle,
                scopes: Arc::clone(rewrites),
            })),
            post_write::ID => regs
                .post_write_normalizers
                .push(Arc::new(rewrite::Normalizer {
                    peer: peer.clone(),
                    handle: exp.handle,
                })),
            _ => regs.drivers.push(Arc::new(Driver {
                directory: directory.cloned(),
                peer: peer.clone(),
                handle: exp.handle,
                name: exp.name.clone(),
            })),
        }
    }
    for reg in &loaded.description.registrations {
        if let Some(w::handshake::registration::Descriptor::Uri(desc)) = &reg.descriptor {
            require(bundle, Cap::Schemas)?;
            regs.uri_handlers.push((
                desc.description.clone(),
                Arc::new(Uri {
                    peer: peer.clone(),
                    handle: reg.handle,
                    desc: desc.clone(),
                }),
            ));
        }
    }
    Ok((regs, svcs))
}

#[derive(Default)]
pub(crate) struct Registrations {
    pub governor: Option<Arc<governor::Instance>>,
    pub rewriters: Vec<Arc<dyn crate::tool::rewrite::Rewriter>>,
    pub post_write_normalizers: Vec<Arc<dyn crate::tool::PostWriteNormalizer>>,
    pub uri_handlers: Vec<(String, Arc<dyn DynamicUriHandler>)>,
    pub drivers: Vec<Arc<dyn NativeDriver>>,
}

// --- Descriptor Cache ---

pub(crate) mod descriptor_cache {
    use std::collections::BTreeMap;
    use std::io::Write as _;
    use std::path::{Path, PathBuf};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    };

    use crate::bundle::Bundle;
    use crate::tool_loader::ABI_VERSION_V3;
    use hya_native_v3_wire::{
        ffi::ENCODING_PROTOBUF,
        rpc::{Packet, decode_message},
        wire::handshake::DescribeResponse,
    };
    use serde::{Deserialize, Serialize};

    use super::lock;

    const CACHE_FILE: &str = "native-v3-descriptors-v2.bin";
    const MAX_BYTES: usize = 16 * 1024 * 1024;

    #[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
    struct CacheKey {
        prepared_digest: String,
        library_sha256: String,
        official: bool,
    }
    #[derive(Clone, Serialize, Deserialize)]
    struct StoredEntry {
        describe_pb: Vec<u8>,
        granted_interfaces: Vec<u32>,
    }
    #[derive(Serialize, Deserialize)]
    struct DiskFile {
        version: u32,
        abi: u32,
        hya_version: String,
        entries: Vec<(CacheKey, StoredEntry)>,
    }

    #[derive(Clone)]
    pub(crate) struct CachedDescriptor {
        pub(crate) description: Arc<DescribeResponse>,
        pub(crate) granted_interfaces: Vec<u32>,
    }
    pub(crate) struct PendingDescriptor {
        key: CacheKey,
        entry: StoredEntry,
    }
    type CacheMap = BTreeMap<CacheKey, StoredEntry>;
    struct CacheState {
        path: Option<PathBuf>,
        entries: CacheMap,
    }

    static CACHE: Mutex<CacheState> = Mutex::new(CacheState {
        path: None,
        entries: BTreeMap::new(),
    });
    static WRITE_LOCK: Mutex<()> = Mutex::new(());
    static WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

    fn cache_path() -> Option<PathBuf> {
        (!std::env::var_os("HYA_DISABLE_NATIVE_DESCRIPTOR_CACHE").is_some_and(|v| v == "1"))
            .then(|| crate::version::paths::cache_dir().map(|d| d.join(CACHE_FILE)))
            .flatten()
    }

    fn bundle_key(bundle: &Bundle, official: bool) -> Option<CacheKey> {
        let rt = bundle.runtime()?;
        let lib = rt.library.as_deref()?;
        let res = bundle.extensions().iter().find(|r| r.source_path == lib)?;
        let sha = rt
            .native_artifact
            .as_ref()
            .map_or(res.digest.as_str(), |a| a.library_sha256.as_str());
        Some(CacheKey {
            prepared_digest: bundle.digest().to_owned(),
            library_sha256: sha.to_ascii_lowercase(),
            official,
        })
    }

    fn encode_file(entries: &CacheMap) -> Option<Vec<u8>> {
        let f = DiskFile {
            version: 3,
            abi: ABI_VERSION_V3,
            hya_version: crate::version::VERSION.into(),
            entries: entries
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        };
        serde_json::to_vec(&f).ok().filter(|b| b.len() <= MAX_BYTES)
    }

    fn decode_file(bytes: &[u8]) -> Option<CacheMap> {
        let f: DiskFile = serde_json::from_slice(bytes).ok()?;
        (f.version == 3 && f.abi == ABI_VERSION_V3 && f.hya_version == crate::version::VERSION)
            .then(|| f.entries.into_iter().collect())
    }

    fn ensure_loaded(state: &mut CacheState, path: &Path) {
        if state.path.as_deref() != Some(path) {
            state.path = Some(path.to_path_buf());
            state.entries = std::fs::metadata(path)
                .ok()
                .filter(|m| m.is_file() && m.len() <= MAX_BYTES as u64)
                .and_then(|_| std::fs::read(path).ok())
                .and_then(|b| decode_file(&b))
                .unwrap_or_default();
        }
    }

    pub(crate) fn lookup(bundle: &Bundle, official: bool) -> Option<CachedDescriptor> {
        let (path, key) = (cache_path()?, bundle_key(bundle, official)?);
        let stored = {
            let mut s = lock(&CACHE);
            ensure_loaded(&mut s, &path);
            s.entries.get(&key).cloned()?
        };
        Some(CachedDescriptor {
            description: Arc::new(decode_message(&stored.describe_pb, ENCODING_PROTOBUF).ok()?),
            granted_interfaces: stored.granted_interfaces,
        })
    }

    pub(crate) fn prepare_entry(
        bundle: &Bundle,
        official: bool,
        desc: &DescribeResponse,
        granted_interfaces: Vec<u32>,
    ) -> Option<PendingDescriptor> {
        let key = bundle_key(bundle, official)?;
        let describe_pb = Packet::<_, ()>::new(desc.clone())
            .encode(ENCODING_PROTOBUF)
            .ok()?
            .message;
        Some(PendingDescriptor {
            key,
            entry: StoredEntry {
                describe_pb,
                granted_interfaces,
            },
        })
    }

    pub(crate) fn store_batch(entries: Vec<PendingDescriptor>) {
        if entries.is_empty() {
            return;
        }
        let Some(path) = cache_path() else { return };
        let (seq, snap) = {
            let mut s = lock(&CACHE);
            ensure_loaded(&mut s, &path);
            let mut changed = false;
            for p in entries {
                if s.entries.get(&p.key).is_none_or(|e| {
                    e.describe_pb != p.entry.describe_pb
                        || e.granted_interfaces != p.entry.granted_interfaces
                }) {
                    s.entries.insert(p.key, p.entry);
                    changed = true;
                }
            }
            if !changed {
                return;
            }
            (
                WRITE_SEQ.fetch_add(1, Ordering::AcqRel) + 1,
                encode_file(&s.entries),
            )
        };
        let Some(bytes) = snap else { return };
        let flush = move || {
            let _g = lock(&WRITE_LOCK);
            if WRITE_SEQ.load(Ordering::Acquire) == seq {
                use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
                static NEXT: AtomicU64 = AtomicU64::new(0);
                if let Some(p) = path.parent() {
                    let _ = std::fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(p);
                }
                let tmp = path.with_file_name(format!(
                    ".{CACHE_FILE}.{}.{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                let ok = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&tmp)
                    .and_then(|mut f| f.write_all(&bytes))
                    .and_then(|()| std::fs::rename(&tmp, &path));
                if ok.is_err() {
                    let _ = std::fs::remove_file(&tmp);
                }
            }
        };
        if let Ok(h) = tokio::runtime::Handle::try_current() {
            h.spawn_blocking(flush);
        } else {
            flush();
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn round_trips_descriptor_cache_and_rejects_corrupt_bytes() -> anyhow::Result<()> {
            let desc = DescribeResponse {
                bundle_id: "acme/provider".into(),
                bundle_version: "1.0.0".into(),
                ..Default::default()
            };
            let enc = Packet::<_, ()>::new(desc)
                .encode(ENCODING_PROTOBUF)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let key = CacheKey {
                prepared_digest: "a".repeat(64),
                library_sha256: "b".repeat(64),
                official: true,
            };
            let entries = BTreeMap::from([(
                key.clone(),
                StoredEntry {
                    describe_pb: enc.message,
                    granted_interfaces: vec![1, 2, 3],
                },
            )]);
            let bytes = encode_file(&entries).ok_or_else(|| anyhow::anyhow!("encode failed"))?;
            let dec = decode_file(&bytes).ok_or_else(|| anyhow::anyhow!("decode failed"))?;
            let st = dec.get(&key).ok_or_else(|| anyhow::anyhow!("missing"))?;
            let rt: DescribeResponse = decode_message(&st.describe_pb, ENCODING_PROTOBUF)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            assert_eq!(
                (rt.bundle_id.as_str(), st.granted_interfaces.as_slice()),
                ("acme/provider", &[1, 2, 3][..])
            );
            assert!(decode_file(&bytes[..bytes.len() - 1]).is_none());
            Ok(())
        }
    }
}

const GOVERNOR_INTERFACE: (&str, u32, u32) = (
    "hya.native.v3.host.StreamGovernor",
    stream_governor::ID,
    stream_governor::REVISION,
);

struct GovHandler(governor::Control, Arc<governor::Instance>);
impl stream_governor::Handler<Incoming, Attachment> for GovHandler {
    rpc_handler! { self;
        configure(pkt: h::ConfigureRequest) -> w::Empty { self.0.configure(&self.1, pkt.message)?; Ok(Packet::default()) }
    }
}

#[cfg(test)]
#[path = "native_v3_tests.rs"]
mod tests;
#[cfg(test)]
pub(super) use tests::prepared as test_host_catalog;
