//! Bundle sources, packaging and archive access.
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

mod archive;
pub use archive::{
    inspect_public_package, inspect_public_package_prepared_only, read_public_package,
};
use archive::{preflight_archive, verify_archive_against_prepared};
pub use hya_bundle_catalog::bundle::*;
mod native_archive;
pub mod prepare;
pub use native_archive::try_decode_native_metadata;

pub(crate) use hya_bundle_catalog::{bail_manifest, ensure_manifest};

#[derive(Clone, Debug)]
pub struct SourceFile {
    path: String,
    bytes: Vec<u8>,
}
#[derive(Clone, Debug)]
pub struct BundleSource {
    name: String,
    files: Vec<SourceFile>,
}
impl SourceFile {
    pub fn new(p: impl Into<String>, b: impl Into<Vec<u8>>) -> Self {
        Self {
            path: p.into(),
            bytes: b.into(),
        }
    }
    pub fn path(&self) -> &str {
        &self.path
    }
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub fn into_parts(self) -> (String, Vec<u8>) {
        (self.path, self.bytes)
    }
}

impl BundleSource {
    pub fn new(n: impl Into<String>, files: Vec<SourceFile>) -> Self {
        Self {
            name: n.into(),
            files,
        }
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn files(&self) -> &[SourceFile] {
        &self.files
    }
    pub fn read_directory(root: impl AsRef<Path>) -> Res<Self> {
        let (root, rs) = (root.as_ref(), root.as_ref().display().to_string());
        fn walk(rs: &str, dir: &Path, out: &mut Vec<PathBuf>) -> Res<()> {
            for e in
                std::fs::read_dir(dir).map_err(|e| BundleError::io(dir.display().to_string(), e))?
            {
                let p = e
                    .map_err(|e| BundleError::io(dir.display().to_string(), e))?
                    .path();
                let m = std::fs::symlink_metadata(&p)
                    .map_err(|e| BundleError::io(p.display().to_string(), e))?;
                if m.file_type().is_symlink() {
                    return Err(BundleError::bad_path(rs, p.display().to_string()));
                }
                if m.is_dir() {
                    if p.file_name().is_some_and(|name| name == "node_modules") {
                        continue;
                    }
                    walk(rs, &p, out)?;
                } else if m.is_file() {
                    out.push(p);
                }
            }
            Ok(())
        }
        let mut paths = Vec::new();
        walk(&rs, root, &mut paths)?;
        let mut files = Vec::with_capacity(paths.len());
        for p in paths {
            let ps = p.display().to_string();
            let rel = p.strip_prefix(root).map_err(|e| BundleError::io(&ps, e))?;
            let logical = rel
                .iter()
                .map(|c| c.to_str())
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| BundleError::bad_path(&rs, rel.display().to_string()))?
                .join("/");
            files.push(SourceFile::new(
                logical,
                std::fs::read(&p).map_err(|e| BundleError::io(&ps, e))?,
            ));
        }
        Ok(Self::new(rs, files))
    }
    pub fn with_file(mut self, p: impl Into<String>, b: impl Into<Vec<u8>>) -> Self {
        let p = p.into();
        self.files.retain(|f| f.path != p);
        self.files.push(SourceFile::new(p, b));
        self
    }
    pub fn into_parts(self) -> (String, Vec<SourceFile>) {
        (self.name, self.files)
    }
}

#[must_use]
pub fn closure_paths(p: &PreparedCatalog, manifest: &str) -> BTreeSet<String> {
    let mut paths = BTreeSet::from([manifest.to_string()]);
    let b = p.bundle();
    paths.extend(b.agents().iter().filter_map(|a| a.prompt_source.clone()));
    paths.extend(
        all_resources(b)
            .filter(|r| !is_native_v3_metadata(r))
            .map(|r| r.source_path.clone()),
    );
    paths
}
