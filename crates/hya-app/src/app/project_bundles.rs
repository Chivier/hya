//! Project bundle sources: `.hya/bundles/<name>/` source directories.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use crate::bundle::{BundleError, BundleSource, PreparedCatalog, SourceFile};
use sha2::Digest as _;

#[derive(Debug, thiserror::Error)]
pub enum ProjectBundleError {
    #[error("bundle registry data: project bundle {0} has no bundle.yaml or bundle.hya.md")]
    MissingManifest(PathBuf),
    #[error(transparent)]
    Bundle(#[from] BundleError),
    #[error("project bundle {path}: {detail}")]
    Io { path: PathBuf, detail: String },
}

impl ProjectBundleError {
    pub fn io(path: &Path, e: &std::io::Error) -> Self {
        Self::Io {
            path: path.to_path_buf(),
            detail: e.to_string(),
        }
    }
}

pub fn list_project_bundle_dirs(dir: &Path) -> Result<Vec<PathBuf>, ProjectBundleError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(ProjectBundleError::io(dir, &e)),
    };
    let mut dirs = Vec::new();
    for e in entries {
        let p = e.map_err(|e| ProjectBundleError::io(dir, &e))?.path();
        let m = std::fs::symlink_metadata(&p).map_err(|e| ProjectBundleError::io(&p, &e))?;
        if m.file_type().is_symlink() {
            return Err(invalid_path(dir, &p));
        }
        if m.is_dir() {
            dirs.push(p);
        }
    }
    dirs.sort_unstable();
    Ok(dirs)
}
pub fn load_project_bundles(dir: &Path) -> Result<(Vec<PreparedCatalog>, u64), ProjectBundleError> {
    let (l, fp) = load_project_bundle_dirs(dir)?;
    Ok((l.into_iter().map(|(p, _)| p).collect(), fp))
}
pub(crate) fn prepare_project_bundle_dir(
    dir: &Path,
) -> Result<PreparedCatalog, ProjectBundleError> {
    let src = directory_source(dir)?
        .ok_or_else(|| ProjectBundleError::MissingManifest(dir.to_owned()))?;
    Ok(crate::bundle::prepare::prepare_package(src)?)
}
pub(crate) fn load_project_bundle_dirs(
    dir: &Path,
) -> Result<(Vec<(PreparedCatalog, PathBuf)>, u64), ProjectBundleError> {
    let bdirs = list_project_bundle_dirs(dir)?;
    if bdirs.is_empty() && !dir.exists() {
        return Ok((Vec::new(), 0));
    }
    let mut loaded = BTreeMap::new();
    for bd in bdirs {
        let (d, p) = (directory_digest(&bd)?, prepare_project_bundle_dir(&bd)?);
        let b = p.bundle();
        loaded.insert(
            format!("{}@{}", b.identity().id, b.identity().version),
            (p, bd, d),
        );
    }
    let mut fp = std::collections::hash_map::DefaultHasher::new();
    for (id, (_, _, d)) in &loaded {
        id.hash(&mut fp);
        d.hash(&mut fp);
    }
    Ok((
        loaded.into_values().map(|(p, d, _)| (p, d)).collect(),
        match fp.finish() {
            0 => 1,
            n => n,
        },
    ))
}
/// When `hya` installed each bundle of a `.hya/bundles` directory, by bundle ID
/// in milliseconds. File times change with every update and every checkout.
pub const INSTALL_TIMES_FILE: &str = ".install-times.json";

/// Install times recorded in `dir`. A bundle that was copied there by hand has none.
pub fn install_times(dir: &Path) -> Result<BTreeMap<String, i64>, ProjectBundleError> {
    let path = dir.join(INSTALL_TIMES_FILE);
    let detail = |detail: String| ProjectBundleError::Io {
        path: path.clone(),
        detail,
    };
    match std::fs::symlink_metadata(&path) {
        Ok(m) if m.is_file() => {}
        Ok(_) => return Err(detail("not a regular file".into())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(detail(e.to_string())),
    }
    let bytes = std::fs::read(&path).map_err(|e| detail(e.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|e| detail(e.to_string()))
}
pub(crate) fn root_bundles_dir(root: &Path) -> PathBuf {
    root.join(".hya/bundles")
}
pub(crate) fn contained_bundle_root(root: &Path) -> std::io::Result<Option<PathBuf>> {
    let dir = root_bundles_dir(root);
    let canon = match dir.canonicalize() {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(canon.starts_with(root.canonicalize()?).then_some(dir))
}
pub(crate) fn bundle_manifests_are_local(dir: &Path) -> bool {
    ["bundle.yaml", "bundle.hya.md"]
        .iter()
        .all(|n| match std::fs::symlink_metadata(dir.join(n)) {
            Ok(m) => m.is_file(),
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        })
}
pub(crate) fn project_roots_digest(roots: &[PathBuf], h: &mut sha2::Sha256) {
    for root in roots {
        h.update(b"root\0");
        h.update(root.as_os_str().as_encoded_bytes());
        let broot = match contained_bundle_root(root) {
            Ok(Some(p)) => p,
            Ok(None) => continue,
            Err(e) => {
                h.update(e.to_string());
                continue;
            }
        };
        let dirs = match list_project_bundle_dirs(&broot) {
            Ok(d) => d,
            Err(e) => {
                h.update(e.to_string());
                continue;
            }
        };
        if let Ok(times) = std::fs::read(broot.join(INSTALL_TIMES_FILE)) {
            h.update(b"installed\0");
            h.update(sha2::Sha256::digest(times));
        }
        for dir in dirs {
            h.update(b"bundle\0");
            h.update(dir.as_os_str().as_encoded_bytes());
            match directory_digest(&dir) {
                Ok(d) => h.update(d.to_le_bytes()),
                Err(e) => {
                    h.update(e.to_string());
                    continue;
                }
            }
            match std::fs::read(dir.join(crate::app::bundle_config::BUNDLE_CONFIG_FILE_NAME)) {
                Ok(b) => {
                    h.update(b"config\0");
                    h.update(sha2::Sha256::digest(b));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => h.update(b"no-config\0"),
                Err(e) => h.update(e.to_string()),
            }
        }
    }
}
pub fn directory_source(dir: &Path) -> Result<Option<BundleSource>, ProjectBundleError> {
    let files = collect_sorted_files(dir)?;
    if !files
        .iter()
        .any(|(p, _)| p == "bundle.yaml" || p == "bundle.hya.md")
    {
        return Ok(None);
    }
    Ok(Some(BundleSource::new(
        dir.to_string_lossy().into_owned(),
        files
            .into_iter()
            .map(|(p, b)| SourceFile::new(p, b))
            .collect(),
    )))
}
pub(crate) fn directory_digest(dir: &Path) -> Result<u64, ProjectBundleError> {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for (p, b) in collect_sorted_files(dir)? {
        p.hash(&mut h);
        b.hash(&mut h);
    }
    Ok(h.finish())
}
fn collect_sorted_files(dir: &Path) -> Result<Vec<(String, Vec<u8>)>, ProjectBundleError> {
    if std::fs::symlink_metadata(dir)
        .map_err(|e| ProjectBundleError::io(dir, &e))?
        .file_type()
        .is_symlink()
    {
        return Err(invalid_path(dir, dir));
    }
    let (cr, mut files) = (
        std::fs::canonicalize(dir).map_err(|e| ProjectBundleError::io(dir, &e))?,
        Vec::new(),
    );
    collect_files(dir, &cr, dir, &mut files)?;
    files.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(files)
}
fn collect_files(
    root: &Path,
    cr: &Path,
    dir: &Path,
    files: &mut Vec<(String, Vec<u8>)>,
) -> Result<(), ProjectBundleError> {
    for e in std::fs::read_dir(dir).map_err(|e| ProjectBundleError::io(dir, &e))? {
        let p = e.map_err(|e| ProjectBundleError::io(dir, &e))?.path();
        let m = std::fs::symlink_metadata(&p).map_err(|e| ProjectBundleError::io(&p, &e))?;
        if m.file_type().is_symlink()
            || !std::fs::canonicalize(&p)
                .map_err(|e| ProjectBundleError::io(&p, &e))?
                .starts_with(cr)
        {
            return Err(invalid_path(root, &p));
        }
        if m.is_dir() {
            collect_files(root, cr, &p, files)?;
        } else if m.is_file()
            && let Ok(rel) = p.strip_prefix(root)
        {
            let keyed = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            if !crate::app::bundle_config::is_bundle_config_entry(&keyed) {
                files.push((
                    keyed,
                    std::fs::read(&p).map_err(|e| ProjectBundleError::io(&p, &e))?,
                ));
            }
        }
    }
    Ok(())
}
fn invalid_path(root: &Path, path: &Path) -> ProjectBundleError {
    BundleError::InvalidSourcePath {
        source_name: root.display().to_string(),
        path: path.display().to_string(),
    }
    .into()
}
