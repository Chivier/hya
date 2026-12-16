pub mod bridge;
pub mod client;
pub mod manager;
pub mod protocol;

pub use client::{McpClient, McpError};
pub use manager::{
    McpExposure, McpServerConfig, McpStatus, McpToolExport, PreparedMcpServer, prepare,
    prepare_bundle,
};
