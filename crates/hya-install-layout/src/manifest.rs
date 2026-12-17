use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::paths::{RELEASE_MANIFEST_FILE, self_release_root};

/// Default schema version for [`ReleaseManifest`].
const fn default_manifest_schema_version() -> u32 {
    1
}

/// Platform-independent release manifest published alongside `SHA256SUMS` and
/// embedded into each immutable release directory as `release-manifest.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReleaseManifest {
    /// Manifest format version (currently `1`).
    #[serde(default = "default_manifest_schema_version")]
    pub schema_version: u32,
    /// Release semantic version (without leading `v`, e.g. `"0.65.0"`).
    pub version: String,
    /// Git release tag (e.g. `"v0.65.0"`).
    pub tag: String,
    /// ISO-8601 UTC publication timestamp.
    pub published_at: String,
    /// Minimum backend version compatible with this release's frontend.
    pub minimum_backend_version: String,
    /// Native ABI v3 compatibility metadata.
    pub abi: AbiManifest,
    /// Daemon Tier 2 handoff protocol negotiation metadata.
    pub handoff: HandoffManifest,
    /// SQLite session store schema and migration compatibility metadata.
    pub store_schema: StoreSchemaManifest,
    /// Deterministic frontend asset content-digest build identifiers.
    pub frontend: FrontendManifest,
    /// Pinned third-party runtime metadata (Bun and OpenTUI).
    pub runtime_pins: RuntimePinsManifest,
    /// Per-target release archive metadata keyed by target triple.
    pub targets: BTreeMap<String, TargetArchiveManifest>,
    /// Official bundle profile and minimum version metadata.
    pub bundles: BundlesManifest,
}

impl Default for ReleaseManifest {
    fn default() -> Self {
        Self {
            schema_version: default_manifest_schema_version(),
            version: String::new(),
            tag: String::new(),
            published_at: String::new(),
            minimum_backend_version: String::new(),
            abi: AbiManifest::default(),
            handoff: HandoffManifest::default(),
            store_schema: StoreSchemaManifest::default(),
            frontend: FrontendManifest::default(),
            runtime_pins: RuntimePinsManifest::default(),
            targets: BTreeMap::new(),
            bundles: BundlesManifest::default(),
        }
    }
}

/// Native ABI metadata inside [`ReleaseManifest`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AbiManifest {
    /// ABI major version (e.g. `3`).
    pub major: u32,
    /// ABI semantic version string (e.g. `"3.0.0"`).
    pub version: String,
    /// Per-interface revision map (e.g. `host`, `tool`, `provider`).
    pub revisions: BTreeMap<String, u32>,
}

/// Daemon Tier 2 handoff negotiation metadata inside [`ReleaseManifest`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HandoffManifest {
    /// Lowest handoff control protocol version supported by this release.
    pub min_protocol_version: u32,
    /// Highest handoff control protocol version supported by this release.
    pub max_protocol_version: u32,
    /// Canonical `Event` wire codec version emitted by this release.
    pub event_codec_version: u32,
    /// Optional handoff capability tokens advertised by this release.
    pub capabilities: Vec<String>,
}

/// SQLite session store schema metadata inside [`ReleaseManifest`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StoreSchemaManifest {
    /// Highest compiled SQLite schema migration version.
    pub version: i64,
    /// Oldest on-disk schema version that supports zero-downtime online handoff.
    pub min_online_handoff_from_version: i64,
    /// Migration classification (`"online_additive"` or `"breaking_requires_drain"`).
    pub migration_class: String,
}

/// Deterministic frontend build identifiers inside [`ReleaseManifest`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FrontendManifest {
    /// Content-addressed build ID for `lib/hya/tui` + `lib/hya/tui-sdk`.
    pub tui_build_id: String,
    /// Content-addressed build ID for `lib/hya/tui-web`.
    pub tui_web_build_id: String,
    /// `@hya/tui-sdk` package version shipped with this release.
    pub tui_sdk_version: String,
}

/// Pinned third-party runtimes inside [`ReleaseManifest`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimePinsManifest {
    /// Pinned Bun runtime version and per-target archive checksums.
    pub bun: RuntimePinGroup,
    /// Pinned `@opentui/core` native library version and per-target checksums.
    pub opentui: RuntimePinGroup,
}

/// Version and per-target asset table for one pinned runtime.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimePinGroup {
    /// Pinned runtime version string.
    pub version: String,
    /// Per-target asset descriptors (flexible JSON structure per runtime).
    pub assets: BTreeMap<String, serde_json::Value>,
}

/// Per-target release archive metadata inside [`ReleaseManifest`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TargetArchiveManifest {
    /// Archive filename (e.g. `"hya-0.65.0-x86_64-unknown-linux-gnu.tar.xz"`).
    pub archive: String,
    /// Lowercase hex SHA-256 digest of the archive.
    pub sha256: String,
    /// Archive size in bytes.
    pub size_bytes: u64,
}

/// Bundle profile and official co-upgrade metadata inside [`ReleaseManifest`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BundlesManifest {
    /// Default distribution profile name (e.g. `"default"`).
    pub default_profile: String,
    /// Recommended official bundle registry URL.
    pub recommended_registry: String,
    /// Minimum recommended official bundle versions for this host release.
    pub min_official_versions: BTreeMap<String, String>,
}

/// Reads and parses `release-manifest.json` from `release_root`, returning `Ok(None)` if absent.
pub fn read_release_manifest(release_root: &Path) -> Result<Option<ReleaseManifest>> {
    let path = release_root.join(RELEASE_MANIFEST_FILE);
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let manifest: ReleaseManifest =
        serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?;
    Ok(Some(manifest))
}

/// Returns the parsed [`ReleaseManifest`] belonging to the currently executing release, if any.
#[must_use]
pub fn self_release_manifest() -> Option<ReleaseManifest> {
    let root = self_release_root()?;
    read_release_manifest(&root).ok().flatten()
}
