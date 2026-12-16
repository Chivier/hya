//! Compose a working Hya session engine with application storage, providers and hosts.
#![recursion_limit = "256"]

pub mod app;
use hya_bundle_package::bundle;
use hya_bundle_trust::bundle_trust;
use hya_code_mode::code_mode;
use hya_daemon::{handoff as daemon_handoff, install_layout};
use hya_engine::{core_kernel, engine};
use hya_native_v3_loader::tool_loader;
use hya_plugin_host::plugin;
use hya_providers::provider;
use hya_store::store;
use hya_tool_runtime::tool;
use hya_version as version;

#[cfg(test)]
#[path = "../../../tests/fixtures/engine.rs"]
mod fixtures;
#[cfg(test)]
#[path = "../../../tests/fixtures/offline_catalogs.rs"]
mod offline_catalogs;
#[cfg(test)]
#[path = "../../../tests/fixtures/native_package.rs"]
mod package_fixture;
#[cfg(test)]
#[path = "../../../tests/fixtures/provider_test_support.rs"]
pub(crate) mod provider_test_support;
#[cfg(test)]
#[path = "../../../tests/fixtures/sigstore.rs"]
#[allow(clippy::unwrap_used)]
mod sigstore_fixture;
