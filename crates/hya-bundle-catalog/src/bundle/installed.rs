//! Verified installed bundles and per-profile selection, independent of storage.
use super::{Bundle, PreparedCatalog};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnreadableBundleRegistryRecord {
    pub bundle_id: String,
    pub version: String,
    pub publisher: String,
    pub error: String,
}

/// One consistent read of the catalog and its profile selection. The generation
/// belongs to this snapshot, even if installation continues during verification.
#[derive(Debug)]
pub struct VerifiedRegistrySnapshot<T = Arc<PreparedCatalog>> {
    pub generation: u64,
    pub bundles: Vec<T>,
    /// When each bundle was first installed, in milliseconds. An update keeps
    /// this time. Removing a bundle and installing it again sets a new one.
    pub installed_at: BTreeMap<String, i64>,
    pub unreadable: Vec<UnreadableBundleRegistryRecord>,
    pub profile_overrides: BundleProfileOverrides,
}

/// Bundles that no longer load in any scope, also when an earlier release
/// installed them.
const RETIRED: [&str; 2] = [
    // Temporarily: it must not override the core file tools while large
    // stale-anchor edits exceed turn deadlines.
    "hya/hashline",
    // Removed: scripts in REPL Mode run multi-stage agent work.
    "hya/workflow",
];

/// Whether this version of Hya refuses to load `id`.
#[must_use]
pub fn is_retired(id: &str) -> bool {
    RETIRED.contains(&id)
}

#[derive(Clone, Debug, Default)]
pub struct BundleProfileOverrides {
    pub enabled: BTreeSet<String>,
    pub disabled: BTreeSet<String>,
}
impl BundleProfileOverrides {
    pub fn allows(&self, profile: &str, id: &str, dedicated: Option<&str>) -> bool {
        !is_retired(id)
            && !self.disabled.contains(id)
            && (dedicated.is_none_or(|name| name == profile) || self.enabled.contains(id))
    }
    pub fn allows_bundle(&self, profile: &str, bundle: &Bundle) -> bool {
        self.allows(
            profile,
            &bundle.identity().id,
            bundle.profile().map(|p| p.name.as_str()),
        )
    }
}
