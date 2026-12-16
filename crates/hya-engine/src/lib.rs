//! Session engine and core kernel tools for `hya`.
#![recursion_limit = "256"]

extern crate self as hya_engine;

pub mod core_kernel;
pub mod engine;

pub(crate) use hya_bundle_catalog::bundle;
pub(crate) use hya_model::provider;
pub mod storage;
pub(crate) mod store {
    pub use hya_session::store::*;
    #[cfg(test)]
    pub use hya_store::store::{ExitDrainReport, SessionStore, WriteQueueConfig};
}
pub(crate) use hya_tool_runtime::tool;
pub(crate) use hya_version as version;

#[cfg(test)]
#[path = "../../../tests/fixtures/engine.rs"]
mod fixtures;
#[cfg(test)]
#[path = "../../../tests/fixtures/fake_provider.rs"]
pub(crate) mod provider_test_support;

#[cfg(test)]
mod test_alloc;

#[cfg(test)]
#[path = "../../../tests/fixtures/events.rs"]
mod events;
