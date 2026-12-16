use crate::core_kernel::CoreError;
use crate::engine::hooks::HookEntry;
use crate::tool::ResolvedTool;
use futures::future::BoxFuture;
use hya_domain::domain::MemberId;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidecarLifecycle {
    Transient,
    Persistent,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidecarStart {
    pub activation_id: String,
    pub lifecycle: SidecarLifecycle,
}
impl SidecarStart {
    fn new(lifecycle: SidecarLifecycle) -> Self {
        Self {
            activation_id: format!("activation-{}", MemberId::new()),
            lifecycle,
        }
    }
    pub(crate) fn transient() -> Self {
        Self::new(SidecarLifecycle::Transient)
    }
    pub(crate) fn persistent() -> Self {
        Self::new(SidecarLifecycle::Persistent)
    }
}
pub trait SidecarHandle: Send {
    fn ready<'a>(&'a mut self) -> BoxFuture<'a, Result<(), CoreError>>;
    fn shutdown<'a>(&'a mut self) -> BoxFuture<'a, Result<(), CoreError>>;
    fn is_healthy(&self) -> bool {
        self.loss_token().is_none_or(|t| !t.is_cancelled())
    }
    fn loss_token(&self) -> Option<CancellationToken> {
        None
    }
    fn terminate<'a>(&'a mut self) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move { self.shutdown().await })
    }
    fn tool_bindings(&self) -> Arc<[ResolvedTool]> {
        Arc::from([])
    }
    fn hook_dispatcher(&self) -> Option<HookEntry> {
        None
    }
}
pub trait BoundSidecarFactory: Send + Sync {
    fn start<'a>(
        &'a self,
        start: SidecarStart,
    ) -> BoxFuture<'a, Result<Box<dyn SidecarHandle>, CoreError>>;
}
pub trait SidecarEnvironment: Send + Sync {
    fn factory_for(
        &self,
        binding: &crate::engine::TurnBinding,
        stable_id: &str,
    ) -> Result<Option<Arc<dyn BoundSidecarFactory>>, CoreError>;
}
