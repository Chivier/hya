#![recursion_limit = "256"]

pub mod bundle;
pub mod bundle_trust;
pub mod store;

// Unifies `syn@3.0.6/visit-mut` across standalone `-p hya-store` and `hya-backend`
// so `syn`, `serde_derive`, `tokio`, `sqlx`, and `hya-native-v3-wire` share one hash.
use async_trait as _;

pub(crate) use hya_version as version;

#[cfg(test)]
mod test_alloc;

#[cfg(test)]
#[path = "../../../tests/fixtures/events.rs"]
mod events;

#[cfg(test)]
extern crate self as hya_store;
#[cfg(test)]
#[path = "../../../tests/fixtures/store.rs"]
mod test_store;
