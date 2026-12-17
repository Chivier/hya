//! Shared ABI v3 transport for the native host and the standalone verification runner.

#[cfg(unix)]
pub mod conduit;
#[cfg(unix)]
pub mod negotiate;
pub mod payload;

#[cfg(unix)]
pub use conduit::{Conduit, ConduitItem, Conduits};
pub use payload::{Attachment, Payload, Slab};

#[cfg(unix)]
mod runtime;
#[cfg(unix)]
pub use runtime::executor;
