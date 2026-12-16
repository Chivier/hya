//! Bundle-owned projection state. Each successful apply transfers one immutable
//! generation to the host; copying a fold shares the lease on its base.

pub use hya_session::store::reducer::*;
use std::collections::{BTreeMap, BTreeSet};

use std::sync::{Arc, OnceLock};

use hya_domain::domain::{Envelope, Event, PartId, PartProjection, Projection, SessionId};
use serde_json::value::RawValue as RawJson;

use crate::store::StoreError;

/// A live run already has one route. Replay may also cross owner and core
/// events, and needs the full registry to select its next run.
pub(super) trait RouteSource {
    fn run(&self, events: &[&Envelope]) -> Option<(&Route, usize)>;
}

impl RouteSource for Route {
    fn run(&self, events: &[&Envelope]) -> Option<(&Route, usize)> {
        Some((self, events.len()))
    }
}

impl RouteSource for Registry {
    // Only the extension owner determines the route. Probe the registry once
    // for the whole run, even when it spans several reducer calls.
    fn run(&self, events: &[&Envelope]) -> Option<(&Route, usize)> {
        let (first, rest) = events.split_first()?;
        let (owner, route) = self.route(first)?;
        let more = rest
            .iter()
            .take_while(
                |env| matches!(&env.event, Event::Extension {bundle, ..} if bundle == owner),
            )
            .count();
        Some((route, 1 + more))
    }
}

struct Lease {
    reducer: Arc<dyn StatefulReducer>,
    handle: StateHandle,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.reducer.release_states(&[self.handle]);
    }
}

// The raw snapshot and its decoded view are always shared or invalidated
// together. Each can still be initialized independently and cache its error.
#[derive(Default)]
struct Snapshot {
    raw: OnceLock<Result<Arc<RawJson>, StoreError>>,
    parsed: OnceLock<Result<serde_json::Value, StoreError>>,
}

#[derive(Clone)]
struct Generation {
    lease: Arc<Lease>,
    retained_bytes: usize,
    snapshot: Arc<Snapshot>,
}

// A reader can keep an older generation after the projection is advanced.
// Replace only uniquely held allocations. Assignment still drops the old
// lease and releases its handle before a dirty snapshot is discarded.
fn replace_shared<T>(slot: &mut Arc<T>, next: T) {
    if let Some(slot) = Arc::get_mut(slot) {
        *slot = next;
    } else {
        *slot = Arc::new(next);
    }
}

impl Generation {
    fn new(reducer: &Arc<dyn StatefulReducer>, state: ReducerState) -> Self {
        Self {
            lease: Arc::new(Lease {
                reducer: Arc::clone(reducer),
                handle: state.handle,
            }),
            retained_bytes: state.retained_bytes,
            snapshot: Arc::default(),
        }
    }

    #[cfg(test)]
    fn snapshot(&self) -> Result<&Arc<RawJson>, StoreError> {
        self.snapshot
            .raw
            .get_or_init(|| self.lease.reducer.snapshot(self.lease.handle))
            .as_ref()
            .map_err(Clone::clone)
    }

    async fn snapshot_async(&self) -> Result<Arc<RawJson>, StoreError> {
        if let Some(cached) = self.snapshot.raw.get() {
            return cached.clone();
        }
        let fetched = self.lease.reducer.snapshot_async(self.lease.handle).await;
        let _ = self.snapshot.raw.set(fetched.clone());
        self.snapshot.raw.get().cloned().unwrap_or(fetched)
    }

    #[cfg(test)]
    fn parsed_value(&self) -> Result<&serde_json::Value, StoreError> {
        self.snapshot
            .parsed
            .get_or_init(|| {
                let raw = self.snapshot()?;
                serde_json::from_slice(raw.get().as_bytes()).map_err(StoreError::from)
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    async fn parsed_value_async(&self) -> Result<serde_json::Value, StoreError> {
        if let Some(cached) = self.snapshot.parsed.get() {
            return cached.clone();
        }
        let raw = self.snapshot_async().await?;
        let parsed = serde_json::from_slice(raw.get().as_bytes()).map_err(StoreError::from);
        let _ = self.snapshot.parsed.set(parsed.clone());
        self.snapshot.parsed.get().cloned().unwrap_or(parsed)
    }
}

#[derive(Default, Clone)]
pub(crate) struct States {
    // Keep the owner allocation when a lease advances. The projection
    // charges string capacity, so copy back from &str at the view boundary.
    generations: BTreeMap<Box<str>, Generation>,
}

// Sync and async reducers use the same ownership and failure rules. Only
// the latter may suspend, including when a generation is first created.
macro_rules! apply_reducers {
    ($method:ident, $create:ident, $apply:ident $(, $mode:ident $wait:ident)?) => {
        /// Fold `events` into each reducer of the route. A reducer that fails
        /// loses its generation and joins `failed`; members of `failed` are skipped.
        pub(crate) $($mode)? fn $method<'a>(
            states: &mut Arc<Self>,
            session: SessionId,
            reducers: &'a [Arc<dyn StatefulReducer>],
            events: &'a [&'a Envelope],
            failed: &mut BTreeSet<String>,
        ) -> (Vec<(PartId, String)>, bool) {
            let states = Arc::make_mut(states);
            let mut overrides = Vec::new();
            let mut any_dirty = false;
            for reducer in reducers {
                let owner = reducer.bundle_id();
                if failed.contains(owner) {
                    continue;
                }
                let generation = match states.generations.remove_entry(reducer.bundle_id()) {
                    Some((key, generation)) => Ok((Some(key), generation)),
                    None => reducer
                        .$create(session)$(.$wait)?
                        .map(|state| (None, Generation::new(reducer, state))),
                };
                let result = match generation {
                    Ok((key, base)) => reducer
                        .$apply(base.lease.handle, events)$(.$wait)?
                        .and_then(|batch| states.install(reducer, key, base, batch, &mut overrides)),
                    Err(error) => Err(error),
                };
                any_dirty |= Self::record_result(session, owner, result, failed);
            }
            (overrides, any_dirty)
        }
    };
}

impl States {
    pub(crate) async fn restore_async(
        registry: &Registry,
        session: SessionId,
        projection: &mut Projection,
    ) -> Result<Arc<Self>, StoreError> {
        let mut states = Self::default();
        for (owner, reducer) in registry.owners() {
            if let Some(value) = projection.extensions.get(owner) {
                let raw: Arc<RawJson> = serde_json::value::to_raw_value(value)?.into();
                let state = reducer
                    .restore_snapshot_async(session, projection.last_seq, raw.get().as_bytes())
                    .await?;
                let generation = Generation::new(reducer, state);
                let _ = generation.snapshot.raw.set(Ok(raw));
                let _ = generation.snapshot.parsed.set(Ok(value.clone()));
                states.generations.insert(owner.as_str().into(), generation);
            }
        }
        Ok(Arc::new(states))
    }

    apply_reducers!(apply, create_initial, apply_batch);
    apply_reducers!(apply_async, create_initial_async, apply_batch_async, async await);

    fn record_result(
        session: SessionId,
        owner: &str,
        result: Result<bool, StoreError>,
        failed: &mut BTreeSet<String>,
    ) -> bool {
        match result {
            Ok(dirty) => dirty,
            Err(error) => {
                tracing::warn!(
                    %session,
                    owner,
                    %error,
                    "bundle reducer failed; its state is absent from this fold"
                );
                failed.insert(owner.to_owned());
                false
            }
        }
    }

    /// Install the generation `batch` produced from `generation`; returns
    /// whether its view changed.
    fn install(
        &mut self,
        reducer: &Arc<dyn StatefulReducer>,
        key: Option<Box<str>>,
        mut generation: Generation,
        batch: ReducerBatch,
        overrides: &mut Vec<(PartId, String)>,
    ) -> Result<bool, StoreError> {
        let owner = reducer.bundle_id();
        if batch.state.handle != generation.lease.handle {
            replace_shared(
                &mut generation.lease,
                Lease {
                    reducer: Arc::clone(reducer),
                    handle: batch.state.handle,
                },
            );
            if batch.dirty {
                replace_shared(&mut generation.snapshot, Snapshot::default());
            }
        } else if batch.dirty {
            return Err(StoreError::Reducer(format!(
                "{owner} mutated its base generation"
            )));
        }
        generation.retained_bytes = batch.state.retained_bytes;
        let key = key
            .filter(|k| k.as_ref() == owner)
            .unwrap_or_else(|| owner.into());
        self.generations.insert(key, generation);
        overrides.extend(batch.tool_output_overrides);
        Ok(batch.dirty)
    }

    #[cfg(test)]
    pub(crate) fn populate_extensions(
        &self,
        projection: &mut Projection,
    ) -> Result<(), StoreError> {
        for (owner, state) in &self.generations {
            let value = state.parsed_value()?;
            projection
                .extensions
                .insert(owner.as_ref().to_owned(), value.clone());
        }
        Ok(())
    }

    pub(crate) async fn snapshot_values_async(
        &self,
    ) -> Result<Vec<(String, serde_json::Value)>, StoreError> {
        let mut out = Vec::with_capacity(self.generations.len());
        for (owner, state) in &self.generations {
            out.push((owner.as_ref().to_owned(), state.parsed_value_async().await?));
        }
        Ok(out)
    }

    pub(crate) async fn view_async(
        &self,
        projection: &Arc<Projection>,
    ) -> Result<Arc<Projection>, StoreError> {
        if self.generations.is_empty() {
            return Ok(Arc::clone(projection));
        }
        let values = self.snapshot_values_async().await?;
        let mut view = Projection::clone(projection);
        for (owner, value) in values {
            view.extensions.insert(owner, value);
        }
        Ok(Arc::new(view))
    }

    /// Only keep a sidecar while the projection has live reducer leases.
    pub(crate) fn into_sidecar(self: Arc<Self>) -> Option<Arc<Self>> {
        (!self.generations.is_empty()).then_some(self)
    }

    pub(crate) fn bytes(&self) -> usize {
        self.generations
            .values()
            .map(|g| {
                let raw = g.snapshot.raw.get().and_then(|v| v.as_ref().ok());
                g.retained_bytes + raw.map_or(0, |json| json.get().len())
            })
            .sum()
    }
}

/// Replace projected tool output notices with the latest override per part.
pub(crate) fn replace_tool_outputs(projection: &mut Projection, outputs: Vec<(PartId, String)>) {
    if outputs.len() == 1 {
        let Some((id, output)) = outputs.into_iter().next() else {
            return;
        };
        if let Some(PartProjection::Tool {
            eviction_notice, ..
        }) = projection
            .session
            .messages
            .iter_mut()
            .rev()
            .flat_map(|row| &mut row.parts)
            .find(|part| part.id() == id)
        {
            *eviction_notice = Some(output);
        }
        return;
    }
    if outputs.is_empty() {
        return;
    }
    let mut by_part: std::collections::HashMap<_, _> = outputs.into_iter().collect();
    for part in projection
        .session
        .messages
        .iter_mut()
        .rev()
        .flat_map(|row| &mut row.parts)
    {
        if let PartProjection::Tool {
            id,
            eviction_notice,
            ..
        } = part
            && let Some(output) = by_part.remove(id)
        {
            *eviction_notice = Some(output);
            if by_part.is_empty() {
                return;
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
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
        fn restore_snapshot(
            &self,
            _: SessionId,
            _: u64,
            _: &[u8],
        ) -> Result<ReducerState, StoreError> {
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
        let base =
            hya_domain::domain::Projection::from_events(&store.replay(session).await.unwrap());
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
}
