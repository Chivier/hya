use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context as _, Result};

use crate::paths::{
    COMPLETE_MARKER, LEASE_FILE, LEGACY_UPDATE_LOCK_NAME, STAGING_PREFIX, current_link,
    releases_dir,
};

static SYMLINK_SWAP_SEQ: AtomicU64 = AtomicU64::new(0);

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
