//! Native ABI v3 library staging and bootstrap negotiation.

use std::fmt;
use std::sync::Arc;

use crate::bundle::{Bundle, PreparedRuntimeKind};
#[cfg(unix)]
use crate::bundle::{PreparedNativeCapability, PreparedResource};
use hya_native_v3_wire::{ffi, wire::handshake::DescribeResponse};
use thiserror::Error;

#[cfg(unix)]
mod bus;
#[cfg(unix)]
mod control;
#[cfg(unix)]
mod exports;
#[cfg(unix)]
mod generation;
#[cfg(unix)]
mod host_services;
#[cfg(unix)]
#[path = "v3/handshake.rs"]
mod platform;
#[cfg(unix)]
mod rpc;

#[cfg(unix)]
use hya_abi_v3_conformance::conduit;
#[cfg(unix)]
pub use hya_abi_v3_conformance::conformance;
use hya_abi_v3_conformance::payload;

#[cfg(unix)]
pub use bus::{BUS_INTERFACE, BusContext, BusHost, with_bus};
#[cfg(unix)]
pub use conduit::Conduit;
#[cfg(unix)]
pub(crate) use conduit::ConduitItem;
#[cfg(unix)]
pub use exports::{
    NativeTools, prepare_v3_tools, prepare_v3_tools_lazy, stateful_reducer_lazy,
    stateful_reducer_lazy_with_digest, wire_actor_claim,
};
#[cfg(unix)]
pub use generation::TEARDOWN_DEADLINE;
#[cfg(unix)]
pub use generation::{ShutdownReport, V3Client};
#[cfg(unix)]
pub use host_services::decode_v3_message;
pub use host_services::{
    HOST_MESSAGE_BYTES, PACKET_INLINE_TEXT_BUDGET, PreparedApi, PreparedApiReply,
    RUNTIME_HOST_INTERFACES, decode_v3_event, encode_v3_message, encode_v3_message_with_budget,
    runtime_host_rpc, runtime_host_rpc_with_events, runtime_host_rpc_with_ports, wire_model_ref,
};
#[cfg(unix)]
pub use host_services::{event_kind as v3_event_kind, wire_finish_cause};
pub use payload::Payload;
#[cfg(unix)]
pub use payload::{Attachment, Slab};
#[cfg(unix)]
pub use rpc::{Call, CallOptions, EventStager, HostRpc, Incoming, Reply, reserve_v3_scope_token};

/// The native ABI major used by the C loader.
pub const ABI_VERSION_V3: u32 = ffi::ABI_MAJOR;

/// Revisions implemented by the native v3 host on this platform.
pub const ABI_V3_REVISIONS: &[(&str, u32, u32)] = if cfg!(unix) {
    hya_native_v3_wire::dispatch::REVISIONS
} else {
    &[]
};

/// Check manifest ABI requirements without opening a native library.
pub fn check_bundle_v3_compatibility(bundle: &Bundle) -> Result<(), V3LoadError> {
    let Some(rt) = bundle
        .runtime()
        .filter(|r| r.kind == PreparedRuntimeKind::Native)
    else {
        return Ok(());
    };
    let err = |failure| V3LoadError {
        bundle: bundle.identity().id.clone(),
        failure,
    };
    let lib = |e: &dyn fmt::Display| err(V3Failure::Library(e.to_string()));
    crate::bundle::require_native_abi(&bundle.identity().id, rt.abi_version)
        .map_err(|e| lib(&e))?;
    if !cfg!(unix) {
        return Err(err(V3Failure::Library(
            "ABI v3 dynamic loading requires Unix".into(),
        )));
    }
    if let Some(a) = rt.native_artifact.as_ref()
        && (a.abi_version != ABI_VERSION_V3 || a.target != crate::version::TARGET)
    {
        return Err(err(V3Failure::Library(format!(
            "native artifact declares ABI {} on {}, expected ABI {ABI_VERSION_V3} on {}",
            a.abi_version,
            a.target,
            crate::version::TARGET
        ))));
    }
    if let Some(meta) = crate::bundle::native_v3_metadata(bundle).map_err(|e| lib(&e))? {
        meta.check_host(ABI_V3_REVISIONS)
            .map_err(|e| err(V3Failure::Interface(e)))?;
    }
    Ok(())
}

/// A successfully negotiated bundle generation.
pub struct LoadedV3 {
    /// The bundle's manifest, including descriptors and concurrency metadata.
    pub description: DescribeResponse,
    /// Preferred encoding for host calls after bootstrap.
    pub encoding: hya_native_v3_wire::wire::Encoding,
    /// Negotiated interface and handle pairs, in declaration order.
    pub registrations: Vec<(u32, u64)>,
    /// Host-to-bundle conduits granted during negotiation.
    pub conduits: Vec<hya_native_v3_wire::wire::handshake::ConduitGrant>,
    #[cfg(unix)]
    grants: Vec<hya_native_v3_wire::wire::handshake::InterfaceGrant>,
    #[cfg(unix)]
    lifecycle: Arc<generation::Lifecycle>,
}

#[cfg(unix)]
impl LoadedV3 {
    /// Whether the bundle negotiated a reverse interface.
    pub fn granted(&self, id: u32) -> bool {
        self.granted_revision(id).is_some()
    }
    /// Revision actually granted by this generation's negotiation.
    pub fn granted_revision(&self, id: u32) -> Option<u32> {
        self.grants
            .iter()
            .find(|g| g.interface_id == id)
            .map(|g| g.revision)
    }
}

impl fmt::Debug for LoadedV3 {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.debug_struct("LoadedV3")
            .field("description", &self.description)
            .field("encoding", &self.encoding)
            .field("registrations", &self.registrations)
            .finish_non_exhaustive()
    }
}

/// A v3 library failed to load or negotiate with this host.
#[derive(Debug, Error)]
#[error("load {bundle} (ABI v3): {failure}")]
pub struct V3LoadError {
    pub(crate) bundle: String,
    #[source]
    pub(crate) failure: V3Failure,
}

#[derive(Debug, Error)]
pub(crate) enum V3Failure {
    #[error(transparent)]
    Interface(#[from] crate::bundle::MissingNativeV3Interface),
    #[error("{0}")]
    Library(String),
    #[error("library SHA-256 mismatch: expected {expected}, got {actual}")]
    Sha256 { expected: String, actual: String },
    #[error("{table} abi_major {actual}, expected {ABI_VERSION_V3}")]
    Major { table: &'static str, actual: u32 },
    #[error("{table} struct_size {actual}, expected {minimum}..={capacity} bytes")]
    TableSize {
        table: &'static str,
        actual: usize,
        minimum: usize,
        capacity: usize,
    },
    #[error("malformed {method} handshake manifest: {detail}")]
    Manifest {
        method: &'static str,
        detail: String,
    },
    #[error("{method} returned status {code}: {message}")]
    Status {
        method: &'static str,
        code: ffi::StatusCode,
        message: String,
    },
    #[error("{method} handshake did not complete within {timeout:?}")]
    Timeout {
        method: &'static str,
        timeout: std::time::Duration,
    },
    #[error(
        "required interface {interface} revision {required} unavailable (host revision {available:?}, minimum host release {min_host_release}, status FAILED_PRECONDITION)"
    )]
    RequiredInterface {
        interface: String,
        required: u32,
        available: Option<u32>,
        min_host_release: String,
    },
}

/// Deferred loader used by lazy native v3 proxies to trigger `dlopen` + handshake on first use.
#[cfg(unix)]
pub trait LazyV3Loader: Send + Sync {
    /// Load and negotiate the bundle generation, caching the result inside the loader.
    fn load_v3(&self) -> Result<Arc<LoadedV3>, String>;
}

/// Whether a prepared bundle selects the v3 loader.
pub fn is_v3_bundle(bundle: &Bundle) -> bool {
    bundle.runtime().is_some_and(|r| {
        r.kind == PreparedRuntimeKind::Native && r.abi_version == Some(ABI_VERSION_V3)
    })
}

#[cfg(unix)]
fn v3_library_resource(bundle: &Bundle) -> Result<(&PreparedResource, &str, bool), V3Failure> {
    let rt = bundle.runtime().filter(|_| is_v3_bundle(bundle));
    let lib = rt
        .and_then(|r| r.library.as_deref())
        .ok_or_else(|| V3Failure::Library("v3 runtime declares no `library`".into()))?;
    let res = bundle
        .extensions()
        .iter()
        .find(|r| r.source_path == lib)
        .ok_or_else(|| V3Failure::Library(format!("package carries no library at {lib}")))?;
    let sha = rt
        .and_then(|r| r.native_artifact.as_ref())
        .map_or(res.digest.as_str(), |a| a.library_sha256.as_str());
    let providers = rt.is_some_and(|r| {
        r.capabilities
            .contains(&PreparedNativeCapability::Providers)
    });
    Ok((res, sha, providers))
}

/// Whether a v3 bundle's native library is available inline, mapped, or in cache.
#[cfg(unix)]
#[must_use]
pub fn has_v3_library_available(bundle: &Bundle) -> bool {
    let Ok((res, sha, _)) = v3_library_resource(bundle) else {
        return false;
    };
    res.binary_base64.is_some()
        || platform::parse_sha256_hex(sha)
            .ok()
            .and_then(platform::cached_handle)
            .is_some()
        || crate::tool_loader::library::find_cached_library_path(sha).is_some()
}

/// Stage and negotiate a v3 bundle's embedded library with a minimal host.
pub fn load_bundle_v3(bundle: &Bundle) -> Result<LoadedV3, V3LoadError> {
    #[cfg(unix)]
    return load_bundle_v3_with_host(
        bundle,
        runtime_host_rpc(
            &bundle.identity().id,
            Arc::new(crate::tool::host_runtime::NoHost),
            None,
        ),
    );
    #[cfg(not(unix))]
    Err(V3LoadError {
        bundle: bundle.identity().id.clone(),
        failure: V3Failure::Library("ABI v3 dynamic loading requires Unix".into()),
    })
}

/// Stage and negotiate a bundle with application-supplied reverse RPCs.
#[cfg(unix)]
pub fn load_bundle_v3_with_host(bundle: &Bundle, rpc: HostRpc) -> Result<LoadedV3, V3LoadError> {
    check_bundle_v3_compatibility(bundle)?;
    let id = bundle.identity();
    (|| {
        let meta = crate::bundle::native_v3_metadata(bundle)
            .map_err(|e| V3Failure::Library(e.to_string()))?;
        let (res, sha, providers) = v3_library_resource(bundle)?;
        if let Ok(d) = platform::parse_sha256_hex(sha)
            && let Some(h) = platform::cached_handle(d)
        {
            return platform::load_from_handle(
                h,
                &id.id,
                &id.version,
                providers,
                rpc,
                meta.as_ref(),
            );
        }
        if let Some(p) = crate::tool_loader::library::find_cached_library_path(sha) {
            return platform::load_from_path(
                &p,
                sha,
                &id.id,
                &id.version,
                providers,
                rpc,
                meta.as_ref(),
            );
        }
        if res.binary_base64.is_none() {
            return Err(V3Failure::Library(format!(
                "package carries no inline library bytes at {} and no cached library for {sha}",
                res.source_path
            )));
        }
        let bytes = res
            .source_bytes()
            .map_err(|e| V3Failure::Library(e.to_string()))?;
        platform::load(
            &bytes,
            sha,
            &id.id,
            &id.version,
            providers,
            rpc,
            meta.as_ref(),
        )
    })()
    .map_err(|failure| V3LoadError {
        bundle: id.id.clone(),
        failure,
    })
}
