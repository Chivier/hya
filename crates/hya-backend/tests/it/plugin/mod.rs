//! Integration tests for `hya-plugin`, built as one binary; each module covers one area.

mod configured_id_mismatch;
mod connect_all_observed_in;
mod hook_wire_golden;
mod kind_wire;
mod manifest_config;
pub(crate) mod mcp;
mod permission_identity;
mod protocol_roundtrip;
mod respawn_declaration_drift;
mod transport;

use hya_backend::plugin::config::PluginSpec;
use hya_backend::plugin::messages::{HostInfo, PluginKindWire};

pub(crate) fn host(name: &str, version: &str) -> HostInfo {
    HostInfo {
        name: name.to_owned(),
        version: version.to_owned(),
    }
}

pub(crate) fn spec(id: &str, command: Vec<String>, timeout_ms: u64) -> PluginSpec {
    PluginSpec {
        id: id.to_owned(),
        kind: PluginKindWire::Rust,
        command,
        timeout_ms: Some(timeout_ms),
        env: Default::default(),
        config: Default::default(),
        plugin_dir: None,
        launch: Default::default(),
    }
}
