//! Interfaces retained by a published source for its entire lifetime.
use super::{chat_params::ChatParamsHook, service_activity::PushService, tool_hooks::HostToolHook};
use crate::tool::{ToolRegistry, ToolRegistrySnapshot, host_runtime::NativeDriver};
use futures::future::BoxFuture;
use std::sync::Arc;

pub trait RuntimeSourceOwner: Send + Sync {
    fn chat_params_hook(&self) -> Option<&dyn ChatParamsHook> {
        None
    }
    fn tool_hooks(&self) -> Option<Arc<[HostToolHook]>> {
        None
    }
    fn register_native_tools(&self, _registry: &ToolRegistry) -> Result<(), String> {
        Ok(())
    }
    fn native_tools(&self) -> Option<&ToolRegistrySnapshot> {
        None
    }
    fn push_services(&self) -> Vec<Arc<dyn PushService>> {
        Vec::new()
    }
    fn drivers(&self) -> &[Arc<dyn NativeDriver>] {
        &[]
    }
    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}
impl RuntimeSourceOwner for () {}
