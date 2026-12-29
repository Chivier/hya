pub mod bus_stream;
pub mod child_io;
pub mod client;
pub mod config;
pub mod error;
pub mod host;
pub mod manifest;
pub mod mcp;
pub use bus_stream::{
    BUS_STREAM_BYTE_CREDIT, BUS_STREAM_CREDIT_WINDOW, BUS_STREAM_RECORD_BYTES, BusCallLayer,
    BusCallScope, BusScopeLease, BusStreamClosed, BusStreamEvent, BusStreamFrame, BusStreamHandle,
    BusStreamReceiver, BusStreamSender, METHOD_BUS_DISCOVER, METHOD_BUS_INVOKE,
    METHOD_BUS_INVOKE_NEXT, METHOD_BUS_STREAM_CLOSE, METHOD_BUS_STREAM_CREDIT,
    METHOD_BUS_STREAM_FRAME, METHOD_BUS_STREAM_OPEN, ProcessBusFrame, current_deadline_mono_ns,
    monotonic_ns,
};
pub use hya_plugin_wire::{messages, protocol};
mod native_capability;
pub mod permission_bridge;
mod sync;

pub use client::{
    BusReverseHandler, ChildGuard, DEFAULT_CALL_TIMEOUT, INITIALIZE_TIMEOUT, PluginClient,
    ProviderStreamFrame, ProviderStreamHandle,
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
