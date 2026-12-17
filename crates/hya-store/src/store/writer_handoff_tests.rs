//! Exercise handoff through session writes, recovery and delegated commits.
#![allow(clippy::unwrap_used)]
use super::{DelegatedWriteTransport, GuardedAppend, SessionStore, StoreError, database_paths};
use hya_domain::domain::{Event, MessageId, OwnerRunId, Role, SessionId};
use std::{collections::HashSet, sync::Arc};

fn session_created(session: SessionId) -> Event {
    crate::events::project_session(session, None, "build", "test/model", "/tmp")
}

fn assistant_started(session: SessionId) -> Event {
    crate::events::started(session, MessageId::new(), Role::Assistant)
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
    let transport: Arc<dyn DelegatedWriteTransport> = Arc::new(new_store.clone());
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
    let transport: Arc<dyn DelegatedWriteTransport> = Arc::new(new_store.clone());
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
            &crate::events::title(pinned, "from draining old".into()),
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
