//! `crate::server` — Axum HTTP/SSE/WS and `h2c` gRPC surface over `hya-core` (`hya.v2`).

pub(crate) mod pending;
pub(crate) use pending::{QuestionInfo, QuestionOption};
pub mod relay_host;
mod runtime;
pub(crate) use runtime::publish_catalog_updated;
mod support;
mod v2;

use std::sync::{Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use axum::Router;

pub use crate::app::bundle_runtime::commands_from_bundles;
pub(crate) use crate::app::control::EmptyMcpControl;
pub use crate::app::control::{
    ApiError, McpControl, PermissionsControl, ProjectTrustView, StoredRuleView,
};
pub use crate::bundle_tooling::admin::{BundleControlError, BundleListing};
pub use relay_host::{RelayHost, RelayHostConfig, RelaySettings};
pub(crate) use runtime::{
    ActiveServerConns, RuntimeTaskOwner, ServeOutcome, ServerState, compute_tui_build_id,
    display_text,
};
pub use runtime::{
    AppState, AppStateBuilder, EphemeralGrace, HostPolicy, Origin, Server, ServerReloadControl,
    ShutdownReason, StreamShutdown, build,
};
pub use v2::V2Grpc;
pub(crate) use v2::catalog_scope;
pub(crate) use v2::core::{
    ACP_SESSION_DEFAULTS_PATH, AcpSessionDefaultsRequest, AcpSessionDefaultsResponse,
};

pub(crate) const MAX_TURN_REQUEST_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_TURN_GRPC_MESSAGE_BYTES: usize = MAX_TURN_REQUEST_BYTES / 4 * 3;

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
