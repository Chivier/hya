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

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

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

static STARTUP_LEASES: OnceLock<Vec<File>> = OnceLock::new();
static SYMLINK_SWAP_SEQ: AtomicU64 = AtomicU64::new(0);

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

/// Summary of directories removed or preserved by [`gc_releases`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GcReport {
    /// Names of release or orphaned staging directories removed from `releases/`.
    pub removed_releases: Vec<String>,
    /// Names of unreferenced release directories skipped because a `.lease` was active.
    pub skipped_leased_releases: Vec<String>,
    /// Relative paths (`<kind>/<id>`) of unreferenced runtimes removed from `runtimes/`.
    pub removed_runtimes: Vec<String>,
    /// Relative paths (`<kind>/<id>`) of unreferenced runtimes skipped because a `.lease` was active.
    pub skipped_leased_runtimes: Vec<String>,
}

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

fn active_release_for_exe(exe: &Path) -> Option<(PathBuf, PathBuf)> {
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

/// Sets `FD_CLOEXEC` on an open file descriptor so leases are never inherited across `exec`.
fn set_cloexec(file: &File) {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd as _;
        // SAFETY: `file` owns a valid open file descriptor; `F_SETFD` with `FD_CLOEXEC` is safe.
        let _ = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    #[cfg(not(unix))]
    {
        let _ = file;
    }
}

/// Opens `path` and acquires a non-blocking shared `flock` (`LOCK_SH | LOCK_NB`) with `FD_CLOEXEC`.
fn open_lease_shared(path: &Path) -> Option<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .or_else(|_| File::open(path))
        .ok()?;
    set_cloexec(&file);
    match file.try_lock_shared() {
        Ok(()) => Some(file),
        Err(_) => None,
    }
}

/// Given a symlink inside a release pointing into `<prefix>/lib/hya/runtimes/<kind>/<id>/...`,
/// returns the `<prefix>/lib/hya/runtimes/<kind>/<id>` directory path if it matches.
fn runtime_dir_from_path(path: &Path) -> Option<PathBuf> {
    let canonical = path.canonicalize().ok()?;
    let mut cur = canonical.as_path();
    loop {
        if let Some(kind_dir) = cur.parent()
            && matches!(
                kind_dir.file_name().and_then(OsStr::to_str),
                Some("bun" | "opentui")
            )
            && let Some(rt_root) = kind_dir.parent()
            && rt_root.file_name() == Some(OsStr::new("runtimes"))
            && let Some(hya_dir) = rt_root.parent()
            && hya_dir.file_name() == Some(OsStr::new("hya"))
        {
            return Some(cur.to_path_buf());
        }
        cur = cur.parent()?;
    }
}

/// Discovers every shared runtime directory (`runtimes/{bun,opentui}/<id>`) referenced by
/// symlinks inside `release_root`.
#[must_use]
pub fn referenced_runtime_dirs(release_root: &Path) -> BTreeSet<PathBuf> {
    let mut dirs = BTreeSet::new();
    let bun_path = release_root.join("lib/hya/bin/bun");
    if let Some(rt) = runtime_dir_from_path(&bun_path) {
        dirs.insert(rt);
    }
    let opentui_scope = release_root.join("lib/hya/tui/node_modules/@opentui");
    if let Ok(entries) = fs::read_dir(&opentui_scope) {
        for ent in entries.flatten() {
            if let Some(rt) = runtime_dir_from_path(&ent.path()) {
                dirs.insert(rt);
            }
        }
    }
    dirs
}

/// Acquires non-blocking shared leases (`LOCK_SH | LOCK_NB`, `FD_CLOEXEC`) on `release_root/.lease`
/// and every shared runtime `.lease` referenced by `release_root`.
#[must_use]
pub fn acquire_release_leases(release_root: &Path) -> Vec<File> {
    let mut held = Vec::new();
    if let Some(f) = open_lease_shared(&release_root.join(LEASE_FILE)) {
        held.push(f);
    }
    for rt_dir in referenced_runtime_dirs(release_root) {
        if let Some(f) = open_lease_shared(&rt_dir.join(LEASE_FILE)) {
            held.push(f);
        }
    }
    held
}

/// Acquires process-lifetime shared `flock` leases on the current release directory and its
/// referenced runtimes. Safe to call multiple times; subsequent calls are no-ops.
pub fn acquire_startup_leases() {
    let _ = STARTUP_LEASES.get_or_init(|| match self_release_root() {
        Some(root) => acquire_release_leases(&root),
        None => Vec::new(),
    });
}

/// Returns `true` if `lease_path` exists and another open file description holds a `flock` on it.
#[must_use]
pub fn is_lease_held(lease_path: &Path) -> bool {
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .open(lease_path)
        .or_else(|_| File::open(lease_path))
    {
        Ok(f) => f,
        Err(_) => return false,
    };
    set_cloexec(&file);
    matches!(file.try_lock(), Err(TryLockError::WouldBlock))
}

/// Returns `true` if any release directory under `<prefix>/lib/hya/releases/*` other than the
/// caller's own release (or `current` when the caller is not executing from inside a release)
/// currently holds an active `.lease`.
#[must_use]
pub fn has_other_active_release_leases(prefix: &Path) -> bool {
    let releases = releases_dir(prefix);
    let Ok(entries) = fs::read_dir(&releases) else {
        return false;
    };
    let skip = self_release_root().or_else(|| active_release_root_in_prefix(prefix));
    for ent in entries.flatten() {
        let path = ent.path();
        if !path.is_dir() {
            continue;
        }
        let canon = path.canonicalize().unwrap_or_else(|_| path.clone());
        if skip.as_deref() == Some(canon.as_path()) {
            continue;
        }
        if is_lease_held(&path.join(LEASE_FILE)) {
            return true;
        }
    }
    false
}

/// Opens (creating parent directories if needed) and acquires a non-blocking exclusive lock on
/// `<prefix>/lib/hya/.hya-update.lock`.
pub fn open_update_lock(prefix: &Path) -> Result<File> {
    let lock_path = update_lock_path(prefix);
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("open {}", lock_path.display()))?;
    set_cloexec(&file);
    file.try_lock()
        .with_context(|| format!("lock {}", lock_path.display()))?;
    Ok(file)
}

/// Returns `true` if a Unix process with `pid` is still alive.
fn is_pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        if pid == 0 {
            return false;
        }
        let Ok(raw) = libc::pid_t::try_from(pid) else {
            return false;
        };
        // SAFETY: `kill(pid, 0)` only checks process existence without delivering a signal.
        let rc = unsafe { libc::kill(raw, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// Remove a release or runtime under its exclusive lease. A missing lease
/// permits removal. Return `Ok(false)` if the lease is busy or inaccessible.
pub fn remove_if_unleased(path: &Path) -> std::io::Result<bool> {
    let lease = path.join(LEASE_FILE);
    let _guard = match OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lease)
        .or_else(|_| File::open(&lease))
    {
        Ok(file) => {
            set_cloexec(&file);
            if file.try_lock().is_err() {
                return Ok(false);
            }
            Some(file)
        }
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(_) => return Ok(false),
    };
    fs::remove_dir_all(path)?;
    Ok(true)
}

/// Runs lease-gated garbage collection on `<prefix>/lib/hya/releases` and
/// `<prefix>/lib/hya/runtimes`, acquiring `.hya-update.lock` non-blockingly.
///
/// If another update currently holds `.hya-update.lock`, returns an empty [`GcReport`] without
/// error so background GC never interferes with an active upgrade.
pub fn gc_releases(prefix: &Path) -> Result<GcReport> {
    let releases = releases_dir(prefix);
    if !releases.is_dir() {
        return Ok(GcReport::default());
    }
    let lock_path = update_lock_path(prefix);
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("open {}", lock_path.display()))?;
    set_cloexec(&lock);
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(GcReport::default()),
        Err(TryLockError::Error(e)) => {
            return Err(e).with_context(|| format!("lock {}", lock_path.display()));
        }
    }
    let report = gc_releases_locked(prefix)?;
    drop(lock);
    Ok(report)
}

/// Runs lease-gated garbage collection assuming the caller already holds `.hya-update.lock`.
pub fn gc_releases_locked(prefix: &Path) -> Result<GcReport> {
    let mut report = GcReport::default();
    let releases = releases_dir(prefix);
    if !releases.is_dir() {
        return Ok(report);
    }

    let mut protected = BTreeSet::new();
    for link in [current_link(prefix), previous_link(prefix)] {
        if let Ok(canon) = link.canonicalize() {
            protected.insert(canon);
        }
    }
    if let Some(self_root) = self_release_root() {
        protected.insert(self_root);
    }

    let mut entries: Vec<_> = fs::read_dir(&releases)
        .with_context(|| format!("read {}", releases.display()))?
        .filter_map(std::result::Result::ok)
        .collect();
    entries.sort_by_key(fs::DirEntry::file_name);

    for ent in entries {
        let path = ent.path();
        if !path.is_dir() {
            continue;
        }
        let name = ent.file_name().to_string_lossy().into_owned();
        if let Some(pid_str) = name.strip_prefix(STAGING_PREFIX) {
            let pid = pid_str
                .split('.')
                .next()
                .and_then(|s| s.parse::<u32>().ok());
            let alive = pid.is_some_and(|p| p == std::process::id() || is_pid_alive(p));
            if !alive && fs::remove_dir_all(&path).is_ok() {
                report.removed_releases.push(name);
            }
            continue;
        }

        let canon = path.canonicalize().unwrap_or_else(|_| path.clone());
        if protected.contains(&canon) {
            continue;
        }

        match remove_if_unleased(&path) {
            Ok(true) => report.removed_releases.push(name),
            Ok(false) => report.skipped_leased_releases.push(name),
            Err(_) => {}
        }
    }

    // Collect runtimes still referenced by any surviving complete release.
    let mut referenced_runtimes = BTreeSet::new();
    if let Ok(surviving) = fs::read_dir(&releases) {
        for ent in surviving.flatten() {
            let path = ent.path();
            if path.is_dir() {
                referenced_runtimes.extend(referenced_runtime_dirs(&path));
            }
        }
    }

    let rt_root = runtimes_dir(prefix);
    for kind in ["bun", "opentui"] {
        let kind_dir = rt_root.join(kind);
        let Ok(rt_entries) = fs::read_dir(&kind_dir) else {
            continue;
        };
        let mut rt_entries: Vec<_> = rt_entries.filter_map(std::result::Result::ok).collect();
        rt_entries.sort_by_key(fs::DirEntry::file_name);
        for ent in rt_entries {
            let path = ent.path();
            if !path.is_dir() {
                continue;
            }
            let canon = path.canonicalize().unwrap_or_else(|_| path.clone());
            if referenced_runtimes.contains(&canon) {
                continue;
            }
            let rel_name = format!("{kind}/{}", ent.file_name().to_string_lossy());
            match remove_if_unleased(&path) {
                Ok(true) => report.removed_runtimes.push(rel_name),
                Ok(false) => report.skipped_leased_runtimes.push(rel_name),
                Err(_) => {}
            }
        }
    }

    Ok(report)
}

/// Atomically creates or replaces the symlink at `link` so it points to `target`.
///
/// Creates a temporary sibling symlink in `link.parent()` and renames it into place so concurrent
/// readers never observe a missing path.
pub fn atomic_symlink_swap(link: &Path, target: &Path) -> Result<()> {
    let parent = link
        .parent()
        .with_context(|| format!("symlink {} has no parent directory", link.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let base = link.file_name().and_then(OsStr::to_str).unwrap_or("link");
    let seq = SYMLINK_SWAP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{base}.tmp.{}.{seq}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, &tmp).with_context(|| {
        format!(
            "create temporary symlink {} -> {}",
            tmp.display(),
            target.display()
        )
    })?;
    if let Err(e) = fs::rename(&tmp, link) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| {
            format!(
                "atomically replace symlink {} -> {}",
                link.display(),
                target.display()
            )
        });
    }
    Ok(())
}

/// Recursively clones `src` to `dst`, preferring hard links for regular files so existing inodes
/// remain untouched for running legacy processes, and preserving symlinks and permissions.
fn clone_tree_preserving_inodes(src: &Path, dst: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(src).with_context(|| format!("stat {}", src.display()))?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        let target = fs::read_link(src).with_context(|| format!("readlink {}", src.display()))?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, dst)
            .with_context(|| format!("symlink {} -> {}", dst.display(), target.display()))?;
        return Ok(());
    }
    if ft.is_dir() {
        fs::create_dir_all(dst).with_context(|| format!("create {}", dst.display()))?;
        for ent in fs::read_dir(src).with_context(|| format!("read {}", src.display()))? {
            let ent = ent?;
            clone_tree_preserving_inodes(&ent.path(), &dst.join(ent.file_name()))?;
        }
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    if fs::hard_link(src, dst).is_err() {
        fs::copy(src, dst)
            .with_context(|| format!("copy {} to {}", src.display(), dst.display()))?;
        let _ = fs::set_permissions(dst, meta.permissions());
    }
    Ok(())
}

/// Best-effort detection of the legacy installed version in `<prefix>`.
fn detect_legacy_version(prefix: &Path) -> String {
    let fe = prefix.join("lib/hya/tui/frontend-version.ts");
    if let Ok(text) = fs::read_to_string(&fe) {
        for line in text.lines() {
            if let Some(rest) = line.split("frontendVersion =").nth(1)
                && let Some(ver) = rest.split('"').nth(1)
                && !ver.is_empty()
            {
                return sanitize_release_component(ver);
            }
        }
    }
    let bin = prefix.join("bin/hya");
    if let Ok(out) = std::process::Command::new(&bin).arg("--version").output()
        && out.status.success()
        && let Ok(stdout) = String::from_utf8(out.stdout)
        && let Some(ver) = stdout
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().last())
        && !ver.is_empty()
    {
        return sanitize_release_component(ver);
    }
    "unknown".to_owned()
}

fn sanitize_release_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "unknown".to_owned()
    } else {
        cleaned
    }
}

/// Non-destructively migrates a legacy flat install (`<prefix>/bin/hya` regular file +
/// `<prefix>/lib/hya/*`) into the immutable release layout if needed.
///
/// Existing inodes in `<prefix>/lib/hya` are preserved via hard links into
/// `<prefix>/lib/hya/releases/<old_ver>-legacy/` so any running legacy daemon continues reading
/// its assets uninterrupted while draining. Sets `<prefix>/lib/hya/current` to the migrated
/// release and atomically swaps `<prefix>/bin/hya` (and `hya-migration` if present) to symlinks
/// through `../lib/hya/current/bin/`.
///
/// Returns `Ok(Some(legacy_release_dir))` if migration ran, or `Ok(None)` if the prefix is empty
/// or already uses the immutable layout.
pub fn migrate_legacy_prefix_if_needed(prefix: &Path) -> Result<Option<PathBuf>> {
    let cur = current_link(prefix);
    if fs::symlink_metadata(&cur).is_ok() {
        return Ok(None);
    }
    let bin_hya = prefix.join("bin/hya");
    let bin_meta = match fs::symlink_metadata(&bin_hya) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("stat {}", bin_hya.display())),
    };
    if bin_meta.file_type().is_symlink() || !bin_meta.is_file() {
        return Ok(None);
    }
    let lib_hya = prefix.join("lib/hya");
    if !lib_hya.is_dir() {
        return Ok(None);
    }

    let ver = detect_legacy_version(prefix);
    let releases = releases_dir(prefix);
    fs::create_dir_all(&releases).with_context(|| format!("create {}", releases.display()))?;
    let mut release_name = format!("{ver}-legacy");
    let mut release_dir = releases.join(&release_name);
    if release_dir.exists() {
        let mut idx = 1u32;
        while release_dir.exists() {
            release_name = format!("{ver}-legacy-{idx}");
            release_dir = releases.join(&release_name);
            idx += 1;
        }
    }

    let staging_dir = releases.join(format!("{STAGING_PREFIX}migrate.{}", std::process::id()));
    let _ = fs::remove_dir_all(&staging_dir);
    fs::create_dir_all(staging_dir.join("bin"))?;
    fs::create_dir_all(staging_dir.join("lib/hya"))?;

    let mut migrated_bins = Vec::new();
    for bin_name in ["hya", "hya-migration"] {
        let src = prefix.join("bin").join(bin_name);
        if let Ok(m) = fs::symlink_metadata(&src)
            && !m.file_type().is_symlink()
            && m.is_file()
        {
            clone_tree_preserving_inodes(&src, &staging_dir.join("bin").join(bin_name))?;
            migrated_bins.push(bin_name);
        }
    }

    const RESERVED: &[&str] = &[
        "releases",
        "runtimes",
        "current",
        "previous",
        LEGACY_UPDATE_LOCK_NAME,
    ];
    for ent in fs::read_dir(&lib_hya).with_context(|| format!("read {}", lib_hya.display()))? {
        let ent = ent?;
        let name = ent.file_name();
        if name
            .to_str()
            .is_some_and(|s| RESERVED.contains(&s) || s.starts_with('.'))
        {
            continue;
        }
        clone_tree_preserving_inodes(&ent.path(), &staging_dir.join("lib/hya").join(&name))?;
    }

    File::create(staging_dir.join(LEASE_FILE))?;
    fs::write(staging_dir.join(COMPLETE_MARKER), format!("{ver}\n"))?;
    fs::rename(&staging_dir, &release_dir).with_context(|| {
        format!(
            "finalize legacy migration {} -> {}",
            staging_dir.display(),
            release_dir.display()
        )
    })?;

    atomic_symlink_swap(&cur, &PathBuf::from("releases").join(&release_name))?;
    for bin_name in migrated_bins {
        atomic_symlink_swap(
            &prefix.join("bin").join(bin_name),
            &PathBuf::from("../lib/hya/current/bin").join(bin_name),
        )?;
    }

    Ok(Some(release_dir))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    fn create_fake_release(prefix: &Path, id: &str, complete: bool) -> PathBuf {
        let rel = releases_dir(prefix).join(id);
        fs::create_dir_all(rel.join("bin")).unwrap();
        fs::create_dir_all(rel.join("lib/hya/bin")).unwrap();
        fs::create_dir_all(rel.join("lib/hya/tui/node_modules/@opentui")).unwrap();
        fs::write(rel.join("bin/hya"), "#!/bin/sh\necho hya 0.65.0\n").unwrap();
        fs::set_permissions(rel.join("bin/hya"), fs::Permissions::from_mode(0o755)).unwrap();
        File::create(rel.join(LEASE_FILE)).unwrap();
        if complete {
            fs::write(rel.join(COMPLETE_MARKER), "ok\n").unwrap();
        }
        rel
    }

    #[test]
    fn resolve_install_prefix_supports_immutable_and_legacy_paths() {
        let p = Path::new("/opt/hya-prefix");
        assert_eq!(resolve_install_prefix(&p.join("bin/hya")).unwrap(), p);
        assert_eq!(
            resolve_install_prefix(&p.join("lib/hya/releases/0.65.0-abcd1234/bin/hya")).unwrap(),
            p
        );
        assert_eq!(
            resolve_install_prefix(&p.join("lib/hya/current/bin/hya")).unwrap(),
            p
        );
        assert_eq!(
            resolve_install_prefix(&p.join("lib/hya/previous/bin/hya")).unwrap(),
            p
        );
        assert!(resolve_install_prefix(&p.join("lib/hya/v")).is_err());
        assert!(resolve_install_prefix(Path::new("/tmp/target/debug/hya")).is_err());

        assert_eq!(
            release_root_for_exe(&p.join("lib/hya/releases/0.65.0-abcd1234/bin/hya")),
            Some(p.join("lib/hya/releases/0.65.0-abcd1234"))
        );
        assert_eq!(release_root_for_exe(&p.join("bin/hya")), None);
    }

    #[test]
    fn flat_binary_ignores_stale_current_link() {
        let tmp = tempfile::tempdir().unwrap();
        let prefix = tmp.path().canonicalize().unwrap();
        let old = create_fake_release(&prefix, "old", true);
        let new = create_fake_release(&prefix, "new", true);
        let link = current_link(&prefix);
        symlink("releases/new", &link).unwrap();
        let bin = prefix.join("bin/hya");
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        symlink("../lib/hya/current/bin/hya", &bin).unwrap();

        // An immutable binary continues to track the active release after a switch.
        let expected = Some((link, new));
        assert_eq!(active_release_for_exe(&old.join("bin/hya")), expected);
        assert_eq!(active_release_for_exe(&bin), expected);

        // A source install replaces only bin/hya. The old release still exists.
        fs::remove_file(&bin).unwrap();
        fs::write(&bin, b"source build").unwrap();
        assert_eq!(active_release_for_exe(&bin), None);
        assert!(active_release_root_in_prefix(&prefix).is_some());
    }

    #[test]
    fn release_manifest_roundtrip_and_serde_defaults() {
        let minimal = r#"{"version":"0.65.0"}"#;
        let parsed: ReleaseManifest = serde_json::from_str(minimal).unwrap();
        assert_eq!(parsed.schema_version, 1);
        assert_eq!(parsed.version, "0.65.0");
        assert!(parsed.frontend.tui_build_id.is_empty());
        assert!(parsed.handoff.capabilities.is_empty());

        let full = serde_json::json!({
            "schema_version": 1,
            "version": "0.65.0",
            "tag": "v0.65.0",
            "published_at": "2026-12-15T00:00:00Z",
            "minimum_backend_version": "0.56.0",
            "abi": { "major": 3, "version": "3.0.0", "revisions": { "host": 2, "tool": 1 } },
            "handoff": {
                "min_protocol_version": 1,
                "max_protocol_version": 2,
                "event_codec_version": 2,
                "capabilities": ["update_freeze", "tui_web_build_id"]
            },
            "store_schema": {
                "version": 9,
                "min_online_handoff_from_version": 8,
                "migration_class": "online_additive"
            },
            "frontend": {
                "tui_build_id": "0.65.0-9c4f2a10e8b1",
                "tui_web_build_id": "0.65.0-31d7ab02f540",
                "tui_sdk_version": "2.1.0"
            },
            "bundles": {
                "default_profile": "default",
                "recommended_registry": "https://bundles.hya.ed-aisys.com",
                "min_official_versions": { "hya/basic-tui-components": "0.65.0" }
            },
            "future_unknown_field": true
        });
        let manifest: ReleaseManifest = serde_json::from_value(full).unwrap();
        assert_eq!(manifest.frontend.tui_build_id, "0.65.0-9c4f2a10e8b1");
        assert_eq!(manifest.frontend.tui_web_build_id, "0.65.0-31d7ab02f540");
        assert_eq!(manifest.store_schema.version, 9);
        assert_eq!(
            manifest
                .bundles
                .min_official_versions
                .get("hya/basic-tui-components")
                .map(String::as_str),
            Some("0.65.0")
        );

        let dir = tempfile::tempdir().unwrap();
        assert!(read_release_manifest(dir.path()).unwrap().is_none());
        fs::write(
            dir.path().join(RELEASE_MANIFEST_FILE),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let reloaded = read_release_manifest(dir.path()).unwrap().unwrap();
        assert_eq!(reloaded, manifest);
    }

    #[test]
    fn atomic_symlink_swap_replaces_existing_symlink_and_file() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("current");

        atomic_symlink_swap(&link, Path::new("releases/0.64.0")).unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("releases/0.64.0"));

        atomic_symlink_swap(&link, Path::new("releases/0.65.0")).unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("releases/0.65.0"));

        let file_link = dir.path().join("bin/hya");
        fs::create_dir_all(file_link.parent().unwrap()).unwrap();
        fs::write(&file_link, "old").unwrap();
        atomic_symlink_swap(&file_link, Path::new("../lib/hya/current/bin/hya")).unwrap();
        assert_eq!(
            fs::read_link(&file_link).unwrap(),
            Path::new("../lib/hya/current/bin/hya")
        );
    }

    #[test]
    fn leases_block_gc_and_release_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path().canonicalize().unwrap();

        let bun_old = runtimes_dir(&prefix).join("bun/1.4.1-old");
        let bun_cur = runtimes_dir(&prefix).join("bun/1.4.2-cur");
        let ot_old = runtimes_dir(&prefix).join("opentui/0.5.11-old");
        for rt in [&bun_old, &bun_cur, &ot_old] {
            fs::create_dir_all(rt.join("bin")).unwrap();
            File::create(rt.join(LEASE_FILE)).unwrap();
        }
        fs::write(bun_old.join("bin/bun"), "old").unwrap();
        fs::write(bun_cur.join("bin/bun"), "cur").unwrap();
        fs::write(ot_old.join("libopentui.so"), "old").unwrap();

        let r_old_leased = create_fake_release(&prefix, "0.62.0-leased", true);
        symlink(
            "../../../../../runtimes/bun/1.4.1-old/bin/bun",
            r_old_leased.join("lib/hya/bin/bun"),
        )
        .unwrap();
        symlink(
            "../../../../../../../runtimes/opentui/0.5.11-old",
            r_old_leased.join("lib/hya/tui/node_modules/@opentui/core-linux-x64"),
        )
        .unwrap();

        let r_old_dead = create_fake_release(&prefix, "0.61.0-dead", true);
        let r_prev = create_fake_release(&prefix, "0.63.0-prev", true);
        let r_cur = create_fake_release(&prefix, "0.64.0-cur", true);
        symlink(
            "../../../../../runtimes/bun/1.4.2-cur/bin/bun",
            r_cur.join("lib/hya/bin/bun"),
        )
        .unwrap();
        let r_incomplete = create_fake_release(&prefix, "0.65.0-incomplete", false);
        let r_orphan_stage = releases_dir(&prefix).join(format!("{STAGING_PREFIX}99999999"));
        fs::create_dir_all(&r_orphan_stage).unwrap();

        atomic_symlink_swap(&current_link(&prefix), Path::new("releases/0.64.0-cur")).unwrap();
        atomic_symlink_swap(&previous_link(&prefix), Path::new("releases/0.63.0-prev")).unwrap();

        // Acquire leases on r_old_leased (release + bun_old + ot_old).
        let leases = acquire_release_leases(&r_old_leased);
        assert_eq!(leases.len(), 3);
        assert!(has_other_active_release_leases(&prefix));

        let report1 = gc_releases(&prefix).unwrap();
        assert!(report1.removed_releases.contains(&"0.61.0-dead".to_owned()));
        assert!(
            report1
                .removed_releases
                .contains(&"0.65.0-incomplete".to_owned())
        );
        assert!(
            report1
                .removed_releases
                .contains(&format!("{STAGING_PREFIX}99999999"))
        );
        assert_eq!(
            report1.skipped_leased_releases,
            vec!["0.62.0-leased".to_owned()]
        );
        assert!(r_old_leased.exists());
        assert!(!r_old_dead.exists());
        assert!(!r_incomplete.exists());
        assert!(!r_orphan_stage.exists());
        assert!(r_prev.exists());
        assert!(r_cur.exists());
        assert!(bun_old.exists());
        assert!(ot_old.exists());
        assert!(bun_cur.exists());

        // Drop leases -> GC now reclaims r_old_leased and its unreferenced runtimes.
        drop(leases);
        assert!(!has_other_active_release_leases(&prefix));

        let report2 = gc_releases(&prefix).unwrap();
        assert_eq!(report2.removed_releases, vec!["0.62.0-leased".to_owned()]);
        assert_eq!(
            report2.removed_runtimes,
            vec!["bun/1.4.1-old".to_owned(), "opentui/0.5.11-old".to_owned()]
        );
        assert!(!r_old_leased.exists());
        assert!(!bun_old.exists());
        assert!(!ot_old.exists());
        assert!(bun_cur.exists());
        assert!(r_prev.exists());
        assert!(r_cur.exists());
    }

    #[test]
    fn migrate_legacy_prefix_preserves_inodes_and_creates_immutable_layout() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = dir.path().canonicalize().unwrap();
        fs::create_dir_all(prefix.join("bin")).unwrap();
        fs::create_dir_all(prefix.join("lib/hya/tui")).unwrap();
        fs::create_dir_all(prefix.join("lib/hya/bun-adapter/src")).unwrap();
        fs::write(prefix.join("bin/hya"), "#!/bin/sh\necho hya 0.63.1\n").unwrap();
        fs::set_permissions(prefix.join("bin/hya"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            prefix.join("lib/hya/tui/frontend-version.ts"),
            "export const frontendVersion = \"0.63.1\"\n",
        )
        .unwrap();
        fs::write(prefix.join("lib/hya/bun-adapter/src/main.ts"), "adapter\n").unwrap();

        let migrated = migrate_legacy_prefix_if_needed(&prefix).unwrap().unwrap();
        assert_eq!(migrated, releases_dir(&prefix).join("0.63.1-legacy"));
        assert!(migrated.join(COMPLETE_MARKER).is_file());
        assert!(migrated.join(LEASE_FILE).is_file());
        assert!(migrated.join("bin/hya").is_file());
        assert!(migrated.join("lib/hya/bun-adapter/src/main.ts").is_file());
        assert_eq!(
            fs::read_link(current_link(&prefix)).unwrap(),
            Path::new("releases/0.63.1-legacy")
        );
        assert_eq!(
            fs::read_link(prefix.join("bin/hya")).unwrap(),
            Path::new("../lib/hya/current/bin/hya")
        );
        assert_eq!(
            active_release_root_in_prefix(&prefix),
            Some(migrated.canonicalize().unwrap())
        );

        // Second call is a no-op.
        assert!(migrate_legacy_prefix_if_needed(&prefix).unwrap().is_none());
    }
}
