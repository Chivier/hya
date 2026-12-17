//! The result of negotiation. Retain a generation until the last user releases it.
#[cfg(unix)]
use super::generation::{self, ShutdownReport, V3Client};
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
    #[doc(hidden)]
    pub fn shutdown_result(&self) -> tokio::sync::watch::Receiver<Option<ShutdownReport>> {
        self.lifecycle.shutdown_result()
    }

    #[cfg(test)]
    pub(crate) fn set_teardown_deadline(&self, deadline: std::time::Duration) {
        self.lifecycle.set_teardown_deadline(deadline);
    }

    /// Obtain a client for this generation. Calls are refused after shutdown starts.
    pub fn client(&self) -> V3Client {
        self.lifecycle.client()
    }

    /// Delegate service lifecycle to the application.
    pub fn manage_services_externally(&self) {
        self.lifecycle.manage_services_externally();
    }

    /// Stop admission, cancel and drain both directions, stop exported services, and release resources.
    pub async fn shutdown(&self) -> ShutdownReport {
        self.lifecycle.shutdown().await
    }

    /// Whether the bundle negotiated a reverse interface.
    pub fn granted(&self, id: u32) -> bool {
        self.granted_revision(id).is_some()
    }

    /// Negotiated revision of a reverse interface, if granted.
    pub fn granted_revision(&self, id: u32) -> Option<u32> {
        self.grants
            .iter()
            .find(|g| g.interface_id == id)
            .map(|g| g.revision)
    }
}

#[cfg(unix)]
impl Drop for LoadedV3 {
    fn drop(&mut self) {
        self.lifecycle.start();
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
