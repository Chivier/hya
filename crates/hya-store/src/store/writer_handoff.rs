//! Single-writer SQLite ownership handoff and delegated write transport for Tier 2 upgrades.
//!
//! In steady state (`active == false`), every write checks a single `AtomicBool::load(Acquire)`
//! and proceeds directly into the local `WriteQueue` with zero lock or IPC overhead.
//! During a cross-binary `hya server upgrade`, the draining predecessor quiesces its local
//! `WriteQueue`, releases `<db>.runtime-owner.lock`, closes its local `writer_pool` and
//! `WalCheckpointer`, and switches to [`DelegatedWriteTransport`] so the successor remains
//! the sole SQLite writer while pinned sessions in the predecessor finish natively.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use futures::future::BoxFuture;
use hya_native_v3_wire::domain::{Envelope, Event, FinishCause, OwnerRunId, SessionId};
use tokio::sync::Notify;

use crate::store::write_queue::RawTxGuard;
use crate::store::{
    BundleClaim, BundleStateEntry, GuardedAppend, SavedPermission, SessionStore, StoreError,
};

/// Return type of [`DelegatedWriteTransport::append_guarded`].
pub type GuardedAppendResult = Result<(Vec<Envelope>, Vec<BundleClaim>), StoreError>;

/// Remote write transport used only by a draining predecessor server process after
/// handing SQLite writer ownership to its successor.
pub trait DelegatedWriteTransport: Send + Sync {
    /// Forward an event/blob batch to the sole SQLite writer and return committed envelopes.
    fn append_events(
        &self,
        blobs: Vec<(SessionId, String, Vec<u8>)>,
        events: Vec<(SessionId, Event)>,
        interactive: bool,
    ) -> BoxFuture<'_, Result<Vec<Envelope>, StoreError>>;

    /// Forward a guarded append batch (fences, expected seqs, claims, events, blobs).
    fn append_guarded(&self, batch: GuardedAppend) -> BoxFuture<'_, GuardedAppendResult>;

    /// Forward a `bundle_state` upsert/CAS mutation.
    fn put_scoped_bundle_state(
        &self,
        bundle: String,
        scope: String,
        key: String,
        value: Vec<u8>,
        expected_version: Option<u64>,
    ) -> BoxFuture<'_, Result<BundleStateEntry, StoreError>>;

    /// Forward a `bundle_state` deletion.
    fn delete_scoped_bundle_state(
        &self,
        bundle: String,
        scope: String,
        key: String,
    ) -> BoxFuture<'_, Result<bool, StoreError>>;

    /// Forward a `bundle_claim` acquire mutation.
    fn acquire_bundle_claim_at(
        &self,
        bundle: String,
        claim_key: String,
        owner: String,
        ttl_ms: Option<u64>,
        metadata: Option<serde_json::Value>,
        now_ms: i64,
    ) -> BoxFuture<'_, Result<BundleClaim, StoreError>>;

    /// Forward a `bundle_claim` renew mutation.
    fn renew_bundle_claim_at(
        &self,
        claim: BundleClaim,
        ttl_ms: Option<u64>,
        metadata: Option<serde_json::Value>,
        now_ms: i64,
    ) -> BoxFuture<'_, Result<BundleClaim, StoreError>>;

    /// Forward a `bundle_claim` release mutation.
    fn release_bundle_claim_at(
        &self,
        claim: BundleClaim,
        now_ms: i64,
    ) -> BoxFuture<'_, Result<(), StoreError>>;

    /// Forward a `saved_permission` insert.
    fn save_permission(&self, entry: SavedPermission) -> BoxFuture<'_, Result<(), StoreError>>;

    /// Forward a `saved_permission` delete.
    fn remove_saved_permission(&self, id: String) -> BoxFuture<'_, Result<(), StoreError>>;

    /// Forward `close_open_turns` terminalization.
    fn close_open_turns(
        &self,
        session: SessionId,
        cause: FinishCause,
        reason: String,
    ) -> BoxFuture<'_, Result<Vec<Envelope>, StoreError>>;
}

enum HandoffPhase {
    Direct,
    Quiescing,
    Delegated(Arc<dyn DelegatedWriteTransport>),
}

/// Lock-free steady-state gate controlling local vs delegated SQLite writes.
pub(crate) struct WriterHandoffState {
    active: AtomicBool,
    phase: Mutex<HandoffPhase>,
    settled: Notify,
}

impl WriterHandoffState {
    pub(crate) fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
            phase: Mutex::new(HandoffPhase::Direct),
            settled: Notify::new(),
        }
    }

    /// Fast-path check: returns `None` immediately with one atomic load in steady state.
    /// If quiescing for handoff, waits until commit (returns `Some(transport)`) or abort
    /// (returns `None`).
    #[inline]
    pub(crate) async fn delegated_or_wait(&self) -> Option<Arc<dyn DelegatedWriteTransport>> {
        if !self.active.load(Ordering::Acquire) {
            return None;
        }
        loop {
            let notified = self.settled.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let guard = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
                match &*guard {
                    HandoffPhase::Direct => return None,
                    HandoffPhase::Delegated(transport) => return Some(Arc::clone(transport)),
                    HandoffPhase::Quiescing => {}
                }
            }
            notified.await;
        }
    }

    pub(crate) fn is_delegated(&self) -> bool {
        if !self.active.load(Ordering::Acquire) {
            return false;
        }
        matches!(
            *self.phase.lock().unwrap_or_else(PoisonError::into_inner),
            HandoffPhase::Delegated(_)
        )
    }

    fn begin_quiesce(&self) -> Result<(), StoreError> {
        let mut guard = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        match *guard {
            HandoffPhase::Direct => {
                *guard = HandoffPhase::Quiescing;
                self.active.store(true, Ordering::Release);
                Ok(())
            }
            HandoffPhase::Quiescing | HandoffPhase::Delegated(_) => {
                Err(StoreError::RuntimeOwnerBusy)
            }
        }
    }

    fn commit(&self, transport: Arc<dyn DelegatedWriteTransport>) {
        let mut guard = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = HandoffPhase::Delegated(transport);
        self.active.store(true, Ordering::Release);
        drop(guard);
        self.settled.notify_waiters();
    }

    fn abort(&self) {
        let mut guard = self.phase.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = HandoffPhase::Direct;
        self.active.store(false, Ordering::Release);
        drop(guard);
        self.settled.notify_waiters();
    }
}

/// Exclusive quiesce guard held during Tier 2 SQLite writer handoff.
///
/// While held, all local writes are paused, `WriteQueue` is drained to disk, and
/// `<db>.runtime-owner.lock` has been released so the successor process can acquire it.
/// Call [`Self::commit`] once the successor confirms takeover, or [`Self::abort`]
/// (or drop) to roll back seamlessly without losing ownership.
pub struct HandoffQuiesceGuard {
    store: SessionStore,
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
        self.store.handoff.commit(transport);
        drop(self.writer.take());
        drop(self.raw_guard.take());
        if let Some(queue) = &self.store.write_queue {
            queue.stop_for_drain().await;
        }
        self.store.writer_pool.close().await;
    }

    /// Roll back the handoff, catching up with any recovery writes before
    /// allowing local sequence assignment again.
    pub fn abort(mut self) -> Result<(), StoreError> {
        self.rollback()
    }

    fn rollback(&mut self) -> Result<(), StoreError> {
        self.settled = true;
        let result = if self.released_lock {
            self.store
                .runtime_owner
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
        self.store.handoff.abort();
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
            store: self.clone(),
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
            guard.writer = Some(self.writer_pool.acquire().await?);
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use futures::future::BoxFuture;
    use hya_native_v3_wire::domain::{
        Envelope, Event, FinishCause, MessageId, OwnerRunId, Role, SessionId, SessionKind,
    };

    use super::*;
    use crate::store::{
        BundleClaim, BundleStateEntry, GuardedAppend, SavedPermission, SessionStore, database_paths,
    };

    struct LoopbackTransport {
        target: SessionStore,
    }

    impl DelegatedWriteTransport for LoopbackTransport {
        fn append_events(
            &self,
            blobs: Vec<(SessionId, String, Vec<u8>)>,
            events: Vec<(SessionId, Event)>,
            interactive: bool,
        ) -> BoxFuture<'_, Result<Vec<Envelope>, StoreError>> {
            let target = self.target.clone();
            Box::pin(async move {
                if interactive && blobs.is_empty() && events.len() == 1 {
                    let Some((sid, ev)) = events.into_iter().next() else {
                        return Ok(Vec::new());
                    };
                    return target.append_interactive_event(sid, ev).await;
                }
                target.append_batch_with_blobs(blobs, events).await
            })
        }

        fn append_guarded(
            &self,
            batch: GuardedAppend,
        ) -> BoxFuture<'_, Result<(Vec<Envelope>, Vec<BundleClaim>), StoreError>> {
            let target = self.target.clone();
            Box::pin(async move { target.append_guarded(batch).await })
        }

        fn put_scoped_bundle_state(
            &self,
            bundle: String,
            scope: String,
            key: String,
            value: Vec<u8>,
            expected_version: Option<u64>,
        ) -> BoxFuture<'_, Result<BundleStateEntry, StoreError>> {
            let target = self.target.clone();
            Box::pin(async move {
                target
                    .put_scoped_bundle_state(&bundle, &scope, &key, &value, expected_version)
                    .await
            })
        }

        fn delete_scoped_bundle_state(
            &self,
            bundle: String,
            scope: String,
            key: String,
        ) -> BoxFuture<'_, Result<bool, StoreError>> {
            let target = self.target.clone();
            Box::pin(async move {
                target
                    .delete_scoped_bundle_state(&bundle, &scope, &key)
                    .await
            })
        }

        fn acquire_bundle_claim_at(
            &self,
            bundle: String,
            claim_key: String,
            owner: String,
            ttl_ms: Option<u64>,
            metadata: Option<serde_json::Value>,
            now_ms: i64,
        ) -> BoxFuture<'_, Result<BundleClaim, StoreError>> {
            let target = self.target.clone();
            Box::pin(async move {
                target
                    .acquire_bundle_claim_at(
                        &bundle,
                        &claim_key,
                        &owner,
                        ttl_ms,
                        metadata.as_ref(),
                        now_ms,
                    )
                    .await
            })
        }

        fn renew_bundle_claim_at(
            &self,
            claim: BundleClaim,
            ttl_ms: Option<u64>,
            metadata: Option<serde_json::Value>,
            now_ms: i64,
        ) -> BoxFuture<'_, Result<BundleClaim, StoreError>> {
            let target = self.target.clone();
            Box::pin(async move {
                target
                    .renew_bundle_claim_at(&claim, ttl_ms, metadata.as_ref(), now_ms)
                    .await
            })
        }

        fn release_bundle_claim_at(
            &self,
            claim: BundleClaim,
            now_ms: i64,
        ) -> BoxFuture<'_, Result<(), StoreError>> {
            let target = self.target.clone();
            Box::pin(async move { target.release_bundle_claim_at(&claim, now_ms).await })
        }

        fn save_permission(&self, entry: SavedPermission) -> BoxFuture<'_, Result<(), StoreError>> {
            let target = self.target.clone();
            Box::pin(async move { target.save_permission(&entry).await })
        }

        fn remove_saved_permission(&self, id: String) -> BoxFuture<'_, Result<(), StoreError>> {
            let target = self.target.clone();
            Box::pin(async move { target.remove_saved_permission(&id).await })
        }

        fn close_open_turns(
            &self,
            session: SessionId,
            cause: FinishCause,
            reason: String,
        ) -> BoxFuture<'_, Result<Vec<Envelope>, StoreError>> {
            let target = self.target.clone();
            Box::pin(async move { target.close_open_turns(session, cause, &reason).await })
        }
    }

    fn session_created(session: SessionId) -> Event {
        Event::SessionCreated {
            session,
            parent: None,
            project: None,
            kind: SessionKind::Project,
            agent: "build".into(),
            model: "test/model".into(),
            workdir: "/tmp".into(),
        }
    }

    fn assistant_started(session: SessionId) -> Event {
        Event::MessageStarted {
            session,
            message: MessageId::new(),
            role: Role::Assistant,
            agent: None,
            model: None,
        }
    }

    #[tokio::test]
    async fn quiesce_abort_rolls_back_lock_and_resumes_local_writes() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("abort.db");
        let db_str = db.to_str().unwrap();
        let owner = OwnerRunId::new();
        let store = SessionStore::connect_runtime(db_str).await.unwrap();
        store.claim_runtime_owner(owner).unwrap();
        let sid = SessionId::new();

        let guard = store.quiesce_for_handoff(owner).await.unwrap();
        guard.abort().unwrap();

        assert!(!store.is_writer_delegated());
        let (seq, _) = store
            .append_event(sid, &session_created(sid))
            .await
            .unwrap();
        assert_eq!(seq.0, 1);

        // Second runtime owner must still be rejected because lock was re-acquired.
        let other = SessionStore::connect_runtime(db_str).await;
        assert!(matches!(other, Err(StoreError::RuntimeOwnerBusy)));
    }

    #[tokio::test]
    async fn aborted_handoff_observes_successor_recovery_before_resuming_writes() {
        for explicit in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("recovery.db");
            let path = db.to_str().unwrap();
            let owner = OwnerRunId::new();
            let store = SessionStore::connect_runtime(path).await.unwrap();
            store.claim_runtime_owner(owner).unwrap();
            let live = SessionId::new();
            let orphan = SessionId::new();
            store
                .append_event(live, &session_created(live))
                .await
                .unwrap();
            store
                .append_events(
                    orphan,
                    vec![session_created(orphan), assistant_started(orphan)],
                )
                .await
                .unwrap();
            let before = store.read_projection(orphan).await.unwrap();
            assert!(before.session.messages[0].finish.is_none());

            let guard = store.quiesce_for_handoff(owner).await.unwrap();
            let next_owner = OwnerRunId::new();
            let next = SessionStore::connect_runtime_handoff(path).await.unwrap();
            next.claim_runtime_owner(next_owner).unwrap();
            let recovery = next
                .recover_interrupted_turns_excluding(next_owner, &HashSet::from([live]))
                .await
                .unwrap();
            assert!(recovery.events > 0);
            let recovered = next.read_projection(orphan).await.unwrap();
            next.release_runtime_owner(next_owner).unwrap();
            drop(next);

            if explicit {
                guard.abort().unwrap();
            } else {
                drop(guard);
            }
            let (seq, _) = store
                .append_event(live, &assistant_started(live))
                .await
                .unwrap();
            assert!(seq.0 > recovered.last_seq);
            assert_eq!(store.health(), crate::store::StoreHealth::Healthy);
            assert!(
                store
                    .read_projection(orphan)
                    .await
                    .unwrap()
                    .session
                    .messages[0]
                    .finish
                    .is_some()
            );
            let disk = SessionStore::connect_read_only(path).await.unwrap();
            assert_eq!(disk.read_projection(live).await.unwrap().last_seq, seq.0);
            assert_eq!(
                store.session_info(orphan).await.unwrap().unwrap().events,
                disk.session_info(orphan).await.unwrap().unwrap().events
            );
        }
    }

    #[tokio::test]
    async fn failed_reacquisition_does_not_resume_a_second_writer() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("busy.db");
        let path = db.to_str().unwrap();
        let owner = OwnerRunId::new();
        let store = SessionStore::connect_runtime(path).await.unwrap();
        store.claim_runtime_owner(owner).unwrap();
        let guard = store.quiesce_for_handoff(owner).await.unwrap();
        let next = SessionStore::connect_runtime_handoff(path).await.unwrap();
        next.claim_runtime_owner(OwnerRunId::new()).unwrap();
        assert!(matches!(guard.abort(), Err(StoreError::RuntimeOwnerBusy)));
        let id = SessionId::new();
        assert!(matches!(
            store.append_event(id, &session_created(id)).await,
            Err(StoreError::StoreDegraded { .. })
        ));
        next.append_event(id, &session_created(id)).await.unwrap();
    }

    #[tokio::test]
    async fn handoff_checkpoints_wal_and_keeps_it_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("wal-bound.db");
        let db_str = db.to_str().unwrap();
        let wal_path = dir.path().join("wal-bound.db-wal");
        let old_owner = OwnerRunId::new();
        let old_store = SessionStore::connect_runtime(db_str).await.unwrap();
        old_store.claim_runtime_owner(old_owner).unwrap();

        let sid = SessionId::new();
        old_store
            .append_event(sid, &session_created(sid))
            .await
            .unwrap();
        for _ in 0..32 {
            old_store
                .append_event(sid, &assistant_started(sid))
                .await
                .unwrap();
        }
        assert!(std::fs::metadata(&wal_path).unwrap().len() > 0);

        // Quiesce drains local writes and truncates the WAL before the owner
        // lock is released, so the successor starts from a bounded WAL.
        let guard = old_store.quiesce_for_handoff(old_owner).await.unwrap();
        assert_eq!(std::fs::metadata(&wal_path).unwrap().len(), 0);

        let new_owner = OwnerRunId::new();
        let new_store = SessionStore::connect_runtime_handoff(db_str).await.unwrap();
        new_store.claim_runtime_owner(new_owner).unwrap();
        let transport: Arc<dyn DelegatedWriteTransport> = Arc::new(LoopbackTransport {
            target: new_store.clone(),
        });
        guard.commit(transport).await;
        assert!(old_store.is_writer_delegated());

        // Delegated writes land in the successor and regrow the shared WAL.
        for _ in 0..32 {
            old_store
                .append_event(sid, &assistant_started(sid))
                .await
                .unwrap();
        }
        assert!(std::fs::metadata(&wal_path).unwrap().len() > 0);

        // The drained predecessor closed its writer pool and checkpointer, so
        // its checkpoint request is a no-op and reopens no connection...
        old_store.try_checkpoint_wal().await;
        assert!(std::fs::metadata(&wal_path).unwrap().len() > 0);
        // ...while the successor, the sole writer, keeps the WAL bounded.
        new_store.try_checkpoint_wal().await;
        assert_eq!(std::fs::metadata(&wal_path).unwrap().len(), 0);
    }

    #[tokio::test]
    async fn single_writer_handoff_delegates_writes_and_excludes_pinned_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("handoff.db");
        let db_str = db.to_str().unwrap();
        let paths = database_paths(db_str).unwrap().unwrap();
        let old_owner = OwnerRunId::new();
        let old_store = SessionStore::connect_runtime(db_str).await.unwrap();
        old_store.claim_runtime_owner(old_owner).unwrap();

        // Write sentinel discovery file to confirm handoff connect preserves it.
        std::fs::write(&paths.discovery, r#"{"url":"http://127.0.0.1:9999"}"#).unwrap();

        let pinned = SessionId::new();
        let abandoned = SessionId::new();
        for sid in [pinned, abandoned] {
            old_store
                .append_events(sid, vec![session_created(sid), assistant_started(sid)])
                .await
                .unwrap();
        }

        // Quiesce old writer and release owner lock.
        let guard = old_store.quiesce_for_handoff(old_owner).await.unwrap();

        // Successor connects via handoff mode (preserving discovery file).
        let new_owner = OwnerRunId::new();
        let new_store = SessionStore::connect_runtime_handoff(db_str).await.unwrap();
        new_store.claim_runtime_owner(new_owner).unwrap();
        assert!(paths.discovery.exists());

        // A raw transaction queued during the handoff must not reach a closed pool.
        let raw = old_store.begin_transaction();
        tokio::pin!(raw);
        assert!(futures::poll!(&mut raw).is_pending());

        // Commit handoff in old_store to delegate writes to new_store.
        let transport: Arc<dyn DelegatedWriteTransport> = Arc::new(LoopbackTransport {
            target: new_store.clone(),
        });
        guard.commit(transport).await;
        assert!(old_store.is_writer_delegated());

        assert!(matches!(raw.await, Err(StoreError::WriterDelegated)));
        assert!(matches!(
            old_store.begin_transaction().await,
            Err(StoreError::WriterDelegated)
        ));
        let (committed, _) = old_store
            .append_guarded(GuardedAppend {
                events: vec![(
                    pinned,
                    Event::SessionTitled {
                        session: pinned,
                        title: "guarded".into(),
                    },
                )],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(committed.len(), 1);
        assert_eq!(
            new_store.replay(pinned).await.unwrap().last().unwrap().seq,
            committed[0].seq
        );

        // Successor recovers interrupted turns EXCLUDING `pinned`.
        let mut exclude = HashSet::new();
        exclude.insert(pinned);
        let recovered = new_store
            .recover_interrupted_turns_excluding(new_owner, &exclude)
            .await
            .unwrap();
        assert_eq!((recovered.sessions, recovered.messages), (1, 1));
        let pinned_proj = new_store.read_projection(pinned).await.unwrap();
        assert!(
            pinned_proj
                .session
                .messages
                .iter()
                .any(|m| m.finish.is_none())
        );
        let abandoned_proj = new_store.read_projection(abandoned).await.unwrap();
        assert!(
            abandoned_proj
                .session
                .messages
                .iter()
                .all(|m| m.finish.is_some())
        );

        // Pinned session in old_store writes through DelegatedWriteTransport into new_store.
        let (delegated_seq, _) = old_store
            .append_event(
                pinned,
                &Event::SessionTitled {
                    session: pinned,
                    title: "from draining old".into(),
                },
            )
            .await
            .unwrap();
        assert!(delegated_seq.0 > 0);

        // Bundle state mutations also route cleanly through new_store.
        let state = old_store
            .put_scoped_bundle_state("demo", "global", "k", b"v1", None)
            .await
            .unwrap();
        assert_eq!(state.version, 1);
        let fetched = new_store
            .get_scoped_bundle_state_entry("demo", "global", "k")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fetched.value, b"v1");

        // Concurrent direct write on new_store shares strictly monotonic seqs with delegated writes.
        let fresh = SessionId::new();
        let (fresh_seq, _) = new_store
            .append_event(fresh, &session_created(fresh))
            .await
            .unwrap();
        assert!(fresh_seq.0 > delegated_seq.0);

        // Both stores observe all sessions via WAL.
        let old_sessions = old_store.list_sessions().await.unwrap();
        assert_eq!(old_sessions.len(), 3);
    }
}
