//! Isolated Rust executor with terminal-once C ABI v3 wrappers.

mod binary;
mod json;
pub use binary::{BinaryDriver, BinaryStep};
pub use json::{JsonArgs, JsonDriver};

use std::collections::HashMap;
use std::ffi::c_void;
use std::future::Future;
use std::num::NonZeroU64;
use std::pin::Pin;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::runtime::{Builder, Runtime};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::ffi::*;
use crate::panic::{contain, contain_future};
use crate::rpc::{CallError, Encoded, FrameBatch, Method, Packet, WireMessage};
use crate::wire::handshake::Concurrency;

/// Application dispatch, including Describe and Negotiate handlers.
pub type Dispatch = dyn for<'call> Fn(Request<'call>) -> Pin<Box<dyn Future<Output = Response> + Send + 'call>>
    + Send
    + Sync;
/// Callback for a batch of retired bundle-owned handles.
pub type HandleRelease = dyn Fn(&[Handle]) + Send + Sync;

pub_struct! {
    Config { concurrency: Concurrency, bootstrap_encoding: u32, dispatch: Box<Dispatch> };
    #[derive(Debug, Default)] Response { code: StatusCode, message: String, payload: Vec<u8>, attachments: Vec<AttachmentData>, detail: Vec<u8> };
    #[derive(Clone, Copy)] Context { encoding: u32, deadline_mono_ns: u64, budget_ns: u64, context_token: Handle };
    #[derive(Debug)] AttachmentData { media: u32, bytes: Vec<u8> };
    Callbacks { conduit_notify: Box<dyn Fn(Handle, u32) + Send + Sync>, release_handles: Box<HandleRelease>, transfer_response_slabs: bool };
}

impl Response {
    /// Produce a status-only response.
    pub fn status(code: StatusCode) -> Self {
        Self {
            code,
            ..Self::default()
        }
    }
    /// Produce an OK response.
    pub fn ok(payload: Vec<u8>) -> Self {
        Self {
            code: STATUS_OK,
            payload,
            ..Self::default()
        }
    }
    fn internal(message: String) -> Self {
        Self {
            code: STATUS_INTERNAL,
            message,
            ..Self::default()
        }
    }
}
impl From<Result<Encoded<AttachmentData>, CallError>> for Response {
    fn from(r: Result<Encoded<AttachmentData>, CallError>) -> Self {
        match r {
            Ok(p) => Self {
                code: STATUS_OK,
                payload: p.message,
                attachments: p.attachments,
                ..Self::default()
            },
            Err(e) => Self {
                code: e.code,
                message: e.message,
                detail: e.detail,
                ..Self::default()
            },
        }
    }
}
impl From<Response> for Result<Encoded<AttachmentData>, CallError> {
    fn from(r: Response) -> Self {
        if r.code == STATUS_OK {
            Ok(Packet {
                message: r.payload,
                attachments: r.attachments,
            })
        } else {
            Err(CallError {
                code: r.code,
                message: r.message,
                detail: r.detail,
            })
        }
    }
}
impl crate::codec::CodecAttachment for AttachmentData {
    fn owned(media: u32, bytes: Vec<u8>) -> Self {
        Self { media, bytes }
    }
    fn media(&self) -> u32 {
        self.media
    }
    fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

/// One incoming call.
pub struct Request<'call> {
    /// Interface being called.
    pub interface: u32,
    /// Method being called.
    pub method: u32,
    /// Run and scope data.
    pub context: Context,
    /// Encoded request.
    pub payload: Vec<u8>,
    /// Out-of-band data in record order.
    pub attachments: Vec<AttachmentData>,
    host: Host,
    call: &'call Call,
}

impl Request<'_> {
    /// Move the encoded input and attachment table into a generated dispatcher.
    pub fn take_packet(&mut self) -> Encoded<AttachmentData> {
        Packet {
            message: std::mem::take(&mut self.payload),
            attachments: std::mem::take(&mut self.attachments),
        }
    }
    /// Share the incoming call's advisory cancellation with its handlers.
    pub fn cancellation(&self) -> &CancellationToken {
        &self.call.cancel
    }
    /// Observe advisory cancellation.
    pub async fn cancelled(&self) {
        self.call.cancel.cancelled().await;
    }
    /// Get the host endpoint for an explicitly tracked background job.
    pub fn host(&self) -> Host {
        self.host
    }
    /// Send a frame after acquiring credit.
    pub async fn frame(&mut self, count: u64, payload: &[u8]) -> Result<(), StatusCode> {
        self.send_frame(count, payload, &[]).await
    }
    /// Encode and send a batch after the caller grants its item credits.
    pub async fn send_typed_frame<M: WireMessage>(
        &mut self,
        batch: FrameBatch<M, AttachmentData>,
    ) -> Result<(), CallError> {
        let b = batch.encode(self.context.encoding)?;
        Ok(self
            .send_frame(b.items.get(), &b.packet.message, &b.packet.attachments)
            .await?)
    }
    async fn send_frame(
        &mut self,
        n: u64,
        data: &[u8],
        atts: &[AttachmentData],
    ) -> Result<(), StatusCode> {
        let frame = self.call.cb.frame.ok_or(STATUS_FAILED_PRECONDITION)?;
        if n == 0 {
            return Err(STATUS_INVALID_ARGUMENT);
        }
        loop {
            let changed = self.call.changed.notified();
            if self.call.cancel.is_cancelled() {
                return Err(STATUS_CANCELLED);
            }
            let ok = matches!(frame, FrameCb::Legacy(_)) || {
                let mut c = lock(&self.call.credit);
                c.checked_sub(n).is_some_and(|l| {
                    *c = l;
                    true
                })
            };
            if ok {
                let desc = borrowed_atts(atts);
                let (u, id, b, t) = (
                    self.call.cb.user,
                    self.call.id,
                    bytes(data),
                    att_table(&desc),
                );
                unsafe {
                    match frame {
                        FrameCb::Legacy(f) => f(u, id, b, &t),
                        FrameCb::Counted(f) => f(u, id, b, &t, n),
                    }
                }
                return Ok(());
            }
            tokio::select! { _ = changed => {}, _ = self.cancelled() => return Err(STATUS_CANCELLED) }
        }
    }
    /// Issue a unary reverse RPC with the originating deadline and scope.
    pub async fn call_host(&self, iface: u32, method: u32, payload: Vec<u8>) -> Response {
        unsafe { self.host.call(self.context, iface, method, payload).await }
    }
    /// Issue an encoded reverse RPC with record-local attachments.
    pub async fn call_host_encoded(
        &self,
        iface: u32,
        method: u32,
        pkt: Encoded<AttachmentData>,
    ) -> Response {
        unsafe {
            self.host
                .call_packet(self.context, iface, method, pkt)
                .await
        }
    }
    /// Issue a generated host method with the originating deadline and scope.
    pub async fn call_host_typed<I: WireMessage, O: WireMessage>(
        &self,
        m: Method<I, O>,
        req: Packet<I, AttachmentData>,
    ) -> Result<Packet<O, AttachmentData>, CallError> {
        m.call(self.context.encoding, req, |id, p| async move {
            self.call_host_encoded(id.interface, id.method, p)
                .await
                .into()
        })
        .await
    }
    /// Issue a typed counted reverse call.
    pub async fn call_host_counted<I: WireMessage, O: WireMessage, F: WireMessage>(
        &self,
        m: Method<I, O>,
        req: Packet<I, AttachmentData>,
        init: NonZeroU64,
        on_frame: impl FnMut(FrameBatch<F, AttachmentData>) -> u64,
    ) -> Result<Packet<O, AttachmentData>, CallError> {
        // SAFETY: this request keeps its host endpoint and call context live.
        unsafe {
            self.host
                .call_counted(self.context, m, req, init, on_frame)
                .await
        }
    }
}

/// Host C endpoint for generation-owned service tasks.
#[derive(Clone, Copy)]
pub struct Host {
    ctx: *mut c_void,
    call: CallFn,
    cancel: Option<CancelFn>,
    release: Option<ReleaseBatchBufFn>,
    alloc: Option<AllocBatchBufFn>,
    counted: Option<(InvokeFn, GrantFn, CancelCallFn)>,
    bundle_id: &'static str,
}
unsafe impl Send for Host {}
unsafe impl Sync for Host {}

impl Host {
    /// Issue a unary reverse RPC. Dropping the future requests cancellation.
    /// # Safety
    /// The owner must quiesce the task before the generation finishes.
    pub async unsafe fn call(
        self,
        ctx: Context,
        iface: u32,
        method: u32,
        payload: Vec<u8>,
    ) -> Response {
        unsafe {
            self.call_packet(ctx, iface, method, Packet::new(payload))
                .await
        }
    }
    /// Send a reverse RPC with attachments.
    /// # Safety
    /// The generation and originating scope must stay live through completion.
    pub async unsafe fn call_packet(
        self,
        ctx: Context,
        iface: u32,
        method: u32,
        pkt: Encoded<AttachmentData>,
    ) -> Response {
        match unsafe { self.start_call(ctx, iface, method, pkt, None) } {
            Ok((mut g, rx)) => g.reply(rx).await,
            Err(c) => Response::status(c),
        }
    }
    /// Issue a typed counted reverse call with the supplied context.
    ///
    /// # Safety
    /// The host endpoint and context must be valid until the call completes or is dropped.
    pub async unsafe fn call_counted<I: WireMessage, O: WireMessage, F: WireMessage>(
        self,
        context: Context,
        m: Method<I, O>,
        req: Packet<I, AttachmentData>,
        init: NonZeroU64,
        mut on_frame: impl FnMut(FrameBatch<F, AttachmentData>) -> u64,
    ) -> Result<Packet<O, AttachmentData>, CallError> {
        let counted = self.counted.ok_or(STATUS_UNIMPLEMENTED)?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let enc = context.encoding;
        let pkt = req.encode(enc)?;
        let (mut guard, done) = unsafe {
            self.start_call(
                context,
                m.id.interface,
                m.id.method,
                pkt,
                Some((counted, tx)),
            )
        }?;
        guard.grant(counted.1, init.get())?;
        while let Some(f) = rx.recv().await {
            let extra = on_frame(f?.decode(enc)?);
            if extra != 0 {
                guard.grant(counted.1, extra)?;
            }
        }
        Result::<Encoded<AttachmentData>, CallError>::from(guard.reply(done).await)?.decode(enc)
    }

    unsafe fn start_call(
        self,
        c: Context,
        iface: u32,
        method: u32,
        pkt: Encoded<AttachmentData>,
        stream: Option<((InvokeFn, GrantFn, CancelCallFn), ReverseFrames)>,
    ) -> Result<(CancelGuard, oneshot::Receiver<Response>), StatusCode> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        #[allow(deprecated)]
        let id = NEXT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| STATUS_RESOURCE_EXHAUSTED)?;
        let (send, rx) = oneshot::channel();
        let (counted, frames) = stream.unzip();
        let desc = borrowed_atts(&pkt.attachments);
        let req = Box::new(Reverse {
            id,
            host: self,
            pkt,
            desc,
            send,
            frames,
        });
        let hdr = CallHeader {
            struct_size: CALL_HEADER_V3_0_SIZE as u32,
            call_id: id,
            interface_id: iface,
            method_id: method,
            encoding: c.encoding,
            deadline_mono_ns: c.deadline_mono_ns,
            budget_ns: c.budget_ns,
            context_token: c.context_token,
            request: bytes(&req.pkt.message),
            attachments: att_table(&req.desc),
        };
        let user = Box::into_raw(req).cast();
        let mut g = CancelGuard(self, self.cancel, 0);
        unsafe {
            if let Some((inv, _, cxl)) = counted {
                (g.1, g.2) = (Some(cxl), id);
                inv(self.ctx, &hdr, reverse_complete, user, Some(reverse_frame));
            } else {
                (self.call)(self.ctx, &hdr, reverse_complete, user, None, &mut g.2);
            }
        }
        Ok((g, rx))
    }
    fn log_panic(self, msg: &str, log: Option<LogFn>) {
        if let Some(f) = log {
            unsafe {
                f(
                    self.ctx,
                    LOG_ERROR,
                    bytes(b"hya.native.v3"),
                    bytes(msg.as_bytes()),
                    EMPTY,
                )
            };
        }
    }
}

type ReverseFrames = mpsc::UnboundedSender<Result<FrameBatch<Vec<u8>, AttachmentData>, CallError>>;
struct Reverse {
    id: u64,
    host: Host,
    pkt: Encoded<AttachmentData>,
    desc: Vec<Attachment>,
    send: oneshot::Sender<Response>,
    frames: Option<ReverseFrames>,
}
struct CancelGuard(Host, Option<CancelFn>, Cancel);
impl CancelGuard {
    fn grant(&self, grant: GrantFn, count: u64) -> Result<(), CallError> {
        match unsafe { grant(self.0.ctx, self.2, count) } {
            STATUS_OK | STATUS_NOT_FOUND | STATUS_CANCELLED => Ok(()),
            code => Err(code.into()),
        }
    }

    async fn reply(&mut self, rx: oneshot::Receiver<Response>) -> Response {
        let r = rx
            .await
            .unwrap_or_else(|_| Response::status(STATUS_INTERNAL));
        self.2 = 0;
        r
    }
}
impl Drop for CancelGuard {
    fn drop(&mut self) {
        if let Some(c) = self.1.filter(|_| self.2 != 0) {
            unsafe { c(self.0.ctx, self.2) };
        }
    }
}

unsafe extern "C" fn reverse_frame(
    user: *mut c_void,
    id: u64,
    frame: Bytes,
    atts: *const Attachments,
    items: u64,
) {
    let r = unsafe { &*user.cast::<Reverse>() };
    let Some(tx) = &r.frames else { return };
    let batch = contain(r.host.bundle_id, || unsafe {
        match (
            slice(frame.ptr, frame.len),
            recv_opt_atts(atts, r.host),
            NonZeroU64::new(items),
        ) {
            (Some(m), Some(attachments), Some(items)) if id == r.id => Ok(FrameBatch {
                items,
                packet: Packet {
                    message: m.to_vec(),
                    attachments,
                },
            }),
            _ => Err(STATUS_DATA_LOSS.into()),
        }
    })
    .unwrap_or_else(|message| {
        Err(CallError {
            code: STATUS_INTERNAL,
            message,
            detail: Vec::new(),
        })
    });
    let _ = contain(r.host.bundle_id, || tx.send(batch));
}

unsafe extern "C" fn reverse_complete(
    user: *mut c_void,
    id: u64,
    st: *const Status,
    resp: Bytes,
    atts: *const Attachments,
) {
    let r = unsafe { Box::from_raw(user.cast::<Reverse>()) };
    let res = contain(r.host.bundle_id, || unsafe {
        match (
            st.as_ref(),
            slice(resp.ptr, resp.len),
            recv_opt_atts(atts, r.host),
        ) {
            (Some(s), Some(p), Some(attachments)) if id == r.id => Response {
                code: s.code,
                message: slice(s.message.ptr, s.message.len)
                    .map_or_else(String::new, |b| String::from_utf8_lossy(b).into_owned()),
                payload: p.to_vec(),
                attachments,
                detail: slice(s.detail.ptr, s.detail.len)
                    .unwrap_or_default()
                    .to_vec(),
            },
            _ => Response::status(STATUS_DATA_LOSS),
        }
    })
    .unwrap_or_else(Response::internal);
    let _ = contain(r.host.bundle_id, || {
        let _ = r.send.send(res);
    });
}

#[derive(Clone, Copy)]
enum FrameCb {
    Legacy(FrameFn),
    Counted(FrameBatchFn),
}
#[derive(Clone, Copy)]
struct Callback {
    user: *mut c_void,
    complete: CompleteFn,
    frame: Option<FrameCb>,
}
unsafe impl Send for Callback {}
unsafe impl Sync for Callback {}

impl Callback {
    fn complete(self, id: u64, resp: Response, host: Option<Host>) {
        let mut desc = borrowed_atts(&resp.attachments);
        if let Some((h, alloc)) = host.and_then(|h| h.release.and(h.alloc).map(|a| (h, a))) {
            for (i, d) in resp
                .attachments
                .iter()
                .enumerate()
                .filter(|(_, d)| !d.bytes.is_empty())
            {
                let (mut slab_id, mut out) = (0, ptr::null_mut());
                let code = unsafe { alloc(h.ctx, d.bytes.len(), &mut slab_id, &mut out) };
                if code != STATUS_OK {
                    unsafe { release_slabs(att_table(&desc), h) };
                    return self.complete(id, Response::status(code), None);
                }
                unsafe { ptr::copy_nonoverlapping(d.bytes.as_ptr(), out, d.bytes.len()) };
                desc[i] = Attachment {
                    kind: ATTACHMENT_SLAB,
                    bytes: Bytes {
                        ptr: out,
                        len: d.bytes.len(),
                    },
                    slab_id,
                    media: d.media,
                };
            }
        }
        let st = Status {
            code: resp.code,
            message: bytes(resp.message.as_bytes()),
            detail: bytes(&resp.detail),
        };
        let tbl = att_table(&desc);
        unsafe { (self.complete)(self.user, id, &st, bytes(&resp.payload), &tbl) };
    }
}

struct Call {
    id: u64,
    cb: Callback,
    credit: Mutex<u64>,
    cancel: CancellationToken,
    changed: Notify,
}
struct Bundle {
    host: Host,
    log: Option<LogFn>,
    runtime: Option<Runtime>,
    active: Arc<Mutex<HashMap<u64, Arc<Call>>>>,
    dispatch: Option<Arc<Dispatch>>,
    callbacks: Option<Callbacks>,
    binary: Option<Arc<dyn BinaryDriver>>,
    json: Option<Arc<dyn JsonDriver>>,
}

/// Build a Rust bundle generation and publish its C table atomically.
/// # Safety
/// The caller must follow the entry contract for the two table pointers.
pub unsafe fn enter(
    id: &'static str,
    host: *const HostTable,
    out: *mut BundleTable,
    cfg: impl FnOnce() -> Config,
) -> StatusCode {
    unsafe { enter_managed(id, host, out, || (cfg(), None)) }
}

/// Build a bundle generation with optional SDK lifecycle callbacks.
/// # Safety
/// The two table pointers must follow the same contract as [`enter`].
pub unsafe fn enter_managed(
    bundle_id: &'static str,
    host: *const HostTable,
    output: *mut BundleTable,
    configure: impl FnOnce() -> (Config, Option<Callbacks>),
) -> StatusCode {
    // SAFETY: Identical table contract, no synchronous driver extension.
    unsafe {
        enter_managed_with_binary(bundle_id, host, output, || {
            let (cfg, cb) = configure();
            (cfg, cb, None)
        })
    }
}

/// Like [`enter_managed`] with optional synchronous binary Driver transforms.
/// # Safety
/// Table pointers must satisfy [`enter`]. The host must hold the generation
/// live for each step and may only read fields covered by both table sizes.
pub unsafe fn enter_managed_with_binary(
    bundle_id: &'static str,
    host: *const HostTable,
    output: *mut BundleTable,
    configure: impl FnOnce() -> (Config, Option<Callbacks>, Option<Arc<dyn BinaryDriver>>),
) -> StatusCode {
    // SAFETY: The caller supplies the same table contract without JSON transforms.
    unsafe {
        enter_managed_with_drivers(bundle_id, host, output, || {
            let (cfg, cb, binary) = configure();
            (cfg, cb, binary, None)
        })
    }
}

/// Generation configuration including independently optional Driver extensions.
pub type DriverConfig = (
    Config,
    Option<Callbacks>,
    Option<Arc<dyn BinaryDriver>>,
    Option<Arc<dyn JsonDriver>>,
);

/// Configure a managed generation with optional synchronous Driver transforms.
/// # Safety
/// Both tables must satisfy [`enter`]. The host must keep the generation live
/// for each step, respect both table sizes and lend stable argument text
/// until the corresponding BEGIN step returns.
pub unsafe fn enter_managed_with_drivers(
    bundle_id: &'static str,
    host: *const HostTable,
    output: *mut BundleTable,
    configure: impl FnOnce() -> DriverConfig,
) -> StatusCode {
    if host.is_null()
        || output.is_null()
        || unsafe { (*host).abi_major } != ABI_MAJOR
        || (unsafe { (*host).struct_size } as usize) < HOST_TABLE_V3_0_SIZE
        || (unsafe { (*output).struct_size } as usize) < BUNDLE_TABLE_V3_0_SIZE
    {
        return STATUS_FAILED_PRECONDITION;
    }
    let Some(call_host) = (unsafe { (*host).call }) else {
        return STATUS_FAILED_PRECONDITION;
    };
    let hsz = unsafe { (*host).struct_size } as usize;
    let osz = unsafe { (*output).struct_size } as usize;
    let log = unsafe { (*host).log };
    let has_cnt =
        hsz >= core::mem::offset_of!(HostTable, cancel_call) + size_of::<Option<CancelCallFn>>();
    let counted = has_cnt
        .then(|| unsafe { ((*host).invoke, (*host).grant, (*host).cancel_call) })
        .and_then(|(i, g, c)| i.zip(g).zip(c).map(|((i, g), c)| (i, g, c)));
    let host = Host {
        counted,
        ctx: unsafe { (*host).ctx },
        call: call_host,
        cancel: unsafe { (*host).cancel },
        release: unsafe { (*host).release_batch_buf },
        alloc: unsafe { (*host).alloc_batch_buf },
        bundle_id,
    };
    let res = contain(bundle_id, || {
        let (cfg, callbacks, binary, json) = configure();
        let has_json = json.is_some();
        let has_binary = binary.is_some();
        let managed = callbacks.is_some();
        let cpus = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1);
        let w = if cfg.concurrency == Concurrency::Concurrent && cpus > 2 {
            2
        } else {
            1
        };
        let rt = Builder::new_multi_thread()
            .enable_io()
            .enable_time()
            .worker_threads(w)
            .max_blocking_threads(2)
            .thread_name(format!("hya-v3:{bundle_id}"))
            .build()
            .map_err(|e| format!("start executor for {bundle_id}: {e}"))?;
        let b = Box::new(Bundle {
            host,
            log,
            runtime: Some(rt),
            active: Arc::default(),
            dispatch: Some(cfg.dispatch.into()),
            callbacks,
            binary,
            json,
        });
        let size = osz.min(size_of::<BundleTable>());
        let slot = size_of::<Option<FinishFn>>();
        let written = BUNDLE_TABLE_V3_0_SIZE + (size - BUNDLE_TABLE_V3_0_SIZE) / slot * slot;
        let tbl = BundleTable {
            abi_major: ABI_MAJOR,
            struct_size: size as u32,
            ctx: Box::into_raw(b).cast(),
            bootstrap_encoding: cfg.bootstrap_encoding,
            call: Some(call),
            cancel: Some(cancel),
            conduit_notify: managed.then_some(conduit_notify),
            grant: Some(grant),
            release_handles: managed.then_some(release_handles),
            finish: Some(finish),
            invoke: Some(invoke),
            cancel_call: Some(cancel),
            binary_driver: has_binary.then_some(binary::step),
            json_driver: has_json.then_some(json::step),
        };
        unsafe {
            ptr::copy_nonoverlapping((&raw const tbl).cast::<u8>(), output.cast(), written);
        }
        Ok(())
    })
    .and_then(|r| r);
    match res {
        Ok(()) => STATUS_OK,
        Err(m) => {
            host.log_panic(&m, log);
            STATUS_INTERNAL
        }
    }
}

macro_rules! c_admit_fn {
    ($name:ident, $fty:ty, $var:ident $(, $out:ident : *mut Cancel)?) => {
        unsafe extern "C" fn $name(ctx: *mut c_void, h: *const CallHeader, complete: CompleteFn, user: *mut c_void, f: Option<$fty> $(, $out: *mut Cancel)?) {
            let mut _null = ptr::null_mut();
            $(_null = $out;)?
            unsafe { admit(ctx, h, Callback { user, complete, frame: f.map(FrameCb::$var) }, _null) };
        }
    };
}
c_admit_fn!(call, FrameFn, Legacy, out_cancel: *mut Cancel);
c_admit_fn!(invoke, FrameBatchFn, Counted);

unsafe fn admit(
    ctx: *mut c_void,
    header: *const CallHeader,
    cb: Callback,
    out_cancel: *mut Cancel,
) {
    unsafe {
        let b = &*ctx.cast::<Bundle>();
        if !out_cancel.is_null() {
            out_cancel.write(0);
        }
        if header.is_null() || ((*header).struct_size as usize) < CALL_HEADER_V3_0_SIZE {
            return cb.complete(0, Response::status(STATUS_INVALID_ARGUMENT), None);
        }
        let h = header.read();
        let id = h.call_id;
        let mut slabs = Some(SlabGuard(h.attachments, b.host));
        let res = contain(b.host.bundle_id, || {
            let (Some(disp), Some(rt)) = (&b.dispatch, &b.runtime) else {
                return Err(Response::status(STATUS_FAILED_PRECONDITION));
            };
            if id == 0 {
                return Err(Response::status(STATUS_INVALID_ARGUMENT));
            }
            let call = Arc::new(Call {
                id,
                cb,
                credit: Mutex::default(),
                cancel: CancellationToken::new(),
                changed: Notify::new(),
            });
            {
                let mut act = lock(&b.active);
                if act.contains_key(&id) {
                    return Err(Response::status(STATUS_ALREADY_EXISTS));
                }
                act.insert(id, Arc::clone(&call));
            }
            if !out_cancel.is_null() {
                out_cancel.write(id);
            }
            let (attachments, payload) = match (
                copy_atts(h.attachments),
                slice(h.request.ptr, h.request.len),
            ) {
                (Some(a), Some(r)) => (a, r.to_vec()),
                _ => {
                    lock(&b.active).remove(&id);
                    return Err(Response::status(STATUS_INVALID_ARGUMENT));
                }
            };
            // Release incoming host slabs before spawning or completing.
            drop(slabs.take());
            let context = Context {
                encoding: h.encoding,
                deadline_mono_ns: h.deadline_mono_ns,
                budget_ns: h.budget_ns,
                context_token: h.context_token,
            };
            let (host, active, disp, transfer) = (
                b.host,
                Arc::clone(&b.active),
                Arc::clone(disp),
                b.callbacks
                    .as_ref()
                    .is_some_and(|c| c.transfer_response_slabs),
            );
            rt.spawn(async move {
                let work = async {
                    let req = Request {
                        interface: h.interface_id,
                        method: h.method_id,
                        context,
                        payload,
                        attachments,
                        host,
                        call: &call,
                    };
                    disp(req).await
                };
                let resp = contain_future(host.bundle_id, work)
                    .await
                    .unwrap_or_else(Response::internal);
                lock(&active).remove(&id);
                cb.complete(id, resp, transfer.then_some(host));
            });
            Ok(())
        })
        .unwrap_or_else(|m| Err(Response::internal(m)));
        // On early return or panic, release incoming slabs before invoking `complete`.
        drop(slabs);
        if let Err(resp) = res {
            cb.complete(id, resp, None);
        }
    }
}

macro_rules! c_bundle_cb {
    ($fn_name:ident($($arg:ident : $ty:ty),*) -> $ret:ty = $on_panic:expr; |$b:ident| $body:block) => {
        unsafe extern "C" fn $fn_name(ctx: *mut c_void, $($arg: $ty),*) -> $ret {
            let $b = unsafe { &*ctx.cast::<Bundle>() };
            contain($b.host.bundle_id, || $body).unwrap_or_else(|msg| { $b.host.log_panic(&msg, $b.log); $on_panic })
        }
    };
}
c_bundle_cb!(cancel(id: u64) -> () = (); |b| { if let Some(c) = lock(&b.active).get(&id) { c.cancel.cancel(); } });
c_bundle_cb!(conduit_notify(id: Handle, edge: u32) -> () = (); |b| { if let Some(cb) = &b.callbacks { (cb.conduit_notify)(id, edge); } });
c_bundle_cb!(release_handles(ids: *const Handle, len: usize) -> () = (); |b| { if let (Some(cb), Some(ids)) = (&b.callbacks, unsafe { slice(ids, len) }) { (cb.release_handles)(ids); } });
c_bundle_cb!(grant(id: u64, count: u64) -> StatusCode = STATUS_INTERNAL; |b| {
    let active = lock(&b.active);
    let Some(call) = active.get(&id) else { return STATUS_NOT_FOUND; };
    if call.cancel.is_cancelled() { return STATUS_CANCELLED; }
    if !matches!(call.cb.frame, Some(FrameCb::Counted(_))) { return STATUS_FAILED_PRECONDITION; }
    let mut c = lock(&call.credit);
    let Some(total) = c.checked_add(count) else { return STATUS_OUT_OF_RANGE; };
    *c = total;
    call.changed.notify_waiters();
    STATUS_OK
});

unsafe extern "C" fn finish(ctx: *mut c_void) -> StatusCode {
    let b = unsafe { &mut *ctx.cast::<Bundle>() };
    contain(b.host.bundle_id, || {
        if !lock(&b.active).is_empty() {
            return STATUS_FAILED_PRECONDITION;
        }
        drop(b.runtime.take());
        drop(b.dispatch.take());
        drop(unsafe { Box::from_raw(ctx.cast::<Bundle>()) });
        STATUS_OK
    })
    .unwrap_or(STATUS_INTERNAL)
}

struct SlabGuard(Attachments, Host);
impl Drop for SlabGuard {
    fn drop(&mut self) {
        unsafe { release_slabs(self.0, self.1) };
    }
}
fn borrowed_atts(atts: &[AttachmentData]) -> Vec<Attachment> {
    atts.iter()
        .map(|d| Attachment {
            kind: ATTACHMENT_BORROWED,
            bytes: bytes(&d.bytes),
            slab_id: 0,
            media: d.media,
        })
        .collect()
}
fn att_table(d: &[Attachment]) -> Attachments {
    Attachments {
        ptr: d.as_ptr(),
        len: d.len(),
    }
}
unsafe fn copy_atts(atts: Attachments) -> Option<Vec<AttachmentData>> {
    unsafe { slice(atts.ptr, atts.len) }?
        .iter()
        .map(|i| {
            matches!(i.kind, ATTACHMENT_BORROWED | ATTACHMENT_SLAB)
                .then(|| {
                    unsafe { slice(i.bytes.ptr, i.bytes.len) }.map(|d| AttachmentData {
                        media: i.media,
                        bytes: d.to_vec(),
                    })
                })
                .flatten()
        })
        .collect()
}
unsafe fn recv_opt_atts(atts: *const Attachments, host: Host) -> Option<Vec<AttachmentData>> {
    unsafe {
        atts.as_ref().map_or(Some(Vec::new()), |t| {
            let _g = SlabGuard(*t, host);
            copy_atts(*t)
        })
    }
}
unsafe fn release_slabs(atts: Attachments, host: Host) {
    unsafe {
        if let Some(rel) = host.release
            && let Some(items) = slice(atts.ptr, atts.len)
        {
            items
                .iter()
                .filter(|i| i.kind == ATTACHMENT_SLAB)
                .for_each(|i| rel(host.ctx, i.slab_id));
        }
    }
}

const EMPTY: Bytes = Bytes {
    ptr: ptr::null(),
    len: 0,
};
fn bytes(d: &[u8]) -> Bytes {
    Bytes {
        ptr: d.as_ptr(),
        len: d.len(),
    }
}
unsafe fn slice<'a, T>(p: *const T, len: usize) -> Option<&'a [T]> {
    if len == 0 {
        Some(&[])
    } else if p.is_null() || len > isize::MAX as usize / size_of::<T>() {
        None
    } else {
        Some(unsafe { std::slice::from_raw_parts(p, len) })
    }
}
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
