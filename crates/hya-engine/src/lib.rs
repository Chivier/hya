//! Session engine, core kernel tools, and native tool loader for `hya`.
#![recursion_limit = "256"]

extern crate self as hya_engine;

pub mod core_kernel;
pub mod engine;
pub mod tool_loader;

pub(crate) use hya_store::{bundle, store};
pub(crate) use hya_tools::{provider, tool};
pub(crate) use hya_version as version;

#[cfg(test)]
#[path = "../../../tests/fixtures/engine.rs"]
mod fixtures;
#[cfg(test)]
#[path = "../../../tests/fixtures/provider_test_support.rs"]
pub(crate) mod provider_test_support;

#[cfg(test)]
mod test_alloc;

#[cfg(test)]
#[path = "../../../tests/fixtures/events.rs"]
mod events;
