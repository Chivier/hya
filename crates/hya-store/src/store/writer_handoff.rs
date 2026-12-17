//! Single-writer SQLite ownership handoff and delegated write transport for Tier 2 upgrades.
//!
//! In steady state (`active == false`), every write checks a single `AtomicBool::load(Acquire)`
//! and proceeds directly into the local `WriteQueue` with zero lock or IPC overhead.
//! During a cross-binary `hya server upgrade`, the draining predecessor quiesces its local
//! `WriteQueue`, releases `<db>.runtime-owner.lock`, closes its local `writer_pool` and
//! `WalCheckpointer`, and switches to [`DelegatedWriteTransport`] so the successor remains
//! the sole SQLite writer while pinned sessions in the predecessor finish natively.

use crate::store::error::sqlite;
use std::sync::Arc;

use super::write_routing::WriterHandoffState;
use hya_domain::domain::{Envelope, OwnerRunId, SessionId};

use crate::store::runtime_owner::RuntimeOwnerState;
use crate::store::write_queue::{RawTxGuard, WriteQueue};
use crate::store::{SessionStore, StoreError};

pub use hya_session::store::DelegatedWriteTransport;

/// Exclusive quiesce guard held during Tier 2 SQLite writer handoff.
///
/// While held, all local writes are paused, `WriteQueue` is drained to disk, and
/// `<db>.runtime-owner.lock` has been released so the successor process can acquire it.
/// Call [`Self::commit`] once the successor confirms takeover, or [`Self::abort`]
/// (or drop) to roll back seamlessly without losing ownership.
pub struct HandoffQuiesceGuard {
    handoff: Arc<WriterHandoffState>,
    runtime_owner: Arc<RuntimeOwnerState>,
    write_queue: Option<WriteQueue>,
    writer_pool: sqlx::SqlitePool,
    owner: OwnerRunId,
    raw_guard: Option<RawTxGuard>,
    writer: Option<sqlx::pool::PoolConnection<sqlx::Sqlite>>,
    released_lock: bool,
    settled: bool,
}

impl HandoffQuiesceGuard {
    /// Complete the handoff: switch this store to `transport` and close local SQLite writers.
    pub async fn commit(mut self, transport: Arc<dyn DelegatedWriteTransport>) {
        self.settled = true;
        if let Some(guard) = &self.raw_guard {
            guard.delegate();
        }
        self.handoff.commit(transport);
        drop(self.writer.take());
        drop(self.raw_guard.take());
        if let Some(queue) = &self.write_queue {
            queue.stop_for_drain().await;
        }
        self.writer_pool.close().await;
    }

    /// Roll back the handoff, catching up with any recovery writes before
    /// allowing local sequence assignment again.
    pub fn abort(mut self) -> Result<(), StoreError> {
        self.rollback()
    }

    fn rollback(&mut self) -> Result<(), StoreError> {
        self.settled = true;
        let result = if self.released_lock {
            self.runtime_owner
                .reacquire_lock_after_handoff_abort(self.owner)
                .and_then(|()| {
                    if let (Some(guard), Some(writer)) = (&self.raw_guard, &mut self.writer) {
                        guard.resume_after_handoff(writer)?;
                    }
                    Ok(())
                })
        } else {
            Ok(())
        };
        if let Err(error) = &result
            && let Some(guard) = &self.raw_guard
        {
            // Never number or acknowledge writes without ownership and a
            // verified high-water mark, even when the guard was just dropped.
            guard.halt_after_handoff(error);
        }
        drop(self.writer.take());
        drop(self.raw_guard.take());
        self.handoff.abort();
        result
    }
}

impl Drop for HandoffQuiesceGuard {
    fn drop(&mut self) {
        if !self.settled {
            let _ = self.rollback();
        }
    }
}

impl SessionStore {
    /// Whether this store has handed off SQLite writer ownership to a successor process.
    #[must_use]
    pub fn is_writer_delegated(&self) -> bool {
        self.handoff.is_delegated()
    }

    /// Best-effort, non-blocking `PRAGMA main.wal_checkpoint(TRUNCATE)` to keep
    /// the WAL bounded.
    ///
    /// Runs on the dedicated checkpointer connection with `busy_timeout = 0`:
    /// a reader holding an old snapshot (or a concurrent checkpoint) turns it
    /// into a no-op instead of a stall. Does nothing for in-memory stores or
    /// once writes are delegated to a successor process, which owns the WAL.
    pub async fn try_checkpoint_wal(&self) {
        if self.handoff.is_delegated() {
            return;
        }
        if let Some(queue) = &self.write_queue {
            queue.try_checkpoint_wal().await;
        }
    }

    /// Quiesce local writes, drain the `WriteQueue` to disk, and release
    /// `<db>.runtime-owner.lock` so a successor server can acquire writer ownership.
    pub async fn quiesce_for_handoff(
        &self,
        owner: OwnerRunId,
    ) -> Result<HandoffQuiesceGuard, StoreError> {
        self.require_runtime_owner(owner)?;
        self.handoff.begin_quiesce()?;
        // Install the rollback guard before awaiting the drain so cancellation
        // cannot leave callers parked in Quiescing.
        let mut guard = HandoffQuiesceGuard {
            handoff: Arc::clone(&self.handoff),
            runtime_owner: Arc::clone(&self.runtime_owner),
            write_queue: self.write_queue.clone(),
            writer_pool: self.writer_pool.clone(),
            owner,
            raw_guard: None,
            writer: None,
            released_lock: false,
            settled: false,
        };
        if let Some(queue) = &self.write_queue {
            guard.raw_guard = Some(queue.acquire_raw_barrier().await?);
            queue.try_checkpoint_wal().await;
            // Keep the idle worker (no transaction or SQLite lock) for the
            // synchronous rollback path, including Drop.
            guard.writer = Some(self.writer_pool.acquire().await.map_err(sqlite)?);
        }
        guard.released_lock = self.runtime_owner.release_lock_for_handoff(owner)?;
        Ok(guard)
    }

    /// Apply envelopes committed remotely by the sole SQLite writer to this
    /// draining process's in-memory caches so pinned sessions see coherent reads.
    pub(crate) async fn publish_delegated_envelopes(&self, envelopes: &[Envelope]) {
        if envelopes.is_empty() {
            return;
        }
        let pairs: Vec<(SessionId, &Envelope)> = envelopes
            .iter()
            .filter_map(|env| env.event.session().map(|sid| (sid, env)))
            .collect();
        if pairs.is_empty() {
            return;
        }
        let _ = self
            .projections
            .apply_envelopes_async(pairs.iter().copied(), true)
            .await;
        self.session_index.record_events(pairs.iter().copied());
        for env in envelopes {
            self.placements.event(env);
        }
    }
}
