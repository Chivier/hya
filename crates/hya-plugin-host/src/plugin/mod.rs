pub mod child_io;
pub mod client;
pub mod config;
pub mod error;
pub mod host;
pub mod manifest;
pub mod mcp;
pub use hya_plugin_wire::{messages, protocol};
mod native_capability;
pub mod permission_bridge;
mod sync;

pub use client::{
    ChildGuard, DEFAULT_CALL_TIMEOUT, INITIALIZE_TIMEOUT, PluginClient, ProviderStreamFrame,
    ProviderStreamHandle,
};
pub use host::{PluginConn, PluginHost, PluginStatus, PreparedPlugin};
pub use hya_plugin_wire::PluginError;
pub use messages::{
    HostInfo, MAX_SKILL_CONTENT_BYTES, MAX_SKILL_DIGEST_BYTES, MAX_SKILL_ID_BYTES,
    PROTOCOL_VERSION, PluginContributionSet, SkillContribution,
};
pub use native_capability::{SessionUsageReader, SessionUsageScope};
pub use permission_bridge::PermissionBridge;

#[cfg(test)]
mod stdio_tests;
