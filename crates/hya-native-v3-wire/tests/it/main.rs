//! Integration tests for `hya-native-v3-wire` (domain model, projection, codec, and runtime).

mod domain_and_wire;
#[path = "../../../../tests/fixtures/events.rs"]
mod events;
#[cfg(feature = "bundle-runtime")]
mod json_driver;
mod projection;
mod projection_snapshot;
mod protojson;
mod revert_projection;
mod rpc;
mod session_lifecycle;
