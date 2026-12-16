//! Host-side native ABI v3 loading, negotiation, dispatch and teardown.
#![recursion_limit = "256"]

pub mod tool_loader;

pub(crate) use hya_bundle_catalog::bundle;
#[cfg(test)]
pub(crate) use hya_engine::engine;
pub(crate) use hya_session::store;
pub(crate) use hya_tool_runtime::tool;
pub(crate) use hya_version as version;

#[cfg(test)]
#[path = "../../../tests/fixtures/engine.rs"]
mod fixtures;
