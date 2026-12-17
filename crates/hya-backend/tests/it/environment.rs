//! All suites in this test binary must share a single process environment lock.

use std::ffi::{OsStr, OsString};
use std::sync::OnceLock;
use tokio::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

static ENV_LOCK: OnceLock<RwLock<()>> = OnceLock::new();

fn shared_env_lock() -> &'static RwLock<()> {
    ENV_LOCK.get_or_init(|| RwLock::new(()))
}

/// Exclusive process-wide gate for integration tests that mutate `HOME`/`XDG_*`.
pub(crate) async fn env_lock() -> RwLockWriteGuard<'static, ()> {
    shared_env_lock().write().await
}

/// Shared read gate so concurrent tests reading env or spawning subprocesses never
/// race with [`env_lock`] mutations.
pub(crate) async fn env_read_lock() -> RwLockReadGuard<'static, ()> {
    shared_env_lock().read().await
}

/// Hold [`env_lock`] until this guard restores the environment on drop.
pub(crate) struct EnvVarGuard {
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvVarGuard {
    pub(crate) fn new() -> Self {
        Self { saved: Vec::new() }
    }

    pub(crate) fn set(&mut self, key: &'static str, value: impl AsRef<OsStr>) {
        if !self.saved.iter().any(|(existing, _)| *existing == key) {
            self.saved.push((key, std::env::var_os(key)));
        }
        // SAFETY: callers hold the process-wide `env_lock` gate.
        unsafe { std::env::set_var(key, value) };
    }

    pub(crate) fn remove(&mut self, key: &'static str) {
        if !self.saved.iter().any(|(existing, _)| *existing == key) {
            self.saved.push((key, std::env::var_os(key)));
        }
        // SAFETY: callers hold the process-wide `env_lock` gate.
        unsafe { std::env::remove_var(key) };
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        for (key, previous) in self.saved.iter().rev() {
            match previous {
                Some(value) => unsafe { std::env::set_var(key, value) },
                None => unsafe { std::env::remove_var(key) },
            }
        }
    }
}
