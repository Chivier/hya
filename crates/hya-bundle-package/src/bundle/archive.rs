use sevenz_rust2::{
    ArchiveReader, ArchiveReaderOptions, EncoderMethod, Error as ArchiveError, Password,
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    io::Cursor,
};

use super::{BundleSource, SourceFile, closure_paths, prepare};
use hya_bundle_catalog::bundle::*;

pub fn inspect_public_package(b: &[u8]) -> Res<PreparedCatalog> {
    read_public_package(b).map(|(p, _)| p)
}
pub fn inspect_public_package_prepared_only(b: &[u8]) -> Res<PreparedCatalog> {
    read_public_package_inner(b, false).map(|(p, _)| p)
}
pub fn read_public_package(b: &[u8]) -> Res<(PreparedCatalog, Vec<SourceFile>)> {
    read_public_package_inner(b, true)
}
const MAX_ENTRY_BYTES: usize = 64 * 1024 * 1024;
const MAX_EXPANDED_BYTES: usize = 256 * 1024 * 1024;
const MAX_EXPANSION_RATIO: u128 = 1_000;
fn map_archive_error(e: ArchiveError) -> BundleError {
    match e {
        ArchiveError::StructuralLimitExceeded { field, .. } => {
            BundleError::PackageLimitExceeded { limit: field }
        }
        ArchiveError::MaxMemLimited { .. } => BundleError::PackageLimitExceeded {
            limit: "decoder memory bytes",
        },
        _ => BundleError::CorruptPackage,
    }
}
fn within_expansion_ratio(exp: u64, packed: u64) -> bool {
    if packed == 0 {
        exp == 0
    } else {
        u128::from(exp) <= u128::from(packed) * MAX_EXPANSION_RATIO
    }
}
fn retain_public_chunk(
    buf: &mut Vec<u8>,
    actual: &mut usize,
    chunk: &[u8],
    packed: u64,
) -> Res<()> {
    let (nl, na) = (
        buf.len()
            .checked_add(chunk.len())
            .ok_or(BundleError::InvalidPackageFormat)?,
        actual
            .checked_add(chunk.len())
            .ok_or(BundleError::InvalidPackageFormat)?,
    );
    if nl > MAX_ENTRY_BYTES || na > MAX_EXPANDED_BYTES {
        return Err(BundleError::InvalidPackageFormat);
    }
    if !within_expansion_ratio(
        u64::try_from(na).map_err(|_| BundleError::InvalidPackageFormat)?,
        packed,
    ) {
        return Err(BundleError::PackageLimitExceeded {
            limit: "expansion ratio",
        });
    }
    buf.extend_from_slice(chunk);
    *actual = na;
    Ok(())
}
fn read_public_package_inner(
    bytes: &[u8],
    reprepare: bool,
) -> Res<(PreparedCatalog, Vec<SourceFile>)> {
    if bytes.len() > PUBLIC_PACKAGE_MAX_BYTES {
        return Err(BundleError::PackageLimitExceeded {
            limit: "archive bytes",
        });
    }
    detect_package_format(bytes)?;
    let mut reader = ArchiveReader::new_with_options(
        Cursor::new(bytes),
        Password::empty(),
        ArchiveReaderOptions::strict(),
    )
    .map_err(map_archive_error)?;
    let (expected, dec_exp, mut apaths) = preflight_archive(reader.archive())?;
    let (mut cnt, mut exp, mut bad, mut cerr, mut pbytes, mut files) = (
        0usize,
        0usize,
        false,
        None,
        None,
        Vec::with_capacity(expected.len()),
    );
    reader
        .for_each_entries(|entry, stream| {
            cnt = cnt
                .checked_add(1)
                .ok_or_else(|| std::io::Error::other("overflow"))?;
            let Some((en, es, ec, pk)) = expected.get(cnt - 1) else {
                bad = true;
                return Ok(false);
            };
            if entry.name != *en
                || !entry.has_stream
                || entry.is_directory
                || entry.is_anti_item
                || !entry.has_crc
                || entry.size != *es
                || entry.crc != *ec
            {
                bad = true;
                return Ok(false);
            }
            let dec = usize::try_from(*es).map_err(|_| std::io::Error::other("size"))?;
            let prealloc_cap = bytes.len().max(4 * 1024 * 1024);
            let (mut act, mut buf, mut chunk) = (
                0usize,
                Vec::with_capacity(dec.min(prealloc_cap)),
                [0u8; 64 * 1024],
            );
            loop {
                let n = stream.read(&mut chunk)?;
                if n == 0 {
                    break;
                }
                let sl = chunk
                    .get(..n)
                    .ok_or_else(|| std::io::Error::other("read"))?;
                match exp.checked_add(n) {
                    Some(nx) if nx <= MAX_EXPANDED_BYTES => {
                        if let Err(e) = retain_public_chunk(&mut buf, &mut act, sl, *pk) {
                            cerr = Some(e);
                            return Ok(false);
                        }
                        exp = nx;
                    }
                    _ => {
                        cerr = Some(BundleError::InvalidPackageFormat);
                        return Ok(false);
                    }
                }
            }
            if act != dec || buf.len() != dec {
                bad = true;
                return Ok(false);
            }
            if entry.name == PREPARED_ARCHIVE_ENTRY {
                pbytes = Some(buf);
            } else {
                files.push(SourceFile::new(entry.name.clone(), buf));
            }
            Ok(true)
        })
        .map_err(map_archive_error)?;
    if let Some(e) = cerr {
        return Err(e);
    }
    if bad
        || cnt != expected.len()
        || files.len() + usize::from(pbytes.is_some()) != expected.len()
        || exp != dec_exp
    {
        return Err(BundleError::InvalidPackageFormat);
    }
    files.sort_unstable_by(|a, b| a.path().cmp(b.path()));
    apaths.remove(PREPARED_ARCHIVE_ENTRY);
    let manifest = if apaths.contains("bundle.yaml") {
        "bundle.yaml"
    } else {
        "bundle.hya.md"
    };
    let prepared = if let Some(pb) = pbytes {
        let prepared = decode_prepared_catalog_owned(pb)?;
        verify_archive_against_prepared(&prepared, manifest, &apaths, &files, None)?;
        if reprepare {
            let reprepared =
                prepare::prepare_package(BundleSource::new("public-package", files.clone()))?;
            let expected = reprepared.digest_for_archive(&prepared)?;
            if expected != prepared.digest() {
                return Err(BundleError::PreparedDigestMismatch {
                    expected,
                    actual: prepared.digest().into(),
                });
            }
        }
        prepared
    } else {
        let prepared =
            prepare::prepare_package(BundleSource::new("public-package", files.clone()))?;
        if closure_paths(&prepared, manifest) != apaths {
            return Err(BundleError::UnsafePackage);
        }
        prepared
    };
    Ok((prepared, files))
}
type PreflightArchive = (Vec<(String, u64, u64, u64)>, usize, BTreeSet<String>);
pub(super) fn preflight_archive(a: &sevenz_rust2::Archive) -> Res<PreflightArchive> {
    if a.files.is_empty()
        || a.files
            .iter()
            .filter(|e| e.name == "bundle.hya.md" || e.name == "bundle.yaml")
            .count()
            != 1
    {
        return Err(BundleError::UnsafePackage);
    }
    let (starts, ps) = (a.stream_map.block_first_pack_stream_index(), a.pack_sizes());
    if a.is_solid
        || a.blocks.len() != a.files.len()
        || a.stream_map.file_block_index.len() != a.files.len()
        || a.stream_map.block_first_file_index.len() != a.blocks.len()
        || starts.len() != a.blocks.len()
        || starts.first().copied() != Some(0)
        || a.blocks.is_empty()
        || ps.is_empty()
    {
        return Err(BundleError::InvalidPackageFormat);
    }
    let (mut names, mut lower, mut used, mut out, mut exp) = (
        BTreeSet::new(),
        BTreeSet::new(),
        vec![false; a.blocks.len()],
        Vec::with_capacity(a.files.len()),
        0usize,
    );
    for (fi, e) in a.files.iter().enumerate() {
        if !is_safe_rel_path(&e.name, 1024, 32) || !names.insert(e.name.clone()) {
            return Err(BundleError::InvalidPackageFormat);
        }
        if !lower.insert(e.name.to_ascii_lowercase()) {
            return Err(BundleError::UnsafePackage);
        }
        let bad_attr = e.has_windows_attributes && {
            let u = (e.windows_attributes >> 16) & 0o170000;
            (e.windows_attributes & (0x10 | 0x40 | 0x400) != 0) || (u != 0 && u != 0o100000)
        };
        if !e.has_stream
            || e.is_directory
            || e.is_anti_item
            || !e.has_crc
            || e.size > MAX_ENTRY_BYTES as u64
            || bad_attr
        {
            return Err(BundleError::InvalidPackageFormat);
        }
        let bi = a
            .stream_map
            .file_block_index
            .get(fi)
            .copied()
            .flatten()
            .ok_or(BundleError::InvalidPackageFormat)?;
        if bi >= a.blocks.len() || used[bi] || a.stream_map.block_first_file_index[bi] != fi {
            return Err(BundleError::InvalidPackageFormat);
        }
        used[bi] = true;
        let blk = &a.blocks[bi];
        let bad_c = blk.coders.is_empty()
            || blk.coders.len() > 2
            || blk.coders.iter().any(|c| {
                !matches!(
                    c.encoder_method_id(),
                    EncoderMethod::ID_COPY | EncoderMethod::ID_LZMA | EncoderMethod::ID_LZMA2
                )
            });
        let (s0, s1) = (starts[bi], starts.get(bi + 1).copied().unwrap_or(ps.len()));
        if bad_c || s0 >= s1 || s1 > ps.len() {
            return Err(BundleError::InvalidPackageFormat);
        }
        let pk = ps[s0..s1]
            .iter()
            .try_fold(0u64, |acc, &sz| acc.checked_add(sz))
            .ok_or(BundleError::InvalidPackageFormat)?;
        if !within_expansion_ratio(e.size, pk) {
            return Err(BundleError::PackageLimitExceeded {
                limit: "expansion ratio",
            });
        }
        exp = exp
            .checked_add(usize::try_from(e.size).map_err(|_| BundleError::InvalidPackageFormat)?)
            .ok_or(BundleError::InvalidPackageFormat)?;
        if exp > MAX_EXPANDED_BYTES {
            return Err(BundleError::InvalidPackageFormat);
        }
        out.push((e.name.clone(), e.size, e.crc, pk));
    }
    if used.iter().any(|u| !u)
        || starts.windows(2).any(|w| w[0] >= w[1])
        || *starts.last().ok_or(BundleError::InvalidPackageFormat)? >= ps.len()
    {
        return Err(BundleError::InvalidPackageFormat);
    }
    Ok((out, exp, names))
}
pub(super) fn verify_archive_against_prepared(
    prep: &PreparedCatalog,
    manifest: &str,
    apaths: &BTreeSet<String>,
    files: &[SourceFile],
    streamed_library: Option<(&str, &str)>,
) -> Res<()> {
    if closure_paths(prep, manifest) != *apaths {
        return Err(BundleError::UnsafePackage);
    }
    let by_path: BTreeMap<&str, &[u8]> = files.iter().map(|f| (f.path(), f.bytes())).collect();
    let b = prep.bundle();
    for r in all_resources(b) {
        if is_native_v3_metadata(r) && b.extensions().contains(r) {
            continue;
        }
        let actual = match streamed_library {
            Some((path, digest)) if r.source_path == path => Cow::Borrowed(digest),
            _ => Cow::Owned(digest_bytes(
                by_path
                    .get(r.source_path.as_str())
                    .ok_or(BundleError::UnsafePackage)?,
            )),
        };
        if actual != r.digest {
            return Err(BundleError::content(&b.identity().id, &r.source_path));
        }
    }
    for a in b.agents() {
        let Some(src) = a.prompt_source.as_deref() else {
            continue;
        };
        let (&raw, exp) = (
            by_path.get(src).ok_or(BundleError::UnsafePackage)?,
            a.prompt_digest
                .as_deref()
                .ok_or(BundleError::NonCanonicalPreparedCatalog)?,
        );
        if !str::from_utf8(raw).is_ok_and(|t| {
            digest_bytes(t.trim_end().as_bytes()) == exp
                || digest_bytes(raw) == exp
                || prepare::split_markdown(t)
                    .is_some_and(|(_, body)| digest_bytes(body.trim().as_bytes()) == exp)
        }) {
            return Err(BundleError::content(&b.identity().id, src));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expansion_ratio_and_streaming_chunk_limits() {
        assert!(
            within_expansion_ratio(1_024_000, 1_024)
                && !within_expansion_ratio(1_024_001, 1_024)
                && within_expansion_ratio(0, 0)
                && !within_expansion_ratio(1, 0)
                && within_expansion_ratio(0, 1_024)
        );
        let (mut retained, mut actual) = (vec![0x61; 999], 999_usize);
        let unchanged = retained.clone();
        assert!(matches!(
            retain_public_chunk(&mut retained, &mut actual, &[0x62; 2], 1),
            Err(BundleError::PackageLimitExceeded {
                limit: "expansion ratio"
            })
        ));
        assert_eq!((retained, actual), (unchanged, 999));
    }
}
