//! Bounded verification of store-only native packages on the runtime path.
use super::{
    PREPARED_ARCHIVE_ENTRY, PUBLIC_PACKAGE_MAX_BYTES, PreparedCatalog, SourceFile,
    preflight_archive, verify_archive_against_prepared,
};
use ring::digest::{Context, SHA256};
use sevenz_rust2::{ArchiveReader, ArchiveReaderOptions, EncoderMethod, Password};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

const BLOCK: usize = 64 * 1024;

// 7z reads its small headers at the end before traversing packed streams.
// Hash exactly the bytes the strict reader saw, even if the file changes.
// Accept only a disjoint, gap-free cover of the whole file. Any other access
// pattern, including duplicate reads, falls back to the in-memory verifier.
struct ObservedFile {
    file: io::BufReader<File>,
    pos: u64,
    hashed: u64,
    hash: Context,
    pending: Vec<(u64, Vec<u8>)>,
    pending_bytes: usize,
}

impl Read for ObservedFile {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(out)?;
        if n == 0 {
            return Ok(0);
        }
        if self.pos == self.hashed {
            self.hash.update(&out[..n]);
            self.hashed += n as u64;
        } else {
            if self.pos < self.hashed || self.pending_bytes + n > BLOCK || self.pending.len() >= 128
            {
                return Err(io::Error::other("nonsequential archive"));
            }
            if let Some((offset, bytes)) = self.pending.last_mut()
                && *offset + bytes.len() as u64 == self.pos
            {
                bytes.extend_from_slice(&out[..n]);
            } else {
                self.pending.push((self.pos, out[..n].to_vec()));
            }
            self.pending_bytes += n;
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for ObservedFile {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.pos = self.file.seek(to)?;
        Ok(self.pos)
    }
}

impl ObservedFile {
    fn matches(mut self, len: u64, sha: &[u8; 32]) -> bool {
        self.pending.sort_unstable_by_key(|(offset, _)| *offset);
        for (offset, bytes) in self.pending {
            if offset != self.hashed {
                return false;
            }
            self.hash.update(&bytes);
            self.hashed += bytes.len() as u64;
        }
        self.hashed == len && self.hash.finish().as_ref() == sha
    }
}

pub fn try_decode_native_metadata(
    len: usize,
    expected_digest: &str,
    archive: Option<(File, &[u8; 32])>,
    read: impl FnMut(usize, &mut [u8]) -> bool,
) -> Option<PreparedCatalog> {
    PreparedCatalog::try_decode_native_metadata(
        len,
        expected_digest,
        archive.map(|(file, sha)| Archive(file, sha)),
        read,
    )
}

struct Archive<'a>(File, &'a [u8; 32]);

impl super::NativeArchive for Archive<'_> {
    fn verify(
        self,
        len: usize,
        library: &str,
        decode: impl FnOnce(&mut dyn Read) -> Option<PreparedCatalog>,
    ) -> Option<PreparedCatalog> {
        check_native_archive(self.0, self.1, len, library, decode)
    }
}

pub(super) fn check_native_archive(
    file: File,
    sha: &[u8; 32],
    prepared_len: usize,
    library: &str,
    decode: impl FnOnce(&mut dyn Read) -> Option<PreparedCatalog>,
) -> Option<PreparedCatalog> {
    let len = file.metadata().ok()?.len();
    if len > PUBLIC_PACKAGE_MAX_BYTES as u64 {
        return None;
    }
    let mut observed = ObservedFile {
        file: io::BufReader::new(file),
        pos: 0,
        hashed: 0,
        hash: Context::new(&SHA256),
        pending: Vec::new(),
        pending_bytes: 0,
    };
    let mut reader = ArchiveReader::new_with_options(
        &mut observed,
        Password::empty(),
        ArchiveReaderOptions::strict(),
    )
    .ok()?;
    let archive = reader.archive();
    let (expected, expanded, mut paths) = preflight_archive(archive).ok()?;
    // Only ordinary copy blocks: stored and expanded sizes must agree.
    // Compressed or unusual packages continue through the full decoder.
    if !paths.remove(PREPARED_ARCHIVE_ENTRY)
        || !paths.contains(library)
        || archive.blocks.iter().any(|b| {
            b.coders.len() != 1 || b.coders[0].encoder_method_id() != EncoderMethod::ID_COPY
        })
        || expected.iter().any(|(_, size, _, packed)| size != packed)
    {
        return None;
    }
    let mut files = Vec::new();
    let mut library_hash = Context::new(&SHA256);
    let mut chunk = vec![0; BLOCK];
    let mut decode = Some(decode);
    let mut prepared = None;
    let mut remaining = 1024 * 1024usize;
    let mut total = 0;
    let mut count = 0;
    reader
        .for_each_entries(|entry, stream| {
            let bad = || io::Error::other("unexpected native archive entry");
            let (name, size, crc, _) = expected.get(count).ok_or_else(bad)?;
            let size = usize::try_from(*size).map_err(|_| bad())?;
            if &entry.name != name
                || entry.crc != *crc
                || (name == PREPARED_ARCHIVE_ENTRY && size != prepared_len)
            {
                return Err(bad().into());
            }
            if name == PREPARED_ARCHIVE_ENTRY {
                let parse = decode.take().ok_or_else(bad)?;
                prepared = Some(parse(stream).ok_or_else(bad)?);
                if stream.read(&mut chunk)? != 0 {
                    return Err(bad().into());
                }
                count += 1;
                total += size;
                return Ok(true);
            }
            let mut data = Vec::new();
            let mut offset = 0;
            loop {
                let n = stream.read(&mut chunk)?;
                if n == 0 {
                    break;
                }
                if offset + n > size {
                    return Err(bad().into());
                }
                if name == library {
                    library_hash.update(&chunk[..n]);
                } else {
                    remaining = remaining.checked_sub(n).ok_or_else(bad)?;
                    data.extend_from_slice(&chunk[..n]);
                }
                offset += n;
            }
            if offset != size {
                return Err(bad().into());
            }
            if name != library {
                files.push(SourceFile::new(name.clone(), data));
            }
            count += 1;
            total += size;
            Ok(true)
        })
        .ok()?;
    drop(reader);
    if count != expected.len() || total != expanded || !observed.matches(len, sha) {
        return None;
    }
    let manifest = if paths.contains("bundle.yaml") {
        "bundle.yaml"
    } else {
        "bundle.hya.md"
    };
    let digest = hex::encode(library_hash.finish());
    let prepared = prepared?;
    verify_archive_against_prepared(
        &prepared,
        manifest,
        &paths,
        &files,
        Some((library, &digest)),
    )
    .ok()?;
    Some(prepared)
}
