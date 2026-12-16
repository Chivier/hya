//! Incremental BLOB reads inside the registry's existing read transaction.
//! A SQLx row would materialize the whole value before we can validate it.

use libsqlite3_sys as sqlite;
use sqlx::sqlite::LockedSqliteHandle;
use std::sync::Mutex;

type Connection<'a> = Mutex<LockedSqliteHandle<'a>>;

// Each worker owns its blob. Serialize *all* SQLite calls on the shared
// connection, including finalization, while hashing outside the lock.
pub(super) struct Blob<'a, 'db> {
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

impl<'a, 'db> Blob<'a, 'db> {
    pub(super) fn open(db: &'a Connection<'db>, rowid: i64, len: i64) -> Option<(usize, Self)> {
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
        Some((usize::try_from(len).ok()?, blob))
    }
    pub(super) fn read(&self, offset: usize, buf: &mut [u8]) -> bool {
        let Ok(_guard) = self.db.lock() else {
            return false;
        };
        let (Ok(offset), Ok(size)) = (i32::try_from(offset), i32::try_from(buf.len())) else {
            return false;
        };
        // SAFETY: the live blob belongs to this locked connection, and buf
        // has exactly size writable bytes. SQLite checks the range in the row.
        unsafe {
            sqlite::sqlite3_blob_read(self.raw, buf.as_mut_ptr().cast(), size, offset)
                == sqlite::SQLITE_OK
        }
    }
}
