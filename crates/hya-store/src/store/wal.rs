//! Off-path WAL maintenance for the single file-store writer.

use crate::store::error::sqlite;
use std::ffi::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use libsqlite3_sys as ffi;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection};
use sqlx::{ConnectOptions as _, Connection as _};
use tokio::sync::{Mutex, Notify};

use crate::store::StoreError;

pub(super) const DEFAULT_CEILING: u64 = 256 * 1024 * 1024;
const PASSIVE_BYTES: u64 = 32 * 1024 * 1024;
// A private extended FULL code distinguishes our limit from a full disk.
const WAL_FULL: c_int = ffi::SQLITE_FULL | (1 << 8);

pub(super) fn hit_ceiling(error: &StoreError) -> bool {
    matches!(error, StoreError::Sqlite(error)
        if error.source.downcast_ref::<sqlx::Error>().and_then(sqlx::Error::as_database_error).and_then(|db| db.code())
            .is_some_and(|code| code.parse() == Ok(WAL_FULL)))
}

pub(super) struct WalProgress {
    ceiling: u64,
    bytes: AtomicU64,
    pressure: AtomicBool,
    wake: Notify,
}

impl WalProgress {
    pub(super) fn new(ceiling: u64) -> Self {
        Self {
            ceiling,
            bytes: AtomicU64::new(0),
            pressure: AtomicBool::new(false),
            wake: Notify::new(),
        }
    }

    fn passive_interval(&self) -> u64 {
        PASSIVE_BYTES.min(self.ceiling / 8)
    }

    pub(super) fn writer_options(
        &self,
        options: SqliteConnectOptions,
    ) -> Result<SqliteConnectOptions, StoreError> {
        Ok(options
            .vfs(capped_vfs(self.ceiling)?)
            .pragma("wal_autocheckpoint", "0")
            .pragma("journal_size_limit", (self.ceiling / 4).to_string()))
    }

    pub(super) async fn install(
        self: Arc<Self>,
        conn: &mut SqliteConnection,
    ) -> Result<(), sqlx::Error> {
        let page_size: u64 = sqlx::query_scalar::<_, i64>("PRAGMA page_size")
            .fetch_one(&mut *conn)
            .await? as u64;
        // Open the pager's WAL file before attaching its pressure signal.
        sqlx::query("SELECT 1 FROM sqlite_schema LIMIT 1")
            .execute(&mut *conn)
            .await?;
        let mut handle = conn.lock_handle().await?;
        let db = handle.as_raw_handle().as_ptr();
        let mut file: *mut ffi::sqlite3_file = std::ptr::null_mut();
        // The locked connection owns the file for the duration of this call.
        unsafe {
            let rc = ffi::sqlite3_file_control(
                db,
                c"main".as_ptr(),
                ffi::SQLITE_FCNTL_JOURNAL_POINTER,
                (&raw mut file).cast(),
            );
            if rc != ffi::SQLITE_OK
                || file.is_null()
                || (*file).pMethods.is_null()
                || !(*(*file).pMethods).xWrite.is_some_and(|write| {
                    std::ptr::fn_addr_eq(write, write_wal as unsafe extern "C" fn(_, _, _, _) -> _)
                })
            {
                return Err(sqlx::Error::Protocol(
                    "cannot attach WAL pressure signal".into(),
                ));
            }
            (*(*file).pMethods.cast_mut().cast::<CappedFile>()).progress = Some(Arc::clone(&self));
        }
        let hook = Box::new(CommitHook {
            progress: self,
            frame_size: page_size + 24,
            last_signal: 0,
        });
        let hook = Box::into_raw(hook).cast();
        // SQLite owns the context through the function destructor, including if
        // registration fails. The function is private and has no SQL behavior.
        let rc = unsafe {
            ffi::sqlite3_create_function_v2(
                db,
                c"hya_wal_hook_context".as_ptr(),
                0,
                ffi::SQLITE_UTF8,
                hook,
                Some(hook_context),
                None,
                None,
                Some(drop_hook),
            )
        };
        if rc != ffi::SQLITE_OK {
            return Err(sqlx::Error::Protocol(format!(
                "register WAL hook context: SQLite code {rc}"
            )));
        }
        // The worker is paused by lock_handle, and the context lives until SQLite closes.
        unsafe { ffi::sqlite3_wal_hook(db, Some(committed), hook) };
        Ok(())
    }
}

struct CommitHook {
    progress: Arc<WalProgress>,
    frame_size: u64,
    last_signal: u64,
}

unsafe extern "C" fn hook_context(
    _context: *mut ffi::sqlite3_context,
    _argc: c_int,
    _argv: *mut *mut ffi::sqlite3_value,
) {
}

unsafe extern "C" fn drop_hook(context: *mut c_void) {
    // SQLite calls the registered destructor exactly once.
    drop(unsafe { Box::from_raw(context.cast::<CommitHook>()) });
}

unsafe extern "C" fn committed(
    context: *mut c_void,
    _db: *mut ffi::sqlite3,
    _schema: *const c_char,
    frames: c_int,
) -> c_int {
    // SQLite serializes the callback on this connection.
    let hook = unsafe { &mut *context.cast::<CommitHook>() };
    let bytes = 32 + frames as u64 * hook.frame_size;
    let previous = hook.progress.bytes.swap(bytes, Ordering::Relaxed);
    if previous == 0 || bytes < previous {
        hook.last_signal = 0;
    }
    let interval = hook.progress.passive_interval();
    if bytes >= hook.last_signal + interval {
        hook.last_signal = bytes;
        hook.progress.wake.notify_one();
    }
    ffi::SQLITE_OK
}

pub(super) struct WalCheckpointer {
    progress: Arc<WalProgress>,
    options: SqliteConnectOptions,
    conn: Mutex<Option<SqliteConnection>>,
    /// Set under the `conn` lock by [`Self::stop_and_close`]; once set, no
    /// path reopens the dedicated connection, so a draining predecessor
    /// retains zero read-write SQLite connections after writer handoff.
    closed: AtomicBool,
    stop: Notify,
    checkpoint_timeout: Duration,
}

impl WalCheckpointer {
    /// Defer opening the dedicated checkpointer connection until the first
    /// checkpoint actually runs, keeping startup off a second SQLite worker.
    pub(super) fn lazy(
        options: SqliteConnectOptions,
        progress: Arc<WalProgress>,
        checkpoint_timeout: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            progress,
            options: options
                .busy_timeout(Duration::ZERO)
                .pragma("wal_autocheckpoint", "0"),
            conn: Mutex::new(None),
            closed: AtomicBool::new(false),
            stop: Notify::new(),
            checkpoint_timeout,
        })
    }

    // The caller holds the `conn` lock through `slot`, ordering this load
    // against the close in `stop_and_close`.
    async fn connect_if_needed<'a>(
        &self,
        slot: &'a mut Option<SqliteConnection>,
    ) -> Result<&'a mut SqliteConnection, StoreError> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(sqlite(sqlx::Error::PoolClosed));
        }
        if slot.is_none() {
            let mut conn = self.options.connect().await.map_err(sqlite)?;
            sqlx::query("SELECT 1 FROM sqlite_schema LIMIT 1")
                .execute(&mut conn)
                .await
                .map_err(sqlite)?;
            *slot = Some(conn);
        }
        match slot.as_mut() {
            Some(conn) => Ok(conn),
            None => unreachable!("checkpointer connection initialized above"),
        }
    }

    // Opening is still exclusive within the store, before the worker starts.
    pub(super) async fn initialize(&self, existing_bytes: u64) -> Result<(), StoreError> {
        self.progress
            .bytes
            .fetch_max(existing_bytes, Ordering::Relaxed);
        if existing_bytes >= self.progress.ceiling {
            self.prepare_write(true).await?;
        } else if existing_bytes >= self.progress.passive_interval() {
            self.progress.wake.notify_one();
        }
        Ok(())
    }

    // Suppress best-effort spill writes while the WAL approaches its cap.
    pub(super) fn needs_truncate(&self) -> bool {
        self.progress.pressure.load(Ordering::Relaxed)
            || self.progress.bytes.load(Ordering::Relaxed) >= self.progress.ceiling * 3 / 4
    }

    pub(super) fn ceiling(&self) -> u64 {
        self.progress.ceiling
    }

    // The caller holds the sole writer checkout, with no SQLite write tx active.
    pub(super) async fn prepare_write(&self, force: bool) -> Result<(), StoreError> {
        // PASSIVE and SQLite's automatic WAL reuse handle the soft limit.
        // Wait for readers only after a write has hit the physical cap.
        if !force && !self.progress.pressure.load(Ordering::Relaxed) {
            return Ok(());
        }
        let deadline = tokio::time::Instant::now() + self.checkpoint_timeout;
        loop {
            let busy = {
                let mut slot = self.conn.lock().await;
                let conn = self.connect_if_needed(&mut slot).await?;
                let (busy, _, _): (i64, i64, i64) =
                    sqlx::query_as("PRAGMA main.wal_checkpoint(TRUNCATE)")
                        .fetch_one(&mut *conn)
                        .await
                        .map_err(sqlite)?;
                busy
            };
            if busy == 0 {
                self.progress.bytes.store(0, Ordering::Relaxed);
                self.progress.pressure.store(false, Ordering::Relaxed);
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(StoreError::StorageTimeout {
                    operation: "wal_checkpoint",
                    timeout: self.checkpoint_timeout,
                });
            }
            // Leave SQLite's checkpoint and writer locks free while readers drain.
            tokio::time::sleep(remaining.min(Duration::from_millis(25))).await;
        }
    }

    /// Best-effort, non-blocking `PRAGMA main.wal_checkpoint(TRUNCATE)`.
    ///
    /// The dedicated connection runs with `busy_timeout = 0`, so a reader
    /// holding an old snapshot (or a concurrent checkpoint) makes this a
    /// no-op instead of a stall: failures are non-fatal and never retried.
    pub(super) async fn try_truncate(&self) {
        let mut slot = self.conn.lock().await;
        let result = async {
            let conn = self.connect_if_needed(&mut slot).await?;
            let (busy, _, _): (i64, i64, i64) =
                sqlx::query_as("PRAGMA main.wal_checkpoint(TRUNCATE)")
                    .fetch_one(&mut *conn)
                    .await
                    .map_err(sqlite)?;
            Ok::<i64, StoreError>(busy)
        }
        .await;
        match result {
            Ok(0) => {
                self.progress.bytes.store(0, Ordering::Relaxed);
                self.progress.pressure.store(false, Ordering::Relaxed);
            }
            Ok(_) => {}
            Err(error) => tracing::debug!(%error, "best-effort WAL truncate skipped"),
        }
    }

    /// Stop the background checkpoint task and close the dedicated SQLite
    /// connection for good, so a draining predecessor holds no read-write
    /// connection after writer handoff. Later checkpoint attempts are no-ops.
    pub(super) async fn stop_and_close(&self) {
        self.stop.notify_one();
        // Mark closed under the lock so no concurrent caller reopens the
        // connection between the take and the close.
        let conn = {
            let mut slot = self.conn.lock().await;
            self.closed.store(true, Ordering::Relaxed);
            slot.take()
        };
        if let Some(conn) = conn
            && let Err(error) = conn.close().await
        {
            tracing::debug!(%error, "close WAL checkpointer connection failed");
        }
    }

    pub(super) fn start(self: &Arc<Self>) {
        let wal = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = wal.stop.notified() => break,
                    _ = wal.progress.wake.notified() => {}
                }
                let mut slot = wal.conn.lock().await;
                match wal.connect_if_needed(&mut slot).await {
                    Ok(conn) => {
                        if let Err(error) = sqlx::query("PRAGMA main.wal_checkpoint(PASSIVE)")
                            .execute(&mut *conn)
                            .await
                        {
                            tracing::warn!(%error, "WAL checkpoint failed");
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "open WAL checkpointer failed");
                    }
                }
            }
        });
    }

    pub(super) fn stop(&self) {
        self.stop.notify_one();
    }
}

// SQLite permits spilling frames even before COMMIT, including a single
// transaction larger than the WAL budget. Check the byte end at xWrite so
// neither case can overrun the limit when a reader pins the log.
#[repr(C)]
struct CappedVfs {
    methods: ffi::sqlite3_vfs,
    parent: *mut ffi::sqlite3_vfs,
    ceiling: u64,
}

#[repr(C)]
struct CappedFile {
    methods: ffi::sqlite3_io_methods,
    parent: *const ffi::sqlite3_io_methods,
    ceiling: u64,
    progress: Option<Arc<WalProgress>>,
}

fn capped_vfs(ceiling: u64) -> Result<&'static str, StoreError> {
    static DEFAULT: OnceLock<c_int> = OnceLock::new();
    #[cfg(test)]
    static TEST: OnceLock<c_int> = OnceLock::new();
    #[cfg(test)]
    if ceiling == TEST_CEILING {
        return register_vfs(&TEST, c"hya-wal-test", ceiling);
    }
    assert_eq!(ceiling, DEFAULT_CEILING);
    register_vfs(&DEFAULT, c"hya-wal", ceiling)
}

fn register_vfs(
    registered: &OnceLock<c_int>,
    name: &'static std::ffi::CStr,
    ceiling: u64,
) -> Result<&'static str, StoreError> {
    let rc = *registered.get_or_init(|| {
        // SQLite owns the default VFS. Keep our registered copy alive for the
        // process and leave the original as the default for other clients.
        unsafe {
            let parent = ffi::sqlite3_vfs_find(std::ptr::null());
            let Some(base) = parent.as_ref() else {
                return ffi::SQLITE_NOTFOUND;
            };
            let mut methods = *base;
            methods.zName = name.as_ptr();
            methods.pNext = std::ptr::null_mut();
            methods.xOpen = Some(open_file);
            let vfs = Box::new(CappedVfs {
                methods,
                parent,
                ceiling,
            });
            let raw = Box::into_raw(vfs);
            let rc = ffi::sqlite3_vfs_register(raw.cast(), 0);
            if rc != ffi::SQLITE_OK {
                drop(Box::from_raw(raw));
            }
            rc
        }
    });
    if rc != ffi::SQLITE_OK {
        return Err(sqlite(sqlx::Error::Protocol(format!(
            "register WAL VFS: SQLite code {rc}"
        ))));
    }
    name.to_str().map_err(|error| {
        sqlite(sqlx::Error::Protocol(format!(
            "invalid WAL VFS name: {error}"
        )))
    })
}

unsafe extern "C" fn open_file(
    vfs: *mut ffi::sqlite3_vfs,
    path: *const c_char,
    file: *mut ffi::sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    // SQLite supplies its live file buffer; the parent initializes it in place.
    unsafe {
        let vfs = &*vfs.cast::<CappedVfs>();
        let Some(open) = (*vfs.parent).xOpen else {
            return ffi::SQLITE_CANTOPEN;
        };
        let rc = open(vfs.parent, path, file, flags, out_flags);
        if rc == ffi::SQLITE_OK && flags & ffi::SQLITE_OPEN_WAL != 0 {
            let parent = (*file).pMethods;
            let mut methods = *parent;
            methods.xClose = Some(close_wal);
            methods.xWrite = Some(write_wal);
            (*file).pMethods = Box::into_raw(Box::new(CappedFile {
                methods,
                parent,
                ceiling: vfs.ceiling,
                progress: None,
            }))
            .cast();
        }
        rc
    }
}

unsafe extern "C" fn close_wal(file: *mut ffi::sqlite3_file) -> c_int {
    // Restore the parent table before delegating the file close.
    unsafe {
        let cap = Box::from_raw((*file).pMethods.cast_mut().cast::<CappedFile>());
        (*file).pMethods = cap.parent;
        (*cap.parent)
            .xClose
            .map_or(ffi::SQLITE_IOERR_CLOSE, |close| close(file))
    }
}

unsafe extern "C" fn write_wal(
    file: *mut ffi::sqlite3_file,
    data: *const c_void,
    len: c_int,
    offset: i64,
) -> c_int {
    // SQLite invokes this only for WAL files opened by open_file.
    unsafe {
        let cap = &*(*file).pMethods.cast::<CappedFile>();
        if offset as u64 + len as u64 >= cap.ceiling {
            // The caller may execute arbitrary SQL through a raw transaction.
            // Record spill and COMMIT failures before SQLx returns the error.
            if let Some(progress) = &cap.progress {
                progress.pressure.store(true, Ordering::Relaxed);
            }
            return WAL_FULL;
        }
        (*cap.parent)
            .xWrite
            .map_or(ffi::SQLITE_IOERR_WRITE, |write| {
                write(file, data, len, offset)
            })
    }
}

#[cfg(test)]
pub(super) const TEST_CEILING: u64 = 512 * 1024;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn soft_pressure_does_not_open_a_writer_side_checkpoint() -> Result<(), StoreError> {
        let progress = Arc::new(WalProgress::new(TEST_CEILING));
        progress
            .bytes
            .store(TEST_CEILING * 3 / 4, Ordering::Relaxed);
        let checkpointer = WalCheckpointer::lazy(
            SqliteConnectOptions::new(),
            progress,
            Duration::from_secs(1),
        );
        assert!(checkpointer.needs_truncate());
        checkpointer.prepare_write(false).await?;
        assert!(checkpointer.conn.lock().await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn stop_and_close_takes_the_connection_and_blocks_reopening() {
        let progress = Arc::new(WalProgress::new(TEST_CEILING));
        let checkpointer = WalCheckpointer::lazy(
            SqliteConnectOptions::new(),
            progress,
            Duration::from_secs(1),
        );
        checkpointer.try_truncate().await;
        assert!(checkpointer.conn.lock().await.is_some());
        checkpointer.stop_and_close().await;
        assert!(checkpointer.conn.lock().await.is_none());
        // A later best-effort checkpoint must not reopen the connection.
        checkpointer.try_truncate().await;
        assert!(checkpointer.conn.lock().await.is_none());
    }
}
