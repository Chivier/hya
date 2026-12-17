//! Test-only commit timing and WAL sampling for the local SQLite writer.
use std::cell::RefCell;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::time::Instant;

thread_local! {
    pub(super) static COMMITS: RefCell<Option<Vec<Commit>>> = const { RefCell::new(None) };
}

#[derive(Clone, Copy)]
pub(super) struct Commit {
    pub(super) seconds: f64,
    pub(super) writer_seconds: f64,
    pub(super) wal_pages: i32,
    pub(super) checkpoint: bool,
}

static WAL_PAGES: AtomicI32 = AtomicI32::new(0);
static CHECKPOINT_NS: AtomicU64 = AtomicU64::new(0);
pub(super) static CHECKPOINT_LIMIT: AtomicI32 = AtomicI32::new(0);

pub(super) unsafe extern "C" fn wal_probe(
    _: *mut std::ffi::c_void,
    db: *mut libsqlite3_sys::sqlite3,
    name: *const std::ffi::c_char,
    pages: i32,
) -> i32 {
    WAL_PAGES.store(pages, Ordering::Relaxed);
    let limit = CHECKPOINT_LIMIT.load(Ordering::Relaxed);
    if limit > 0 && pages >= limit {
        let start = Instant::now();
        // SQLite's default autocheckpoint uses PASSIVE on the committing database.
        unsafe {
            libsqlite3_sys::sqlite3_wal_checkpoint_v2(
                db,
                name,
                libsqlite3_sys::SQLITE_CHECKPOINT_PASSIVE,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
        }
        CHECKPOINT_NS.store(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
    libsqlite3_sys::SQLITE_OK
}

pub(super) fn record_commit(writer: Instant, commit: Instant) {
    let end = Instant::now();
    COMMITS.with_borrow_mut(|rows| {
        if let Some(rows) = rows {
            rows.push(Commit {
                seconds: (end - commit).as_secs_f64(),
                writer_seconds: (end - writer).as_secs_f64(),
                wal_pages: WAL_PAGES.swap(0, Ordering::Relaxed),
                checkpoint: CHECKPOINT_NS.swap(0, Ordering::Relaxed) != 0,
            });
        }
    });
}
