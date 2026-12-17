pub mod bridge;
pub mod client;
mod config;
pub mod manager;
pub mod protocol;

pub use client::{McpClient, McpError};
pub use config::{McpExposure, McpServerConfig, McpStatus, valid_server_name};
pub use manager::{McpToolExport, PreparedMcpServer, prepare, prepare_bundle};
