//! Bounded streaming line windows for files beyond the snapshot threshold.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Write};

use sha2::{Digest, Sha256};
use std::path::Path;

use tokio_util::sync::CancellationToken;
use xxhash_rust::xxh32::Xxh32;

use super::{
    DEFAULT_HASH_LENGTH, DEFAULT_READ_LIMIT, MAX_READ_BYTES, ReadFormat, ReadRuntimeError,
    format_page, hash,
};

/// Keep small snapshots in memory and stream larger ones to a temporary file.
pub(super) const SNAPSHOT_FILE_BYTES: usize = 64 * 1024;
/// The original upper bound for retaining a complete read snapshot.
pub(super) const MAX_SPOOLED_BYTES: usize = 32 * 1024 * 1024;

pub(super) struct PagedRead {
    pub(super) format: ReadFormat,
    pub(super) warnings: Vec<String>,
    pub(super) snapshot: Option<SpooledSnapshot>,
}

pub(super) struct SpooledSnapshot {
    pub(super) file: tempfile::TempPath,
    pub(super) bytes: usize,
    pub(super) digest: [u8; 32],
}

struct SnapshotWriter {
    file: BufWriter<tempfile::NamedTempFile>,
    digest: Sha256,
    bytes: usize,
}

fn spool(writer: &mut Option<SnapshotWriter>, bytes: &[u8]) -> io::Result<()> {
    if let Some(output) = writer {
        if output.bytes + bytes.len() > MAX_SPOOLED_BYTES {
            *writer = None;
        } else {
            output.file.write_all(bytes)?;
            output.digest.update(bytes);
            output.bytes += bytes.len();
        }
    }
    Ok(())
}

struct Row {
    text: String,
    oversized: bool,
    hash: String,
}

struct Anchor {
    row: usize,
    hash: Xxh32,
    trimmed: Xxh32,
}

impl Anchor {
    fn new(row: usize, first: bool) -> Self {
        let mut hash = Xxh32::new(0);
        if first {
            // The first line's preceding context is empty.
            hash.update(&[0]);
        }
        Self {
            row,
            trimmed: hash.clone(),
            hash,
        }
    }

    fn feed(&mut self, text: &str) {
        let trimmed = hash::trim_ecmascript_end(text);
        if !trimmed.is_empty() {
            self.hash.update(trimmed.as_bytes());
            self.trimmed = self.hash.clone();
        }
        self.hash.update(&text.as_bytes()[trimmed.len()..]);
    }

    fn next_line(&mut self) {
        self.trimmed.update(&[0]);
        self.hash = self.trimmed.clone();
    }

    fn finish(&self) -> String {
        hash::encode_hash(self.trimmed.digest(), DEFAULT_HASH_LENGTH)
    }
}

pub(super) fn read(
    path: &Path,
    offset: usize,
    limit: usize,
    raw: bool,
    cancel: &CancellationToken,
    retain_snapshot: bool,
) -> Result<PagedRead, ReadRuntimeError> {
    let io = ReadRuntimeError::Io;
    let mut reader = BufReader::with_capacity(64 * 1024, File::open(path).map_err(io)?);
    let mut snapshot = if retain_snapshot {
        Some(SnapshotWriter {
            file: BufWriter::new(tempfile::NamedTempFile::new().map_err(io)?),
            digest: Sha256::new(),
            bytes: 0,
        })
    } else {
        None
    };
    if reader.fill_buf().map_err(io)?.starts_with(b"\xEF\xBB\xBF") {
        reader.consume(3);
    }

    let end = offset.saturating_add(limit.min(DEFAULT_READ_LIMIT));
    let mut rows: Vec<Row> = Vec::new();
    let mut anchors = VecDeque::new();
    let mut total = 0;
    let mut bytes = 0usize;
    let mut endings = 0u8;
    let mut invalid = false;
    let mut carry = Vec::with_capacity(4);
    if offset == 1 && !raw {
        anchors.push_back(Anchor::new(1, true));
    }
    while !reader.fill_buf().map_err(io)?.is_empty() {
        let line = total + 1;
        let capture = line >= offset && line < end && bytes <= MAX_READ_BYTES;
        if !raw && line + 1 >= offset && line + 1 < end && bytes <= MAX_READ_BYTES {
            anchors.push_back(Anchor::new(line + 1, false));
        }
        let mut text = String::new();
        let mut oversized = false;
        carry.clear();
        loop {
            if cancel.is_cancelled() {
                return Err(ReadRuntimeError::Cancelled);
            }
            let buffer = reader.fill_buf().map_err(io)?;
            let split = memchr::memchr2(b'\r', b'\n', buffer);
            let size = split.unwrap_or(buffer.len());
            let separator = split.map(|index| buffer[index]);
            let eof = buffer.is_empty();
            let last = separator.is_some() || eof;
            let mut feed = |fragment: &str| {
                for anchor in &mut anchors {
                    anchor.feed(fragment);
                }
                if capture && !oversized {
                    let remaining = MAX_READ_BYTES.saturating_sub(text.len());
                    let mut keep = fragment.len().min(remaining);
                    while !fragment.is_char_boundary(keep) {
                        keep -= 1;
                    }
                    oversized |= keep != fragment.len();
                    text.push_str(&fragment[..keep]);
                }
                spool(&mut snapshot, fragment.as_bytes())
            };
            invalid |= feed_utf8(&mut carry, &buffer[..size], last, &mut feed).map_err(io)?;
            reader.consume(size + usize::from(separator.is_some()));
            match separator {
                Some(b'\r') if reader.fill_buf().map_err(io)?.first() == Some(&b'\n') => {
                    reader.consume(1);
                    endings |= 1;
                }
                Some(b'\r') => endings |= 2,
                Some(b'\n') => endings |= 4,
                _ => {}
            }
            if separator.is_some() {
                spool(&mut snapshot, b"\n").map_err(io)?;
            }
            if last {
                break;
            }
        }
        if capture {
            bytes = if oversized {
                MAX_READ_BYTES + 1
            } else {
                bytes + text.len() + 1
            };
            rows.push(Row {
                text,
                oversized,
                hash: String::new(),
            });
        }
        if anchors.front().is_some_and(|anchor| anchor.row + 1 == line)
            && let Some(anchor) = anchors.pop_front()
            && let Some(row) = rows.get_mut(anchor.row - offset)
        {
            row.hash = anchor.finish();
        }
        for anchor in &mut anchors {
            anchor.next_line();
        }
        total = line;
    }
    if let Some(anchor) = anchors.front()
        && anchor.row == total
        && let Some(row) = rows.get_mut(anchor.row - offset)
    {
        row.hash = anchor.finish();
    }

    let format = format_page(
        total,
        offset,
        limit,
        raw,
        |index| {
            rows.get(index + 1 - offset)
                .map_or(("", true), |row| (row.text.as_str(), row.oversized))
        },
        |index| {
            Ok(rows
                .get(index + 1 - offset)
                .map_or_else(String::new, |row| row.hash.clone()))
        },
    )
    .map_err(ReadRuntimeError::Hashline)?;
    let mut warnings = Vec::new();
    if invalid {
        warnings.push("Invalid UTF-8 was replaced with U+FFFD.".into());
    }
    if endings.count_ones() > 1 {
        warnings.push("Mixed line endings detected; preserving the first detected style.".into());
    }
    let snapshot = if let Some(mut snapshot) = snapshot {
        snapshot.file.flush().map_err(io)?;
        let file = snapshot
            .file
            .into_inner()
            .map_err(|error| io(error.into_error()))?;
        Some(SpooledSnapshot {
            file: file.into_temp_path(),
            bytes: snapshot.bytes,
            digest: snapshot.digest.finalize().into(),
        })
    } else {
        None
    };
    Ok(PagedRead {
        format,
        warnings,
        snapshot,
    })
}

/// Decode exactly as from_utf8_lossy, retaining an incomplete UTF-8 sequence
/// when a buffered chunk ends in the middle of it.
fn feed_utf8(
    carry: &mut Vec<u8>,
    mut bytes: &[u8],
    last: bool,
    feed: &mut impl FnMut(&str) -> io::Result<()>,
) -> io::Result<bool> {
    let mut invalid = false;
    if !carry.is_empty() {
        while let Err(error) = std::str::from_utf8(carry) {
            if error.error_len().is_some() || bytes.is_empty() {
                break;
            }
            carry.push(bytes[0]);
            bytes = &bytes[1..];
        }
        match std::str::from_utf8(carry) {
            Ok(text) => feed(text)?,
            Err(error) if error.error_len().is_none() && !last => return Ok(false),
            Err(error) => {
                // The byte that resolved an incomplete sequence may itself
                // begin the next character.
                let lost = error.error_len().unwrap_or(carry.len());
                feed("\u{fffd}")?;
                invalid = true;
                if lost < carry.len() {
                    let rest = &carry[lost..];
                    if let Ok(text) = std::str::from_utf8(rest) {
                        feed(text)?;
                    } else {
                        let mut pending = rest.to_vec();
                        invalid |= feed_utf8(&mut pending, bytes, last, feed)?;
                        *carry = pending;
                        return Ok(invalid);
                    }
                }
            }
        }
        carry.clear();
    }
    loop {
        match std::str::from_utf8(bytes) {
            Ok(text) => {
                feed(text)?;
                return Ok(invalid);
            }
            Err(error) => {
                let (valid, remainder) = bytes.split_at(error.valid_up_to());
                if let Ok(text) = std::str::from_utf8(valid) {
                    feed(text)?;
                }
                if let Some(size) = error.error_len() {
                    feed("\u{fffd}")?;
                    invalid = true;
                    bytes = &remainder[size..];
                } else {
                    if last {
                        feed("\u{fffd}")?;
                        invalid = true;
                    } else {
                        carry.extend_from_slice(remainder);
                    }
                    return Ok(invalid);
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn paged_read_matches_full_formatting_across_chunk_edges() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        // Split a multibyte code point across the reader boundary and hash
        // a small row whose preceding line is larger than the output budget.
        let mut input = vec![b'x'; 64 * 1024 - 4];
        input.extend_from_slice("é\r\nvisible\r\n\twide\u{2000}\nending\r".as_bytes());
        input.extend_from_slice(b"bad utf-8 \xF0\x90\x80z\nfinal");
        file.write_all(b"\xEF\xBB\xBF").unwrap();
        file.write_all(&input).unwrap();
        let full = hash::normalize_line_endings(&String::from_utf8_lossy(&input));
        for (offset, limit, raw) in [(1, 3, true), (1, 3, false), (2, 3, false), (4, 20, false)] {
            let page = read(
                file.path(),
                offset,
                limit,
                raw,
                &CancellationToken::new(),
                !raw,
            )
            .unwrap();
            assert_eq!(
                page.format,
                super::super::format_read(&full, offset, limit, raw).unwrap()
            );
            assert_eq!(page.warnings.len(), 2);
            if let Some(snapshot) = page.snapshot {
                assert_eq!(std::fs::read_to_string(snapshot.file).unwrap(), full);
            }
        }
    }
}
