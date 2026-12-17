//! Bundle sources, packaging and archive access.
mod archive;
pub use archive::{
    inspect_public_package, inspect_public_package_prepared_only, read_public_package,
};
use archive::{preflight_archive, verify_archive_against_prepared};
pub use hya_bundle_catalog::bundle::*;
mod native_archive;
pub mod prepare;
pub use native_archive::try_decode_native_metadata;

pub(crate) use hya_bundle_catalog::{bail_manifest, ensure_manifest};

mod source;
pub use source::{BundleSource, SourceFile, closure_paths};
