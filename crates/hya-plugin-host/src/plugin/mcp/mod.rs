pub mod bridge;
pub mod client;
mod config;
pub mod manager;
pub mod protocol;

pub use client::{McpClient, McpError};
pub use config::{McpExposure, McpServerConfig, McpStatus};
pub use manager::{McpToolExport, PreparedMcpServer, prepare, prepare_bundle};
