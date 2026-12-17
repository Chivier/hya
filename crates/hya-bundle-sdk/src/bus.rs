//! hya-bus authoring and single-target calls within a live session.
//!
//! Declare [`requirement`] in `DescribeResponse.optional` and the corresponding
//! `16@1` in the manifest. Check [`available`] before choosing a legacy path.
//! After [`discover`], encode exactly the selected revision and [`invoke`] it.
//! A result is a hint, not a transferable address or a grant. Never retry
//! failed calls by silently choosing another provider.
//!
//! Providers declare [`offer`] in `describe`, implement [`provider::Handler`]
//! and use `register_interface!(router, provider)` in `route`. They do not
//! need a reverse directory grant unless they are also consumers.
//!
//! A Driver may implement [one exact call](crate::Router::json_driver) for
//! selected JSON arguments. Read top-level strings and booleans from [JsonArgs]
//! during selection. Return `None` for all other cases, including strings
//! larger than [MAX_PAYLOAD]. The ordinary handler remains required.
//! [JsonFinish] must reproduce its stdout for both replies and directory
//! errors. Use [push_json_string] to quote UTF-8 fields in a reusable buffer.
mod client;
mod drivers;
mod watch;
pub use crate::dispatch::bundle::capability_provider as provider;
pub use crate::driver_route::{BinaryBegin, BinaryFinish, JsonBegin, JsonFinish};
pub use crate::wire::CapabilitySpec as Spec;
pub use crate::wire::bundle::{ExecuteCapabilityRequest, ExecuteCapabilityResponse};
pub use client::{
    Discovery, MAX_PAYLOAD, Match, Reply, available, discover, invoke, offer, requirement,
};
pub use drivers::push_json_string;
pub use hya_native_v3_wire::bundle_runtime::JsonArgs;
pub use watch::{Availability, Watch, watch};
