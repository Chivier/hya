//! Host-side native ABI v3 loading, negotiation, dispatch and teardown.
#![recursion_limit = "256"]

pub mod tool_loader;

pub(crate) use hya_engine::engine;
pub(crate) use hya_store::{bundle, store};
pub(crate) use hya_tools::tool;
pub(crate) use hya_version as version;

#[cfg(test)]
#[path = "../../../tests/fixtures/engine.rs"]
mod fixtures;
