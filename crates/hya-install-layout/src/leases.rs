use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context as _, Result};

use crate::paths::{
    LEASE_FILE, active_release_root_in_prefix, releases_dir, self_release_root, update_lock_path,
};

static STARTUP_LEASES: OnceLock<Vec<File>> = OnceLock::new();

/// Sets `FD_CLOEXEC` on an open file descriptor so leases are never inherited across `exec`.
pub(super) fn set_cloexec(file: &File) {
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
