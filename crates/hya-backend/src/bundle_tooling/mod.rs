//! Offline bundle tooling: packaging, staging, admin, registry, and `hya bundle` CLI.

pub(crate) mod admin;
pub(crate) mod cli;
pub(crate) mod manager;
pub mod project_install;
mod prompt;
pub(crate) mod registry;

pub use package::{
    PublicPackageInspection, StagedPackage, cleanup_orphaned_staging, inspect_public_package_bytes,
    stage_package, write_public_package,
};

pub(crate) mod package {
    use std::fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError};
    use std::io::{self, Cursor, Read, Seek, SeekFrom};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use crate::bundle::prepare::package_closure_with_prepared;
    use crate::bundle::{
        Bundle, BundleError, BundleSource, PREPARED_ARCHIVE_ENTRY, PUBLIC_PACKAGE_MAX_BYTES,
        PreparedCatalog, PreparedRuntimeKind, SourceFile, read_public_package,
    };
    use crate::version::{RUSTC, TARGET};
    use hya_native_v3_wire::domain::bundle::PreparedNativeArtifact;
    use sevenz_rust2::{ArchiveEntry, ArchiveWriter, EncoderConfiguration, EncoderMethod};
    use sha2::{Digest, Sha256};

    const STAGE_PFX: &str = "hya-bundle-stage-";
    const BUILD_PFX: &str = "hya-bundle-building-";
    const STAGED_FILE: &str = "package";
    static NEXT_SEQ: AtomicU64 = AtomicU64::new(0);
    #[derive(Debug)]
    pub struct PublicPackageInspection {
        pub prepared: PreparedCatalog,
        pub files: Vec<SourceFile>,
        pub source_digest: [u8; 32],
    }
    pub struct StagedPackage {
        dir: PathBuf,
        file_path: PathBuf,
        file: Option<File>,
    }
    impl Drop for StagedPackage {
        fn drop(&mut self) {
            drop(self.file.take());
            let _ = fs::remove_file(&self.file_path);
            let _ = fs::remove_dir(&self.dir);
        }
    }

    pub fn inspect_public_package_bytes(
        bytes: &[u8],
    ) -> Result<PublicPackageInspection, BundleError> {
        inspect_public_package_bytes_with_digest(bytes, None)
    }

    pub(super) fn inspect_public_package_bytes_with_digest(
        bytes: &[u8],
        known_sha256: Option<[u8; 32]>,
    ) -> Result<PublicPackageInspection, BundleError> {
        if bytes.len() > PUBLIC_PACKAGE_MAX_BYTES {
            return Err(BundleError::PackageLimitExceeded {
                limit: "archive bytes",
            });
        }
        let source_digest = known_sha256.unwrap_or_else(|| Sha256::digest(bytes).into());
        let (prepared, files) = read_public_package(bytes)?;
        let [bundle] = prepared.bundles() else {
            return Err(BundleError::NonCanonicalPreparedCatalog);
        };
        validate_packaged_native(bundle, &files)?;
        Ok(PublicPackageInspection {
            prepared,
            files,
            source_digest,
        })
    }

    impl StagedPackage {
        pub fn inspect(mut self) -> Result<PublicPackageInspection, BundleError> {
            let fp = self.file_path.clone();
            let f = self.file_mut()?;
            io_at(&fp, f.seek(SeekFrom::Start(0)))?;
            let mut bytes = Vec::new();
            io_at(
                &fp,
                f.take(PUBLIC_PACKAGE_MAX_BYTES as u64 + 1)
                    .read_to_end(&mut bytes),
            )?;
            inspect_public_package_bytes(&bytes)
        }
        fn file_mut(&mut self) -> Result<&mut File, BundleError> {
            let fp = self.file_path.clone();
            self.file
                .as_mut()
                .ok_or_else(|| io_err(&fp, "staged file closed"))
        }
    }

    fn io_err(p: &Path, e: impl std::fmt::Display) -> BundleError {
        BundleError::Io {
            path: p.display().to_string(),
            detail: e.to_string(),
        }
    }
    fn io_at<T>(p: &Path, r: io::Result<T>) -> Result<T, BundleError> {
        r.map_err(|e| io_err(p, e))
    }
    /// `None` when the entry is gone: a concurrent cleaner or its owner removed it.
    fn unless_gone<T>(p: &Path, r: io::Result<T>) -> Result<Option<T>, BundleError> {
        match r {
            Ok(v) => Ok(Some(v)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_err(p, e)),
        }
    }
    // A concurrent cleaner may remove the directory even after read_dir
    // succeeds. Propagate errors from both reads to the same NotFound check.
    fn lone_package(dir: &Path) -> io::Result<Option<PathBuf>> {
        let mut it = fs::read_dir(dir)?;
        let Some(first) = it.next().transpose()? else {
            return Ok(None);
        };
        if it.next().transpose()?.is_some() || first.file_name().to_str() != Some(STAGED_FILE) {
            return Ok(None);
        }
        Ok(Some(first.path()))
    }
    pub fn cleanup_orphaned_staging(root: &Path) -> Result<(), BundleError> {
        let Some(entries) = unless_gone(root, fs::read_dir(root))? else {
            return Ok(());
        };
        for e in entries {
            let e = io_at(root, e)?;
            let dir = e.path();
            if !e
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(STAGE_PFX))
                || !unless_gone(&dir, fs::symlink_metadata(&dir))?
                    .is_some_and(|m| m.file_type().is_dir())
            {
                continue;
            }
            let Some(fp) = unless_gone(&dir, lone_package(&dir))?.flatten() else {
                continue;
            };
            if !unless_gone(&fp, fs::symlink_metadata(&fp))?
                .is_some_and(|m| m.file_type().is_file())
            {
                continue;
            };
            let Some(f) = unless_gone(&fp, OpenOptions::new().read(true).write(true).open(&fp))?
            else {
                continue;
            };
            match f.try_lock() {
                Ok(()) => {
                    drop(f);
                    unless_gone(&fp, fs::remove_file(&fp))?;
                    unless_gone(&dir, fs::remove_dir(&dir))?;
                }
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(e)) => return Err(io_err(&fp, e)),
            }
        }
        Ok(())
    }
    pub fn stage_package(src_p: &Path, root: &Path) -> Result<StagedPackage, BundleError> {
        io_at(root, fs::create_dir_all(root))?;
        let (bdir, fdir) = loop {
            let (pid, seq) = (std::process::id(), NEXT_SEQ.fetch_add(1, Ordering::Relaxed));
            let fd = root.join(format!("{STAGE_PFX}{pid}-{seq}"));
            match fs::symlink_metadata(&fd) {
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_err(&fd, e)),
            }
            let bd = root.join(format!("{BUILD_PFX}{pid}-{seq}"));
            match DirBuilder::new().mode(0o700).create(&bd) {
                Ok(()) => {
                    if let Err(e) = fs::set_permissions(&bd, Permissions::from_mode(0o700)) {
                        let _ = fs::remove_dir(&bd);
                        return Err(io_err(&bd, e));
                    }
                    break (bd, fd);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io_err(&bd, e)),
            }
        };
        let fp = bdir.join(STAGED_FILE);
        let file = match OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&fp)
        {
            Ok(f) => f,
            Err(e) => {
                let _ = fs::remove_dir(&bdir);
                return Err(io_err(&fp, e));
            }
        };
        let mut st = StagedPackage {
            dir: bdir,
            file_path: fp.clone(),
            file: Some(file),
        };
        let f = st.file_mut()?;
        io_at(&fp, f.set_permissions(Permissions::from_mode(0o600)))?;
        match f.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(io_err(&fp, "staged file locked")),
            Err(TryLockError::Error(e)) => return Err(io_err(&fp, e)),
        }
        if fs::symlink_metadata(&fdir).is_ok() {
            return Err(io_err(&fdir, "staged directory already exists"));
        }
        io_at(&fdir, fs::rename(&st.dir, &fdir))?;
        st.dir = fdir;
        st.file_path = st.dir.join(STAGED_FILE);
        let (mut src, lim, sp) = (
            io_at(src_p, File::open(src_p))?,
            PUBLIC_PACKAGE_MAX_BYTES as u64,
            st.file_path.clone(),
        );
        if io_at(
            &sp,
            io::copy(&mut src.by_ref().take(lim + 1), st.file_mut()?),
        )? > lim
        {
            return Err(BundleError::PackageLimitExceeded {
                limit: "archive bytes",
            });
        }
        Ok(st)
    }
    pub fn write_public_package(src: &BundleSource) -> Result<Vec<u8>, BundleError> {
        write_public_package_for_target(src, TARGET, RUSTC)
    }
    pub(crate) fn write_public_package_for_target(
        src: &BundleSource,
        target: &str,
        rustc: &str,
    ) -> Result<Vec<u8>, BundleError> {
        let (prep, closure) = package_closure_with_prepared(src)?;
        let [b] = prep.bundles() else {
            return Err(BundleError::NonCanonicalPreparedCatalog);
        };
        let prep = if let Some(lib) = b.runtime().and_then(|r| r.library.as_deref()) {
            let bytes = lib_bytes(lib, &closure)?;
            io_at(Path::new(lib), validate_native_library_bytes(bytes, target))?;
            prep.with_native_artifact(PreparedNativeArtifact {
                target: target.into(),
                abi_version: crate::tool_loader::ABI_VERSION_V3,
                abi_digest: String::new(),
                rustc: rustc.into(),
                library_sha256: hex::encode(Sha256::digest(bytes)),
            })?
        } else {
            prep
        };
        encode_public_package(&prep, &closure)
    }
    fn lib_bytes<'a>(lib: &str, files: &'a [SourceFile]) -> Result<&'a [u8], BundleError> {
        files
            .iter()
            .find(|f| f.path() == lib)
            .map(SourceFile::bytes)
            .ok_or(BundleError::NonCanonicalPreparedCatalog)
    }
    pub(crate) fn validate_packaged_native(
        b: &Bundle,
        files: &[SourceFile],
    ) -> Result<(), BundleError> {
        let Some(rt) = b
            .runtime()
            .filter(|r| r.kind == PreparedRuntimeKind::Native)
        else {
            return Ok(());
        };
        crate::bundle::require_native_abi(&b.identity().id, rt.abi_version)?;
        let Some(lib) = rt.library.as_deref() else {
            return Ok(());
        };
        let p = Path::new(lib);
        let art = rt
            .native_artifact
            .as_ref()
            .ok_or_else(|| io_err(p, "missing artifact metadata"))?;
        if art.abi_version != crate::tool_loader::ABI_VERSION_V3 || !art.abi_digest.is_empty() {
            return Err(io_err(p, "ABI v3 artifact requires empty ABI digest"));
        }
        let bytes = lib_bytes(lib, files)?;
        io_at(p, validate_native_library_bytes(bytes, &art.target))?;
        if !hex::encode(Sha256::digest(bytes)).eq_ignore_ascii_case(&art.library_sha256) {
            return Err(io_err(p, "native library SHA-256 mismatch"));
        }
        Ok(())
    }
    pub(crate) fn validate_native_library_bytes(bytes: &[u8], target: &str) -> io::Result<()> {
        let ok = match target.split_once('-') {
            Some((arch, os)) if os.contains("-linux-") => {
                let m = match arch {
                    "x86_64" => [0x3e, 0],
                    "aarch64" => [0xb7, 0],
                    _ => [0, 0],
                };
                m != [0, 0]
                    && bytes.len() >= 64
                    && bytes.starts_with(b"\x7fELF\x02\x01")
                    && bytes[16..18] == [3, 0]
                    && bytes[18..20] == m
            }
            Some(("x86_64", "apple-darwin")) => mach_dylib(bytes, 0x0100_0007),
            Some(("aarch64", "apple-darwin")) => mach_dylib(bytes, 0x0100_000c),
            _ => false,
        };
        if ok {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("expected native library for {target}"),
            ))
        }
    }
    fn mach_dylib(bytes: &[u8], cpu: u32) -> bool {
        let (thin, rd): (bool, fn([u8; 4]) -> u32) = match bytes.get(..4) {
            Some([0xfe, 0xed, 0xfa, 0xcf]) => (true, u32::from_be_bytes),
            Some([0xcf, 0xfa, 0xed, 0xfe]) => (true, u32::from_le_bytes),
            Some([0xca, 0xfe, 0xba, 0xbe]) => (false, u32::from_be_bytes),
            Some([0xbe, 0xba, 0xfe, 0xca]) => (false, u32::from_le_bytes),
            _ => return false,
        };
        let w = |o| bytes.get(o..o + 4).and_then(|s| s.try_into().ok()).map(rd);
        if thin {
            return bytes.len() >= 32 && w(4) == Some(cpu) && w(12) == Some(6);
        }
        let Some(n) = w(4)
            .map(|c| c as usize)
            .filter(|&c| c <= (bytes.len() - 8) / 20)
        else {
            return false;
        };
        (0..n).any(|i| {
            let e = 8 + i * 20;
            let (Some(off), Some(sz)) = (w(e + 8), w(e + 12)) else {
                return false;
            };
            let Some(sl) = bytes.get(off as usize..).and_then(|r| r.get(..sz as usize)) else {
                return false;
            };
            w(e) == Some(cpu)
                && matches!(
                    sl.get(..4),
                    Some([0xfe, 0xed, 0xfa, 0xcf] | [0xcf, 0xfa, 0xed, 0xfe])
                )
                && mach_dylib(sl, cpu)
        })
    }
    pub(crate) fn encode_public_package(
        prep: &PreparedCatalog,
        closure: &[SourceFile],
    ) -> Result<Vec<u8>, BundleError> {
        let mut es: Vec<(&str, &[u8])> = Vec::with_capacity(closure.len() + 1);
        es.push((PREPARED_ARCHIVE_ENTRY, prep.bytes()));
        es.extend(closure.iter().map(|f| (f.path(), f.bytes())));
        es.sort_by_key(|(p, _)| *p);
        let err = |e: &dyn std::fmt::Display| io_err(Path::new("public-package"), e);
        let mut w = ArchiveWriter::new(Cursor::new(Vec::new())).map_err(|e| err(&e))?;
        w.set_encrypt_header(false);
        w.set_content_methods(vec![EncoderConfiguration::new(EncoderMethod::COPY)]);
        for (p, b) in es {
            w.push_archive_entry(ArchiveEntry::new_file(p), Some(Cursor::new(b)))
                .map_err(|e| err(&e))?;
        }
        w.finish().map(Cursor::into_inner).map_err(|e| err(&e))
    }

    #[cfg(test)]
    pub(crate) fn native_library_fixture(target: &str) -> Vec<u8> {
        if target.ends_with("apple-darwin") {
            let cpu: u32 = if target.starts_with("aarch64-") {
                0x0100_000c
            } else {
                0x0100_0007
            };
            let mut b = vec![0; 32];
            b[..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]);
            b[4..8].copy_from_slice(&cpu.to_le_bytes());
            b[12..16].copy_from_slice(&6u32.to_le_bytes());
            b
        } else {
            let mut b = vec![0; 64];
            b[..6].copy_from_slice(b"\x7fELF\x02\x01");
            b[16] = 3;
            b[18] = if target.starts_with("aarch64-") {
                0xb7
            } else {
                0x3e
            };
            b
        }
    }

    #[cfg(test)]
    #[allow(clippy::unwrap_used, clippy::expect_used)]
    mod tests {
        use super::*;

        #[test]
        fn inspect_public_package_bytes_matches_staged_and_validates_native_and_limits() {
            // 1. Static bundle round-trip
            let static_src = BundleSource::new(
                "static-fast",
                vec![
                    SourceFile::new(
                        "bundle.yaml",
                        b"kind: Bundle\nschema_version: 2\nidentity: { id: acme/static-fast, version: 1.0.0, publisher: acme }\nagents: [{ id: lead, role: main, prompt: prompts/lead.md }]\n".as_slice(),
                    ),
                    SourceFile::new("prompts/lead.md", b"Lead prompt.\n".as_slice()),
                ],
            );
            let pkg = write_public_package(&static_src).unwrap();
            let ins = inspect_public_package_bytes(&pkg).unwrap();
            assert_eq!(ins.source_digest, <[u8; 32]>::from(Sha256::digest(&pkg)));
            assert_eq!(ins.prepared.bundles().len(), 1);
            assert_eq!(ins.prepared.bundles()[0].identity().id, "acme/static-fast");
            assert_eq!(ins.files.len(), 2);

            // Parity with StagedPackage::inspect
            let tmp = tempfile::tempdir().unwrap();
            let pkg_path = tmp.path().join("static.hyabundle");
            fs::write(&pkg_path, &pkg).unwrap();
            let staged_ins = stage_package(&pkg_path, &tmp.path().join("staging"))
                .unwrap()
                .inspect()
                .unwrap();
            assert_eq!(ins.source_digest, staged_ins.source_digest);
            assert_eq!(ins.prepared.digest(), staged_ins.prepared.digest());
            assert_eq!(ins.prepared.bytes(), staged_ins.prepared.bytes());
            assert_eq!(
                ins.files
                    .iter()
                    .map(|f| (f.path(), f.bytes()))
                    .collect::<Vec<_>>(),
                staged_ins
                    .files
                    .iter()
                    .map(|f| (f.path(), f.bytes()))
                    .collect::<Vec<_>>(),
            );

            // 2. Native v3 bundle round-trip and native validation
            let lib_bytes = native_library_fixture(TARGET);
            let native_src = BundleSource::new(
                "native-fast",
                vec![
                    SourceFile::new(
                        "bundle.yaml",
                        b"kind: Bundle\nschema_version: 2\nidentity: { id: acme/native-fast, version: 1.0.0, publisher: acme }\nruntime:\n  kind: native\n  abi_version: 3\n  library: native/libdemo.so\n  capabilities: [tools]\n".as_slice(),
                    ),
                    SourceFile::new("native/libdemo.so", lib_bytes.clone()),
                ],
            );
            let native_pkg = write_public_package(&native_src).unwrap();
            let native_ins = inspect_public_package_bytes(&native_pkg).unwrap();
            assert_eq!(
                native_ins.source_digest,
                <[u8; 32]>::from(Sha256::digest(&native_pkg))
            );
            assert_eq!(
                native_ins.prepared.bundles()[0].identity().id,
                "acme/native-fast"
            );

            // 3. Rejects invalid magic
            assert!(matches!(
                inspect_public_package_bytes(b"not-a-7z-archive"),
                Err(BundleError::InvalidPackageFormat)
            ));

            // 4. Rejects tampered native bytes inside archive
            let mut tampered_files = native_ins.files.clone();
            let lib_entry = tampered_files
                .iter_mut()
                .find(|f| f.path() == "native/libdemo.so")
                .unwrap();
            let mut bad_lib = lib_bytes;
            bad_lib[0] ^= 0xff;
            *lib_entry = SourceFile::new("native/libdemo.so", bad_lib);
            let tampered_pkg =
                encode_public_package(&native_ins.prepared, &tampered_files).unwrap();
            assert!(matches!(
                inspect_public_package_bytes(&tampered_pkg),
                Err(BundleError::PreparedContentDigestMismatch { .. })
            ));

            // 5. Rejects archive exceeding PUBLIC_PACKAGE_MAX_BYTES
            let oversize = vec![0u8; PUBLIC_PACKAGE_MAX_BYTES + 1];
            assert!(matches!(
                inspect_public_package_bytes(&oversize),
                Err(BundleError::PackageLimitExceeded {
                    limit: "archive bytes"
                })
            ));
        }
    }
}
