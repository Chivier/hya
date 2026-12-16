//! Shared build-time transformations for protocol descriptors.
//! Only the repository builds and xtask compile schemas from source.

#[cfg(feature = "schema")]
pub mod codegen;
#[cfg(feature = "native")]
pub mod dispatch;
#[cfg(feature = "protojson")]
pub mod protojson;
#[cfg(feature = "schema")]
pub mod v2_contract;
