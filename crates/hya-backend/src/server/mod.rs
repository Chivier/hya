//! `crate::server` — Axum HTTP/SSE/WS and `h2c` gRPC surface over `hya-core` (`hya.v2`).

pub(crate) mod pending;
pub(crate) use pending::{QuestionInfo, QuestionOption};
pub mod relay_host;
mod runtime;
pub(crate) use runtime::publish_catalog_updated;
mod support;
mod v2;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use axum::Router;
use futures::future::BoxFuture;
use serde_json::Value;

use crate::plugin::mcp::{McpServerConfig, McpStatus};
use crate::tool::{Action, ProjectTrust, ProjectTrustStatus};

pub(crate) use hya_api::v2::RulePermission;
pub use relay_host::{RelayHost, RelayHostConfig, RelaySettings};
pub(crate) use runtime::{
    ActiveServerConns, RuntimeTaskOwner, ServeOutcome, ServerState, compute_tui_build_id,
    display_text,
};
pub use runtime::{
    AppState, AppStateBuilder, EphemeralGrace, HostPolicy, Origin, Server, ServerReloadControl,
    ShutdownReason, StreamShutdown, build,
};
pub use support::commands_from_bundles;
pub(crate) use v2::catalog_scope;
pub(crate) use v2::core::{
    ACP_SESSION_DEFAULTS_PATH, AcpSessionDefaultsRequest, AcpSessionDefaultsResponse,
};
pub use v2::{ApiError, V2Grpc};

pub(crate) const MAX_TURN_REQUEST_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_TURN_GRPC_MESSAGE_BYTES: usize = MAX_TURN_REQUEST_BYTES / 4 * 3;
pub(crate) const BUNDLE_INVALID_REQUEST: &str = "BUNDLE_INVALID_REQUEST";
pub(crate) const BUNDLE_NOT_FOUND: &str = "BUNDLE_NOT_FOUND";
pub(crate) const BUNDLE_CONFLICT: &str = "BUNDLE_CONFLICT";
pub(crate) const BUNDLE_CONTROL_FAILURE: &str = "BUNDLE_CONTROL_FAILURE";

macro_rules! str_enum {
    ($(#[$m:meta])* $vis:vis enum $name:ident { $($v:ident => $s:literal),* $(,)? }) => {
        $(#[$m])*
        $vis enum $name { $($v,)* }
        impl $name {
            pub(crate) fn as_str(self) -> &'static str { match self { $(Self::$v => $s,)* } }
            pub(crate) fn parse(v: &str) -> Option<Self> { match v { $($s => Some(Self::$v),)* _ => None } }
        }
    };
}
macro_rules! with_lock {
    ($ty:ty, |$me:ident| $get:expr => {
        $($vis:vis fn $name:ident(&$self:ident $(, $arg:ident: $aty:ty)*) $(-> $ret:ty)? |$g:ident| $body:block)*
    }) => {
        impl $ty { $(
            $vis fn $name(&$self $(, $arg: $aty)*) $(-> $ret)? {
                let $me = $self;
                #[allow(unused_mut)]
                let mut $g = crate::server::lock($get);
                $body
            }
        )* }
    };
}
pub(crate) use {str_enum, with_lock};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct BundleListingComponents {
    pub agents: Vec<String>,
    pub skills: Vec<String>,
    pub tools: Vec<String>,
    pub mcp_servers: Vec<String>,
    pub permission_modes: Vec<String>,
    pub apis: Vec<String>,
    pub hooks: u32,
    pub tui: bool,
    pub tui_permissions: Vec<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BundleListing {
    pub id: String,
    pub version: String,
    pub publisher: String,
    pub scope: String,
    pub kind: String,
    pub state: String,
    pub enabled: bool,
    pub removable: bool,
    pub description: String,
    pub prepared_digest: String,
    pub error: String,
    pub(crate) components: BundleListingComponents,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BundleControlError {
    pub code: String,
    pub message: String,
}
impl BundleControlError {
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}
impl std::fmt::Display for BundleControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for BundleControlError {}

pub struct ProjectTrustView {
    pub canonical_path: PathBuf,
    pub trust: ProjectTrustStatus,
    pub detected_artifacts: Vec<String>,
}

pub struct StoredRuleView {
    pub id: String,
    pub project_path: Option<PathBuf>,
    pub permission: RulePermission,
    pub rule: String,
}

pub trait McpControl: Send + Sync {
    fn status(&self) -> BoxFuture<'_, BTreeMap<String, McpStatus>>;
    fn upsert(&self, name: String, config: McpServerConfig) -> BoxFuture<'_, Result<(), String>>;
    fn set_enabled(&self, name: String, enabled: bool) -> BoxFuture<'_, Result<bool, String>>;
    fn resources(&self) -> BoxFuture<'_, BTreeMap<String, Value>>;
    fn tools(&self) -> BoxFuture<'_, BTreeMap<String, Vec<String>>> {
        Box::pin(async { BTreeMap::new() })
    }
}

pub(crate) struct EmptyMcpControl;
impl McpControl for EmptyMcpControl {
    fn status(&self) -> BoxFuture<'_, BTreeMap<String, McpStatus>> {
        Box::pin(async { BTreeMap::new() })
    }
    fn upsert(&self, _: String, _: McpServerConfig) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Err("MCP reconciliation is unavailable".into()) })
    }
    fn set_enabled(&self, _: String, _: bool) -> BoxFuture<'_, Result<bool, String>> {
        Box::pin(async { Ok(false) })
    }
    fn resources(&self) -> BoxFuture<'_, BTreeMap<String, Value>> {
        Box::pin(async { BTreeMap::new() })
    }
}

pub trait PermissionsControl: Send + Sync {
    fn get_project_trust(&self, path: &Path) -> Result<ProjectTrustView, String>;
    fn set_project_trust<'a>(
        &'a self,
        path: &'a Path,
        trust: ProjectTrust,
    ) -> BoxFuture<'a, Result<PathBuf, String>>;
    fn list_rules(&self) -> Result<Vec<StoredRuleView>, String>;
    fn add_grant<'a>(
        &'a self,
        project_root: Option<&'a Path>,
        action: Action,
        pattern: &'a str,
    ) -> BoxFuture<'a, Result<(), String>>;
    fn add_remembered_grant<'a>(
        &'a self,
        project_root: Option<&'a Path>,
        action: Action,
        rule: &'a str,
        pattern: &'a str,
    ) -> BoxFuture<'a, Result<(), String>>;
    fn delete_rule<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<bool, String>>;
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
pub(crate) fn rlock<T>(m: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(PoisonError::into_inner)
}
pub(crate) fn wlock<T>(m: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(PoisonError::into_inner)
}

/// Build the full HTTP app: `/v2` routes behind the Host/browser admission guard.
pub fn router(state: AppState) -> Router {
    let (handlers, hosts) = (state.handlers.clone(), state.hosts.clone());
    v2::router()
        .with_state(state.server_state())
        .layer(axum::middleware::from_fn_with_state(
            state.server_state(),
            v2::remote::guard,
        ))
        .layer(axum::Extension(handlers))
        .layer(axum::middleware::from_fn(v2::directory_header_guard))
        .layer(axum::middleware::from_fn(move |req, next| {
            runtime::host_guard(hosts.clone(), req, next)
        }))
}

pub(crate) fn spawn_background_drivers(
    state: &ServerState,
    busy_updates: tokio::sync::mpsc::UnboundedReceiver<runtime::BusyUpdate>,
) {
    runtime::spawn_busy_tracker(state, busy_updates);
    let mut inv = state.engine.subscribe_catalog_scope_invalidations();
    let notices = state.catalog_updates.clone();
    let meta_epoch = state.metadata_epoch.clone();
    state.spawn_background(async move {
        use std::sync::atomic::Ordering;
        use tokio::sync::broadcast::error::RecvError;
        loop {
            let project = match inv.recv().await {
                Ok(crate::engine::ScopeKey::Project(p)) => Some(p),
                Ok(_) | Err(RecvError::Lagged(_)) => None,
                Err(RecvError::Closed) => break,
            };
            meta_epoch.fetch_add(1, Ordering::AcqRel);
            runtime::publish_catalog_updated(&notices, project);
        }
    });
    runtime::spawn_reaper(state.clone());
}
