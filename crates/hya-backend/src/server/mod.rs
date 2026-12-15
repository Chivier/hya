//! `crate::server` — Axum HTTP/SSE/WS and `h2c` gRPC surface over `hya-core` (`hya.v2`).

pub mod relay_host;
mod runtime;
use crate::app::control::publish_catalog_updated;
mod support;
mod v2;

use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use axum::Router;
use axum::extract::{FromRef, Request, State};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse as _, Response};

pub use crate::app::bundle_runtime::commands_from_bundles;
pub(crate) use crate::app::control::EmptyMcpControl;
pub use crate::app::control::{
    ApiError, McpControl, PermissionsControl, ProjectTrustView, StoredRuleView,
};
pub use crate::bundle_tooling::admin::{BundleControlError, BundleListing};
pub use relay_host::{RelayHost, RelayHostConfig, RelaySettings};
pub(crate) use runtime::{
    ActiveServerConns, ServeOutcome, ServerState, compute_tui_build_id, display_text,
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

pub(crate) use crate::app::lock_unpoison as lock;
pub(crate) fn rlock<T>(m: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(PoisonError::into_inner)
}
pub(crate) fn wlock<T>(m: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(PoisonError::into_inner)
}

// Axum clones the router state while dispatching. Share the app between
// layers and only clone the full ServerState when an extractor requests it.
#[derive(Clone)]
struct HttpState(Arc<AppState>);

impl FromRef<HttpState> for ServerState {
    fn from_ref(state: &HttpState) -> Self {
        state.0.server_state()
    }
}

async fn admit_http(
    State(HttpState(app)): State<HttpState>,
    mut req: Request,
    next: Next,
) -> Response {
    if let Err(err) = runtime::admit(&app.hosts, req.headers(), req.uri(), req.extensions())
        .and_then(|()| v2::removed_directory_header(req.headers()))
    {
        return err.into_response();
    }
    req.extensions_mut().insert(app.handlers.clone());
    v2::remote::guard(&app, req, next).await
}

/// Build the full HTTP app: `/v2` routes behind the Host/browser admission guard.
pub fn router(state: AppState) -> Router {
    let shared = HttpState(Arc::new(state));
    v2::router()
        .with_state(shared.clone())
        .layer(from_fn_with_state(shared, admit_http))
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
            publish_catalog_updated(&notices, project);
        }
    });
    runtime::spawn_reaper(state.clone());
}
