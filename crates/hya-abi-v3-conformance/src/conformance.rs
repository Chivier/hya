//! Strict ABI v3 callback and ownership checks for compiled bundle libraries.
#![allow(clippy::unwrap_used)]

use std::cell::Cell;
use std::collections::{HashSet, VecDeque};
use std::ffi::{CString, c_void};
use std::mem::{offset_of, size_of};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use hya_native_v3_transport::conduit::{ConduitItem, Conduits, raw};
use hya_native_v3_transport::executor;
use hya_native_v3_transport::negotiate::negotiate;
use hya_native_v3_transport::payload::{self, Slab, Slabs, bytes};
use hya_native_v3_wire::rpc::{Packet, WireMessage};
use hya_native_v3_wire::{dispatch::*, ffi::*, wire};
use prost::Message;
use serde_json::{Value, json};

const RAW_JSON: &[u8] =
    " { \"unsigned\": 18446744073709551615, \"signed\": -9223372036854775808, \"text\": \"λ\" } "
        .as_bytes();
const CONDUIT_BYTES: &[u8] = b"\xff\0\xc0";
const HANDLE: u64 = u64::MAX;
const SESSION_STORE: &str = "hya.native.v3.host.SessionStore";
const CATALOG_READER: &str = "hya.native.v3.host.CatalogReader";
const SERVICE_NAME: &str = "hya.native.v3.bundle.Service";
const STREAM_NAME: &str = "hya.conformance.Stream";
const STREAM: u32 = 4096;
const TOKEN: u64 = 91;
const TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum wall-clock duration of a conformance run.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(15);

fn callback_timeout() -> Duration {
    std::env::var("HYA_CONFORMANCE_CALLBACK_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map_or(TIMEOUT, Duration::from_millis)
}

/// Host capabilities exposed to a conformance peer.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum HostProfile {
    /// The original conformance host, offering SessionStore revision 1.
    #[default]
    Full,
    /// A wider offer with SessionStore and CatalogReader at revision 2.
    Additive,
    /// The original sized prefix, without counted reverse RPCs or batch conduits.
    V3_0Prefix,
    /// A host without the required SessionStore interface.
    MissingRequired,
}

impl HostProfile {
    /// Parse a standalone runner profile name.
    pub fn parse(name: &str) -> Result<Self, String> {
        match name {
            "full" => Ok(Self::Full),
            "additive" => Ok(Self::Additive),
            "v3.0-prefix" => Ok(Self::V3_0Prefix),
            "missing-required" => Ok(Self::MissingRequired),
            _ => Err(format!("unknown conformance host profile {name:?}")),
        }
    }
    fn interfaces(self) -> &'static [(&'static str, u32, u32)] {
        match self {
            Self::Full => &[(SESSION_STORE, INTERFACE_SESSION_STORE, 1)],
            Self::V3_0Prefix => &[
                (SESSION_STORE, INTERFACE_SESSION_STORE, 1),
                (CATALOG_READER, INTERFACE_CATALOG_READER, 1),
            ],
            Self::Additive => &[
                (SESSION_STORE, INTERFACE_SESSION_STORE, 2),
                (CATALOG_READER, INTERFACE_CATALOG_READER, 2),
            ],
            Self::MissingRequired => &[],
        }
    }
}

#[derive(Clone, PartialEq, Message, serde::Serialize, serde::Deserialize)]
struct StreamItems {
    #[prost(uint32, repeated, tag = "1")]
    items: Vec<u32>,
}

thread_local! {
    static CONTROL: Cell<Option<&'static str>> = const { Cell::new(None) };
}

fn control<T>(name: &'static str, f: impl FnOnce() -> T) -> T {
    CONTROL.set(Some(name));
    let r = f();
    CONTROL.set(None);
    r
}

unsafe fn copy(b: Bytes) -> Vec<u8> {
    if b.len == 0 {
        vec![]
    } else {
        unsafe { std::slice::from_raw_parts(b.ptr, b.len) }.to_vec()
    }
}

fn encode<M: WireMessage>(enc: u32, msg: M) -> Vec<u8> {
    let mut b = Packet::<_, ()>::new(msg).encode(enc).unwrap().message;
    if enc == ENCODING_PROTOJSON {
        assert_eq!(b.pop(), Some(b'}'));
        if b.last() != Some(&b'{') {
            b.push(b',');
        }
        b.extend(br#""futureField":{"nested":[1,true,null]}}"#);
    }
    b
}

fn decode<M: WireMessage>(enc: u32, msg: &[u8]) -> Result<M, String> {
    Packet::<Vec<u8>, ()>::new(msg.to_vec())
        .decode::<M>(enc)
        .map(|p| p.message)
        .map_err(|e| e.to_string())
}

fn output_table(size: usize) -> BundleTable {
    let mut t: BundleTable = unsafe { std::mem::zeroed() };
    t.struct_size = size as u32;
    t
}

fn status_only(code: u32) -> Status {
    Status {
        code,
        message: bytes(b""),
        detail: bytes(b""),
    }
}

fn finish_table(t: &BundleTable) -> Option<u32> {
    let end = offset_of!(BundleTable, finish) + size_of::<Option<FinishFn>>();
    ((t.struct_size as usize) >= end)
        .then(|| t.finish.map(|f| unsafe { f(t.ctx) }))
        .flatten()
}

#[derive(Clone, Debug)]
struct Reply {
    code: u32,
    bytes: Vec<u8>,
    attachments: Vec<(u32, Vec<u8>)>,
}

#[derive(Default)]
struct Events {
    terminal: Option<Reply>,
    frames: Vec<(u64, Vec<u8>)>,
    credits: u64,
}

struct Probe {
    host: &'static Host,
    id: u64,
    legacy_cancel: AtomicU64,
    request: Box<[u8]>,
    input: Option<Attachment>,
    events: Mutex<Events>,
    changed: Condvar,
}
unsafe impl Send for Probe {}
unsafe impl Sync for Probe {}

impl Probe {
    fn wait(&self, ready: impl Fn(&Events) -> bool) -> Result<(), String> {
        let guard = self.events.lock().unwrap();
        let (ev, _) = self
            .changed
            .wait_timeout_while(guard, callback_timeout(), |e| !ready(e))
            .unwrap();
        if !ready(&ev) {
            return Err(format!("call {} timed out waiting for a callback", self.id));
        }
        Ok(())
    }

    fn terminal(&self, expected: u32) -> Result<Reply, String> {
        self.wait(|e| e.terminal.is_some())?;
        let ev = self.events.lock().unwrap();
        self.host.check()?;
        let r = ev.terminal.clone().unwrap();
        if r.code != expected {
            return Err(format!(
                "call {} returned status {}, expected {expected}",
                self.id, r.code
            ));
        }
        Ok(r)
    }
}

struct Host {
    table: HostTable,
    bundle: OnceLock<BundleTable>,
    service_handle: OnceLock<u64>,
    negotiated_encoding: OnceLock<u32>,
    declared_host_interfaces: OnceLock<Vec<u32>>,
    stopped: AtomicBool,
    next: AtomicU64,
    probes: Mutex<Vec<Arc<Probe>>>,
    slabs: Arc<Slabs>,
    conduits: Arc<Conduits>,
    runtime: tokio::runtime::Handle,
    released_slabs: Mutex<HashSet<Handle>>,
    pushed_ptr: AtomicU64,
    drain_ptr: AtomicU64,
    diagnostic: Mutex<Option<String>>,
    reverse_counts: [AtomicU64; 2],
    reverse_workers: Mutex<Vec<std::thread::JoinHandle<()>>>,
}
unsafe impl Send for Host {}
unsafe impl Sync for Host {}

impl Host {
    fn allocate(profile: HostProfile) -> *mut Self {
        let slabs = Arc::new(Slabs::new(1));
        let conduits = Arc::new(Conduits::default());
        let runtime = executor().unwrap().handle().clone();
        let host = Box::into_raw(Box::new(Self {
            table: HostTable {
                abi_major: ABI_MAJOR,
                struct_size: size_of::<HostTable>() as u32,
                ctx: ptr::null_mut(),
                call: Some(reverse_call),
                cancel: Some(ignore_cancel),
                alloc_batch_buf: Some(alloc_slab),
                release_batch_buf: Some(release_slab),
                conduit_open: None,
                conduit_push: None,
                conduit_drain: None,
                conduit_close: Some(close_conduit),
                log: Some(ignore_log),
                grant: None,
                release_handles: None,
                release_batch_bufs: Some(release_slabs),
                invoke: Some(reverse_invoke),
                cancel_call: Some(ignore_cancel),
                conduit_open_batch: Some(open_conduit),
                conduit_push_batch: Some(push_conduit),
                conduit_drain_batch: Some(drain_conduit),
            },
            bundle: OnceLock::new(),
            service_handle: OnceLock::new(),
            negotiated_encoding: OnceLock::new(),
            declared_host_interfaces: OnceLock::new(),
            stopped: Default::default(),
            next: AtomicU64::new(1),
            probes: Mutex::default(),
            slabs,
            conduits,
            runtime,
            released_slabs: Mutex::default(),
            pushed_ptr: Default::default(),
            drain_ptr: Default::default(),
            diagnostic: Mutex::default(),
            reverse_counts: Default::default(),
            reverse_workers: Mutex::default(),
        }));
        unsafe { (*host).table.ctx = host.cast() };
        if profile == HostProfile::V3_0Prefix {
            let t = unsafe { &mut (*host).table };
            t.struct_size = HOST_TABLE_V3_0_SIZE as u32;
            t.release_batch_bufs = None;
            t.invoke = None;
            t.cancel_call = None;
            t.conduit_open_batch = None;
            t.conduit_push_batch = None;
            t.conduit_drain_batch = None;
        }
        host
    }

    fn fault(&self, detail: impl Into<String>) {
        self.diagnostic
            .lock()
            .unwrap()
            .get_or_insert_with(|| detail.into());
    }
    fn check(&self) -> Result<(), String> {
        self.diagnostic.lock().unwrap().clone().map_or(Ok(()), Err)
    }
    fn encoding(&self, iface: u32) -> u32 {
        if iface == INTERFACE_HANDSHAKE {
            self.bundle.get().unwrap().bootstrap_encoding
        } else {
            *self.negotiated_encoding.get().unwrap()
        }
    }
    fn rpc<M: WireMessage>(
        &'static self,
        iface: u32,
        method: u32,
        req: M,
        expected: u32,
    ) -> Result<Reply, String> {
        self.start(iface, method, req, false).terminal(expected)
    }
    fn rpc_ok<I: WireMessage, O: WireMessage>(
        &'static self,
        iface: u32,
        method: u32,
        req: I,
    ) -> Result<O, String> {
        let rep = self.rpc(iface, method, req, STATUS_OK)?;
        decode(self.encoding(iface), &rep.bytes)
    }
    fn start<M: WireMessage>(
        &'static self,
        iface: u32,
        method: u32,
        req: M,
        stream: bool,
    ) -> Arc<Probe> {
        self.start_encoded(iface, method, encode(self.encoding(iface), req), stream)
    }
    fn start_encoded(
        &'static self,
        iface: u32,
        method: u32,
        req: Vec<u8>,
        stream: bool,
    ) -> Arc<Probe> {
        let table = self.bundle.get().unwrap();
        let file = Attachment {
            kind: ATTACHMENT_BORROWED,
            bytes: bytes(RAW_JSON),
            slab_id: 0,
            media: MEDIA_JSON,
        };
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut backing = vec![0; 32];
        backing.extend(req);
        let probe = Arc::new(Probe {
            host: self,
            id,
            legacy_cancel: Default::default(),
            request: backing.into_boxed_slice(),
            input: (iface == INTERFACE_TOOL && method == TOOL_SUBMIT_BATCH).then_some(file),
            events: Mutex::default(),
            changed: Condvar::new(),
        });
        self.probes.lock().unwrap().push(Arc::clone(&probe));
        let header = CallHeader {
            struct_size: size_of::<CallHeader>() as u32,
            call_id: id,
            interface_id: iface,
            method_id: method,
            encoding: self.encoding(iface),
            deadline_mono_ns: 0,
            budget_ns: 0,
            context_token: if iface == INTERFACE_HANDSHAKE {
                0
            } else {
                TOKEN
            },
            request: bytes(&probe.request[32..]),
            attachments: Attachments {
                ptr: probe.input.as_ref().map_or(ptr::null(), ptr::from_ref),
                len: usize::from(probe.input.is_some()),
            },
        };
        let user = Arc::as_ptr(&probe).cast_mut().cast();
        unsafe {
            if iface == INTERFACE_HANDSHAKE {
                let mut tok = 0;
                table.call.unwrap()(table.ctx, &header, complete, user, None, &mut tok);
                probe.legacy_cancel.store(tok, Ordering::Relaxed);
            } else {
                table.invoke.unwrap()(table.ctx, &header, complete, user, stream.then_some(frame));
            }
        }
        probe
    }
    fn grant(&self, p: &Probe, count: u64, expected: u32) {
        if expected == STATUS_OK {
            p.events.lock().unwrap().credits += count;
        }
        let t = self.bundle.get().unwrap();
        assert_eq!(
            control("grant", || unsafe { t.grant.unwrap()(t.ctx, p.id, count) }),
            expected
        );
    }
    fn cancel(&self, p: &Probe) {
        let t = self.bundle.get().unwrap();
        control("cancel_call", || unsafe {
            t.cancel_call.unwrap()(t.ctx, p.id)
        });
    }
}

unsafe extern "C" fn complete(
    user: *mut c_void,
    id: u64,
    status: *const Status,
    resp: Bytes,
    atts: *const Attachments,
) {
    let p = unsafe { &*user.cast::<Probe>() };
    if let Some(c) = CONTROL.get() {
        p.host
            .fault(format!("inline callback during {c} for call {id}"));
    }
    let mut ev = p.events.lock().unwrap();
    if id != p.id {
        p.host
            .fault(format!("completion call ID {id}, expected {}", p.id));
    } else if ev.terminal.is_some() {
        p.host.fault(format!("double completion for call {id}"));
    } else {
        let mut out = Vec::new();
        if let Some(a) = unsafe { atts.as_ref() }.filter(|a| a.len > 0) {
            for item in unsafe { std::slice::from_raw_parts(a.ptr, a.len) } {
                match item.kind {
                    ATTACHMENT_BORROWED => out.push((item.kind, unsafe { copy(item.bytes) })),
                    ATTACHMENT_SLAB => match p.host.slabs.remove(item.slab_id) {
                        None => p
                            .host
                            .fault(format!("invalid slab transfer {}", item.slab_id)),
                        Some(b) => {
                            let off = (item.bytes.ptr as usize).checked_sub(b.ptr() as usize);
                            if off.is_some_and(|o| o <= b.len() && item.bytes.len <= b.len() - o) {
                                out.push((item.kind, unsafe { copy(item.bytes) }));
                            } else {
                                p.host.fault(format!("invalid slab range {}", item.slab_id));
                            }
                        }
                    },
                    k => p.host.fault(format!("invalid attachment kind {k}")),
                }
            }
        }
        ev.terminal = Some(Reply {
            code: unsafe { (*status).code },
            bytes: unsafe { copy(resp) },
            attachments: out,
        });
    }
    p.changed.notify_all();
}

unsafe extern "C" fn frame(
    user: *mut c_void,
    id: u64,
    data: Bytes,
    atts: *const Attachments,
    items: u64,
) {
    let p = unsafe { &*user.cast::<Probe>() };
    if let Some(c) = CONTROL.get() {
        p.host
            .fault(format!("inline callback during {c} for call {id}"));
    }
    let mut ev = p.events.lock().unwrap();
    if id != p.id {
        p.host
            .fault(format!("frame call ID {id}, expected {}", p.id));
    } else if ev.terminal.is_some() {
        p.host
            .fault(format!("frame after terminal completion for call {id}"));
    } else if items == 0 || items > ev.credits {
        p.host.fault(format!(
            "frame exceeds granted credits for call {id}: {items} items, {} credits",
            ev.credits
        ));
    } else {
        ev.credits -= items;
    }
    if unsafe { atts.as_ref() }.is_some_and(|a| a.len > 0) {
        p.host
            .fault(format!("unexpected stream attachments for call {id}"));
    }
    ev.frames.push((items, unsafe { copy(data) }));
    p.changed.notify_all();
}

unsafe extern "C" fn alloc_slab(
    ctx: *mut c_void,
    size: usize,
    id: *mut Handle,
    out: *mut *mut u8,
) -> StatusCode {
    let h = unsafe { &*ctx.cast::<Host>() };
    if size > 1024 * 1024 || h.slabs.outstanding() >= 16 {
        return STATUS_RESOURCE_EXHAUSTED;
    }
    unsafe { payload::alloc_slab(&h.slabs, true, size, id, out) }
}

unsafe extern "C" fn release_slab(ctx: *mut c_void, id: Handle) {
    unsafe { release_slabs(ctx, &id, 1) };
}

unsafe extern "C" fn release_slabs(ctx: *mut c_void, ids: *const Handle, len: usize) {
    if len == 0 {
        return;
    }
    let h = unsafe { &*ctx.cast::<Host>() };
    let mut rel = h.released_slabs.lock().unwrap();
    for &id in unsafe { std::slice::from_raw_parts(ids, len) } {
        if h.slabs.remove(id).is_some() {
            rel.insert(id);
        } else if rel.contains(&id) {
            h.fault(format!("double release of host slab handle {id}"));
        } else {
            h.fault(format!("invalid host slab handle {id}"));
        }
    }
}

unsafe extern "C" fn open_conduit(
    ctx: *mut c_void,
    tok: Handle,
    cfg: *const ConduitConfig,
    id: *mut Handle,
) -> StatusCode {
    let h = unsafe { &*ctx.cast::<Host>() };
    unsafe { raw::open_batch(&h.conduits, &h.runtime, tok == TOKEN, cfg, id) }
}

unsafe extern "C" fn close_conduit(
    ctx: *mut c_void,
    id: Handle,
    out: *mut ConduitCloseResult,
) -> StatusCode {
    let h = unsafe { &*ctx.cast::<Host>() };
    unsafe { raw::close(&h.conduits, id, out) }
}

unsafe extern "C" fn push_conduit(
    ctx: *mut c_void,
    id: Handle,
    recs: *const c_void,
    len: usize,
    stride: usize,
    out: *mut ConduitPushBatchResult,
) -> StatusCode {
    let h = unsafe { &*ctx.cast::<Host>() };
    if len == 2 && stride == size_of::<ConduitRecordHeader>() && !recs.is_null() {
        let hdr = unsafe { recs.cast::<ConduitRecordHeader>().read_unaligned() };
        h.slabs.with_entries(|s| {
            if let Some(b) = s.get(&hdr.slab_id) {
                h.pushed_ptr.store(
                    b.ptr().wrapping_add(hdr.slab_offset) as u64,
                    Ordering::Relaxed,
                );
            }
        });
    }
    unsafe { raw::push_batch(&h.conduits, &h.slabs, id, recs, len, stride, out) }
}

unsafe extern "C" fn drain_conduit(
    ctx: *mut c_void,
    id: Handle,
    sess: u64,
    out: *mut ConduitRead,
    cap: usize,
    len: *mut usize,
) -> StatusCode {
    let h = unsafe { &*ctx.cast::<Host>() };
    let code = unsafe { raw::drain_batch(&h.conduits, &h.slabs, id, sess, out, cap, len) };
    if code == STATUS_OK
        && unsafe { *len } != 0
        && unsafe { (*out).payload.ptr } as u64 != h.drain_ptr.load(Ordering::Relaxed)
    {
        h.fault("conduit drain changed the slab address");
    }
    code
}

unsafe extern "C" fn ignore_cancel(_: *mut c_void, _: u64) {}

// A nonzero canary for bytes that a shorter host table does not expose.
unsafe extern "C" fn untouched_binary(
    _: *mut c_void,
    _: Handle,
    _: u32,
    _: Bytes,
    _: Bytes,
    _: Bytes,
    _: BinaryEmitFn,
    _: *mut c_void,
) -> StatusCode {
    STATUS_UNIMPLEMENTED
}

unsafe extern "C" fn untouched_json(
    _: *mut c_void,
    _: Handle,
    _: u32,
    _: StatusCode,
    _: Bytes,
    _: Bytes,
    _: Option<JsonGetFn>,
    _: BinaryEmitFn,
    _: *mut c_void,
) -> StatusCode {
    STATUS_UNIMPLEMENTED
}

unsafe extern "C" fn ignore_log(_: *mut c_void, _: u32, _: Bytes, _: Bytes, _: Bytes) {}
unsafe extern "C" fn reverse_call(
    ctx: *mut c_void,
    h: *const CallHeader,
    cb: CompleteFn,
    user: *mut c_void,
    _: Option<FrameFn>,
    c: *mut Cancel,
) {
    if !c.is_null() {
        unsafe { c.write(0) };
    }
    unsafe { reverse_invoke(ctx, h, cb, user, None) };
}

unsafe extern "C" fn reverse_invoke(
    ctx: *mut c_void,
    hdr: *const CallHeader,
    cb: CompleteFn,
    user: *mut c_void,
    _: Option<FrameBatchFn>,
) {
    let (h, hdr) = (unsafe { &*ctx.cast::<Host>() }, unsafe { &*hdr });
    let (id, enc) = (hdr.call_id, hdr.encoding);
    let req = || decode::<wire::SessionRef>(enc, &unsafe { copy(hdr.request) });
    let code = if hdr.interface_id != INTERFACE_SESSION_STORE
        || h.negotiated_encoding.get().is_none()
    {
        let k = if h
            .declared_host_interfaces
            .get()
            .is_some_and(|ids| ids.contains(&hdr.interface_id))
        {
            "ungranted"
        } else {
            "undeclared"
        };
        h.fault(format!("call to {k} host interface {}", hdr.interface_id));
        STATUS_UNIMPLEMENTED
    } else if hdr.method_id != SESSION_STORE_SESSION_EXISTS
        || hdr.context_token != TOKEN
        || enc != h.encoding(hdr.interface_id)
        || !req().is_ok_and(|r| matches!(r.session.as_str(), "conformance" | "conformance-error"))
    {
        h.fault("invalid SessionStore.SessionExists reverse request");
        STATUS_INVALID_ARGUMENT
    } else {
        let app_err = req().unwrap().session == "conformance-error";
        h.reverse_counts[usize::from(app_err)].fetch_add(1, Ordering::Relaxed);
        let user = user as usize;
        let w = std::thread::spawn(move || {
            let handle = *h.service_handle.get().unwrap();
            let health = h.start(
                INTERFACE_SERVICE,
                SERVICE_HEALTH,
                wire::bundle::ExportRef { handle },
                false,
            );
            let ok = health.terminal(STATUS_OK).is_ok_and(|r| {
                decode::<wire::bundle::HealthResponse>(enc, &r.bytes).is_ok_and(|r| r.healthy)
            });
            let (code, resp) = match (ok, app_err) {
                (true, true) => (STATUS_ABORTED, vec![]),
                (true, false) => (
                    STATUS_OK,
                    encode(enc, wire::host::SessionExistsResponse { exists: true }),
                ),
                (false, _) => {
                    h.fault("nested Service.Health reverse call failed");
                    (STATUS_INTERNAL, vec![])
                }
            };
            let st = status_only(code);
            unsafe { cb(user as *mut c_void, id, &st, bytes(&resp), ptr::null()) };
        });
        h.reverse_workers.lock().unwrap().push(w);
        return;
    };
    let st = status_only(code);
    unsafe { cb(user, id, &st, payload::EMPTY, ptr::null()) };
}

fn tool_req(handle: u64, op: &str) -> wire::bundle::SubmitBatchRequest {
    let call = wire::ToolInvocation {
        call_id: op.into(),
        tool: "conformance".into(),
        arguments: Some(wire::AttachmentRef { index: 0 }),
    };
    let item = wire::bundle::ToolBatchItem {
        operation_id: op.into(),
        context_token: TOKEN,
        call: Some(call),
        ..Default::default()
    };
    wire::bundle::SubmitBatchRequest {
        handle,
        completion_conduit: 0,
        calls: vec![item],
    }
}

fn cleanup(host: &'static Host, failed: bool) -> Option<u32> {
    let t = host.bundle.get().unwrap();
    if failed {
        let probes = host.probes.lock().unwrap().clone();
        for p in &probes {
            if p.events.lock().unwrap().terminal.is_some() {
                continue;
            }
            let tok = p.legacy_cancel.load(Ordering::Relaxed);
            if tok != 0 {
                if let Some(c) = t.cancel {
                    unsafe { c(t.ctx, tok) };
                }
            } else if t.cancel_call.is_some() {
                host.cancel(p);
            }
        }
        let dl = Instant::now() + Duration::from_secs(1);
        for p in probes {
            let rem = dl.saturating_duration_since(Instant::now());
            let _ = p
                .changed
                .wait_timeout_while(p.events.lock().unwrap(), rem, |e| e.terminal.is_none())
                .unwrap();
        }
        if t.invoke.is_some()
            && !host.stopped.load(Ordering::Relaxed)
            && host.negotiated_encoding.get().is_some()
            && let Some(&handle) = host.service_handle.get()
        {
            let stop = host.start(
                INTERFACE_SERVICE,
                SERVICE_STOP,
                wire::bundle::ExportRef { handle },
                false,
            );
            let _ = stop.wait(|e| e.terminal.is_some());
        }
    }
    host.conduits.close_all();
    executor().unwrap().block_on(host.conduits.drained());
    let join = || loop {
        let ws = std::mem::take(&mut *host.reverse_workers.lock().unwrap());
        if ws.is_empty() {
            break;
        }
        for w in ws {
            if w.join().is_err() {
                host.fault("reverse dispatch worker panicked");
            }
        }
    };
    join();
    let fin = finish_table(t);
    join();
    fin
}

fn empty_stream_terminal(r: Reply) {
    assert!(
        r.attachments.is_empty(),
        "unexpected stream terminal attachments"
    );
    let ok = r.bytes.is_empty()
        || serde_json::from_slice::<Value>(&r.bytes).is_ok_and(|v| v == json!({}));
    assert!(ok, "nonempty stream terminal message");
}

fn exercise(host: &'static Host, profile: HostProfile) -> Result<(), String> {
    let desc: wire::handshake::DescribeResponse =
        host.rpc_ok(INTERFACE_HANDSHAKE, HANDSHAKE_DESCRIBE, wire::Empty {})?;
    assert!(
        !desc.bundle_id.is_empty()
            && !desc.bundle_version.is_empty()
            && desc.requires.iter().any(|r| r.interface == SESSION_STORE)
    );
    let declared = desc
        .requires
        .iter()
        .chain(&desc.optional)
        .filter_map(|r| {
            INTERFACES
                .iter()
                .find(|(n, _)| *n == r.interface)
                .map(|(_, id)| *id)
        })
        .collect();
    host.declared_host_interfaces.set(declared).unwrap();
    let export = |id, name| {
        desc.exports
            .iter()
            .find(|e| {
                e.interface_id == id && e.interface == name && e.revision == 1 && e.handle != 0
            })
            .unwrap_or_else(|| panic!("missing export {name} with interface ID {id}"))
            .handle
    };
    let (service, stream) = (
        export(INTERFACE_SERVICE, SERVICE_NAME),
        export(STREAM, STREAM_NAME),
    );
    let tool_h = desc.registrations.iter().find(|r| {
        r.interface_id == INTERFACE_TOOL && matches!(&r.descriptor, Some(wire::handshake::registration::Descriptor::Tool(t)) if t.schema.as_ref().is_some_and(|s| s.name == "conformance"))
    }).unwrap().handle;
    assert!(tool_h != 0 && service == HANDLE);
    host.service_handle.set(service).unwrap();
    let neg = negotiate(&desc, profile.interfaces(), env!("CARGO_PKG_VERSION"))
        .map_err(|e| e.to_string())?;
    let cat_ok = neg.granted.iter().any(|g| g.interface == CATALOG_READER);
    let mut no_grants = neg.clone();
    no_grants.granted.clear();
    host.rpc(
        INTERFACE_HANDSHAKE,
        HANDSHAKE_NEGOTIATE,
        no_grants,
        STATUS_FAILED_PRECONDITION,
    )?;
    let enc = neg.encoding as u32;
    host.rpc(INTERFACE_HANDSHAKE, HANDSHAKE_NEGOTIATE, neg, STATUS_OK)?;
    host.negotiated_encoding.set(enc).unwrap();
    let eref = |handle| wire::bundle::ExportRef { handle };
    let svc = |m, exp| host.rpc(INTERFACE_SERVICE, m, eref(service), exp);
    let tool = |op| {
        host.start(
            INTERFACE_TOOL,
            TOOL_SUBMIT_BATCH,
            tool_req(tool_h, op),
            false,
        )
    };
    svc(SERVICE_START, STATUS_OK)?;
    let r = tool("check").terminal(STATUS_OK)?;
    let out: wire::bundle::SubmitBatchResponse = decode(enc, &r.bytes)?;
    assert_eq!(
        (
            out.completions.len(),
            out.completions[0].operation_id.as_str()
        ),
        (1, "check")
    );
    assert!(matches!(
        out.completions[0].result.as_ref().and_then(|r| r.outcome.as_ref()),
        Some(wire::tool_result::Outcome::Output(i)) if i.index == 0
    ));
    assert_eq!(
        r.attachments,
        [(ATTACHMENT_SLAB, RAW_JSON.to_vec())],
        "tool output must transfer a live host slab"
    );
    tool("reverse-error").terminal(STATUS_ABORTED)?;
    assert_eq!(
        host.reverse_counts
            .each_ref()
            .map(|c| c.load(Ordering::Relaxed)),
        [1, 1],
        "expected one successful and one failing reverse RPC"
    );
    let sess = wire::bundle::ServiceSession {
        handle: service,
        session: "idle".into(),
    };
    let cs: wire::bundle::CancelSessionResponse =
        host.rpc_ok(INTERFACE_SERVICE, SERVICE_CANCEL_SESSION, sess.clone())?;
    assert!(!cs.signalled);
    host.rpc(
        INTERFACE_SERVICE,
        SERVICE_WAIT_SESSION_IDLE,
        sess,
        STATUS_OK,
    )?;
    let p = tool("wait");
    host.grant(&p, 1, STATUS_FAILED_PRECONDITION);
    tool("check").terminal(STATUS_RESOURCE_EXHAUSTED)?;
    host.cancel(&p);
    host.cancel(&p);
    p.terminal(STATUS_CANCELLED)?;
    let p = tool("wait");
    host.rpc(
        INTERFACE_TOOL,
        TOOL_CANCEL_OPERATION,
        wire::bundle::CancelOperationRequest {
            handle: tool_h,
            operation_id: "wait".into(),
        },
        STATUS_OK,
    )?;
    p.terminal(STATUS_CANCELLED)?;
    // Fence round-trip with unknown fields and 64-bit JSON representations.
    let fence = wire::SessionFence {
        session: "conformance".into(),
        epoch: HANDLE,
        expires_at_millis: Some(i64::MIN),
        ..Default::default()
    };
    let mut freq = vec![encode(enc, fence.clone())];
    if enc == ENCODING_PROTOJSON {
        freq.push(br#"{"session":"conformance","epoch":18446744073709551615,"expiresAtMillis":-9223372036854775808,"futureField":true}"#.to_vec());
    } else {
        freq[0].extend([0xf8, 0x07, 1]);
    }
    for req in freq {
        let rep = host
            .start_encoded(STREAM, 2, req, false)
            .terminal(STATUS_OK)?;
        assert_eq!(decode::<wire::SessionFence>(enc, &rep.bytes)?, fence);
        if enc == ENCODING_PROTOJSON {
            let j: Value = serde_json::from_slice(&rep.bytes).unwrap();
            assert_eq!(
                (&j["epoch"], &j["expiresAtMillis"]),
                (
                    &Value::from(HANDLE.to_string()),
                    &Value::from(i64::MIN.to_string())
                )
            );
        }
    }
    if profile == HostProfile::V3_0Prefix {
        for m in [3, 4] {
            host.rpc(STREAM, m, eref(stream), STATUS_UNIMPLEMENTED)?;
        }
    } else {
        let out_ref: wire::ConduitRef = host.rpc_ok(STREAM, 3, eref(stream))?;
        let reader = host.conduits.take(out_ref.id).unwrap();
        let items = reader.drain_batch(1, 2).unwrap();
        assert_eq!(
            (items.len(), items[0].header.seq, items[1].header.seq),
            (2, u64::MAX - 1, u64::MAX)
        );
        let slab = items[0].payload.as_ref().unwrap().bytes();
        assert_eq!(
            (slab, slab.as_ptr() as u64, items[1].payload.is_none()),
            (CONDUIT_BYTES, host.pushed_ptr.load(Ordering::Relaxed), true)
        );
        host.rpc(STREAM, 6, out_ref, STATUS_OK)?;
        assert_eq!(reader.drain_batch(1, 1).unwrap_err(), STATUS_CLOSED);
        let in_ref: wire::ConduitRef = host.rpc_ok(STREAM, 4, eref(stream))?;
        let writer = host.conduits.take(in_ref.id).unwrap();
        let mut backing = vec![0];
        backing.extend(CONDUIT_BYTES);
        let end = backing.len();
        let s = Slab::new(MEDIA_OPAQUE, backing.into_boxed_slice())
            .into_range(1..end)
            .ok_or("conformance slab has no leading byte")?;
        host.drain_ptr
            .store(s.bytes().as_ptr() as u64, Ordering::Relaxed);
        let mut pend = VecDeque::from([
            ConduitItem {
                header: items[0].header,
                payload: Some(s),
            },
            ConduitItem {
                header: items[1].header,
                payload: None,
            },
        ]);
        let (st, rc) = writer.push_batch(&mut pend);
        assert_eq!((st, rc.consumed, pend.is_empty()), (STATUS_OK, 2, true));
        host.rpc(STREAM, 5, in_ref, STATUS_OK)?;
        assert_eq!(writer.push_batch(&mut pend).0, STATUS_CLOSED);
    }
    if desc
        .optional
        .iter()
        .any(|i| i.interface == CATALOG_READER && i.min_revision == 2)
    {
        host.rpc(
            STREAM,
            7,
            eref(stream),
            if cat_ok {
                STATUS_OK
            } else {
                STATUS_UNIMPLEMENTED
            },
        )?;
    }
    let start_stream = || host.start(STREAM, 1, eref(stream), true);
    let recv = |p: &Probe, idx: usize| -> Result<(), String> {
        p.wait(|e| e.frames.len() > idx)?;
        let ev = p.events.lock().unwrap();
        host.check()?;
        let (cnt, payload) = &ev.frames[idx];
        let off = idx as u32 * 2 + 1;
        assert_eq!(
            (*cnt, decode::<StreamItems>(enc, payload)?.items),
            (2, vec![off, off + 1])
        );
        Ok(())
    };
    let s1 = start_stream();
    host.check()?;
    for (n, st) in [
        (1, STATUS_OK),
        (u64::MAX, STATUS_OUT_OF_RANGE),
        (1, STATUS_OK),
    ] {
        host.grant(&s1, n, st);
    }
    recv(&s1, 0)?;
    host.grant(&s1, 2, STATUS_OK);
    recv(&s1, 1)?;
    empty_stream_terminal(s1.terminal(STATUS_OK)?);
    host.grant(&s1, 1, STATUS_NOT_FOUND);
    let s2 = start_stream();
    host.grant(&s2, 2, STATUS_OK);
    recv(&s2, 0)?;
    host.cancel(&s2);
    empty_stream_terminal(s2.terminal(STATUS_CANCELLED)?);
    host.rpc(
        INTERFACE_SERVICE,
        SERVICE_STOP,
        wire::bundle::StopRequest {
            handle: service,
            cause: None,
        },
        STATUS_OK,
    )?;
    host.stopped.store(true, Ordering::Relaxed);
    let health: wire::bundle::HealthResponse =
        host.rpc_ok(INTERFACE_SERVICE, SERVICE_HEALTH, eref(service))?;
    assert!(!health.healthy);
    let handles = [service, stream, tool_h];
    let t = host.bundle.get().unwrap();
    unsafe { t.release_handles.unwrap()(t.ctx, handles.as_ptr(), handles.len()) };
    svc(SERVICE_HEALTH, STATUS_NOT_FOUND)?;
    tool("check").terminal(STATUS_NOT_FOUND)?;
    start_stream().terminal(STATUS_NOT_FOUND)?;
    Ok(())
}

/// Run the ABI probes inside the supervised worker process.
pub fn run_worker(path: &Path) -> Result<(), String> {
    run_worker_with_profile(path, HostProfile::Full)
}

/// Run the supervised worker with an explicit capability offer.
pub fn run_worker_with_profile(path: &Path, profile: HostProfile) -> Result<(), String> {
    let path = CString::new(path.as_os_str().as_encoded_bytes()).map_err(|e| e.to_string())?;
    let lib = unsafe {
        libc::dlopen(
            path.as_ptr(),
            libc::RTLD_NOW | libc::RTLD_LOCAL | libc::RTLD_NODELETE,
        )
    };
    if lib.is_null() {
        return Err(unsafe { std::ffi::CStr::from_ptr(libc::dlerror()) }
            .to_string_lossy()
            .into_owned());
    }
    let sym = unsafe { libc::dlsym(lib, c"hya_v3_entry".as_ptr()) };
    if sym.is_null() {
        return Err("missing hya_v3_entry".into());
    }
    let entry = unsafe { std::mem::transmute::<*mut c_void, EntryFn>(sym) };
    let host_ptr = Host::allocate(profile);
    let host = unsafe { &*host_ptr };
    let mut bad_major = host.table;
    bad_major.abi_major += 1;
    let mut bad_host = host.table;
    bad_host.struct_size = (HOST_TABLE_V3_0_SIZE - 1) as u32;
    let rejects = [
        (
            &bad_major,
            size_of::<BundleTable>(),
            Some("entry accepted the wrong host ABI major"),
        ),
        (&bad_host, size_of::<BundleTable>(), None),
        (&host.table, BUNDLE_TABLE_V3_0_SIZE - 1, None),
    ];
    for (ht, cap, msg) in rejects {
        let mut out = output_table(cap);
        let st = unsafe { entry(ht, &mut out) };
        if st == STATUS_OK {
            finish_table(&out);
            if let Some(m) = msg {
                return Err(m.into());
            }
        }
        assert_eq!(st, STATUS_FAILED_PRECONDITION);
    }
    let cap = offset_of!(BundleTable, cancel_call) + 1;
    let mut shorter = output_table(cap);
    shorter.cancel_call = Some(ignore_cancel);
    assert_eq!(unsafe { entry(&host.table, &mut shorter) }, STATUS_OK);
    let fin_short = finish_table(&shorter);
    assert!((offset_of!(BundleTable, cancel_call)..=cap).contains(&(shorter.struct_size as usize)));
    assert!(
        std::ptr::fn_addr_eq(shorter.cancel_call.unwrap(), ignore_cancel as CancelCallFn),
        "entry wrote a partial tail field"
    );
    assert_eq!(fin_short, Some(STATUS_OK));

    // Probe the previous host's exact allocation, then both edges of a
    // partial binary_driver pointer. A frozen peer may report its own size.
    let start = offset_of!(BundleTable, binary_driver);
    for cap in [
        start,
        start + 1,
        start + size_of::<Option<BinaryDriverFn>>() - 1,
    ] {
        let mut out = output_table(cap);
        out.binary_driver = Some(untouched_binary);
        assert_eq!(unsafe { entry(&host.table, &mut out) }, STATUS_OK);
        let finished = finish_table(&out);
        assert!((start..=cap).contains(&(out.struct_size as usize)));
        assert!(out.cancel_call.is_some());
        assert!(
            out.binary_driver
                .is_some_and(|f| ptr::fn_addr_eq(f, untouched_binary as BinaryDriverFn)),
            "entry wrote an incomplete binary_driver slot"
        );
        assert_eq!(finished, Some(STATUS_OK));
    }
    // Frozen tables may end at cancel_call or binary_driver. Neither may
    // expose any part of json_driver unless the host has the complete slot.
    let json = offset_of!(BundleTable, json_driver);
    for cap in [json, json + 1, json + size_of::<Option<JsonDriverFn>>() - 1] {
        let mut out = output_table(cap);
        out.json_driver = Some(untouched_json);
        assert_eq!(unsafe { entry(&host.table, &mut out) }, STATUS_OK);
        let finished = finish_table(&out);
        assert!((start..=cap).contains(&(out.struct_size as usize)));
        assert!(out.cancel_call.is_some());
        assert!(
            out.json_driver
                .is_some_and(|f| ptr::fn_addr_eq(f, untouched_json as JsonDriverFn)),
            "entry wrote an incomplete json_driver slot"
        );
        assert_eq!(finished, Some(STATUS_OK));
    }
    let mut table = output_table(size_of::<BundleTable>());
    assert_eq!(unsafe { entry(&host.table, &mut table) }, STATUS_OK);
    host.bundle.set(table).unwrap();
    host.conduits.activate(table, executor().unwrap().handle());
    let res = std::panic::catch_unwind(|| {
        assert_eq!(table.abi_major, ABI_MAJOR);
        let req = offset_of!(BundleTable, cancel_call) + size_of::<Option<CancelCallFn>>();
        if !(req..=size_of::<BundleTable>()).contains(&(table.struct_size as usize)) {
            return Err(format!(
                "bundle table has invalid size {}",
                table.struct_size
            ));
        }
        assert!(matches!(
            table.bootstrap_encoding,
            ENCODING_PROTOJSON | ENCODING_PROTOBUF
        ));
        assert!(
            table.call.is_some()
                && table.invoke.is_some()
                && table.cancel_call.is_some()
                && table.grant.is_some()
                && table.release_handles.is_some()
                && table.finish.is_some(),
            "bundle table is missing a required conformance callback"
        );
        exercise(host, profile)
    });
    let finished = cleanup(host, !matches!(res, Ok(Ok(()))));
    let (diag, empty) = (host.check(), host.slabs.outstanding() == 0);
    if finished == Some(STATUS_OK) {
        drop(unsafe { Box::from_raw(host_ptr) });
    }
    diag?;
    let res = res.unwrap_or_else(|p| std::panic::resume_unwind(p));
    assert_eq!(
        finished,
        Some(STATUS_OK),
        "bundle finish failed (probe result: {res:?})"
    );
    assert!(
        empty,
        "unreleased host slab handles (probe result: {res:?})"
    );
    res
}

/// Launch a conformance worker with the supplied arguments, library path and deadline.
pub fn supervise_with(
    program: &Path,
    args: &[&str],
    path: &Path,
    timeout: Duration,
) -> std::io::Result<(Output, bool)> {
    supervise_with_env(program, args, path, timeout, &[])
}

/// Launch a conformance worker with extra environment variables for the child process.
pub fn supervise_with_env(
    program: &Path,
    args: &[&str],
    path: &Path,
    timeout: Duration,
    envs: &[(&str, &str)],
) -> std::io::Result<(Output, bool)> {
    let (stdout, stderr) = (
        tempfile::NamedTempFile::new()?,
        tempfile::NamedTempFile::new()?,
    );
    let mut cmd = Command::new(program);
    cmd.args(args)
        .arg(path.canonicalize()?)
        .envs(envs.iter().copied())
        .stdout(Stdio::from(stdout.reopen()?))
        .stderr(Stdio::from(stderr.reopen()?))
        .process_group(0);
    unsafe {
        cmd.pre_exec(|| {
            let lim = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::setrlimit(libc::RLIMIT_CORE, &lim) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let dl = Instant::now() + timeout;
    let mut child = cmd.spawn()?;
    let (status, timed_out) = loop {
        if let Some(st) = child.try_wait()? {
            break (st, false);
        }
        let rem = dl.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
            let _ = child.kill();
            break (child.wait()?, true);
        }
        std::thread::sleep(rem.min(Duration::from_millis(10)));
    };
    Ok((
        Output {
            status,
            stdout: std::fs::read(stdout.path())?,
            stderr: std::fs::read(stderr.path())?,
        },
        timed_out,
    ))
}

/// Run conformance in a subprocess and return its diagnostic on failure.
pub fn verify(args: &[&str], path: &Path) -> Result<(), String> {
    let (out, timed_out) = std::env::current_exe()
        .and_then(|p| supervise_with(&p, args, path, RUN_TIMEOUT))
        .map_err(|e| format!("start conformance worker for {}: {e}", path.display()))?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if timed_out {
        Err(format!("conformance exceeded {RUN_TIMEOUT:?}: {stderr}"))
    } else if !out.status.success() {
        Err(format!(
            "conformance worker exited with {}: {stderr}",
            out.status
        ))
    } else {
        Ok(())
    }
}
