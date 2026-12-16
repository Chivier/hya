//! Pin each native library by content digest across negotiated generations.
use super::failure::V3Failure;
use super::rpc::lock;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

/// Refcounted handle to a `dlopen`'d native ABI v3 shared library.
///
/// Libraries are loaded with `RTLD_NODELETE` by default because Rust/C++
/// `cdylib`s can register TLS destructors or background threads that make
/// `dlclose` unsound. Keeping an `Arc<NativeLibraryHandle>` inside each
/// `LoadedV3`'s `Lifecycle` guarantees that the library handle outlives every
/// generation's `Anchor`, `finish()` call, and slab/handle reclamation.
#[derive(Debug)]
pub(super) struct NativeLibraryHandle {
    handle: usize,
    _digest: [u8; 32],
    /// Optional staged temp path kept alive if a platform requires it.
    _staged: Option<tempfile::TempPath>,
}

impl PartialEq for NativeLibraryHandle {
    fn eq(&self, other: &Self) -> bool {
        self.handle == other.handle
    }
}
impl Eq for NativeLibraryHandle {}

impl NativeLibraryHandle {
    pub(super) fn raw(&self) -> usize {
        self.handle
    }
}

type LibraryInitLocks = HashMap<[u8; 32], Arc<Mutex<()>>>;

static LIBRARY_INIT_LOCKS: OnceLock<Mutex<LibraryInitLocks>> = OnceLock::new();
static LIBRARIES_V3: OnceLock<Mutex<HashMap<[u8; 32], Arc<NativeLibraryHandle>>>> = OnceLock::new();
pub(super) fn cached_handle(digest: [u8; 32]) -> Option<Arc<NativeLibraryHandle>> {
    lock(LIBRARIES_V3.get_or_init(Mutex::default))
        .get(&digest)
        .cloned()
}

pub(super) fn get_or_load_library(
    digest: [u8; 32],
    cold_load: impl FnOnce() -> Result<usize, V3Failure>,
) -> Result<Arc<NativeLibraryHandle>, V3Failure> {
    if let Some(handle) = cached_handle(digest) {
        return Ok(handle);
    }
    let init_locks = LIBRARY_INIT_LOCKS.get_or_init(Mutex::default);
    let init = Arc::clone(lock(init_locks).entry(digest).or_default());
    let result = {
        let _guard = lock(&init);
        match cached_handle(digest) {
            Some(handle) => Ok(handle),
            None => cold_load().map(|raw| {
                let handle = Arc::new(NativeLibraryHandle {
                    handle: raw,
                    _digest: digest,
                    _staged: None,
                });
                lock(LIBRARIES_V3.get_or_init(Mutex::default)).insert(digest, Arc::clone(&handle));
                handle
            }),
        }
    };
    let mut locks = lock(init_locks);
    // Only retire the lock when no other caller holds a reference to it.
    if Arc::strong_count(&init) == 2 {
        locks.remove(&digest);
    }
    drop(init);
    result
}
