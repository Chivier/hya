//! Release inspection and progress format shared by the updater and HTTP endpoints.

use std::path::{Path, PathBuf};

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::install_layout;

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
