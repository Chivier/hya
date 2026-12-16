//! Durable installed packages, profile selection, and upgrade rollback.
//! Callers supply a profile lookup for old registry migrations. No native
//! libraries are loaded and no session database is opened here.
use hya_bundle_package::bundle;
use hya_bundle_trust::bundle_trust;
use hya_install_layout as install_layout;
use hya_version as version;

mod bundle_registry;
pub use bundle_registry::*;

#[cfg(test)]
#[path = "../../../tests/fixtures/native_package.rs"]
mod package_fixture;
#[cfg(test)]
#[path = "../../../tests/fixtures/sigstore.rs"]
#[allow(clippy::unwrap_used)]
mod sigstore_fixture;
