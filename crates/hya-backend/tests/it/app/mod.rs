//! Integration tests for `hya_backend::app`; each module covers one area.
//! Tests that mutate process environment (`HOME`, `XDG_*`, `HYA_*`) run via
//! `crate::common::isolate!` so they never race with other host
//! tests under `cargo test`.

pub(super) mod support;

mod agent_model_control;
mod bundle_registry;
mod config_minimal_edit;
mod config_schema;
mod host_turns;
mod installed_bundle_refresh;
mod plugin_adapter;
mod profiles;
mod project_bundles;
mod project_plugins;
mod provider_control;
mod provider_router_bench;
mod resource_view_deny;
mod runtime;
mod skill;
mod support_fixture_guard;
