//! Environment paths, staged writes, file locks and directory cleanup.

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::Context as _;

pub fn env_path(k: &str) -> Option<PathBuf> {
    std::env::var_os(k)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
}

pub fn lock_for(path: &Path) -> anyhow::Result<File> {
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    if !parent.as_os_str().is_empty() {
        fs::create_dir_all(parent)?;
    }
    let mut name = std::ffi::OsString::from(".");
    name.push(path.file_name().context("missing file name")?);
    name.push(".lock");
    let lock = parent.join(name);
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let file = opts.open(&lock)?;
    #[cfg(unix)]
    fs::set_permissions(&lock, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    file.lock()?;
    Ok(file)
}

#[cfg(unix)]
#[test]
fn distinct_non_utf8_names_have_independent_locks() -> anyhow::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::MetadataExt as _;

    let dir = tempfile::tempdir()?;
    let lock_inode = |name: &[u8]| -> anyhow::Result<u64> {
        let path = dir.path().join(std::ffi::OsStr::from_bytes(name));
        Ok(lock_for(&path)?.metadata()?.ino())
    };
    assert_ne!(lock_inode(b"a\xfe")?, lock_inode(b"a\xff")?);
    Ok(())
}

pub(crate) fn atomic_replace(path: &Path, body: &str) -> anyhow::Result<()> {
    stage_replace(path, body.as_bytes(), None)?
        .persist(path)
        .map_err(|e| e.error)?;
    Ok(())
}

pub(super) fn stage_replace(
    path: &Path,
    body: &[u8],
    perms: Option<fs::Permissions>,
) -> anyhow::Result<tempfile::NamedTempFile> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(body)?;
    if let Some(p) = perms {
        fs::set_permissions(tmp.path(), p)?;
    }
    tmp.as_file().sync_all()?;
    Ok(tmp)
}

pub(crate) struct DirGuard(pub(crate) Option<PathBuf>);
impl Drop for DirGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = fs::remove_dir_all(p);
        }
    }
}
