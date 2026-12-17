//! Offline bundle tooling: packaging, staging, admin, registry, and `hya bundle` CLI.

pub(crate) mod admin;
pub(crate) mod cli;
pub(crate) mod manager;
pub mod project_install;
mod prompt;
pub(crate) mod registry;

pub use package::{
    PublicPackageInspection, StagedPackage, cleanup_orphaned_staging, inspect_public_package_bytes,
    stage_package, write_public_package,
};

use hya_bundle_package::package;
