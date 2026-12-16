//! The result of negotiation. Retain a generation until the last user releases it.
#[cfg(unix)]
use super::generation;
use hya_native_v3_wire::wire::handshake::DescribeResponse;
use std::fmt;
#[cfg(unix)]
use std::sync::Arc;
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
    pub(super) grants: Vec<hya_native_v3_wire::wire::handshake::InterfaceGrant>,
    #[cfg(unix)]
    pub(super) lifecycle: Arc<generation::Lifecycle>,
}

#[cfg(unix)]
impl LoadedV3 {
    /// Whether the bundle negotiated a reverse interface.
    pub fn granted(&self, id: u32) -> bool {
        self.grants.iter().any(|g| g.interface_id == id)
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

/// Deferred loader used by lazy native v3 proxies to trigger `dlopen` + handshake on first use.
#[cfg(unix)]
pub trait LazyV3Loader: Send + Sync {
    /// Load and negotiate the bundle generation, caching the result inside the loader.
    fn load_v3(&self) -> Result<Arc<LoadedV3>, String>;
}
