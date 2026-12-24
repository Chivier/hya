//! HTTP, SSE, WebSocket and gRPC adapters over a prepared application.

mod admission;
mod assembly;
mod authority;
mod busy;
mod frontend;
mod lifecycle;
mod watchers;
pub use assembly::ServerRuntime;
mod error;
pub use error::ApiError;
mod pty;
#[cfg(feature = "relay")]
pub use hya_relay_host::relay_host;
mod runtime;
mod transport;
#[cfg(feature = "relay")]
pub use hya_relay_host::display_text;
pub use transport::{ActiveServerConns, ServeOutcome};
pub use transport::{Server, build};
mod message_cache;
mod v2;

pub use crate::app::bundle_control::{BundleControlError, BundleListing};
pub use crate::app::bundle_runtime::commands_from_bundles;
pub use crate::app::control::{McpControl, PermissionsControl, ProjectTrustView, StoredRuleView};
pub use admission::Origin;
pub use authority::HostPolicy;
pub use frontend::compute_tui_build_id;
pub use lifecycle::{ServerReloadControl, ShutdownReason, StreamShutdown};
#[cfg(feature = "relay")]
pub use relay_host::{RelayHost, RelayHostConfig, RelaySettings};
use runtime::SharedState;
pub use runtime::{AppState, ServerState, builder::AppStateBuilder};
pub use v2::bus::{
    BUS_POLICY_RELOAD_FAILED, diagnostics_to_pb as bus_diagnostics_to_pb,
    entry_to_pb as bus_entry_to_pb, route_matches_point as bus_route_matches_point,
    routes_to_pb as bus_routes_to_pb,
};
pub use v2::core::{
    ACP_SESSION_DEFAULTS_PATH, AcpSessionDefaultsRequest, AcpSessionDefaultsResponse,
};
pub use v2::{grpc::V2Grpc, routes::router};
pub use watchers::EphemeralGrace;

mod limits;
pub use limits::MAX_TURN_GRPC_MESSAGE_BYTES;
pub(crate) use limits::MAX_TURN_REQUEST_BYTES;

macro_rules! str_enum {
    ($(#[$m:meta])* $vis:vis enum $name:ident { $($v:ident => $s:literal),* $(,)? }) => {
        $(#[$m])*
        $vis enum $name { $($v,)* }
        impl $name {
            pub fn as_str(self) -> &'static str { match self { $(Self::$v => $s,)* } }
            pub fn parse(v: &str) -> Option<Self> { match v { $($s => Some(Self::$v),)* _ => None } }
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
