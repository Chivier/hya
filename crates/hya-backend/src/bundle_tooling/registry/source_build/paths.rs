//! Resolve a source or SDK path within its checkout.
use anyhow::ensure;
use std::path::{Component, Path, PathBuf};
pub(super) fn inside(root: &Path, rel: &str) -> anyhow::Result<PathBuf> {
    let r = Path::new(rel);
    ensure!(
        r.components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
        "source path must be relative: {rel}"
    );
    let p = root.join(r).canonicalize()?;
    ensure!(
        p.starts_with(root),
        "source path leaves checkout: {}",
        p.display()
    );
    Ok(p)
}
