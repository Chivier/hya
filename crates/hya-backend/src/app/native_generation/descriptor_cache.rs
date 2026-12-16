//! Cache negotiated descriptors without retaining a live host.
use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use crate::bundle::Bundle;
use crate::tool_loader::ABI_VERSION_V3;
use hya_native_v3_wire::{
    ffi::ENCODING_PROTOBUF,
    rpc::{Packet, decode_message},
    wire::handshake::DescribeResponse,
};
use serde::{Deserialize, Serialize};

use crate::app::lock_unpoison as lock;

const CACHE_FILE: &str = "native-v3-descriptors-v1.bin";
const MAX_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
struct CacheKey {
    prepared_digest: String,
    library_sha256: String,
    official: bool,
}
#[derive(Clone, Serialize, Deserialize)]
struct StoredEntry {
    describe_pb: Vec<u8>,
    granted_interfaces: Vec<u32>,
}
#[derive(Serialize, Deserialize)]
struct DiskFile {
    version: u32,
    abi: u32,
    hya_version: String,
    entries: Vec<(CacheKey, StoredEntry)>,
}

#[derive(Clone)]
pub(crate) struct CachedDescriptor {
    pub(crate) description: Arc<DescribeResponse>,
    pub(crate) granted_interfaces: Vec<u32>,
}
pub(crate) struct PendingDescriptor {
    key: CacheKey,
    entry: StoredEntry,
}
type CacheMap = BTreeMap<CacheKey, StoredEntry>;
struct CacheState {
    path: Option<PathBuf>,
    entries: CacheMap,
}

static CACHE: Mutex<CacheState> = Mutex::new(CacheState {
    path: None,
    entries: BTreeMap::new(),
});
static WRITE_LOCK: Mutex<()> = Mutex::new(());
static WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

fn cache_path() -> Option<PathBuf> {
    (!std::env::var_os("HYA_DISABLE_NATIVE_DESCRIPTOR_CACHE").is_some_and(|v| v == "1"))
        .then(|| crate::version::paths::cache_dir().map(|d| d.join(CACHE_FILE)))
        .flatten()
}

fn bundle_key(bundle: &Bundle, official: bool) -> Option<CacheKey> {
    let rt = bundle.runtime()?;
    let lib = rt.library.as_deref()?;
    let res = bundle.extensions().iter().find(|r| r.source_path == lib)?;
    let sha = rt
        .native_artifact
        .as_ref()
        .map_or(res.digest.as_str(), |a| a.library_sha256.as_str());
    Some(CacheKey {
        prepared_digest: bundle.digest().to_owned(),
        library_sha256: sha.to_ascii_lowercase(),
        official,
    })
}

fn encode_file(entries: &CacheMap) -> Option<Vec<u8>> {
    let f = DiskFile {
        version: 2,
        abi: ABI_VERSION_V3,
        hya_version: crate::version::VERSION.into(),
        entries: entries
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    };
    serde_json::to_vec(&f).ok().filter(|b| b.len() <= MAX_BYTES)
}

fn decode_file(bytes: &[u8]) -> Option<CacheMap> {
    let f: DiskFile = serde_json::from_slice(bytes).ok()?;
    (f.version == 2 && f.abi == ABI_VERSION_V3 && f.hya_version == crate::version::VERSION)
        .then(|| f.entries.into_iter().collect())
}

fn ensure_loaded(state: &mut CacheState, path: &Path) {
    if state.path.as_deref() != Some(path) {
        state.path = Some(path.to_path_buf());
        state.entries = std::fs::metadata(path)
            .ok()
            .filter(|m| m.is_file() && m.len() <= MAX_BYTES as u64)
            .and_then(|_| std::fs::read(path).ok())
            .and_then(|b| decode_file(&b))
            .unwrap_or_default();
    }
}

pub(crate) fn lookup(bundle: &Bundle, official: bool) -> Option<CachedDescriptor> {
    let (path, key) = (cache_path()?, bundle_key(bundle, official)?);
    let stored = {
        let mut s = lock(&CACHE);
        ensure_loaded(&mut s, &path);
        s.entries.get(&key).cloned()?
    };
    Some(CachedDescriptor {
        description: Arc::new(decode_message(&stored.describe_pb, ENCODING_PROTOBUF).ok()?),
        granted_interfaces: stored.granted_interfaces,
    })
}

pub(crate) fn prepare_entry(
    bundle: &Bundle,
    official: bool,
    desc: &DescribeResponse,
    granted_interfaces: Vec<u32>,
) -> Option<PendingDescriptor> {
    let key = bundle_key(bundle, official)?;
    let describe_pb = Packet::<_, ()>::new(desc.clone())
        .encode(ENCODING_PROTOBUF)
        .ok()?
        .message;
    Some(PendingDescriptor {
        key,
        entry: StoredEntry {
            describe_pb,
            granted_interfaces,
        },
    })
}

pub(crate) fn store_batch(entries: Vec<PendingDescriptor>) {
    if entries.is_empty() {
        return;
    }
    let Some(path) = cache_path() else { return };
    let (seq, snap) = {
        let mut s = lock(&CACHE);
        ensure_loaded(&mut s, &path);
        let mut changed = false;
        for p in entries {
            if s.entries.get(&p.key).is_none_or(|e| {
                e.describe_pb != p.entry.describe_pb
                    || e.granted_interfaces != p.entry.granted_interfaces
            }) {
                s.entries.insert(p.key, p.entry);
                changed = true;
            }
        }
        if !changed {
            return;
        }
        (
            WRITE_SEQ.fetch_add(1, Ordering::AcqRel) + 1,
            encode_file(&s.entries),
        )
    };
    let Some(bytes) = snap else { return };
    let flush = move || {
        let _g = lock(&WRITE_LOCK);
        if WRITE_SEQ.load(Ordering::Acquire) == seq {
            use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
            static NEXT: AtomicU64 = AtomicU64::new(0);
            if let Some(p) = path.parent() {
                let _ = std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(p);
            }
            let tmp = path.with_file_name(format!(
                ".{CACHE_FILE}.{}.{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let ok = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)
                .and_then(|mut f| f.write_all(&bytes))
                .and_then(|()| std::fs::rename(&tmp, &path));
            if ok.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    };
    if let Ok(h) = tokio::runtime::Handle::try_current() {
        h.spawn_blocking(flush);
    } else {
        flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn round_trips_descriptor_cache_and_rejects_corrupt_bytes() -> anyhow::Result<()> {
        let desc = DescribeResponse {
            bundle_id: "acme/provider".into(),
            bundle_version: "1.0.0".into(),
            ..Default::default()
        };
        let enc = Packet::<_, ()>::new(desc)
            .encode(ENCODING_PROTOBUF)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let key = CacheKey {
            prepared_digest: "a".repeat(64),
            library_sha256: "b".repeat(64),
            official: true,
        };
        let entries = BTreeMap::from([(
            key.clone(),
            StoredEntry {
                describe_pb: enc.message,
                granted_interfaces: vec![1, 2, 3],
            },
        )]);
        let bytes = encode_file(&entries).ok_or_else(|| anyhow::anyhow!("encode failed"))?;
        let dec = decode_file(&bytes).ok_or_else(|| anyhow::anyhow!("decode failed"))?;
        let st = dec.get(&key).ok_or_else(|| anyhow::anyhow!("missing"))?;
        let rt: DescribeResponse = decode_message(&st.describe_pb, ENCODING_PROTOBUF)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        assert_eq!(
            (rt.bundle_id.as_str(), st.granted_interfaces.as_slice()),
            ("acme/provider", &[1, 2, 3][..])
        );
        assert!(decode_file(&bytes[..bytes.len() - 1]).is_none());
        Ok(())
    }
}
