//! `crate::server` — Axum HTTP/SSE/WS and `h2c` gRPC surface over `hya-core` (`hya.v2`).

pub(crate) mod assembly;
pub mod relay_host;
mod runtime;
mod session_cache;
mod support;
mod v2;

use std::sync::Arc;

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
    ShutdownReason, StreamShutdown,
};
pub(crate) use v2::catalog_scope;
pub(crate) use v2::core::{
    ACP_SESSION_DEFAULTS_PATH, AcpSessionDefaultsRequest, AcpSessionDefaultsResponse,
};
pub use v2::{V2Grpc, router};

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
// Background drivers share the routing state. AppState owns handler cancellation.
type SharedState = Arc<ServerState>;

/// Share the route table with the gRPC binding for unary HTTP-backed calls.
#[must_use]
pub fn build(app: AppState) -> Server {
    let policy = app.hosts.clone();
    let draining_peers = app.draining_peers.clone();
    let inner = V2Grpc::new(app);
    Server {
        router: inner.http_router(),
        grpc: runtime::GrpcHostGuard { inner, policy },
        draining_peers,
    }
}
