//! Plugin lifecycle, host services, MCP and stdio transport.
#![recursion_limit = "256"]
pub mod plugin;
pub(crate) use hya_tool_runtime::tool;
pub(crate) use hya_version as version;
