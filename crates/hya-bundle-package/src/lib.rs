//! Prepare sources and read, compare and verify public bundle archives.
#![recursion_limit = "256"]
pub mod bundle;
pub(crate) use hya_version as version;

#[cfg(unix)]
pub mod package;
#[cfg(all(test, unix))]
#[path = "../../../tests/fixtures/native_package.rs"]
mod package_fixture;
