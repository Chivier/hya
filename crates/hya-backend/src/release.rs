//! Release inspection and progress format shared by the updater and HTTP endpoints.

pub(crate) mod commands;

use std::path::{Path, PathBuf};

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::install_layout;

pub(crate) fn evaluate_manifest_handoff_compat(
    manifest: &install_layout::ReleaseManifest,
) -> (bool, String) {
    let current_schema = hya_version::handoff::STORE_SCHEMA_VERSION;
    let current_codec = hya_version::handoff::EVENT_CODEC_VERSION;
    if manifest.store_schema.version > 0 && manifest.store_schema.version < current_schema {
        return (
            false,
            format!(
                "target schema v{} is older than running schema v{current_schema}",
                manifest.store_schema.version
            ),
        );
    }
    if manifest.store_schema.migration_class == "breaking_requires_drain"
        && manifest.store_schema.version > current_schema
    {
        return (
            false,
            format!(
                "target release requires a breaking SQLite migration to v{}; wait for active sessions to drain",
                manifest.store_schema.version
            ),
        );
    }
    if manifest.handoff.event_codec_version > 0
        && manifest.handoff.event_codec_version < current_codec
    {
        return (
            false,
            format!(
                "target event codec v{} is older than running codec v{current_codec}",
                manifest.handoff.event_codec_version
            ),
        );
    }
    (true, String::new())
}

/// One JSON line on the updater's stdout. The emitter borrows its strings,
/// while the server reads owned values and accepts older, partial lines.
#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
pub(crate) struct UpdateProgressLine<S = String> {
    pub phase: S,
    pub percent: u32,
    pub version: S,
    pub detail: S,
    pub done: bool,
    pub error: Option<S>,
}

pub(crate) fn versions_differ(current: &str, target: &str) -> bool {
    match (Version::parse(current), Version::parse(target)) {
        (Ok(cur), Ok(tgt)) => tgt != cur,
        _ => target != current,
    }
}

/// Only the CLI may run the previous binary to recover a missing version.
/// HTTP checks use the directory name instead.
pub(crate) fn previous_release(prefix: &Path) -> Option<(PathBuf, Option<String>)> {
    let dir = install_layout::previous_link(prefix).canonicalize().ok()?;
    if !dir.is_dir() || !dir.join("bin/hya").is_file() {
        return None;
    }
    let version = install_layout::read_release_manifest(&dir)
        .ok()
        .flatten()
        .map(|m| m.version)
        .filter(|v| !v.is_empty());
    Some((dir, version))
}

#[cfg(test)]
mod tests {
    use super::evaluate_manifest_handoff_compat;
    use crate::install_layout::ReleaseManifest;
    use hya_version::handoff::{EVENT_CODEC_VERSION, STORE_SCHEMA_VERSION};

    #[test]
    fn handoff_uses_the_published_limits_without_opening_a_store() {
        let mut target = ReleaseManifest::default();
        // Old manifests can omit the version fields.
        assert!(evaluate_manifest_handoff_compat(&target).0);
        target.handoff.event_codec_version = EVENT_CODEC_VERSION;
        target.store_schema.version = STORE_SCHEMA_VERSION - 1;
        let (ok, reason) = evaluate_manifest_handoff_compat(&target);
        assert!(!ok && reason.contains("older than running schema"));
        target.store_schema.migration_class = "breaking_requires_drain".into();
        target.store_schema.version = STORE_SCHEMA_VERSION;
        assert!(evaluate_manifest_handoff_compat(&target).0);
        target.store_schema.version += 1;
        let (ok, reason) = evaluate_manifest_handoff_compat(&target);
        assert!(!ok && reason.contains("drain"));
        target.store_schema.migration_class = "online_additive".into();
        assert!(evaluate_manifest_handoff_compat(&target).0);
    }
}
