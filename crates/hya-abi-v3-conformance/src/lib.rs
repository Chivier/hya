//! Lightweight Native ABI v3 payload, conduit, negotiation, and conformance host.

#[cfg(unix)]
pub mod conduit;
#[cfg(unix)]
pub mod conformance;
#[cfg(unix)]
pub mod negotiate;
pub mod payload;

#[cfg(unix)]
pub use conduit::{Conduit, ConduitItem, Conduits};
pub use payload::{Attachment, Payload, Slab};

#[cfg(unix)]
pub fn executor() -> Result<&'static tokio::runtime::Runtime, String> {
    static RUNTIME: std::sync::OnceLock<std::io::Result<tokio::runtime::Runtime>> =
        std::sync::OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            let workers = std::thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(2)
                .clamp(1, 2);
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(workers)
                .max_blocking_threads(8)
                .thread_name("hya-native-v3")
                .build()
        })
        .as_ref()
        .map_err(|e| format!("start ABI v3 host executor: {e}"))
}
