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
mod binary;
mod client;
mod watch;
pub use crate::binary_route::{BinaryBegin, BinaryFinish};
pub use crate::dispatch::bundle::capability_provider as provider;
pub use crate::wire::CapabilitySpec as Spec;
pub use crate::wire::bundle::{ExecuteCapabilityRequest, ExecuteCapabilityResponse};
pub use client::{
    Discovery, MAX_PAYLOAD, Match, Reply, available, discover, invoke, offer, requirement,
};
pub use watch::{Availability, Watch, watch};
