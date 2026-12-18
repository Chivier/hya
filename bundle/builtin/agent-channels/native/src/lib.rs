//! Native ABI v3 entry point for `hya/agent-channels`.

pub use hya_agent_channels_core::*;

hya_bus::export_native_bundle_v3!(AgentChannels, id = "hya/agent-channels", version = "0.2.7");
