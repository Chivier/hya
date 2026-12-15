//! Discovery, live upgrades and release leases shared by daemon generations.
//! The backend supplies application policy and starts or stops the server.

pub mod discovery;
pub mod handoff;
pub mod install_layout;
