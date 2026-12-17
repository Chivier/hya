//! Files, archives and processes shared by repository commands.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail, ensure};
use flate2::{Compression, GzBuilder, write::GzEncoder};

pub(crate) fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

pub(crate) fn sorted_entries(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut v: Vec<_> = fs::read_dir(dir)?
        .map(|e| e.map(|e| e.path()))
        .collect::<std::io::Result<_>>()?;
    v.sort();
    Ok(v)
}

pub(crate) fn files_with_ext(dir: &Path, ext: &str) -> Result<Vec<PathBuf>> {
    Ok(sorted_entries(dir)?
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == ext))
        .collect())
}

pub(crate) fn write_file(path: &Path, bytes: impl AsRef<[u8]>) -> Result<()> {
    let bytes = bytes.as_ref();
    if fs::read(path).ok().as_deref() == Some(bytes) {
        return Ok(());
    }
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?;
    }
    fs::write(path, bytes).with_context(|| format!("write {}", path.display()))
}

pub(crate) fn copy_file(src: &Path, dst: &Path) -> Result<()> {
    if let Some(p) = dst.parent() {
        fs::create_dir_all(p)?;
    }
    fs::copy(src, dst).with_context(|| format!("copy {} to {}", src.display(), dst.display()))?;
    Ok(())
}

pub(crate) fn copy_tree(src: &Path, dst: &Path, no_symlinks: bool) -> Result<()> {
    fs::create_dir_all(dst)?;
    for sp in sorted_entries(src)? {
        let dp = dst.join(sp.file_name().context("missing file name")?);
        let meta = fs::symlink_metadata(&sp)?;
        ensure!(
            !no_symlinks || !meta.file_type().is_symlink(),
            "source contains symlink {}",
            sp.display()
        );
        if meta.is_dir() {
            copy_tree(&sp, &dp, no_symlinks)?;
        } else if meta.is_file() {
            copy_file(&sp, &dp)?;
        } else if no_symlinks {
            bail!("source contains unsupported path {}", sp.display());
        }
    }
    Ok(())
}

pub(crate) fn run_cmd(cmd: &mut Command, label: &str) -> Result<Vec<u8>> {
    let out = cmd.output().with_context(|| format!("spawn {label}"))?;
    ensure!(
        out.status.success(),
        "{label}: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(out.stdout)
}

pub(crate) fn run_status(cmd: &mut Command, label: &str) -> Result<()> {
    let st = cmd.status().with_context(|| format!("spawn {label}"))?;
    ensure!(st.success(), "{label} exited {st}");
    Ok(())
}

pub(crate) fn cargo_run(args: &[&str]) -> Command {
    let mut c = Command::new("cargo");
    c.args(["run", "--quiet", "--manifest-path"])
        .arg(root().join("Cargo.toml"))
        .args(args);
    if !cfg!(debug_assertions) {
        c.arg("--release");
    }
    c.arg("--");
    c
}

pub(crate) fn write_tgz(
    out: &Path,
    name: &str,
    f: impl FnOnce(&mut tar::Builder<GzEncoder<File>>) -> Result<()>,
) -> Result<PathBuf> {
    fs::create_dir_all(out)?;
    let tmp = tempfile::NamedTempFile::new_in(out)?;
    let level = if cfg!(test) {
        Compression::fast()
    } else {
        Compression::best()
    };
    let mut tar = tar::Builder::new(GzBuilder::new().write(tmp.reopen()?, level));
    f(&mut tar)?;
    tar.into_inner()?.finish()?;
    let path = out.join(name);
    tmp.persist(&path)?;
    Ok(path)
}

pub(crate) fn tar_file(
    tar: &mut tar::Builder<impl std::io::Write>,
    src: &Path,
    entry: impl AsRef<Path>,
    mode: u32,
) -> Result<()> {
    let file = File::open(src).with_context(|| format!("open {}", src.display()))?;
    let mut h = tar::Header::new_gnu();
    h.set_mode(mode);
    h.set_size(file.metadata()?.len());
    tar.append_data(&mut h, entry, file)?;
    Ok(())
}

pub(crate) fn tar_tree(
    tar: &mut tar::Builder<impl std::io::Write>,
    root: &Path,
    rel: &Path,
) -> Result<()> {
    for p in sorted_entries(&root.join(rel))? {
        let entry = p.strip_prefix(root)?;
        if p.is_dir() {
            tar_tree(tar, root, entry)?;
        } else {
            tar_file(tar, &p, entry, 0o644)?;
        }
    }
    Ok(())
}
