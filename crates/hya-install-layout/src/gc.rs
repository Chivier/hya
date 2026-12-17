use std::collections::BTreeSet;
use std::fs::{self, OpenOptions, TryLockError};
use std::path::Path;

use anyhow::{Context as _, Result};

use crate::leases::{referenced_runtime_dirs, remove_if_unleased, set_cloexec};
use crate::paths::{
    STAGING_PREFIX, current_link, previous_link, releases_dir, runtimes_dir, self_release_root,
    update_lock_path,
};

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
