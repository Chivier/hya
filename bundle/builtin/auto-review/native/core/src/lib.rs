//! Pure decision logic for the `hya/auto-review` permission mode.
//!
//! The native bundle feeds a [`PlannedAction`] through [`route::route`]. Calls that
//! still need judgment get a reviewer prompt from [`prompt`]; the reviewer model
//! returns an assessment, and [`screen::detail`] computes the outcome from it in
//! code. The model reports facts; it never chooses allow or deny itself.
//! [`breaker`] holds the per-turn circuit breaker and [`feedback`] the text sent
//! back to the agent. Nothing here performs I/O, so the evaluation harness and
//! unit tests exercise exactly the rules the bundle runs.

pub mod action;
pub mod assess;
pub mod breaker;
pub mod feedback;
pub mod prompt;
pub mod route;
pub mod screen;
mod strict;

pub use action::{PlannedAction, Role, TranscriptRow};
pub use assess::{Decision, ReviewRequest, Verdict};
pub use breaker::{Breaker, BreakerInput, Trip};
pub use route::{Category, Route, RouteContext, route};
