//! Incremental BLOB reads inside the registry's existing read transaction.
//! A SQLx row would materialize the whole value before we can validate it.

use super::{BundleRegistryRecord, PreparedCatalog, TrustTier, archive_path_in, open_archive};
use libsqlite3_sys as sqlite;
use sqlx::sqlite::LockedSqliteHandle;
use std::path::Path;
use std::sync::Mutex;

type Connection<'a> = Mutex<LockedSqliteHandle<'a>>;

// Each worker owns its blob. Serialize *all* SQLite calls on the shared
// connection, including finalization, while hashing outside the lock.
struct Blob<'a, 'db> {
    db: &'a Connection<'db>,
    raw: *mut sqlite::sqlite3_blob,
}

impl Drop for Blob<'_, '_> {
    fn drop(&mut self) {
        let _guard = self
            .db
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: opened successfully, read-only, closed exactly once before
        // the borrowed connection can be released back to its SQLx worker.
        unsafe { sqlite::sqlite3_blob_close(self.raw) };
    }
}

pub(super) fn decode(
    db: &Connection<'_>,
    rowid: i64,
    len: i64,
    record: &BundleRegistryRecord,
    archive_dir: Option<&Path>,
    verify_signature: impl FnOnce([u8; 32], &str) -> bool,
) -> Option<PreparedCatalog> {
    let len = i32::try_from(len).ok()?;
    let mut raw = std::ptr::null_mut();
    {
        let mut guard = db.lock().ok()?;
        // SAFETY: the locked SQLx handle excludes the background worker and
        // the three SQL identifiers are static NUL-terminated strings.
        let rc = unsafe {
            sqlite::sqlite3_blob_open(
                guard.as_raw_handle().as_ptr(),
                c"main".as_ptr(),
                c"installed_bundle".as_ptr(),
                c"prepared_bytes".as_ptr(),
                rowid,
                0,
                &mut raw,
            )
        };
        if rc != sqlite::SQLITE_OK {
            return None;
        }
    }
    let blob = Blob { db, raw };
    let len = usize::try_from(len).ok()?;
    let read = |offset: usize, buf: &mut [u8]| {
        let Ok(_guard) = db.lock() else { return false };
        let (Ok(offset), Ok(size)) = (i32::try_from(offset), i32::try_from(buf.len())) else {
            return false;
        };
        // SAFETY: the live blob belongs to this locked connection, and buf
        // has exactly size writable bytes. SQLite checks the range in the row.
        unsafe {
            sqlite::sqlite3_blob_read(blob.raw, buf.as_mut_ptr().cast(), size, offset)
                == sqlite::SQLITE_OK
        }
    };
    // Verify the signature before reading the external archive. A database
    // label alone cannot grant official trust. On any miss the ordinary
    // verifier decides, including whether trust needs to be downgraded.
    let archive = if record.trust_tier == TrustTier::Official {
        let sha = record.archive_sha256.as_ref()?;
        if &record.source_digest != sha
            || !verify_signature(*sha, record.sigstore_bundle_json.as_deref()?)
        {
            return None;
        }
        let (file, _) = open_archive(&archive_path_in(archive_dir?, sha)).ok()?;
        Some((file, sha))
    } else {
        None
    };
    let mut catalog =
        PreparedCatalog::try_decode_native_metadata(len, &record.prepared_digest, archive, read)?;
    if record.trust_tier == TrustTier::Official {
        catalog.set_verified_trust(TrustTier::Official);
    }
    Some(catalog)
}
