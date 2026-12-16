//! Bounded-memory decoding for canonical catalogs with one embedded native library.
use super::{
    BundleWithoutDigest, PreparedCatalog, all_resources, native_library_identity,
    parse_prepared_bundle, validate_decoded_catalog,
};
use base64::Engine as _;
use ring::digest::{Context, SHA256};
use std::io::Read;
use std::sync::Arc;

// A native catalog has three independent digests. The outer digest covers the
// exact stored bytes. These two cover the decoded library and BundleWithoutDigest.
pub(super) struct Digests {
    pub(super) index: usize,
    pub(super) content: String,
    pub(super) bundle: String,
}

const KEY: &str = r#""binary_base64":""#;
const BLOCK: usize = 64 * 1024;

/// A verifier compares the original package bytes with the snapshot being decoded.
/// The decoder is consumed once and cannot outlive that snapshot.
pub trait NativeArchive {
    fn verify(
        self,
        prepared_len: usize,
        library: &str,
        decode: impl FnOnce(&mut dyn Read) -> Option<PreparedCatalog>,
    ) -> Option<PreparedCatalog>;
}

impl PreparedCatalog {
    /// Read metadata without retaining the embedded binary. The callback must
    /// fill each requested range from the same snapshot. A miss (including any
    /// irregular encoding) requires normal decoding for precise diagnostics.
    /// For an external signed archive, the caller verifies the signature on
    /// the supplied SHA. Check its contents against this same database snapshot.
    /// Only use the stripped result after verifying the extracted library.
    pub fn try_decode_native_metadata(
        len: usize,
        expected_digest: &str,
        archive: Option<impl NativeArchive>,
        mut read: impl FnMut(usize, &mut [u8]) -> bool,
    ) -> Option<Self> {
        // Only admit a payload spanning both small windows. Find its bounds
        // before parsing so even multi-MiB strings never reach the JSON parser.
        let mut buf = vec![0; BLOCK];
        if len <= 2 * BLOCK || !read(0, &mut buf) {
            return None;
        }
        let start = std::str::from_utf8(&buf).ok()?.find(KEY)? + KEY.len();
        let mut envelope = Vec::from(&buf[..start]);
        if !read(len - BLOCK, &mut buf) {
            return None;
        }
        let end = len - BLOCK + buf.iter().position(|&b| b == b'"')?;
        if !(end - start).is_multiple_of(4) {
            return None;
        }
        envelope.extend_from_slice(&buf[end + BLOCK - len..]);
        let bundle = parse_prepared_bundle(&envelope).ok()?;
        let (path, _) = native_library_identity(&bundle)?;
        let index = bundle
            .extensions
            .iter()
            .position(|r| r.source_path == path)?;
        // Each serialization must have exactly one unambiguous insertion
        // point. No other JSON field may have been removed by the split.
        if bundle.extensions[index].binary_base64.as_deref() != Some("")
            || all_resources(&bundle)
                .filter(|r| r.binary_base64.is_some())
                .count()
                != 1
            || std::str::from_utf8(&envelope).ok()?.matches(KEY).count() != 1
            || serde_json::to_vec(&bundle).ok()? != envelope
        {
            return None;
        }
        let compact = serde_json::to_string(&BundleWithoutDigest(&bundle)).ok()?;
        let (prefix, suffix) = compact.split_once(KEY)?;
        if !suffix.starts_with('"') || suffix.contains(KEY) {
            return None;
        }

        let library = path.to_owned();
        // Compare the archive while hashing the stored payload. SQLite only
        // needs to traverse each overflow chain once for the payload itself.
        let decode = |mut packed: Option<&mut dyn Read>| {
            let mut other = packed.as_ref().map(|_| vec![0; BLOCK]);
            let mut compare = |bytes: &[u8]| {
                if let (Some(input), Some(buf)) = (packed.as_mut(), other.as_mut()) {
                    let buf = buf.get_mut(..bytes.len())?;
                    input.read_exact(buf).ok()?;
                    if buf != bytes {
                        return None;
                    }
                }
                Some(())
            };
            compare(&envelope[..start])?;
            let mut raw = Context::new(&SHA256);
            let mut inner = Context::new(&SHA256);
            let mut content = Context::new(&SHA256);
            raw.update(&envelope[..start]);
            inner.update(prefix.as_bytes());
            inner.update(KEY.as_bytes());
            let mut decoded = vec![0; BLOCK / 4 * 3];
            for offset in (start..end).step_by(BLOCK) {
                let chunk = &mut buf[..(end - offset).min(BLOCK)];
                if !read(offset, chunk) {
                    return None;
                }
                // STANDARD accepts only unescaped JSON-safe characters. Reject
                // padding in any chunk other than the final one.
                let n = base64::engine::general_purpose::STANDARD
                    .decode_slice(&*chunk, &mut decoded)
                    .ok()?;
                if offset + chunk.len() < end && n != decoded.len() {
                    return None;
                }
                compare(chunk)?;
                raw.update(&*chunk);
                inner.update(&*chunk);
                content.update(&decoded[..n]);
            }
            compare(&envelope[start..])?;
            raw.update(&envelope[start..]);
            if hex::encode(raw.finish()) != expected_digest {
                return None;
            }
            inner.update(suffix.as_bytes());
            let digests = Digests {
                index,
                content: hex::encode(content.finish()),
                bundle: hex::encode(inner.finish()),
            };
            let mut result = validate_decoded_catalog(
                bundle,
                Vec::new(),
                expected_digest.to_owned(),
                Some(digests),
            )
            .ok()?;
            Arc::get_mut(&mut result.bundle)?.extensions[index].binary_base64 = None;
            Some(result)
        };
        match archive {
            Some(archive) => archive.verify(len, &library, |input| decode(Some(input))),
            None => decode(None),
        }
    }
}
