use std::collections::HashSet;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use hya_domain::domain::SessionId;
#[cfg(test)]
use hya_native_v3_wire::rpc::FrameBatch;
use hya_native_v3_wire::{
    dispatch,
    handles::{HandleIdentity, HandleTable},
    panic::contain,
    rpc::{CallError, Method, Packet, WireMessage},
    wire,
};
use tokio::runtime::Runtime;
use tokio::sync::watch;
use tokio_util::task::TaskTracker;

use super::conduit::{Conduit, Conduits, raw as conduit_raw};
use super::payload::{Attachment, Payload, Slabs, alloc_slab, discard, slice};
use super::rpc::report_panic;
use super::rpc::{
    Call, CallOptions, EventStager, Frame, FrameCallback, HostObject, Inbound, Outbound,
    ReversePeer, call_opts, lock, next_call_id,
};
use super::{
    V3Failure,
    completions::{CompletionHub, ToolBatchMetrics},
    control::Controls,
    ffi, scope,
};

/// Time budget for each teardown phase: application service stop, loader drain,
/// and `finish`. Longer than the 5 s turn-drain deadline.
pub const TEARDOWN_DEADLINE: Duration = Duration::from_secs(10);

pub(super) fn executor() -> Result<&'static Runtime, V3Failure> {
    hya_native_v3_transport::executor().map_err(V3Failure::Library)
}

pub(super) struct Anchor {
    pub(super) table: ffi::HostTable,
    pub(super) bundle_id: String,
    pub(super) inbound: Weak<Inbound>,
    pub(super) slabs: Arc<Slabs>,
    pub(super) conduits: Arc<Conduits>,
    handles: Arc<HandleTable<HostObject>>,
    releases: TaskTracker,
    pub(super) runtime: tokio::runtime::Handle,
    pub(super) allocating: AtomicBool,
}

// SAFETY: table is immutable; ctx points to boxed Anchor with synchronized state.
unsafe impl Send for Anchor {}
unsafe impl Sync for Anchor {}

impl Anchor {
    pub(super) fn guarded<T>(&self, fallback: T, f: impl FnOnce() -> T) -> T {
        contain(&self.bundle_id, f).unwrap_or_else(|msg| {
            self.conduits.close_all();
            let id = self.bundle_id.clone();
            self.runtime.spawn_blocking(move || report_panic(&id, &msg));
            fallback
        })
    }

    fn dispose_handles(&self, removed: Vec<HostObject>) {
        if !removed.is_empty() {
            let id = self.bundle_id.clone();
            self.releases.spawn_blocking_on(
                move || {
                    for v in removed {
                        if let Err(m) = contain(&id, || drop(v)) {
                            report_panic(&id, &m);
                        }
                    }
                },
                &self.runtime,
            );
        }
    }

    pub(super) fn open(
        bundle_id: &str,
        log: ffi::LogFn,
    ) -> Result<(AnchorLease, Arc<Inbound>, u64), V3Failure> {
        static NEXT_GEN: AtomicU64 = AtomicU64::new(1);
        #[allow(deprecated)]
        let gen_id = NEXT_GEN
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| V3Failure::Library("ABI v3 generation IDs exhausted".into()))?;
        let (slabs, handles, conduits) = (
            Arc::new(Slabs::new(gen_id)),
            Arc::new(HandleTable::new(gen_id)),
            Arc::new(Conduits::default()),
        );
        let inbound = Arc::new(Inbound::new(
            Arc::from(bundle_id),
            executor()?.handle().clone(),
            Arc::clone(&slabs),
            Arc::clone(&handles),
            Arc::clone(&conduits),
        ));
        let anchor = NonNull::from(Box::leak(Box::new(Self {
            table: ffi::HostTable {
                abi_major: ffi::ABI_MAJOR,
                struct_size: size_of::<ffi::HostTable>() as u32,
                ctx: ptr::null_mut(),
                call: Some(host_call),
                cancel: Some(host_cancel),
                alloc_batch_buf: Some(alloc),
                release_batch_buf: Some(release_slab),
                conduit_open: None,
                conduit_push: None,
                conduit_drain: None,
                conduit_close: Some(conduit_close),
                log: Some(log),
                grant: Some(host_grant),
                release_handles: Some(release_handles),
                release_batch_bufs: Some(release_slabs),
                invoke: Some(host_invoke),
                cancel_call: Some(host_cancel),
                conduit_open_batch: Some(conduit_open_batch),
                conduit_push_batch: Some(conduit_push_batch),
                conduit_drain_batch: Some(conduit_drain_batch),
            },
            bundle_id: bundle_id.to_owned(),
            inbound: Arc::downgrade(&inbound),
            slabs,
            conduits,
            handles,
            releases: TaskTracker::new(),
            runtime: inbound.runtime.clone(),
            allocating: AtomicBool::new(false),
        })));
        unsafe { (*anchor.as_ptr()).table.ctx = anchor.as_ptr().cast() };
        Ok((AnchorLease(anchor), inbound, gen_id))
    }
}

pub(super) struct AnchorLease(NonNull<Anchor>);
unsafe impl Send for AnchorLease {}

impl AnchorLease {
    pub(super) fn get(&self) -> &Anchor {
        unsafe { self.0.as_ref() }
    }
    pub(super) fn reclaim(self) {
        drop(unsafe { Box::from_raw(self.0.as_ptr()) });
    }
}

unsafe extern "C" fn host_call(
    ctx: *mut c_void,
    h: *const ffi::CallHeader,
    cb: ffi::CompleteFn,
    user: *mut c_void,
    f: Option<ffi::FrameFn>,
    out_c: *mut ffi::Cancel,
) {
    unsafe { dispatch_host(ctx, h, cb, user, f.map(FrameCallback::Legacy), out_c) };
}

unsafe extern "C" fn host_invoke(
    ctx: *mut c_void,
    h: *const ffi::CallHeader,
    cb: ffi::CompleteFn,
    user: *mut c_void,
    f: Option<ffi::FrameBatchFn>,
) {
    unsafe {
        dispatch_host(
            ctx,
            h,
            cb,
            user,
            f.map(FrameCallback::Counted),
            ptr::null_mut(),
        )
    };
}

unsafe fn dispatch_host(
    ctx: *mut c_void,
    h: *const ffi::CallHeader,
    cb: ffi::CompleteFn,
    user: *mut c_void,
    f: Option<FrameCallback>,
    out_c: *mut ffi::Cancel,
) {
    let anchor = unsafe { &*ctx.cast::<Anchor>() };
    let (code, msg) = match contain(&anchor.bundle_id, || {
        anchor
            .inbound
            .upgrade()
            .map(|inb| unsafe { inb.invoke(h, cb, user, f, out_c) })
            .is_some()
    }) {
        Ok(true) => return,
        Ok(false) => (ffi::STATUS_UNAVAILABLE, String::new()),
        Err(m) => {
            anchor.conduits.close_all();
            (ffi::STATUS_INTERNAL, m)
        }
    };
    if !out_c.is_null() {
        unsafe { out_c.write(0) };
    }
    let id = if !h.is_null() && (unsafe { (*h).struct_size } as usize) >= ffi::CALL_HEADER_V3_0_SIZE
    {
        unsafe { (*h).call_id }
    } else {
        0
    };
    if id != 0 {
        unsafe { discard((*h).attachments, &anchor.slabs) };
    }
    let st = ffi::Status {
        code,
        message: super::payload::bytes(msg.as_bytes()),
        detail: super::payload::EMPTY,
    };
    unsafe { cb(user, id, &st, super::payload::EMPTY, ptr::null()) };
}

macro_rules! anchor_fn {
    ($vis:vis $name:ident($a:ident $(, $arg:ident: $ty:ty)*) -> $ret:ty = $fb:expr; $body:expr) => {
        $vis unsafe extern "C" fn $name(ctx: *mut c_void, $($arg: $ty),*) -> $ret {
            let $a = unsafe { &*ctx.cast::<Anchor>() };
            $a.guarded($fb, || $body)
        }
    };
}

anchor_fn!(host_cancel(a, id: u64) -> () = (); if let Some(inb) = a.inbound.upgrade() { inb.cancel(id); });
anchor_fn!(host_grant(a, id: u64, credits: u64) -> ffi::StatusCode = ffi::STATUS_INTERNAL; a.inbound.upgrade().map_or(ffi::STATUS_NOT_FOUND, |inb| inb.grant(id, credits)));
anchor_fn!(release_slab(a, id: ffi::Handle) -> () = (); { a.slabs.remove(id); });
anchor_fn!(release_slabs(a, ids: *const ffi::Handle, len: usize) -> () = (); if let Some(ids) = unsafe { slice(ids, len) } { a.slabs.release(ids); });
anchor_fn!(release_handles(a, ids: *const ffi::Handle, len: usize) -> () = (); if let Some(ids) = unsafe { slice(ids, len) } { a.dispose_handles(ids.iter().filter_map(|&id| a.handles.remove(id)).collect()); });
anchor_fn!(alloc(a, size: usize, out_id: *mut ffi::Handle, out_ptr: *mut *mut u8) -> ffi::StatusCode = ffi::STATUS_INTERNAL; unsafe {
    alloc_slab(&a.slabs, a.allocating.load(Ordering::Acquire), size, out_id, out_ptr)
});
anchor_fn!(conduit_open_batch(a, token: ffi::Handle, config: *const ffi::ConduitConfig, out: *mut ffi::ConduitHandle) -> ffi::StatusCode = ffi::STATUS_INTERNAL; {
    let Some(inbound) = a.inbound.upgrade() else {
        if out.is_null()
            || config.is_null()
            || (unsafe { config.cast::<u32>().read() } as usize) < size_of::<ffi::ConduitConfig>()
        {
            return ffi::STATUS_INVALID_ARGUMENT;
        }
        unsafe { out.write(0) };
        return ffi::STATUS_CLOSED;
    };
    let has_scope = lock(&inbound.scopes).contains_key(&token);
    unsafe { conduit_raw::open_batch(&a.conduits, &a.runtime, has_scope, config, out) }
});
anchor_fn!(conduit_push_batch(a, id: ffi::ConduitHandle, headers: *const c_void, len: usize, stride: usize, out: *mut ffi::ConduitPushBatchResult) -> ffi::StatusCode = ffi::STATUS_INTERNAL; unsafe {
    conduit_raw::push_batch(&a.conduits, &a.slabs, id, headers, len, stride, out)
});
anchor_fn!(conduit_drain_batch(a, id: ffi::ConduitHandle, session_id: u64, out: *mut ffi::ConduitRead, cap: usize, out_len: *mut usize) -> ffi::StatusCode = ffi::STATUS_INTERNAL; unsafe {
    conduit_raw::drain_batch(&a.conduits, &a.slabs, id, session_id, out, cap, out_len)
});
anchor_fn!(conduit_close(a, id: ffi::Handle, out: *mut ffi::ConduitCloseResult) -> ffi::StatusCode = ffi::STATUS_INTERNAL; unsafe {
    conduit_raw::close(&a.conduits, id, out)
});

#[cfg(test)]
pub(crate) struct CountedCall<O> {
    call: Call,
    encoding: u32,
    client: V3Client,
    output: std::marker::PhantomData<fn() -> O>,
}

#[cfg(test)]
impl<O: WireMessage> CountedCall<O> {
    pub(crate) fn grant(&self, credits: u64) -> Result<(), CallError> {
        match self.client.grant(self.call.id(), credits) {
            ffi::STATUS_OK => Ok(()),
            code => Err(code.into()),
        }
    }
    pub(crate) async fn wait(self) -> Result<Packet<O, Attachment>, CallError> {
        Result::<Payload, CallError>::from(self.call.wait().await)?.decode(self.encoding)
    }
}

// The generation negotiates its encodings and service handles once.
// Cloning a caller must not allocate or retain the lifecycle itself.
struct ClientBindings {
    generation: u64,
    encodings: Box<[u32]>,
    services: Box<[u64]>,
    // Only explicit Driver exports in a generation granted the directory.
    unary_drivers: Option<Box<[u64]>>,
    managed_services: Mutex<Option<HashSet<u64>>>,
    tools: Arc<CompletionHub>,
}

fn unary_drivers(
    declared: &[wire::handshake::Export],
    neg: &wire::handshake::NegotiateRequest,
) -> Option<Box<[u64]>> {
    let (name, id, revision) = super::BUS_INTERFACE;
    if !neg
        .granted
        .iter()
        .any(|g| g.interface == name && g.interface_id == id && g.revision >= revision)
    {
        return None;
    }
    let mut drivers: Vec<_> = declared
        .iter()
        .filter(|e| {
            e.interface == "hya.native.v3.bundle.Driver"
                && (e.interface_id == 0 || e.interface_id == dispatch::bundle::driver::ID)
                && e.revision >= dispatch::bundle::driver::REVISION
                && e.handle != 0
        })
        .map(|e| e.handle)
        .collect();
    drivers.sort_unstable();
    Some(drivers.into_boxed_slice())
}

/// A cloneable caller bound to a negotiated generation.
#[derive(Clone)]
pub struct V3Client {
    bindings: Arc<ClientBindings>,
    pub(super) outbound: Arc<Outbound>,
}

impl V3Client {
    /// Cancelled bus requests still waiting for provider termination.
    pub fn pending_bus_drains(&self) -> usize {
        self.outbound.bus_drains.len()
    }

    /// Snapshot counters for the tool conduit transport in this generation.
    pub fn tool_batch_metrics(&self) -> ToolBatchMetrics {
        self.tools().metrics.snapshot()
    }

    /// Whether this generation still admits new calls.
    pub fn accepts_calls(&self) -> bool {
        self.outbound.accepts_calls()
    }
    pub(super) fn tools(&self) -> &Arc<CompletionHub> {
        &self.bindings.tools
    }
    /// Take the host endpoint of a conduit opened by this bundle generation.
    pub fn take_conduit(&self, id: ffi::ConduitHandle) -> Result<Conduit, ffi::StatusCode> {
        self.outbound.conduits.take(id)
    }
    fn check_encoding(&self, encoding: u32) -> Result<(), ffi::StatusCode> {
        self.bindings
            .encodings
            .contains(&encoding)
            .then_some(())
            .ok_or(ffi::STATUS_INVALID_ARGUMENT)
    }
    pub(crate) async fn call<I: WireMessage, O: WireMessage>(
        &self,
        m: Method<I, O>,
        opts: CallOptions,
        req: Packet<I, Attachment>,
    ) -> Result<Packet<O, Attachment>, CallError> {
        m.call(opts.encoding, req, |id, payload| async move {
            self.invoke(
                CallOptions {
                    interface_id: id.interface,
                    method_id: id.method,
                    ..opts
                },
                payload,
                None,
            )?
            .wait()
            .await
            .into()
        })
        .await
    }
    #[cfg(test)]
    pub(crate) fn invoke_counted<I: WireMessage, O: WireMessage, F: WireMessage>(
        &self,
        m: Method<I, O>,
        opts: CallOptions,
        req: Packet<I, Attachment>,
        on_frame: impl Fn(Result<FrameBatch<F, Attachment>, CallError>) + Send + Sync + 'static,
    ) -> Result<CountedCall<O>, CallError> {
        let enc = opts.encoding;
        let call = self.invoke(
            CallOptions {
                interface_id: m.id.interface,
                method_id: m.id.method,
                ..opts
            },
            req.encode(enc)?,
            Some(Box::new(move |f| on_frame(f.decode(enc)))),
        )?;
        Ok(CountedCall {
            call,
            encoding: enc,
            client: self.clone(),
            output: std::marker::PhantomData,
        })
    }
    /// Start an invocation.
    pub fn invoke(
        &self,
        opts: CallOptions,
        payload: Payload,
        frame: Option<Box<dyn Fn(Frame) + Send + Sync>>,
    ) -> Result<Call, ffi::StatusCode> {
        self.check_encoding(opts.encoding)?;
        self.outbound.invoke(opts, payload, frame, None, false)
    }
    /// Start a call with a host-minted token for this session's run notices.
    pub fn invoke_for_session(
        &self,
        session: SessionId,
        opts: CallOptions,
        payload: Payload,
        frame: Option<Box<dyn Fn(Frame) + Send + Sync>>,
    ) -> Result<Call, ffi::StatusCode> {
        self.check_encoding(opts.encoding)?;
        self.outbound
            .invoke(opts, payload, frame, Some(session), false)
    }

    /// Start a `Scoped` `CapabilityProvider` invocation with a session-scoped
    /// `context_token` (no `EXECUTE_ONLY` bit), optional event stager, and the
    /// executed layer and call chain for `InvokeNext`.
    pub fn invoke_scoped_capability(
        &self,
        session: SessionId,
        opts: CallOptions,
        payload: Payload,
        stage: Option<Arc<EventStager>>,
        layer: Option<super::BusLayer>,
        call_chain: crate::tool::call_chain::CallChain,
    ) -> Result<Call, ffi::StatusCode> {
        self.check_encoding(opts.encoding)?;
        let id = next_call_id().ok_or(ffi::STATUS_RESOURCE_EXHAUSTED)?;
        let scope = scope::Scope {
            session: Some(session),
            stage,
            layer,
            call_chain: Some(call_chain),
            ..Default::default()
        };
        self.outbound
            .invoke_scoped_capability(id, opts, payload, scope)
    }

    /// Allocate a host-managed Slab conduit (`conduit_*_batch`) for a native bus stream.
    pub fn open_bus_conduit(
        &self,
        cfg: ffi::ConduitConfig,
    ) -> Result<(ffi::ConduitHandle, Conduit), ffi::StatusCode> {
        self.outbound
            .conduits
            .open_host(cfg, &self.outbound.runtime)
    }
    /// Run an explicitly requested unary binary driver. The host supplies both
    /// the session and the directory authenticated for this generation. Neither
    /// authority can be assigned by the native transformation.
    pub async fn run_binary_driver(
        &self,
        handle: u64,
        ctx: super::BusContext,
        schema: [u8; 32],
        payload: Vec<u8>,
        directory: Arc<dyn super::BusHost>,
    ) -> Result<wire::host::InvokeCapabilityResponse, CallError> {
        let drivers = self
            .bindings
            .unary_drivers
            .as_deref()
            .ok_or(ffi::STATUS_PERMISSION_DENIED)?;
        if drivers.binary_search(&handle).is_err() {
            return Err(ffi::STATUS_NOT_FOUND.into());
        }
        self.outbound
            .run_binary_driver(handle, ctx, schema, payload, directory)
            .await
    }

    /// Try a generation's optional projection of a JSON Driver.Run request.
    /// Only a decline before dispatch returns None. A completed attempt,
    /// including any error from the directory, must never be retried.
    /// Accepted calls may consume a string in args. A decline leaves it intact.
    pub async fn try_json_driver(
        &self,
        handle: u64,
        ctx: super::BusContext,
        args: &mut serde_json::Value,
        directory: Arc<dyn super::BusHost>,
    ) -> Result<Option<String>, CallError> {
        let Some(drivers) = self.bindings.unary_drivers.as_deref() else {
            return Ok(None);
        };
        if drivers.binary_search(&handle).is_err() {
            return Err(ffi::STATUS_NOT_FOUND.into());
        }
        self.outbound
            .try_json_driver(handle, ctx, args, directory)
            .await
    }

    /// Record whether an application-managed service needs Stop during loader teardown.
    pub fn record_service_running(&self, handle: u64, running: bool) {
        let mut managed = lock(&self.bindings.managed_services);
        let Some(services) = managed.as_mut() else {
            unreachable!("application must opt into managing service lifecycle")
        };
        if running {
            services.insert(handle);
        } else {
            services.remove(&handle);
        }
    }
    /// Build a staged request with the same token supplied in its call header.
    pub fn invoke_with_staging_token(
        &self,
        session: SessionId,
        opts: CallOptions,
        stage: Arc<EventStager>,
        payload: impl FnOnce(u64) -> Result<Payload, ffi::StatusCode>,
    ) -> Result<Call, ffi::StatusCode> {
        self.check_encoding(opts.encoding)?;
        let id = next_call_id().ok_or(ffi::STATUS_RESOURCE_EXHAUSTED)?;
        let scope = scope::Scope {
            session: Some(session),
            stage: Some(stage),
            ..Default::default()
        };
        self.outbound
            .invoke_scoped(id, opts, payload(id)?, None, Some(scope), false)
    }
    /// Signal advisory cancellation without freeing request state.
    pub fn cancel(&self, call_id: u64) {
        self.outbound.cancel(call_id);
    }
    #[cfg(test)]
    pub(crate) fn grant(&self, call_id: u64, credits: u64) -> ffi::StatusCode {
        self.outbound.grant(call_id, credits)
    }
    pub(crate) fn identity(&self, handle_id: ffi::Handle) -> HandleIdentity {
        HandleIdentity {
            bundle_generation: self.bindings.generation,
            handle_id,
        }
    }
    #[cfg(test)]
    pub(crate) fn release_handles(&self, handles: &[HandleIdentity]) -> ffi::StatusCode {
        if handles
            .iter()
            .any(|k| k.bundle_generation != self.bindings.generation)
        {
            return ffi::STATUS_INVALID_ARGUMENT;
        }
        if handles
            .iter()
            .any(|k| self.bindings.services.binary_search(&k.handle_id).is_ok())
        {
            return ffi::STATUS_FAILED_PRECONDITION;
        }
        self.outbound
            .release(&handles.iter().map(|k| k.handle_id).collect::<Vec<_>>())
    }
}

/// Result of stopping one native generation.
#[derive(Clone, Debug, Default)]
pub struct ShutdownReport {
    /// Service handles whose Stop RPC failed and the returned statuses.
    pub service_errors: Vec<(HandleIdentity, ffi::StatusCode)>,
    /// Status returned by the optional native finish function.
    pub finish_status: Option<ffi::StatusCode>,
    /// Host instance handles the peer left outstanding.
    pub leaked_handles: usize,
    /// Host slab allocations the peer left outstanding.
    pub leaked_slabs: usize,
}

pub(super) struct Lifecycle {
    pub(super) controls: Arc<Controls>,
    client: V3Client,
    runtime: tokio::runtime::Handle,
    anchor: Mutex<Option<AnchorLease>>,
    inbound: Arc<Inbound>,
    result: watch::Sender<Option<ShutdownReport>>,
    exports: Vec<u64>,
    encoding: wire::Encoding,
    _library: Option<Arc<super::library_cache::NativeLibraryHandle>>,
    #[cfg(test)]
    teardown_deadline: Mutex<Duration>,
}

impl Lifecycle {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        anchor: AnchorLease,
        inbound: Arc<Inbound>,
        table: ffi::BundleTable,
        call: ffi::CallFn,
        generation: u64,
        regs: &[(u32, u64)],
        declared: &[wire::handshake::Export],
        neg: &wire::handshake::NegotiateRequest,
        library: Option<Arc<super::library_cache::NativeLibraryHandle>>,
    ) -> Arc<Self> {
        let mut exports: Vec<u64> = regs.iter().map(|&(_, h)| h).collect();
        exports.sort_unstable();
        exports.dedup();
        let mut services: Vec<u64> = regs
            .iter()
            .filter(|&&(i, _)| i == dispatch::INTERFACE_SERVICE)
            .map(|&(_, h)| h)
            .collect();
        services.sort_unstable();
        services.dedup();
        Arc::new(Self {
            controls: Arc::default(),
            client: V3Client {
                bindings: Arc::new(ClientBindings {
                    generation,
                    services: services.into_boxed_slice(),
                    unary_drivers: unary_drivers(declared, neg),
                    managed_services: Mutex::default(),
                    tools: Arc::default(),
                    encodings: neg.encodings.iter().map(|&e| e as u32).collect(),
                }),
                outbound: Arc::new(Outbound::new(table, call, &inbound)),
            },
            runtime: inbound.runtime.clone(),
            anchor: Mutex::new(Some(anchor)),
            inbound,
            result: watch::channel(None).0,
            exports,
            encoding: neg.encoding(),
            _library: library,
            #[cfg(test)]
            teardown_deadline: Mutex::new(TEARDOWN_DEADLINE),
        })
    }

    pub(super) fn reverse_peer(&self, regs: &[(u32, u64)]) -> ReversePeer {
        ReversePeer {
            outbound: Arc::downgrade(&self.client.outbound),
            exports: Arc::from(regs),
            runtime: self.runtime.clone(),
        }
    }

    pub(super) fn start(self: &Arc<Self>) {
        let Some(anchor) = lock(&self.anchor).take() else {
            return;
        };
        self.client.outbound.close();
        anchor.get().conduits.close_all();
        self.runtime.spawn(crate::tool::deadline::inherit(
            Arc::clone(self).drain(anchor),
        ));
    }

    async fn drain(self: Arc<Self>, anchor: AnchorLease) {
        let mut report = ShutdownReport::default();
        #[cfg(test)]
        let deadline = *lock(&self.teardown_deadline);
        #[cfg(not(test))]
        let deadline = TEARDOWN_DEADLINE;
        let drained =
            tokio::time::timeout(deadline, self.quiesce(&anchor.get().conduits, &mut report)).await;
        anchor.get().allocating.store(false, Ordering::Release);
        self.inbound.clear_dispatch();
        if drained.is_err() {
            let bundle_id = &anchor.get().bundle_id;
            tracing::warn!(
                bundle_id,
                "bundle calls ignored cancellation past the drain deadline; leaking the generation"
            );
            self.client.outbound.disable();
        } else if report.service_errors.is_empty() {
            self.client.outbound.release_for_teardown(&self.exports);
            let finish = self.client.outbound.finish(&self.runtime);
            report.finish_status = tokio::time::timeout(deadline, finish).await.unwrap_or_else(
                |_| {
                    let bundle_id = &anchor.get().bundle_id;
                    tracing::warn!(
                        bundle_id,
                        "bundle finish did not return by the drain deadline; leaking the generation"
                    );
                    None
                },
            );
        } else {
            self.client.outbound.disable();
        }
        if report.finish_status == Some(ffi::STATUS_INTERNAL) {
            report_panic(&anchor.get().bundle_id, "bundle finish returned INTERNAL");
        }
        if report.finish_status == Some(ffi::STATUS_OK) {
            let a = anchor.get();
            let removed = a.handles.drain();
            report.leaked_handles = removed.len();
            a.dispose_handles(removed.into_values().collect());
            a.releases.close();
            a.releases.wait().await;
            report.leaked_slabs = a.slabs.reclaim();
            anchor.reclaim();
        } else {
            report.leaked_handles = anchor.get().handles.outstanding();
            report.leaked_slabs = anchor.get().slabs.outstanding();
        }
        self.result.send_replace(Some(report));
    }

    /// Drain both call directions and conduits, then stop exported services.
    async fn quiesce(&self, conduits: &Conduits, report: &mut ShutdownReport) {
        self.controls.drain_jobs().await;
        self.inbound.close();
        self.client.outbound.drained().await;
        self.inbound.drained().await;
        // A timed-out caller can retire before its provider. Every handoff
        // registers while the inbound or outbound call is still admitted.
        self.inbound.bus_drains.close();
        self.inbound.bus_drains.wait().await;
        conduits.drained().await;
        let managed = lock(&self.client.bindings.managed_services).clone();
        for &handle in self.client.bindings.services.iter() {
            if managed.as_ref().is_some_and(|s| !s.contains(&handle)) {
                continue;
            }
            let enc = self.encoding as u32;
            let req = wire::bundle::StopRequest {
                handle,
                cause: None,
            };
            let opts = call_opts(dispatch::INTERFACE_SERVICE, dispatch::SERVICE_STOP, enc);
            let status = match Packet::<_, Attachment>::new(req).encode(enc) {
                Ok(p) => match self.client.outbound.invoke(opts, p, None, None, true) {
                    Ok(call) => call.wait().await.code,
                    Err(code) => code,
                },
                Err(_) => ffi::STATUS_INTERNAL,
            };
            if status != ffi::STATUS_OK {
                report
                    .service_errors
                    .push((self.client.identity(handle), status));
            }
        }
        self.client.outbound.drained().await;
    }
}

impl Lifecycle {
    pub(super) fn shutdown_result(&self) -> watch::Receiver<Option<ShutdownReport>> {
        self.result.subscribe()
    }

    #[cfg(test)]
    pub(super) fn set_teardown_deadline(&self, deadline: Duration) {
        *lock(&self.teardown_deadline) = deadline;
    }

    pub(super) fn client(&self) -> V3Client {
        self.client.clone()
    }
    pub(super) fn manage_services_externally(&self) {
        *lock(&self.client.bindings.managed_services) = Some(HashSet::new());
    }
    pub(super) async fn shutdown(self: &Arc<Self>) -> ShutdownReport {
        let mut res = self.shutdown_result();
        self.start();
        let _ = res.wait_for(Option::is_some).await;
        res.borrow().clone().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    unsafe extern "C" fn quiet_log(
        _: *mut c_void,
        _: u32,
        _: ffi::Bytes,
        _: ffi::Bytes,
        _: ffi::Bytes,
    ) {
    }

    #[tokio::test]
    async fn anchor_guarded_panic_closes_conduits() {
        let (lease, _inbound, _) = Anchor::open("test/anchor-guard", quiet_log).unwrap();
        let anchor = lease.get();
        let code = anchor.guarded(ffi::STATUS_INTERNAL, || {
            std::panic::resume_unwind(Box::new("caught host panic"));
        });
        assert_eq!(code, ffi::STATUS_INTERNAL);
        let cfg = ffi::ConduitConfig {
            struct_size: size_of::<ffi::ConduitConfig>() as u32,
            direction: ffi::BUNDLE_TO_HOST,
            delivery_class: ffi::DELIVERY_LOSSLESS_ORDERED,
            record_kind: ffi::CONDUIT_RECORD_DATA,
            session_byte_cap: size_of::<ffi::ConduitRecordHeader>() as u64 * 4,
            global_byte_cap: size_of::<ffi::ConduitRecordHeader>() as u64 * 8,
            session_record_cap: 4,
            global_record_cap: 8,
        };
        let mut id = 0;
        assert_eq!(
            unsafe { anchor.table.conduit_open_batch.unwrap()(anchor.table.ctx, 0, &cfg, &mut id) },
            ffi::STATUS_CLOSED
        );
        anchor.conduits.drained().await;
        lease.reclaim();
    }
}
