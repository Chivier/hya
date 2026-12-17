//! Negotiation and load errors shared by all native loading paths.
use hya_native_v3_wire::ffi;
use hya_native_v3_wire::ffi::ABI_MAJOR as ABI_VERSION_V3;
use thiserror::Error;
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
