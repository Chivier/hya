//! The projection cache (in-memory + durable snapshots) is a pure cache of the
//! shared reducer: every read equals a full replay of the event log, across
//! appends, restarts, deletes, forks, and reducer-version changes.

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../../../hya-native-v3-wire/tests/it/support/event_script.rs"]
mod event_script;

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use hya_backend::store::SessionStore;
use hya_native_v3_wire::domain;
use hya_native_v3_wire::domain::{PROJECTION_REDUCER_VERSION, Projection, SessionId};

struct TempDb(String);

impl TempDb {
    fn new() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        Self(
            std::env::temp_dir()
                .join(format!(
                    "hya-projection-cache-{nanos}-{}-{id}.db",
                    std::process::id()
                ))
                .to_string_lossy()
                .into_owned(),
        )
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm", ".runtime-owner.lock"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0));
        }
    }
}

async fn full_replay(store: &SessionStore, session: SessionId) -> Projection {
    Projection::from_events(&store.replay(session).await.unwrap())
}

async fn raw_pool(path: &str) -> sqlx::SqlitePool {
    sqlx::SqlitePool::connect(&format!("sqlite://{path}"))
        .await
        .unwrap()
}

/// Property over generated logs: interleaved appends and reads through the
/// warm in-memory cache, and through a fresh store that starts from the
/// durable snapshot, always equal a full replay.
#[tokio::test]
async fn cached_reads_equal_full_replay_across_appends_and_restarts() {
    for seed in 0..6_u64 {
        let db = TempDb::new();
        let store = SessionStore::connect(&db.0)
            .await
            .unwrap()
            .with_projection_snapshot_interval(1 + seed % 5);
        let source = format!("hysec_{:020}", u128::from(seed) + 1_000)
            .parse::<SessionId>()
            .unwrap();
        let session = format!("hysec_{:020}", u128::from(seed) + 2_000)
            .parse::<SessionId>()
            .unwrap();
        let fork_of = (seed % 3 == 0).then_some(source);
        let events = event_script::script(seed, session, fork_of, 80);
        let mut rng = event_script::Rng::new(seed ^ 0xABCD);
        let mut next = 0;
        while next < events.len() {
            let chunk = 1 + rng.below(12);
            for event in events.iter().skip(next).take(chunk) {
                store.append_event(session, event).await.unwrap();
                // Unrelated traffic interleaves global sequence numbers.
                if rng.chance(20) {
                    store
                        .append_event(source, &crate::events::title(source, "other".into()))
                        .await
                        .unwrap();
                }
            }
            next += chunk;
            let expected = full_replay(&store, session).await;
            assert_eq!(
                store.read_projection(session).await.unwrap(),
                expected,
                "warm read, seed {seed} after {next} events"
            );
            if rng.chance(35) {
                let restarted = SessionStore::connect(&db.0).await.unwrap();
                assert_eq!(
                    restarted.read_projection(session).await.unwrap(),
                    expected,
                    "restarted read, seed {seed} after {next} events"
                );
            }
        }

        // `with_projection` reads through the same cache without cloning.
        let expected_usage = full_replay(&store, session).await.session.usage;
        let usage = store
            .with_projection(session, |projection| projection.session.usage.clone())
            .await
            .unwrap();
        assert_eq!(usage, expected_usage);
    }

    // Unique cached values advance in place; retained shared snapshots stay immutable.
    {
        use std::sync::Arc;
        let store = SessionStore::connect_memory().await.unwrap();
        let session = SessionId::new();
        store
            .append_event(session, &crate::events::title(session, "one".into()))
            .await
            .unwrap();
        let first = store.read_projection_shared(session).await.unwrap();
        let address = Arc::as_ptr(&first);
        drop(first);
        store
            .append_event(session, &crate::events::title(session, "two".into()))
            .await
            .unwrap();
        let earlier = store.read_projection_shared(session).await.unwrap();
        assert_eq!(Arc::as_ptr(&earlier), address);
        store
            .append_event(session, &crate::events::title(session, "three".into()))
            .await
            .unwrap();
        let later = store.read_projection_shared(session).await.unwrap();
        assert!(!Arc::ptr_eq(&earlier, &later));
        assert_eq!(earlier.session.title.as_deref(), Some("two"));
        assert_eq!(later.session.title.as_deref(), Some("three"));
        assert_eq!(*later, full_replay(&store, session).await);
    }
}

/// Durable snapshots are used only under the current reducer version with a
/// valid payload and existing anchor event, and `delete_session` removes both
/// in-memory and durable snapshots.
#[tokio::test]
async fn durable_snapshot_version_anchor_and_delete_invalidation() {
    let db = TempDb::new();
    let store = SessionStore::connect(&db.0)
        .await
        .unwrap()
        .with_projection_snapshot_interval(1);
    let session = SessionId::new();
    for event in event_script::script(7, session, None, 60) {
        store.append_event(session, &event).await.unwrap();
    }
    let truth = store.read_projection(session).await.unwrap();

    // 1. Poisoned snapshot under current reducer version is served verbatim by a fresh store.
    let mut poisoned = truth.clone();
    poisoned.session.title = Some("from the snapshot".into());
    let pool = raw_pool(&db.0).await;
    let updated = sqlx::query(
        "UPDATE projection_snapshot SET payload = ? WHERE session_id = ? AND reducer_version = ?",
    )
    .bind(poisoned.encode_snapshot().unwrap())
    .bind(session.storage_key())
    .bind(i64::from(PROJECTION_REDUCER_VERSION))
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(updated.rows_affected(), 1, "the read persisted a snapshot");
    let fresh = SessionStore::connect(&db.0).await.unwrap();
    assert_eq!(
        fresh.read_projection(session).await.unwrap().session.title,
        Some("from the snapshot".into())
    );

    // 2. Mismatched reducer version, corrupt payload, and missing anchor seq all fall back to full replay.
    sqlx::query("UPDATE projection_snapshot SET reducer_version = ? WHERE session_id = ?")
        .bind(i64::from(PROJECTION_REDUCER_VERSION) + 1)
        .bind(session.storage_key())
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        SessionStore::connect(&db.0)
            .await
            .unwrap()
            .read_projection(session)
            .await
            .unwrap(),
        truth
    );

    sqlx::query(
        "UPDATE projection_snapshot SET reducer_version = ?, payload = ? WHERE session_id = ?",
    )
    .bind(i64::from(PROJECTION_REDUCER_VERSION))
    .bind(b"not a snapshot".to_vec())
    .bind(session.storage_key())
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        SessionStore::connect(&db.0)
            .await
            .unwrap()
            .read_projection(session)
            .await
            .unwrap(),
        truth
    );

    let mut stale = truth.clone();
    stale.session.title = Some("stale".into());
    stale.last_seq += 1_000;
    sqlx::query(
        "INSERT OR REPLACE INTO projection_snapshot (session_id, reducer_version, last_seq, payload) \
         VALUES (?, ?, ?, ?)",
    )
    .bind(session.storage_key())
    .bind(i64::from(PROJECTION_REDUCER_VERSION))
    .bind(i64::try_from(stale.last_seq).unwrap())
    .bind(stale.encode_snapshot().unwrap())
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        SessionStore::connect(&db.0)
            .await
            .unwrap()
            .read_projection(session)
            .await
            .unwrap(),
        truth
    );

    // 3. Deleting the session clears both cached and durable snapshots, and reborn logs fold cleanly.
    assert!(store.delete_session(session).await.unwrap());
    assert_eq!(
        store.read_projection(session).await.unwrap(),
        Projection::default()
    );
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM projection_snapshot")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "delete removes the durable snapshot");
    pool.close().await;

    for event in event_script::script(4, session, None, 12) {
        store.append_event(session, &event).await.unwrap();
    }
    assert_eq!(
        store.read_projection(session).await.unwrap(),
        full_replay(&store, session).await
    );
}

/// Bench + equivalence check on a real database (never modified: it is copied).
#[tokio::test]
#[ignore = "needs HYA_PROJECTION_CACHE_DB pointing at a real database"]
async fn real_database_cached_reads_equal_full_replay() {
    use std::time::Instant;

    let Ok(source) = std::env::var("HYA_PROJECTION_CACHE_DB") else {
        eprintln!("HYA_PROJECTION_CACHE_DB unset; nothing to check");
        return;
    };
    let db = TempDb::new();
    std::fs::copy(&source, &db.0).unwrap();
    if std::path::Path::new(&format!("{source}-wal")).is_file() {
        std::fs::copy(format!("{source}-wal"), format!("{}-wal", db.0)).unwrap();
    }
    let store = SessionStore::connect(&db.0).await.unwrap();
    let sessions = store.list_sessions().await.unwrap();
    let mut totals = [0_u128; 4];
    for row in &sessions {
        let started = Instant::now();
        let truth = full_replay(&store, row.session).await;
        let replay_ms = started.elapsed().as_millis();

        let started = Instant::now();
        let cold = store.read_projection(row.session).await.unwrap();
        let cold_ms = started.elapsed().as_millis();

        let restarted = SessionStore::connect(&db.0).await.unwrap();
        let started = Instant::now();
        let from_snapshot = restarted.read_projection(row.session).await.unwrap();
        let snapshot_ms = started.elapsed().as_millis();

        let started = Instant::now();
        let warm = restarted.read_projection_shared(row.session).await.unwrap();
        let warm_ms = started.elapsed().as_millis();

        assert_eq!(cold, truth, "cold read of {}", row.session);
        assert_eq!(from_snapshot, truth, "snapshot read of {}", row.session);
        assert_eq!(*warm, truth, "warm read of {}", row.session);
        eprintln!(
            "{} events={} full_replay={replay_ms}ms cold={cold_ms}ms snapshot={snapshot_ms}ms warm={warm_ms}ms",
            row.session, row.events
        );
        for (total, ms) in totals
            .iter_mut()
            .zip([replay_ms, cold_ms, snapshot_ms, warm_ms])
        {
            *total += ms;
        }
    }
    eprintln!(
        "sessions={} full_replay={}ms cold={}ms snapshot={}ms warm={}ms",
        sessions.len(),
        totals[0],
        totals[1],
        totals[2],
        totals[3]
    );
}

#[tokio::test]
async fn legacy_envelopes_decode_and_replay_from_sqlite() {
    use hya_native_v3_wire::domain::{Envelope, MessageId};
    use serde_json::json;

    let db = TempDb::new();
    let store = SessionStore::connect(&db.0).await.unwrap();
    let session = SessionId::new();
    let user = MessageId::new();
    let assistant = MessageId::new();
    let markers = [MessageId::new(), MessageId::new(), MessageId::new()];
    let mut payloads = vec![
        json!({"type": "session_titled", "session": session, "title": "legacy"}),
        json!({"type": "message_started", "session": session, "message": user, "role": "user"}),
        json!({"type": "message_started", "session": session, "message": assistant, "role": "assistant"}),
    ];
    for (strategy, marker) in ["local_summarizer", "snap_compact", "handoff"]
        .into_iter()
        .zip(markers)
    {
        payloads.push(json!({
            "type": "message_started", "session": session, "message": marker, "role": "system"
        }));
        payloads.push(json!({
            "type": "context_compacted", "session": session, "message": marker,
            "strategy": strategy, "from_message": user, "to_message": user,
            "folded_count": 1, "input_tokens_est": 100, "threshold": 75
        }));
    }

    let pool = raw_pool(&db.0).await;
    let mut envelopes = Vec::new();
    for (seq, event) in (1_i64..).zip(payloads) {
        let envelope: Envelope = serde_json::from_value(json!({
            "seq": seq, "ts_millis": seq, "event": event
        }))
        .unwrap();
        sqlx::query("INSERT INTO event_log (seq, session_id, payload, ts) VALUES (?, ?, ?, ?)")
            .bind(seq)
            .bind(session.storage_key())
            .bind(event.to_string())
            .bind(seq)
            .execute(&pool)
            .await
            .unwrap();
        envelopes.push(envelope);
    }
    assert_eq!(store.replay(session).await.unwrap(), envelopes);
    let projection = store.read_projection(session).await.unwrap();
    assert_eq!(projection, Projection::from_events(&envelopes));
    assert!(projection.extensions.is_empty());
    assert_eq!(
        projection
            .session
            .messages
            .iter()
            .map(|row| row.id)
            .collect::<Vec<_>>(),
        [user, markers[2], markers[1], markers[0], assistant]
    );
}
