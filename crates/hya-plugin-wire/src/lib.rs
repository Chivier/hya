//! Language-neutral plugin messages and the host-independent model RPC contract.
#![recursion_limit = "256"]
mod error;
pub mod messages;
pub mod protocol;
mod provider;

pub use error::PluginError;
pub use provider::{ProviderConnection, ProviderStream, ProviderStreamFrame};
