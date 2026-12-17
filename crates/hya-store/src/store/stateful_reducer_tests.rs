#![allow(clippy::unwrap_used, clippy::expect_used)]
use super::StoreError;
use super::stateful_reducer::*;
use hya_domain::domain::{Envelope, Event, SessionId};
use serde_json::value::RawValue as RawJson;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;

const OWNER: &str = "test/owner";

struct Reducer {
    bundle: &'static str,
    observed: Vec<String>,
    calls: Arc<Mutex<Vec<(&'static str, u64)>>>,
    states: Mutex<(u64, BTreeMap<u64, u64>)>,
}

impl Reducer {
    fn save(next: &mut (u64, BTreeMap<u64, u64>), seq: u64) -> ReducerState {
        next.0 += 1;
        next.1.insert(next.0, seq);
        ReducerState {
            handle: StateHandle(next.0),
            retained_bytes: 8,
        }
    }
}

impl StatefulReducer for Reducer {
    fn bundle_id(&self) -> &str {
        self.bundle
    }
    fn schema_version(&self) -> u32 {
        1
    }
    fn observed_bundles(&self) -> &[String] {
        &self.observed
    }
    fn create_initial(&self, _: SessionId) -> Result<ReducerState, StoreError> {
        Ok(Self::save(&mut self.states.lock().unwrap(), 0))
    }
    fn restore_snapshot(&self, _: SessionId, _: u64, _: &[u8]) -> Result<ReducerState, StoreError> {
        unreachable!("this test never persists snapshots")
    }
    fn apply_batch(
        &self,
        base: StateHandle,
        events: &[&Envelope],
    ) -> Result<ReducerBatch, StoreError> {
        let mut states = self.states.lock().unwrap();
        let seq = events.last().unwrap().seq.0;
        assert!(states.1[&base.0] < seq);
        self.calls.lock().unwrap().push((self.bundle, seq));
        Ok(ReducerBatch {
            state: Self::save(&mut states, seq),
            dirty: true,
            tool_output_overrides: vec![],
        })
    }
    fn snapshot(&self, handle: StateHandle) -> Result<Arc<RawJson>, StoreError> {
        Ok(serde_json::value::to_raw_value(&self.states.lock().unwrap().1[&handle.0])?.into())
    }
    fn release_states(&self, handles: &[StateHandle]) {
        let mut states = self.states.lock().unwrap();
        for handle in handles {
            assert!(states.1.remove(&handle.0).is_some());
        }
    }
}

#[tokio::test]
async fn writer_publishes_owner_and_sorted_observers_at_the_same_cut() {
    let _file_store = crate::store::file_store_test_lock().await;
    let dir = std::env::temp_dir().join(format!("hya-stateful-{}", SessionId::new()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("stateful.db");
    let store = crate::store::SessionStore::connect(path.to_str().unwrap())
        .await
        .unwrap()
        .with_projection_snapshot_interval(u64::MAX);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let make = |bundle, observed| {
        Arc::new(Reducer {
            bundle,
            observed,
            calls: calls.clone(),
            states: Mutex::default(),
        })
    };
    let owner = make(OWNER, vec![]);
    let first = make("test/a", vec![OWNER.into()]);
    let last = make("test/z", vec![OWNER.into(), OWNER.into()]);
    store
        .set_stateful_reducers(vec![last.clone(), first.clone(), owner.clone()])
        .unwrap();
    let session = SessionId::new();
    store
        .append_event(
            session,
            &Event::SessionTitled {
                session,
                title: "anchor".into(),
            },
        )
        .await
        .unwrap();
    store.read_projection_shared(session).await.unwrap();
    let event = || Event::Extension {
        session,
        bundle: OWNER.into(),
        kind: "tick".into(),
        payload: serde_json::Value::Null,
    };
    let first_batch = store
        .append_events(session, vec![event(), event()])
        .await
        .unwrap();
    let n = first_batch[1].seq.0;
    let old = store.read_projection_shared(session).await.unwrap();
    assert_eq!(old.last_seq, n);
    assert!(old.extensions.values().all(|value| value == n));
    // A matching watermark alone doesn't establish that the same reducers ran.
    let base = hya_domain::domain::Projection::from_events(&store.replay(session).await.unwrap());
    assert_eq!(base.last_seq, old.last_seq);
    assert_eq!(base.extensions.len(), 1);
    let items = base.extensions.values().next().unwrap().as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(old.extensions.len(), 3);
    assert_eq!(n, 3);
    for key in [OWNER, "test/a", "test/z"] {
        assert_eq!(old.extensions[key], n);
    }
    assert_eq!(
        *calls.lock().unwrap(),
        [(OWNER, n), ("test/a", n), ("test/z", n)]
    );

    let second_batch = store
        .append_events(session, vec![event(), event()])
        .await
        .unwrap();
    let m = second_batch[1].seq.0;
    let new = store.read_projection_shared(session).await.unwrap();
    assert_eq!(new.last_seq, m);
    assert_eq!(new.extensions.len(), 3);
    for owner in new.extensions.keys() {
        assert_eq!(owner.capacity(), owner.as_str().to_owned().capacity());
    }
    assert!(new.extensions.values().all(|value| value == m));
    assert!(old.extensions.values().all(|value| value == n));
    assert_eq!(
        &calls.lock().unwrap()[3..],
        [(OWNER, m), ("test/a", m), ("test/z", m)]
    );

    assert!(store.delete_session(session).await.unwrap());
    // Held public projections contain rendered JSON. Cache eviction can
    // reclaim the native generations without invalidating either reader.
    assert!(owner.states.lock().unwrap().1.is_empty());
    assert!(first.states.lock().unwrap().1.is_empty());
    assert!(last.states.lock().unwrap().1.is_empty());
    assert_eq!(old.extensions[OWNER], n);
    assert_eq!(new.extensions[OWNER], m);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}
