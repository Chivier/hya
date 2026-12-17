//! Immutable versioned release store, kernel `flock` lease management,
//! `release-manifest.json` schema, and lease-gated garbage collection.
//!
//! Installed prefixes use an immutable release layout:
//!
//! ```text
//! <prefix>/
//! ├── bin/
//! │   └── hya -> ../lib/hya/current/bin/hya
//! └── lib/hya/
//!     ├── .hya-update.lock
//!     ├── current -> releases/<ver>-<sha>
//!     ├── previous -> releases/<old-ver>-<sha>
//!     ├── runtimes/
//!     │   ├── bun/<ver>-<sha>/{bin/bun,.lease}
//!     │   └── opentui/<ver>-<pkg>-<sha>/{libopentui.{so,dylib},package.json,.lease}
//!     └── releases/
//!         └── <ver>-<sha>/
//!             ├── .lease
//!             ├── .complete
//!             ├── release-manifest.json
//!             ├── bin/hya
//!             └── lib/hya/...
//! ```

pub mod database;
mod gc;
mod leases;
mod manifest;
mod migration;
mod paths;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;

pub use gc::{GcReport, gc_releases, gc_releases_locked};
pub use leases::{
    acquire_release_leases, acquire_startup_leases, has_other_active_release_leases, is_lease_held,
    open_update_lock, referenced_runtime_dirs, remove_if_unleased,
};
pub use manifest::{
    AbiManifest, BundlesManifest, FrontendManifest, HandoffManifest, ReleaseManifest,
    RuntimePinGroup, RuntimePinsManifest, StoreSchemaManifest, TargetArchiveManifest,
    read_release_manifest, self_release_manifest,
};
pub use migration::{atomic_symlink_swap, migrate_legacy_prefix_if_needed};
pub use paths::{
    COMPLETE_MARKER, CURRENT_LINK_REL, LEASE_FILE, LEGACY_UPDATE_LOCK_NAME, PREVIOUS_LINK_REL,
    RELEASE_MANIFEST_FILE, RELEASES_REL, RUNTIMES_REL, STAGING_PREFIX, UPDATE_LOCK_REL,
    active_bin_hya, active_current_link, active_release_root, active_release_root_in_prefix,
    current_link, previous_link, release_root_for_exe, releases_dir, resolve_install_prefix,
    runtimes_dir, self_release_root, update_lock_path,
};
