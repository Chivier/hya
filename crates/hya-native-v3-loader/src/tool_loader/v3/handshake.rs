use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, c_void};
use std::io::{BufRead as _, BufReader, ErrorKind, Write as _};
use std::mem::{offset_of, size_of};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::ptr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use hya_native_v3_wire::{
    dispatch,
    panic::contain,
    rpc::{Packet, WireMessage},
    wire::{self, handshake::*},
};
use sha2::{Digest as _, Sha256};

use super::control;
use super::generation::{Anchor, Lifecycle, report_panic};
use super::payload::{bytes, slice};
use super::rpc::{HostRpc, Reply, lock, next_call_id};
use super::{LoadedV3, V3Failure, ffi};
use crate::tool_loader::library;

/// Refcounted handle to a `dlopen`'d native ABI v3 shared library.
///
/// Libraries are loaded with `RTLD_NODELETE` by default because Rust/C++
/// `cdylib`s can register TLS destructors or background threads that make
/// `dlclose` unsound. Keeping an `Arc<NativeLibraryHandle>` inside each
/// `LoadedV3`'s `Lifecycle` guarantees that the library handle outlives every
/// generation's `Anchor`, `finish()` call, and slab/handle reclamation.
#[derive(Debug)]
pub(super) struct NativeLibraryHandle {
    handle: usize,
    _digest: [u8; 32],
    /// Optional staged temp path kept alive if a platform requires it.
    _staged: Option<tempfile::TempPath>,
}

impl PartialEq for NativeLibraryHandle {
    fn eq(&self, other: &Self) -> bool {
        self.handle == other.handle
    }
}
impl Eq for NativeLibraryHandle {}

impl NativeLibraryHandle {
    pub(super) fn raw(&self) -> usize {
        self.handle
    }
}

type LibraryInitLocks = HashMap<[u8; 32], Arc<Mutex<()>>>;

static LIBRARY_INIT_LOCKS: OnceLock<Mutex<LibraryInitLocks>> = OnceLock::new();
static LIBRARIES_V3: OnceLock<Mutex<HashMap<[u8; 32], Arc<NativeLibraryHandle>>>> = OnceLock::new();
const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(5);
use hya_abi_v3_conformance::negotiate::ENCODINGS;

pub(super) fn parse_sha256_hex(hex_str: &str) -> Result<[u8; 32], V3Failure> {
    if hex_str.len() != 64 {
        return Err(V3Failure::Library(format!(
            "invalid library SHA-256 hex length ({})",
            hex_str.len()
        )));
    }
    let mut out = [0u8; 32];
    hex::decode_to_slice(hex_str, &mut out)
        .map_err(|_| V3Failure::Library("invalid hex character in library SHA-256".into()))?;
    Ok(out)
}

pub(super) fn cached_handle(digest: [u8; 32]) -> Option<Arc<NativeLibraryHandle>> {
    lock(LIBRARIES_V3.get_or_init(Mutex::default))
        .get(&digest)
        .cloned()
}

pub(super) fn load_from_handle(
    library_handle: Arc<NativeLibraryHandle>,
    bundle_id: &str,
    version: &str,
    providers: bool,
    rpc: HostRpc,
    meta: Option<&crate::bundle::NativeV3Metadata>,
) -> Result<LoadedV3, V3Failure> {
    let sym =
        library::symbol(library_handle.raw(), b"hya_v3_entry\0").map_err(V3Failure::Library)?;
    // SAFETY: v3 libraries export hya_v3_entry with the EntryFn signature.
    let entry = unsafe { std::mem::transmute::<usize, ffi::EntryFn>(sym) };
    load_entry_with_library(
        entry,
        Some(library_handle),
        bundle_id,
        version,
        providers,
        rpc,
        BOOTSTRAP_TIMEOUT,
        meta,
    )
}

pub(super) fn load_from_path(
    path: &Path,
    expected_sha256: &str,
    bundle_id: &str,
    version: &str,
    providers: bool,
    rpc: HostRpc,
    meta: Option<&crate::bundle::NativeV3Metadata>,
) -> Result<LoadedV3, V3Failure> {
    let digest = parse_sha256_hex(expected_sha256)?;
    let handle = get_or_load_library(digest, || {
        let source_error = |e| V3Failure::Library(format!("{}: {e}", path.display()));
        let (source, parent) = library::open_private_library(path).map_err(source_error)?;
        // Hash the bytes copied to a private snapshot before loading it.
        let stage_error =
            |e| V3Failure::Library(format!("stage native library {}: {e}", path.display()));
        // Prefer the library's filesystem, where executable mappings are expected to work.
        let mut snapshot = library::snapshot_in(parent, expected_sha256)
            .or_else(|err| {
                if matches!(
                    err.kind(),
                    ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
                ) {
                    let dir = library::private_cache_dir().ok_or(err)?;
                    library::snapshot_in(&dir, expected_sha256)
                } else {
                    Err(err)
                }
            })
            .map_err(stage_error)?;
        let mut reader = BufReader::with_capacity(128 * 1024, source);
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        loop {
            let bytes = reader.fill_buf().map_err(source_error)?;
            if bytes.is_empty() {
                break;
            }
            snapshot.write_all(bytes).map_err(stage_error)?;
            hash.update(bytes);
            let len = bytes.len();
            reader.consume(len);
        }
        let actual = hash.finish();
        if actual.as_ref() != digest {
            return Err(V3Failure::Sha256 {
                expected: expected_sha256.to_owned(),
                actual: hex::encode(actual),
            });
        }
        dlopen(&snapshot.into_temp_path())
    })?;
    load_from_handle(handle, bundle_id, version, providers, rpc, meta)
}

pub(super) fn load(
    payload: &[u8],
    expected_sha256: &str,
    bundle_id: &str,
    version: &str,
    providers: bool,
    rpc: HostRpc,
    meta: Option<&crate::bundle::NativeV3Metadata>,
) -> Result<LoadedV3, V3Failure> {
    let digest: [u8; 32] = Sha256::digest(payload).into();
    let actual = hex::encode(digest);
    if !expected_sha256.eq_ignore_ascii_case(&actual) {
        return Err(V3Failure::Sha256 {
            expected: expected_sha256.to_owned(),
            actual,
        });
    }
    let handle = pinned_library_with_hex(payload, digest, &actual)?;
    load_from_handle(handle, bundle_id, version, providers, rpc, meta)
}

#[cfg(test)]
fn pinned_library(payload: &[u8], digest: [u8; 32]) -> Result<Arc<NativeLibraryHandle>, V3Failure> {
    pinned_library_with_hex(payload, digest, &hex::encode(digest))
}

fn pinned_library_with_hex(
    payload: &[u8],
    digest: [u8; 32],
    hex: &str,
) -> Result<Arc<NativeLibraryHandle>, V3Failure> {
    get_or_load_library(digest, || {
        let stage_error = |e| V3Failure::Library(format!("stage native library {hex}: {e}"));
        let fallback;
        let mut snapshot = match library::private_cache_dir()
            .and_then(|dir| library::snapshot_in(&dir, hex).ok())
        {
            Some(snapshot) => snapshot,
            None => {
                fallback = tempfile::Builder::new()
                    .prefix("hya-native-v3-")
                    .permissions(std::fs::Permissions::from_mode(0o700))
                    .tempdir()
                    .map_err(stage_error)?;
                library::snapshot_in(fallback.path(), hex).map_err(stage_error)?
            }
        };
        snapshot.write_all(payload).map_err(stage_error)?;
        dlopen(&snapshot.into_temp_path())
    })
}

fn get_or_load_library(
    digest: [u8; 32],
    cold_load: impl FnOnce() -> Result<usize, V3Failure>,
) -> Result<Arc<NativeLibraryHandle>, V3Failure> {
    if let Some(handle) = cached_handle(digest) {
        return Ok(handle);
    }
    let init_locks = LIBRARY_INIT_LOCKS.get_or_init(Mutex::default);
    let init = Arc::clone(lock(init_locks).entry(digest).or_default());
    let result = {
        let _guard = lock(&init);
        match cached_handle(digest) {
            Some(handle) => Ok(handle),
            None => cold_load().map(|raw| {
                let handle = Arc::new(NativeLibraryHandle {
                    handle: raw,
                    _digest: digest,
                    _staged: None,
                });
                lock(LIBRARIES_V3.get_or_init(Mutex::default)).insert(digest, Arc::clone(&handle));
                handle
            }),
        }
    };
    let mut locks = lock(init_locks);
    // Only retire the lock when no other caller holds a reference to it.
    if Arc::strong_count(&init) == 2 {
        locks.remove(&digest);
    }
    drop(init);
    result
}

#[cfg(test)]
thread_local! {
    static DLOPEN_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn dlopen(staged: &Path) -> Result<usize, V3Failure> {
    let path = CString::new(staged.as_os_str().as_encoded_bytes())
        .map_err(|e| V3Failure::Library(e.to_string()))?;
    #[cfg(test)]
    DLOPEN_CALLS.with(|n| n.set(n.get() + 1));
    let handle = unsafe {
        libc::dlopen(
            path.as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_LOCAL | libc::RTLD_NODELETE,
        )
    };
    if handle.is_null() {
        let err = unsafe { libc::dlerror() };
        let detail = if err.is_null() {
            "unknown dynamic loader error".into()
        } else {
            unsafe { CStr::from_ptr(err) }
                .to_string_lossy()
                .into_owned()
        };
        return Err(V3Failure::Library(format!(
            "dlopen {}: {detail}",
            staged.display()
        )));
    }
    Ok(handle as usize)
}

#[allow(dead_code)]
fn load_entry(
    entry: ffi::EntryFn,
    bundle_id: &str,
    version: &str,
    providers: bool,
    rpc: HostRpc,
    timeout: Duration,
    meta: Option<&crate::bundle::NativeV3Metadata>,
) -> Result<LoadedV3, V3Failure> {
    load_entry_with_library(
        entry, None, bundle_id, version, providers, rpc, timeout, meta,
    )
}

#[allow(clippy::too_many_arguments)]
fn load_entry_with_library(
    entry: ffi::EntryFn,
    library_handle: Option<Arc<NativeLibraryHandle>>,
    bundle_id: &str,
    version: &str,
    providers: bool,
    rpc: HostRpc,
    timeout: Duration,
    meta: Option<&crate::bundle::NativeV3Metadata>,
) -> Result<LoadedV3, V3Failure> {
    let (anchor, inbound, gen_id) = Anchor::open(bundle_id, host_log)?;
    let mut interfaces = rpc.interfaces;
    interfaces.retain(|(_, id, _)| !control::INTERFACES.iter().any(|(_, b, _)| id == b));
    interfaces.extend(control::INTERFACES);
    let mut quiesced = false;
    let neg = match unsafe {
        handshake(
            entry,
            &anchor.get().table,
            size_of::<ffi::HostTable>(),
            bundle_id,
            version,
            providers,
            timeout,
            &interfaces,
            &mut quiesced,
            &anchor.get().conduits,
            meta,
        )
    } {
        Ok(n) => n,
        Err(e) => {
            if quiesced {
                anchor.reclaim();
            }
            return Err(e);
        }
    };
    anchor.get().conduits.activate(neg.table, &inbound.runtime);
    anchor.get().allocating.store(true, Ordering::Release);
    let lifecycle = Lifecycle::new(
        anchor,
        Arc::clone(&inbound),
        neg.table,
        neg.call,
        gen_id,
        &neg.registrations,
        &neg.description.exports,
        &neg.request,
        library_handle,
    );
    inbound.attach_peer(lifecycle.reverse_peer(&neg.registrations));
    let controls = Arc::clone(&inbound.controls);
    inbound.activate(
        Some(Arc::new(move |call, payload| {
            let (controls, dispatch) = (Arc::clone(&controls), rpc.dispatch.clone());
            Box::pin(async move {
                match call.options.interface_id {
                    dispatch::INTERFACE_DEADLINE_SERVICE | dispatch::INTERFACE_BACKGROUND_JOBS => {
                        controls.dispatch(call, &payload.message).await
                    }
                    _ => match dispatch {
                        Some(d) => d(call, payload).await,
                        None => Reply::new(ffi::STATUS_UNIMPLEMENTED, vec![]),
                    },
                }
            })
        })),
        neg.request
            .granted
            .iter()
            .map(|g| (g.interface_id, g.revision))
            .collect(),
        neg.request.encodings.clone(),
    );
    Ok(LoadedV3 {
        description: neg.description,
        encoding: neg.request.encoding(),
        registrations: neg.registrations,
        conduits: neg.request.conduits,
        grants: neg.request.granted,
        lifecycle,
    })
}

unsafe extern "C" fn host_log(
    ctx: *mut c_void,
    level: u32,
    target: ffi::Bytes,
    msg: ffi::Bytes,
    fields: ffi::Bytes,
) {
    let a = unsafe { &*ctx.cast::<Anchor>() };
    let bid = a.bundle_id.as_str();
    let read = |b: ffi::Bytes| unsafe { slice(b.ptr, b.len) }.map(String::from_utf8_lossy);
    // Emit on the calling thread: records from one bundle thread keep their order.
    if let Err(m) = contain(bid, || {
        let (Some(target), Some(msg), Some(fields)) = (read(target), read(msg), read(fields))
        else {
            return;
        };
        macro_rules! log {
            ($lvl:ident) => {
                tracing::event!(
                    tracing::Level::$lvl,
                    bundle_id = bid,
                    native_target = target.as_ref(),
                    fields_json = fields.as_ref(),
                    "{msg}"
                )
            };
        }
        match level {
            ffi::LOG_TRACE => log!(TRACE),
            ffi::LOG_DEBUG => log!(DEBUG),
            ffi::LOG_INFO => log!(INFO),
            ffi::LOG_WARN => log!(WARN),
            ffi::LOG_ERROR => log!(ERROR),
            _ => {}
        }
    }) {
        report_panic(bid, &m);
    }
}

fn table_size(table: &'static str, actual: u32, min: usize, cap: usize) -> Result<(), V3Failure> {
    let actual = actual as usize;
    (min..=cap)
        .contains(&actual)
        .then_some(())
        .ok_or(V3Failure::TableSize {
            table,
            actual,
            minimum: min,
            capacity: cap,
        })
}

unsafe fn enter(
    entry: ffi::EntryFn,
    host: *const ffi::HostTable,
    host_cap: usize,
    output: *mut ffi::BundleTable,
    cap: usize,
) -> Result<ffi::BundleTable, V3Failure> {
    let (major, size) = unsafe { ((*host).abi_major, (*host).struct_size) };
    table_size("host", size, ffi::HOST_TABLE_V3_0_SIZE, host_cap)?;
    if major != ffi::ABI_MAJOR {
        return Err(V3Failure::Major {
            table: "host",
            actual: major,
        });
    }
    let code = unsafe { entry(host, output) };
    if code != ffi::STATUS_OK {
        return Err(V3Failure::Status {
            method: "hya_v3_entry",
            code,
            message: String::new(),
        });
    }
    let mut table = unsafe { output.read() };
    if table.abi_major != ffi::ABI_MAJOR {
        return Err(V3Failure::Major {
            table: "bundle",
            actual: table.abi_major,
        });
    }
    table_size(
        "bundle",
        table.struct_size,
        ffi::BUNDLE_TABLE_V3_0_SIZE,
        cap,
    )?;
    macro_rules! opt {
        ($($f:ident : $t:ty),+) => { $(if (table.struct_size as usize) < offset_of!(ffi::BundleTable, $f) + size_of::<Option<$t>>() { table.$f = None; })+ };
    }
    opt!(grant: ffi::GrantFn, release_handles: ffi::ReleaseHandlesFn, finish: ffi::FinishFn, invoke: ffi::InvokeFn, cancel_call: ffi::CancelCallFn, binary_driver: ffi::BinaryDriverFn);
    Ok(table)
}

struct Negotiated {
    table: ffi::BundleTable,
    call: ffi::CallFn,
    description: DescribeResponse,
    registrations: Vec<(u32, u64)>,
    request: NegotiateRequest,
}

#[allow(clippy::too_many_arguments)]
unsafe fn handshake(
    entry: ffi::EntryFn,
    host: *const ffi::HostTable,
    host_cap: usize,
    bundle_id: &str,
    version: &str,
    providers: bool,
    timeout: Duration,
    host_ifaces: &[(&str, u32, u32)],
    quiesced: &mut bool,
    conduits: &super::conduit::Conduits,
    meta: Option<&crate::bundle::NativeV3Metadata>,
) -> Result<Negotiated, V3Failure> {
    let mut output: ffi::BundleTable = unsafe { std::mem::zeroed() };
    output.struct_size = size_of::<ffi::BundleTable>() as u32;
    let table = unsafe {
        enter(
            entry,
            host,
            host_cap,
            &raw mut output,
            size_of::<ffi::BundleTable>(),
        )?
    };
    let res = (|| {
        let call = table
            .call
            .ok_or_else(|| manifest("Describe", "bundle call function is null"))?;
        let boot = wire::Encoding::try_from(table.bootstrap_encoding as i32)
            .ok()
            .filter(|e| ENCODINGS.contains(e))
            .ok_or_else(|| {
                manifest(
                    "Describe",
                    format!("unknown bootstrap encoding {}", table.bootstrap_encoding),
                )
            })?;
        let desc: DescribeResponse = exchange(
            &table,
            call,
            boot,
            dispatch::HANDSHAKE_DESCRIBE,
            "Describe",
            bundle_id,
            &wire::Empty {},
            timeout,
        )?;
        if desc.bundle_id != bundle_id || desc.bundle_version != version {
            return Err(manifest(
                "Describe",
                format!(
                    "expected {bundle_id}@{version}, got {}@{}",
                    desc.bundle_id, desc.bundle_version
                ),
            ));
        }
        let empty = crate::bundle::NativeV3Metadata::default();
        let meta = meta.unwrap_or(&empty);
        for (decl, descr) in [
            (&meta.required_interfaces, &desc.requires),
            (&meta.optional_interfaces, &desc.optional),
        ] {
            if decl.len() != descr.len()
                || decl.iter().any(|e| {
                    dispatch::INTERFACES
                        .iter()
                        .find(|(_, id)| *id == e.interface_id)
                        .is_some_and(|(n, _)| {
                            !descr
                                .iter()
                                .any(|d| d.interface == *n && d.min_revision == e.min_revision)
                        })
                })
            {
                return Err(manifest(
                    "Describe",
                    "interface requirements differ from bundle.yaml",
                ));
            }
        }
        let mut req = negotiate(&desc, host_ifaces)?;
        if let Some(enc) = meta.encoding {
            let enc = match enc {
                crate::bundle::NativeV3Encoding::Protobuf => wire::Encoding::Protobuf,
                crate::bundle::NativeV3Encoding::Protojson => wire::Encoding::Protojson,
            } as i32;
            if !req.encodings.contains(&enc) {
                return Err(manifest(
                    "Describe",
                    "bundle does not offer its declared encoding",
                ));
            }
            req.encoding = enc;
        }
        let mut names = HashSet::new();
        for d in desc
            .conduits
            .iter()
            .filter(|d| d.message_type == "hya.native.v3.stream.HookObservation")
        {
            let bad = || manifest("Describe", format!("invalid hook conduit {:?}", d.name));
            let cap = d.session_byte_cap;
            if table.conduit_notify.is_none()
                || d.name.is_empty()
                || !names.insert(&d.name)
                || d.direction != wire::Direction::HostToBundle as i32
                || !matches!(
                    d.class(),
                    wire::DeliveryClass::LosslessOrdered | wire::DeliveryClass::Conflatable
                )
                || d.filter.is_some()
                || !(1024..=16 * 1024 * 1024).contains(&cap)
            {
                return Err(bad());
            }
            let global = cap * 16;
            let id = conduits
                .reserve(ffi::ConduitConfig {
                    struct_size: size_of::<ffi::ConduitConfig>() as u32,
                    direction: ffi::HOST_TO_BUNDLE,
                    delivery_class: d.class as u32,
                    record_kind: 1,
                    session_byte_cap: cap,
                    global_byte_cap: global,
                    session_record_cap: 256,
                    global_record_cap: 4096,
                })
                .map_err(|_| bad())?;
            req.conduits.push(ConduitGrant {
                name: d.name.clone(),
                conduit: Some(wire::ConduitRef {
                    id,
                    conduit_cap: global,
                    max_record_bytes: cap - size_of::<ffi::ConduitRecordHeader>() as u64,
                }),
            });
        }
        let regs = registrations(&desc, providers)?;
        let _: wire::Empty = exchange(
            &table,
            call,
            boot,
            dispatch::HANDSHAKE_NEGOTIATE,
            "Negotiate",
            bundle_id,
            &req,
            timeout,
        )?;
        Ok(Negotiated {
            table,
            call,
            description: desc,
            registrations: regs,
            request: req,
        })
    })();
    if res
        .as_ref()
        .is_err_and(|e| !matches!(e, V3Failure::Timeout { .. }))
        && let Some(finish) = table.finish
    {
        let ctx = table.ctx as usize;
        // A finish that never returns leaves `quiesced` false, so the library stays loaded.
        let (tx, rx) = std::sync::mpsc::channel();
        *quiesced = std::thread::Builder::new()
            .spawn(move || tx.send(unsafe { finish(ctx as *mut c_void) }))
            .is_ok_and(|_| rx.recv_timeout(timeout) == Ok(ffi::STATUS_OK));
    }
    res
}

pub(super) fn negotiate(
    desc: &DescribeResponse,
    host_ifaces: &[(&str, u32, u32)],
) -> Result<NegotiateRequest, V3Failure> {
    hya_abi_v3_conformance::negotiate::negotiate(desc, host_ifaces, crate::version::VERSION)
        .map_err(|err| match err {
            hya_abi_v3_conformance::negotiate::NegotiateError::Manifest { method, detail } => {
                V3Failure::Manifest { method, detail }
            }
            hya_abi_v3_conformance::negotiate::NegotiateError::RequiredInterface {
                interface,
                required,
                available,
                min_host_release,
            } => V3Failure::RequiredInterface {
                interface,
                required,
                available,
                min_host_release,
            },
        })
}

fn registrations(desc: &DescribeResponse, providers: bool) -> Result<Vec<(u32, u64)>, V3Failure> {
    use wire::handshake::registration::Descriptor;
    let (mut pairs, mut seen, mut described) = (Vec::new(), HashSet::new(), HashSet::new());
    let check_id = |id, known| match (id, known) {
        (0, 0) => Err(manifest("Describe", "registration has no interface ID")),
        (0, k) => Ok(k),
        (i, k) if k != 0 && i != k => Err(manifest(
            "Describe",
            format!("registration interface ID {i} disagrees with descriptor ID {k}"),
        )),
        (i, _) => Ok(i),
    };
    for e in &desc.exports {
        let known = dispatch::INTERFACES
            .iter()
            .find(|(n, _)| *n == e.interface)
            .map_or(0, |(_, id)| *id);
        let id = check_id(e.interface_id, known)?;
        if e.interface.trim().is_empty()
            || e.revision == 0
            || e.handle == 0
            || !seen.insert((id, e.handle))
        {
            return Err(manifest(
                "Describe",
                format!("invalid or repeated export for {:?}", e.interface),
            ));
        }
        pairs.push((id, e.handle));
    }
    for e in &desc.registrations {
        let known = match e.descriptor {
            Some(Descriptor::Hook(_)) => dispatch::INTERFACE_HOOK,
            Some(Descriptor::Api(_)) => dispatch::INTERFACE_BUNDLE_API,
            Some(Descriptor::Uri(_)) => dispatch::INTERFACE_URI_HANDLER,
            Some(Descriptor::Reducer(_)) => dispatch::INTERFACE_REDUCER,
            Some(Descriptor::Tool(_)) => dispatch::INTERFACE_TOOL,
            Some(Descriptor::Protocol(_)) => dispatch::INTERFACE_PROTOCOL,
            Some(Descriptor::Oauth(_)) => dispatch::INTERFACE_OAUTH,
            None => 0,
        };
        let pair = (check_id(e.interface_id, known)?, e.handle);
        if e.handle == 0 || !described.insert(pair) {
            return Err(manifest(
                "Describe",
                format!("invalid or repeated registration {pair:?}"),
            ));
        }
        if seen.insert(pair) {
            pairs.push(pair);
        }
    }
    if !providers
        && pairs.iter().any(|(id, _)| {
            matches!(
                *id,
                dispatch::INTERFACE_PROTOCOL | dispatch::INTERFACE_OAUTH
            )
        })
    {
        return Err(manifest(
            "Describe",
            "bundle registers providers without the providers capability",
        ));
    }
    Ok(pairs)
}

fn manifest(method: &'static str, detail: impl Into<String>) -> V3Failure {
    V3Failure::Manifest {
        method,
        detail: detail.into(),
    }
}

struct Completion {
    header: ffi::CallHeader,
    _request: Vec<u8>,
    method: &'static str,
    bundle_id: String,
    response: Mutex<Option<Result<Vec<u8>, V3Failure>>>,
    ready: Condvar,
}

unsafe impl Send for Completion {}
unsafe impl Sync for Completion {}

unsafe extern "C" fn complete(
    user: *mut c_void,
    call_id: u64,
    status: *const ffi::Status,
    response: ffi::Bytes,
    attachments: *const ffi::Attachments,
) {
    let comp = unsafe { Arc::from_raw(user.cast::<Completion>()) };
    let m = comp.method;
    let res = contain(&comp.bundle_id, || {
        if comp.header.call_id != call_id {
            Err(manifest(m, "completion call ID mismatch"))
        } else if let Some(s) = unsafe { status.as_ref() } {
            if s.code != ffi::STATUS_OK {
                let message = unsafe { slice(s.message.ptr, s.message.len) }
                    .map(|b| String::from_utf8_lossy(b).into_owned())
                    .unwrap_or_default();
                Err(V3Failure::Status {
                    method: m,
                    code: s.code,
                    message,
                })
            } else if unsafe { attachments.as_ref() }.is_some_and(|a| a.len != 0) {
                Err(manifest(m, "unexpected bootstrap attachments"))
            } else {
                unsafe { slice(response.ptr, response.len) }
                    .map(<[u8]>::to_vec)
                    .ok_or_else(|| manifest(m, "invalid response slice"))
            }
        } else {
            Err(manifest(m, "missing completion status"))
        }
    })
    .unwrap_or_else(|message| {
        Err(V3Failure::Status {
            method: m,
            code: ffi::STATUS_INTERNAL,
            message,
        })
    });
    *lock(&comp.response) = Some(res);
    comp.ready.notify_one();
}

#[allow(clippy::too_many_arguments)]
fn exchange<Req: WireMessage + Clone, Rep: WireMessage>(
    table: &ffi::BundleTable,
    call: ffi::CallFn,
    encoding: wire::Encoding,
    method_id: u32,
    method: &'static str,
    bundle_id: &str,
    request: &Req,
    timeout: Duration,
) -> Result<Rep, V3Failure> {
    let req = Packet::<_, ()>::new(request.clone())
        .encode(encoding as u32)
        .map_err(|e| manifest(method, e.to_string()))?
        .message;
    let comp = Arc::new(Completion {
        header: ffi::CallHeader {
            struct_size: size_of::<ffi::CallHeader>() as u32,
            call_id: next_call_id().ok_or_else(|| manifest(method, "call IDs exhausted"))?,
            interface_id: dispatch::INTERFACE_HANDSHAKE,
            method_id,
            encoding: encoding as u32,
            deadline_mono_ns: 0,
            budget_ns: 0,
            context_token: 0,
            request: bytes(&req),
            attachments: ffi::Attachments {
                ptr: ptr::null(),
                len: 0,
            },
        },
        _request: req,
        method,
        bundle_id: bundle_id.into(),
        response: Mutex::new(None),
        ready: Condvar::new(),
    });
    let (mut cancel, user) = (0, Arc::into_raw(Arc::clone(&comp)).cast_mut().cast());
    unsafe { call(table.ctx, &comp.header, complete, user, None, &mut cancel) };
    let (mut slot, _) = comp
        .ready
        .wait_timeout_while(lock(&comp.response), timeout, |s| s.is_none())
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let res = slot.take();
    drop(slot);
    let Some(resp) = res else {
        if let Some(sig) = table.cancel.filter(|_| cancel != 0) {
            unsafe { sig(table.ctx, cancel) };
        }
        return Err(V3Failure::Timeout { method, timeout });
    };
    Packet::<_, ()>::new(resp?)
        .decode(encoding as u32)
        .map(|p| p.message)
        .map_err(|e| manifest(method, e.to_string()))
}

#[cfg(test)]
#[test]
fn cold_load_rejects_same_size_tampering_before_dlopen() -> std::io::Result<()> {
    use std::io::Seek as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let expected = hex::encode(Sha256::digest(b"original"));
    let actual = hex::encode(Sha256::digest(b"tampered"));
    let path = dir
        .path()
        .join(format!("{expected}{}", std::env::consts::DLL_SUFFIX));
    let mut file = std::fs::File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    file.write_all(b"original")?;
    file.rewind()?;
    file.write_all(b"tampered")?;
    drop(file);

    let result = load_from_path(
        &path,
        &expected,
        "test/tampered",
        "1.0.0",
        false,
        HostRpc::default(),
        None,
    );
    assert!(matches!(
        result,
        Err(V3Failure::Sha256 { expected: want, actual: got })
            if want == expected && got == actual
    ));
    Ok(())
}

#[cfg(test)]
#[path = "handshake/tests.rs"]
mod tests;

#[cfg(test)]
mod snapshot_tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::fs::{self, DirBuilder, Permissions};
    use std::os::unix::fs::DirBuilderExt as _;
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::Barrier;

    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/build_v3.rs"
    ));

    #[test]
    fn cold_loads_isolate_tmpdir_readonly_tampering_and_concurrent_dlopen() {
        const ROOT_VAR: &str = "HYA_NATIVE_SNAPSHOT_TEST_ROOT";
        const CASE_VAR: &str = "HYA_NATIVE_SNAPSHOT_TEST_CASE";
        let filename = format!("bundle{}", std::env::consts::DLL_SUFFIX);
        if let Some(root) = std::env::var_os(ROOT_VAR).map(PathBuf::from) {
            let path = root.join("registry").join(&filename);
            match std::env::var(CASE_VAR).unwrap().as_str() {
                "without_tmpdir" => {
                    let digest = Sha256::digest(fs::read(&path).unwrap());
                    let loaded = load_from_path(
                        &path,
                        &hex::encode(digest),
                        "acme/v3-demo",
                        "1.0.0",
                        false,
                        HostRpc::default(),
                        None,
                    )
                    .unwrap();
                    assert_eq!(loaded.encoding, wire::Encoding::Protobuf);
                    assert!(cached_handle(digest.into()).is_some());
                    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
                }
                "read_only_directory" => {
                    let digest = hex::encode(Sha256::digest(fs::read(&path).unwrap()));
                    let parent = path.parent().unwrap();
                    fs::set_permissions(parent, Permissions::from_mode(0o500)).unwrap();
                    let loaded = load_from_path(
                        &path,
                        &digest,
                        "acme/v3-demo",
                        "1.0.0",
                        false,
                        HostRpc::default(),
                        None,
                    );
                    fs::set_permissions(parent, Permissions::from_mode(0o700)).unwrap();
                    assert_eq!(loaded.unwrap().encoding, wire::Encoding::Protobuf);
                }
                "cached_tampering" => {
                    let payload = fs::read(&path).unwrap();
                    let digest = hex::encode(Sha256::digest(&payload));
                    let cache = root.join("cache/native-tools");
                    let legacy_dir = cache.join(&digest);
                    DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(&legacy_dir)
                        .unwrap();
                    let legacy = legacy_dir
                        .join(format!("libhya-native-v3{}", std::env::consts::DLL_SUFFIX));
                    let tampered = vec![0; payload.len()];
                    fs::write(&legacy, &tampered).unwrap();
                    fs::set_permissions(&legacy, Permissions::from_mode(0o600)).unwrap();

                    let loaded = load(
                        &payload,
                        &digest,
                        "acme/v3-demo",
                        "1.0.0",
                        false,
                        HostRpc::default(),
                        None,
                    )
                    .unwrap();
                    assert_eq!(loaded.encoding, wire::Encoding::Protobuf);
                    assert_eq!(fs::read(legacy).unwrap(), tampered);
                    assert_eq!(fs::read_dir(cache).unwrap().count(), 1);
                }
                "concurrent_dlopen" => {
                    let payload = fs::read(&path).unwrap();
                    let digest = Sha256::digest(&payload).into();
                    assert!(cached_handle(digest).is_none());
                    let start = Barrier::new(2);
                    let (first, second) = std::thread::scope(|scope| {
                        let load = || {
                            start.wait();
                            let handle = pinned_library(&payload, digest).unwrap();
                            (handle, DLOPEN_CALLS.with(std::cell::Cell::get))
                        };
                        let first = scope.spawn(load);
                        let second = scope.spawn(load);
                        (first.join().unwrap(), second.join().unwrap())
                    });
                    assert_eq!(first.0, second.0);
                    assert_eq!(first.1 + second.1, 1);
                }
                other => panic!("unknown snapshot test case: {other}"),
            }
            assert!(!root.join("missing-tmp").exists());
            return;
        }

        // Compile mode = 8 once on the test binary's filesystem and reuse across isolated children.
        let exe = std::env::current_exe().unwrap();
        let build_dir = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(exe.parent().unwrap())
            .unwrap();
        let payload = compile_v3_fixture(build_dir.path(), 8);
        let (_, module) = module_path!().split_once("::").unwrap();
        let exact =
            format!("{module}::cold_loads_isolate_tmpdir_readonly_tampering_and_concurrent_dlopen");
        for case in [
            "without_tmpdir",
            "read_only_directory",
            "cached_tampering",
            "concurrent_dlopen",
        ] {
            let root = tempfile::Builder::new()
                .permissions(Permissions::from_mode(0o700))
                .tempdir_in(exe.parent().unwrap())
                .unwrap();
            let registry = root.path().join("registry");
            DirBuilder::new().mode(0o700).create(&registry).unwrap();
            let path = registry.join(&filename);
            fs::write(&path, &payload).unwrap();
            fs::set_permissions(path, Permissions::from_mode(0o600)).unwrap();
            let output = Command::new(&exe)
                .args(["--exact", &exact])
                .env(ROOT_VAR, root.path())
                .env(CASE_VAR, case)
                .env("HYA_HOME", root.path())
                .env("TMPDIR", root.path().join("missing-tmp"))
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "case {case} failed:\n{stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}
