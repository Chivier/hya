//! Durable folds, snapshot spill and pinning as observed through a session store.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use crate::store::{SessionStore, append_event_in_transaction, replay_projection};
use hya_domain::domain::{Projection, SessionId};

async fn titled(store: &SessionStore, session: SessionId) {
    store
        .append_event(session, &crate::events::title(session, "x".repeat(4096)))
        .await
        .unwrap();
    store.read_projection_shared(session).await.unwrap();
}

#[tokio::test]
async fn pinned_pressure_snapshots_unheld_lru_and_releasing_waiting_pin_clears_demand() {
    // 1. Pinned pressure snapshots unheld LRU before evicting.
    {
        let store = SessionStore::connect_memory()
            .await
            .unwrap()
            .with_projection_cache_budget(std::num::NonZeroUsize::new(10_000).unwrap());
        let [first, second, incoming] = std::array::from_fn(|_| SessionId::new());
        let pins = [first, second, incoming].map(|id| store.pin_projection(id));
        titled(&store, first).await;
        let held = store.read_projection_shared(first).await.unwrap();
        titled(&store, second).await;
        assert!(store.projections.has_pinned_entry(second));
        titled(&store, incoming).await;
        assert!(store.projection_cache_under_pressure());
        assert!(store.projection_cache_bytes() <= 10_000);
        let mut conn = store.read_pool.acquire().await.unwrap();
        assert!(
            super::projection_cache::load_snapshot(&mut conn, second, "")
                .await
                .unwrap()
                .is_some()
        );
        assert!(store.projections.get(second).is_none());
        assert!(store.projections.get(first).is_some());
        drop(conn);
        drop(held);
        assert_eq!(
            store
                .read_projection(incoming)
                .await
                .unwrap()
                .session
                .title
                .unwrap()
                .len(),
            4096
        );
        drop(pins);
        assert!(!store.projection_cache_under_pressure());
    }

    // 2. Releasing a waiting pin clears stale spill demand.
    {
        let store = SessionStore::connect_memory()
            .await
            .unwrap()
            .with_projection_cache_budget(std::num::NonZeroUsize::new(6_000).unwrap());
        let active = SessionId::new();
        let waiting = SessionId::new();
        let _active = store.pin_projection(active);
        let pending = store.pin_projection(waiting);
        titled(&store, active).await;
        let held = store.read_projection_shared(active).await.unwrap();
        titled(&store, waiting).await;
        assert!(store.projections.spill_requested());
        drop(pending);
        drop(held);
        store
            .projections
            .spill_pinned(&store.writer_pool, crate::store::WRITE_TIMEOUT)
            .await;
        assert!(!store.projections.spill_requested());
        assert!(store.projections.get(active).is_some());
        let mut conn = store.read_pool.acquire().await.unwrap();
        assert!(
            super::projection_cache::load_snapshot(&mut conn, active, "")
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn retired_projection_versions_charge_budget_until_readers_drop() {
    let _file_store = crate::store::file_store_test_lock().await;
    let bytes = super::projection_size::projection_bytes(&Projection::default()) + 4096;
    let budget = 13 * bytes;
    let db = std::env::temp_dir().join(format!("hya-cow-{}/state.db", SessionId::new()));
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let store = SessionStore::connect(db.to_str().unwrap())
        .await
        .unwrap()
        .with_projection_cache_budget(std::num::NonZeroUsize::new(budget).unwrap());
    let session = SessionId::new();
    let _pin = store.pin_projection(session);
    titled(&store, session).await;
    let mut readers = Vec::new();
    for _ in 0..12 {
        readers.push(store.read_projection_shared(session).await.unwrap());
        store
            .append_event(session, &crate::events::title(session, "y".repeat(4096)))
            .await
            .unwrap();
        assert_eq!(store.projection_cache_bytes(), bytes * (readers.len() + 1));
    }
    assert!(store.projection_cache_under_pressure());
    drop(readers);
    assert_eq!(store.projection_cache_bytes(), bytes);
    assert!(!store.projection_cache_under_pressure());
    drop(_pin);
    store.writer_pool.close().await;
    drop(store);
    std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn sole_growing_pinned_projection_checkpoints_without_a_read() {
    let _file_store = crate::store::file_store_test_lock().await;
    let db = std::env::temp_dir().join(format!("hya-spill-{}/state.db", SessionId::new()));
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let store = SessionStore::connect(db.to_str().unwrap())
        .await
        .unwrap()
        .with_projection_cache_budget(std::num::NonZeroUsize::new(6_000).unwrap());
    let session = SessionId::new();
    let _pin = store.pin_projection(session);
    titled(&store, session).await;
    store
        .append_event(session, &crate::events::title(session, "z".repeat(12_000)))
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let mut conn = store.read_pool.acquire().await.unwrap();
            if let Some(snapshot) = super::projection_cache::load_snapshot(&mut conn, session, "")
                .await
                .unwrap()
            {
                assert_eq!(snapshot.session.title.unwrap().len(), 12_000);
                break;
            }
            tokio::task::yield_now().await;
        }
        while store.projection_cache_bytes() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(_pin);
    store.writer_pool.close().await;
    drop(store);
    std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
}

#[tokio::test]
async fn read_only_fold_purges_a_deleted_cached_pin() {
    let _file_store = crate::store::file_store_test_lock().await;
    let db = std::env::temp_dir().join(format!("hya-cache-delete-{}/state.db", SessionId::new()));
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let writer = SessionStore::connect(db.to_str().unwrap()).await.unwrap();
    let reader = SessionStore::connect_read_only(db.to_str().unwrap())
        .await
        .unwrap()
        .with_projection_cache_budget(std::num::NonZeroUsize::new(5_000).unwrap());
    let session = SessionId::new();
    let _pin = reader.pin_projection(session);
    titled(&writer, session).await;
    assert_eq!(
        reader
            .read_projection_shared(session)
            .await
            .unwrap()
            .last_seq,
        1
    );
    assert!(reader.projection_cache_under_pressure());
    assert!(writer.delete_session(session).await.unwrap());
    assert_eq!(
        reader
            .read_projection_shared(session)
            .await
            .unwrap()
            .last_seq,
        0
    );
    assert_eq!(reader.projection_cache_bytes(), 0);
    assert!(!reader.projection_cache_under_pressure());
    drop(_pin);
    writer.writer_pool.close().await;
    drop((reader, writer));
    std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
}

/// A fold inside a writer transaction starts from the cache and sees the
/// transaction's own events, but a rolled-back event never reaches the
/// cache that later reads start from.
#[tokio::test]
async fn transaction_fold_sees_own_events_without_poisoning_the_cache() {
    let store = SessionStore::connect_memory().await.unwrap();
    let session = SessionId::new();
    for title in ["one", "two", "three"] {
        store
            .append_event(session, &crate::events::title(session, title.into()))
            .await
            .unwrap();
    }
    let committed = store.read_projection(session).await.unwrap();
    assert!(
        store.projections.get(session).is_some(),
        "read warmed the cache"
    );

    let mut tx = store.begin_transaction().await.unwrap();
    append_event_in_transaction(
        &mut tx,
        session,
        crate::events::title(session, "uncommitted".into()),
    )
    .await
    .unwrap();
    let inside = replay_projection(&store.projections, &mut tx, session)
        .await
        .unwrap();
    assert_eq!(inside.session.title.as_deref(), Some("uncommitted"));
    tx.rollback().await.unwrap();

    assert_eq!(store.read_projection(session).await.unwrap(), committed);
    assert_eq!(
        store.read_projection(session).await.unwrap(),
        Projection::from_events(&store.replay(session).await.unwrap())
    );
}

#[tokio::test]
async fn changes_cover_in_memory_projection_cuts_and_leave_newer_parts_pending()
-> Result<(), crate::store::StoreError> {
    use crate::store::TranscriptChange;
    use hya_domain::domain::{MessageId, PartId, Role};
    let store = SessionStore::connect_memory().await?;
    let session = SessionId::new();
    let message = MessageId::new();
    let part = PartId::new();
    store
        .append_event(
            session,
            &crate::events::started(session, message, Role::Assistant),
        )
        .await?;
    let initial = store.read_projection_shared(session).await?.last_seq;
    let mut cursor = store.track_transcript(session);
    store
        .append_event(session, &crate::events::text_start(session, message, part))
        .await?;
    let started = store.read_projection_shared(session).await?.last_seq;
    store
        .append_event(
            session,
            &crate::events::text_replace(session, message, part, "first".into()),
        )
        .await?;
    let replaced = store.read_projection_shared(session).await?.last_seq;

    for (after, through) in [(initial, started), (started, replaced)] {
        let changes = cursor.take(after, through);
        assert!(matches!(
            changes.as_deref(),
            Some([TranscriptChange::Part(row, id)]) if *row == message && *id == part
        ));
    }
    assert!(cursor.take(initial, replaced).is_none());
    Ok(())
}
