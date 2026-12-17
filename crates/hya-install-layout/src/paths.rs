use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};

/// Relative path from `<prefix>` to the immutable releases directory.
pub const RELEASES_REL: &str = "lib/hya/releases";
/// Relative path from `<prefix>` to the shared content-addressed runtimes directory.
pub const RUNTIMES_REL: &str = "lib/hya/runtimes";
/// Relative path from `<prefix>` to the active release symlink.
pub const CURRENT_LINK_REL: &str = "lib/hya/current";
/// Relative path from `<prefix>` to the previous release symlink.
pub const PREVIOUS_LINK_REL: &str = "lib/hya/previous";
/// Relative path from `<prefix>` to the update mutex lock file.
pub const UPDATE_LOCK_REL: &str = "lib/hya/.hya-update.lock";
/// Legacy update lock filename directly under `<prefix>`.
pub const LEGACY_UPDATE_LOCK_NAME: &str = ".hya-update.lock";
/// Filename of the signed release metadata manifest inside each release root.
pub const RELEASE_MANIFEST_FILE: &str = "release-manifest.json";
/// Filename of the `flock` shared lease file inside each release and runtime directory.
pub const LEASE_FILE: &str = ".lease";
/// Atomic completion marker written once a release directory is fully staged.
pub const COMPLETE_MARKER: &str = ".complete";
/// Directory name prefix used for in-progress release staging under `releases/`.
pub const STAGING_PREFIX: &str = ".staging.";

/// Returns `<prefix>/lib/hya/releases`.
#[must_use]
pub fn releases_dir(prefix: &Path) -> PathBuf {
    prefix.join(RELEASES_REL)
}

/// Returns `<prefix>/lib/hya/runtimes`.
#[must_use]
pub fn runtimes_dir(prefix: &Path) -> PathBuf {
    prefix.join(RUNTIMES_REL)
}

/// Returns `<prefix>/lib/hya/current`.
#[must_use]
pub fn current_link(prefix: &Path) -> PathBuf {
    prefix.join(CURRENT_LINK_REL)
}

/// Returns `<prefix>/lib/hya/previous`.
#[must_use]
pub fn previous_link(prefix: &Path) -> PathBuf {
    prefix.join(PREVIOUS_LINK_REL)
}

/// Returns `<prefix>/lib/hya/.hya-update.lock`.
#[must_use]
pub fn update_lock_path(prefix: &Path) -> PathBuf {
    prefix.join(UPDATE_LOCK_REL)
}

/// Returns `<prefix>/lib/hya/releases/<id>` if `exe` is located at
/// `<prefix>/lib/hya/releases/<id>/bin/<name>`.
#[must_use]
pub fn release_root_for_exe(exe: &Path) -> Option<PathBuf> {
    let bin_dir = exe
        .parent()
        .filter(|p| p.file_name() == Some(OsStr::new("bin")))?;
    let release_dir = bin_dir.parent()?;
    let releases_parent = release_dir
        .parent()
        .filter(|p| p.file_name() == Some(OsStr::new("releases")))?;
    let hya_dir = releases_parent
        .parent()
        .filter(|p| p.file_name() == Some(OsStr::new("hya")))?;
    let lib_dir = hya_dir
        .parent()
        .filter(|p| p.file_name() == Some(OsStr::new("lib")))?;
    let _prefix = lib_dir.parent()?;
    Some(release_dir.to_path_buf())
}

/// Resolves the install `<prefix>` from a `hya` executable path.
///
/// Supports both the immutable release layout:
/// - `<prefix>/lib/hya/releases/<id>/bin/<name>`
/// - `<prefix>/lib/hya/current/bin/<name>` (and `previous`)
///
/// and the legacy flat install layout:
/// - `<prefix>/bin/<name>`
pub fn resolve_install_prefix(exe: &Path) -> Result<PathBuf> {
    let bin_dir = exe
        .parent()
        .filter(|d| d.file_name() == Some(OsStr::new("bin")));
    let Some(bin_dir) = bin_dir else {
        bail!(
            "{} is not in an installed hya's bin directory; \
             pass --prefix to install a release, or rebuild a source checkout",
            exe.display()
        );
    };
    let Some(parent) = bin_dir.parent() else {
        bail!(
            "{} is not in an installed hya's bin directory; \
             pass --prefix to install a release, or rebuild a source checkout",
            exe.display()
        );
    };
    // Case 1: `<prefix>/lib/hya/releases/<id>/bin/<name>`
    if let Some(releases) = parent
        .parent()
        .filter(|p| p.file_name() == Some(OsStr::new("releases")))
        && let Some(hya) = releases
            .parent()
            .filter(|p| p.file_name() == Some(OsStr::new("hya")))
        && let Some(lib) = hya
            .parent()
            .filter(|p| p.file_name() == Some(OsStr::new("lib")))
        && let Some(prefix) = lib.parent()
        && !prefix.as_os_str().is_empty()
    {
        return Ok(prefix.to_path_buf());
    }
    // Case 2: `<prefix>/lib/hya/{current,previous}/bin/<name>`
    if matches!(
        parent.file_name().and_then(OsStr::to_str),
        Some("current" | "previous")
    ) && let Some(hya) = parent
        .parent()
        .filter(|p| p.file_name() == Some(OsStr::new("hya")))
        && let Some(lib) = hya
            .parent()
            .filter(|p| p.file_name() == Some(OsStr::new("lib")))
        && let Some(prefix) = lib.parent()
        && !prefix.as_os_str().is_empty()
    {
        return Ok(prefix.to_path_buf());
    }
    // Case 3: legacy `<prefix>/bin/<name>`
    Ok(parent.to_path_buf())
}

/// Returns the canonical release directory (`<prefix>/lib/hya/releases/<id>`) that owns the
/// currently executing `hya` binary, or `None` for source checkouts and legacy flat installs.
#[must_use]
pub fn self_release_root() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    release_root_for_exe(&exe)
}

/// Resolves the canonical active release directory pointed to by `<prefix>/lib/hya/current`.
#[must_use]
pub fn active_release_root_in_prefix(prefix: &Path) -> Option<PathBuf> {
    let link = current_link(prefix);
    let target = link.canonicalize().ok()?;
    if target.is_dir() && target.join("bin/hya").is_file() {
        Some(target)
    } else {
        None
    }
}

/// Resolves the canonical active release directory (`<prefix>/lib/hya/current` target) for the
/// current installation, or `None` for source checkouts and non-immutable legacy installs.
#[must_use]
pub fn active_release_root() -> Option<PathBuf> {
    active_release_for_exe(&std::env::current_exe().ok()?).map(|(_, root)| root)
}

pub(super) fn active_release_for_exe(exe: &Path) -> Option<(PathBuf, PathBuf)> {
    let exe = exe.canonicalize().ok()?;
    // A flat source install can share a prefix with an older release. Only a
    // binary from the immutable layout should follow subsequent upgrades.
    release_root_for_exe(&exe)?;
    let prefix = resolve_install_prefix(&exe).ok()?;
    let root = active_release_root_in_prefix(&prefix)?;
    Some((current_link(&prefix), root))
}

/// Returns the un-canonicalized `<prefix>/lib/hya/current` symlink path for the current
/// installation when it exists and resolves to an active release directory.
#[must_use]
pub fn active_current_link() -> Option<PathBuf> {
    active_release_for_exe(&std::env::current_exe().ok()?).map(|(link, _)| link)
}

/// Returns the active `hya` binary path: `<active_release_root>/bin/hya` when running from an
/// immutable install layout, falling back to `std::env::current_exe()` for source checkouts and
/// legacy flat installs.
pub fn active_bin_hya() -> Result<PathBuf> {
    if let Some(root) = active_release_root() {
        let bin = root.join("bin/hya");
        if bin.is_file() {
            return Ok(bin);
        }
    }
    std::env::current_exe().context("resolve current hya executable")
}
