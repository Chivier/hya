#![recursion_limit = "256"]

pub mod store;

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
