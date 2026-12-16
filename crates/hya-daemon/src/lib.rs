//! Discovery, live upgrades and release leases shared by daemon generations.
//! The backend supplies application policy and starts or stops the server.

pub mod discovery;
pub mod handoff;
pub use hya_install_layout as install_layout;
