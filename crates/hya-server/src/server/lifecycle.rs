//! Process reload control and the first shutdown reason seen by streams.
use super::{error::ApiError, str_enum};
use crate::app::tool_priority::ToolOrder;
use std::{collections::BTreeMap, future::Future, path::Path, pin::Pin, sync::Arc, time::Duration};
use tokio::sync::watch;

str_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum ShutdownReason {
        Stop => "stop",
        Restart => "restart",
        Signal => "signal",
        Upgrade => "upgrade",
        Handoff => "handoff",
    }
}

/// Live-reload hook implemented by `daemon::reload::ServerReloader`.
pub trait ServerReloadControl: Send + Sync {
    /// Execute a Tier 1 in-process reload (or spawn Tier 2 binary upgrade when `binary == true`).
    fn reload_server(
        &self,
        directory: Option<String>,
        binary: bool,
    ) -> Pin<
        Box<dyn Future<Output = Result<hya_api::v2::ReloadServerResponse, ApiError>> + Send + '_>,
    >;

    /// Pause background filesystem-watch reloads until `ttl` elapses or
    /// [`Self::thaw_updates`] is called. Returns the effective clamped TTL in seconds.
    fn freeze_updates(&self, ttl: Duration) -> u64 {
        let _ = ttl;
        0
    }

    /// Resume background filesystem-watch reloads paused by [`Self::freeze_updates`].
    fn thaw_updates(&self) {}

    /// The order of each tool in `tool-priority.toml` that is in use.
    fn tool_orders(&self) -> BTreeMap<String, ToolOrder> {
        BTreeMap::new()
    }

    /// Save and apply the order of a tool's providers, or return the tool to
    /// hya if there are no `providers`. With `project`, a directory, change the
    /// order of the project that contains it instead of the user's.
    fn set_tool_order<'a>(
        &'a self,
        tool: &'a str,
        providers: Option<&'a [String]>,
        project: Option<&'a Path>,
    ) -> Pin<Box<dyn Future<Output = Result<(), ApiError>> + Send + 'a>> {
        let _ = (tool, providers, project);
        Box::pin(async {
            Err(ApiError::failed_precondition(
                "this server cannot change tool-priority.toml",
            ))
        })
    }

    /// Whether background filesystem-watch reloads are currently frozen.
    fn is_update_frozen(&self) -> bool {
        false
    }
}

#[derive(Clone, Debug)]
pub struct StreamShutdown(Arc<watch::Sender<Option<ShutdownReason>>>);
impl Default for StreamShutdown {
    fn default() -> Self {
        Self(Arc::new(watch::channel(None).0))
    }
}
impl StreamShutdown {
    pub fn close(&self, r: ShutdownReason) {
        self.0.send_if_modified(|c| {
            let u = c.is_none();
            if u {
                *c = Some(r);
            }
            u
        });
    }
    pub(crate) fn is_closing(&self) -> bool {
        self.0.borrow().is_some()
    }
    #[must_use]
    pub fn reason(&self) -> Option<ShutdownReason> {
        *self.0.borrow()
    }
    pub(crate) fn closed(&self) -> impl Future<Output = ()> + Send + use<> {
        let mut rx = self.0.subscribe();
        async move {
            if rx.wait_for(Option::is_some).await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }
}
