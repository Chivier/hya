//! Bundle-owned projection state. Each successful apply transfers one immutable
//! generation to the host; copying a fold shares the lease on its base.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use futures::future::BoxFuture;
use hya_native_v3_wire::domain::{Envelope, Event, PartId, PartProjection, Projection, SessionId};
use serde_json::value::RawValue as RawJson;

use crate::store::StoreError;

/// Maximum envelopes passed in one reducer boundary call.
pub const STATEFUL_REDUCER_BATCH_EVENTS: usize = 32;

/// Opaque generation ID, local to one reducer instance.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StateHandle(pub u64);

/// A leased generation and its attributed bundle heap size.
#[derive(Clone, Copy, Debug)]
pub struct ReducerState {
    /// Generation ID owned by the caller.
    pub handle: StateHandle,
    /// Bytes of bundle heap attributed to this generation.
    pub retained_bytes: usize,
}

/// Atomic result of applying an ordered batch.
pub struct ReducerBatch {
    /// State at the batch watermark.
    pub state: ReducerState,
    /// Whether the serialized JSON view changed.
    pub dirty: bool,
    /// Transcript replacements in event order.
    pub tool_output_overrides: Vec<(PartId, String)>,
}

/// Synchronous and async reducer interface injected into the store by the native loader.
///
/// Calls may run concurrently on independent chains. Apply must keep its base
/// readable and return a new lease, or return the base ID for a clean batch.
/// Snapshot bytes are JSON and must round-trip through restore.
pub trait StatefulReducer: Send + Sync {
    /// ID of the bundle that owns this reducer.
    fn bundle_id(&self) -> &str;
    /// Version of the snapshot schema and fold semantics.
    fn schema_version(&self) -> u32;
    /// Optional implementation digest (e.g. bundle prepared digest) so
    /// upgrades that keep the same `schema_version` never reuse stale snapshots.
    fn digest(&self) -> Option<&str> {
        None
    }
    /// Other bundles whose extension events this reducer observes.
    fn observed_bundles(&self) -> &[String];
    /// Create an empty, independently owned generation.
    fn create_initial(&self, session: SessionId) -> Result<ReducerState, StoreError>;
    /// Restore an independent generation from a persisted JSON view.
    fn restore_snapshot(
        &self,
        session: SessionId,
        seq: u64,
        json: &[u8],
    ) -> Result<ReducerState, StoreError>;
    /// Fold the batch atomically while preserving the base generation.
    fn apply_batch(
        &self,
        base: StateHandle,
        events: &[&Envelope],
    ) -> Result<ReducerBatch, StoreError>;
    /// Serialize this generation as JSON.
    fn snapshot(&self, handle: StateHandle) -> Result<Arc<RawJson>, StoreError>;
    /// Release leases that the host no longer needs.
    fn release_states(&self, handles: &[StateHandle]);

    /// Async counterpart to [`Self::create_initial`]. Default delegates to sync.
    fn create_initial_async<'a>(
        &'a self,
        session: SessionId,
    ) -> BoxFuture<'a, Result<ReducerState, StoreError>> {
        Box::pin(std::future::ready(self.create_initial(session)))
    }

    /// Async counterpart to [`Self::restore_snapshot`]. Default delegates to sync.
    fn restore_snapshot_async<'a>(
        &'a self,
        session: SessionId,
        seq: u64,
        json: &'a [u8],
    ) -> BoxFuture<'a, Result<ReducerState, StoreError>> {
        Box::pin(std::future::ready(
            self.restore_snapshot(session, seq, json),
        ))
    }

    /// Async counterpart to [`Self::apply_batch`]. Default delegates to sync.
    fn apply_batch_async<'a>(
        &'a self,
        base: StateHandle,
        events: &'a [&'a Envelope],
    ) -> BoxFuture<'a, Result<ReducerBatch, StoreError>> {
        Box::pin(std::future::ready(self.apply_batch(base, events)))
    }

    /// Async counterpart to [`Self::snapshot`]. Default delegates to sync.
    fn snapshot_async<'a>(
        &'a self,
        handle: StateHandle,
    ) -> BoxFuture<'a, Result<Arc<RawJson>, StoreError>> {
        Box::pin(std::future::ready(self.snapshot(handle)))
    }
}

static NEXT_REGISTRY_ID: AtomicU64 = AtomicU64::new(1);

/// Immutable, shareable set of bundle-owned stateful reducers belonging to one
/// runtime generation.
#[derive(Clone, Default)]
pub struct ReducerRegistry {
    pub(crate) inner: Arc<Registry>,
}

impl ReducerRegistry {
    /// Empty reducer registry (no bundle reducers).
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Build a validated reducer registry from bundle reducers.
    pub fn new(reducers: Vec<Arc<dyn StatefulReducer>>) -> Result<Self, StoreError> {
        Ok(Self {
            inner: Arc::new(Registry::new(reducers)?),
        })
    }

    pub(crate) fn from_arc(inner: Arc<Registry>) -> Self {
        Self { inner }
    }

    /// Monotonic identity of this reducer set (`0` for the empty default).
    #[must_use]
    pub fn id(&self) -> u64 {
        self.inner.id()
    }

    /// Whether this registry has no bundle reducers.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Whether `bundle` has a stateful reducer registered in this generation.
    #[must_use]
    pub fn owns(&self, bundle: &str) -> bool {
        self.inner.owns(bundle)
    }

    /// Canonical snapshot signature covering every reducer in this registry.
    #[must_use]
    pub fn signature(&self) -> String {
        self.inner.signature()
    }

    /// Whether two handles point to the same underlying registry instance.
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

#[derive(Default)]
pub(crate) struct Registry {
    id: u64,
    by_owner: BTreeMap<String, Arc<dyn StatefulReducer>>,
    routes: BTreeMap<String, Vec<Arc<dyn StatefulReducer>>>,
}

impl Registry {
    pub(crate) fn new(reducers: Vec<Arc<dyn StatefulReducer>>) -> Result<Self, StoreError> {
        let mut registry = Self {
            id: NEXT_REGISTRY_ID.fetch_add(1, Ordering::Relaxed),
            ..Self::default()
        };
        for reducer in reducers {
            let owner = reducer.bundle_id();
            if owner.is_empty() || registry.by_owner.contains_key(owner) {
                return Err(StoreError::Reducer(format!(
                    "invalid or duplicate reducer owner {owner:?}"
                )));
            }
            registry.by_owner.insert(owner.to_owned(), reducer);
        }
        for (owner, reducer) in &registry.by_owner {
            registry
                .routes
                .insert(owner.clone(), vec![Arc::clone(reducer)]);
        }
        for (owner, reducer) in &registry.by_owner {
            for observed in reducer.observed_bundles().iter().collect::<BTreeSet<_>>() {
                if observed != owner {
                    registry
                        .routes
                        .entry(observed.clone())
                        .or_default()
                        .push(Arc::clone(reducer));
                }
            }
        }
        Ok(registry)
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn owns(&self, bundle: &str) -> bool {
        self.by_owner.contains_key(bundle)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.by_owner.is_empty()
    }

    pub(crate) fn signature(&self) -> String {
        let mut signature = String::new();
        if !self.is_empty() {
            use std::fmt::Write;
            for (bundle, reducer) in &self.by_owner {
                let observed: BTreeSet<_> = reducer.observed_bundles().iter().collect();
                match reducer.digest() {
                    Some(digest) => {
                        let _ = write!(
                            signature,
                            "\nv3:{bundle:?}@{}#{digest}:{observed:?}",
                            reducer.schema_version()
                        );
                    }
                    None => {
                        let _ = write!(
                            signature,
                            "\nv3:{bundle:?}@{}:{observed:?}",
                            reducer.schema_version()
                        );
                    }
                }
            }
        }
        signature
    }

    pub(crate) fn route<'a>(
        &self,
        event: &'a Envelope,
    ) -> Option<(&'a str, &[Arc<dyn StatefulReducer>])> {
        if let Event::Extension { bundle, .. } = &event.event {
            self.routes
                .get(bundle)
                .map(|route| (bundle.as_str(), route.as_slice()))
        } else {
            None
        }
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

type Snapshot = Arc<OnceLock<Result<Arc<RawJson>, StoreError>>>;
type ParsedSnapshot = Arc<OnceLock<Result<serde_json::Value, StoreError>>>;

#[derive(Clone)]
struct Generation {
    lease: Arc<Lease>,
    retained_bytes: usize,
    snapshot: Snapshot,
    parsed: ParsedSnapshot,
}

impl Generation {
    fn new(reducer: &Arc<dyn StatefulReducer>, state: ReducerState) -> Self {
        Self {
            lease: Arc::new(Lease {
                reducer: Arc::clone(reducer),
                handle: state.handle,
            }),
            retained_bytes: state.retained_bytes,
            snapshot: Snapshot::default(),
            parsed: ParsedSnapshot::default(),
        }
    }

    #[cfg(test)]
    fn snapshot(&self) -> Result<&Arc<RawJson>, StoreError> {
        self.snapshot
            .get_or_init(|| self.lease.reducer.snapshot(self.lease.handle))
            .as_ref()
            .map_err(Clone::clone)
    }

    async fn snapshot_async(&self) -> Result<Arc<RawJson>, StoreError> {
        if let Some(cached) = self.snapshot.get() {
            return cached.clone();
        }
        let fetched = self.lease.reducer.snapshot_async(self.lease.handle).await;
        let _ = self.snapshot.set(fetched.clone());
        self.snapshot.get().cloned().unwrap_or(fetched)
    }

    #[cfg(test)]
    fn parsed_value(&self) -> Result<&serde_json::Value, StoreError> {
        self.parsed
            .get_or_init(|| {
                let raw = self.snapshot()?;
                serde_json::from_slice(raw.get().as_bytes()).map_err(StoreError::from)
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    async fn parsed_value_async(&self) -> Result<serde_json::Value, StoreError> {
        if let Some(cached) = self.parsed.get() {
            return cached.clone();
        }
        let raw = self.snapshot_async().await?;
        let parsed = serde_json::from_slice(raw.get().as_bytes()).map_err(StoreError::from);
        let _ = self.parsed.set(parsed.clone());
        self.parsed.get().cloned().unwrap_or(parsed)
    }
}

#[derive(Default, Clone)]
pub(crate) struct States {
    generations: BTreeMap<String, Generation>,
}

impl States {
    pub(crate) async fn restore_async(
        registry: &Registry,
        session: SessionId,
        projection: &mut Projection,
    ) -> Result<Arc<Self>, StoreError> {
        let mut states = Self::default();
        for (owner, reducer) in &registry.by_owner {
            if let Some(value) = projection.extensions.get(owner) {
                let raw: Arc<RawJson> = serde_json::value::to_raw_value(value)?.into();
                let state = reducer
                    .restore_snapshot_async(session, projection.last_seq, raw.get().as_bytes())
                    .await?;
                let generation = Generation::new(reducer, state);
                let _ = generation.snapshot.set(Ok(raw));
                let _ = generation.parsed.set(Ok(value.clone()));
                states.generations.insert(owner.clone(), generation);
            }
        }
        Ok(Arc::new(states))
    }

    /// Fold `events` into each reducer of the route. A reducer that fails
    /// loses its generation and joins `failed`; members of `failed` are skipped.
    pub(crate) fn apply(
        states: &mut Arc<Self>,
        session: SessionId,
        reducers: &[Arc<dyn StatefulReducer>],
        events: &[&Envelope],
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
            match states.apply_one(session, reducer, events, &mut overrides) {
                Ok(dirty) => any_dirty |= dirty,
                Err(error) => {
                    tracing::warn!(
                        %session,
                        owner,
                        %error,
                        "bundle reducer failed; its state is absent from this fold"
                    );
                    failed.insert(owner.to_owned());
                }
            }
        }
        (overrides, any_dirty)
    }

    fn apply_one(
        &mut self,
        session: SessionId,
        reducer: &Arc<dyn StatefulReducer>,
        events: &[&Envelope],
        overrides: &mut Vec<(PartId, String)>,
    ) -> Result<bool, StoreError> {
        let owner = reducer.bundle_id();
        let generation = match self.generations.remove(owner) {
            Some(base) => base,
            None => Generation::new(reducer, reducer.create_initial(session)?),
        };
        let batch = reducer.apply_batch(generation.lease.handle, events)?;
        self.install(reducer, generation, batch, overrides)
    }

    /// Async counterpart to [`Self::apply`].
    pub(crate) async fn apply_async<'a>(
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
            match states
                .apply_one_async(session, reducer, events, &mut overrides)
                .await
            {
                Ok(dirty) => any_dirty |= dirty,
                Err(error) => {
                    tracing::warn!(
                        %session,
                        owner,
                        %error,
                        "bundle reducer failed; its state is absent from this fold"
                    );
                    failed.insert(owner.to_owned());
                }
            }
        }
        (overrides, any_dirty)
    }

    async fn apply_one_async<'a>(
        &mut self,
        session: SessionId,
        reducer: &'a Arc<dyn StatefulReducer>,
        events: &'a [&'a Envelope],
        overrides: &mut Vec<(PartId, String)>,
    ) -> Result<bool, StoreError> {
        let owner = reducer.bundle_id();
        let generation = match self.generations.remove(owner) {
            Some(base) => base,
            None => Generation::new(reducer, reducer.create_initial_async(session).await?),
        };
        let batch = reducer
            .apply_batch_async(generation.lease.handle, events)
            .await?;
        self.install(reducer, generation, batch, overrides)
    }

    /// Install the generation `batch` produced from `generation`; returns
    /// whether its view changed.
    fn install(
        &mut self,
        reducer: &Arc<dyn StatefulReducer>,
        mut generation: Generation,
        batch: ReducerBatch,
        overrides: &mut Vec<(PartId, String)>,
    ) -> Result<bool, StoreError> {
        let owner = reducer.bundle_id();
        let mut dirty = false;
        if batch.state.handle != generation.lease.handle {
            let mut next = Generation::new(reducer, batch.state);
            if !batch.dirty {
                next.snapshot = Arc::clone(&generation.snapshot);
                next.parsed = Arc::clone(&generation.parsed);
            } else {
                dirty = true;
            }
            generation = next;
        } else if batch.dirty {
            return Err(StoreError::Reducer(format!(
                "{owner} mutated its base generation"
            )));
        } else {
            generation.retained_bytes = batch.state.retained_bytes;
        }
        self.generations.insert(owner.to_owned(), generation);
        overrides.extend(batch.tool_output_overrides);
        Ok(dirty)
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        self.generations
            .values()
            .map(|state| state.retained_bytes)
            .sum()
    }

    #[cfg(test)]
    pub(crate) fn populate_extensions(
        &self,
        projection: &mut Projection,
    ) -> Result<(), StoreError> {
        for (owner, state) in &self.generations {
            let value = state.parsed_value()?;
            projection.extensions.insert(owner.clone(), value.clone());
        }
        Ok(())
    }

    pub(crate) async fn snapshot_values_async(
        &self,
    ) -> Result<Vec<(String, serde_json::Value)>, StoreError> {
        let mut out = Vec::with_capacity(self.generations.len());
        for (owner, state) in &self.generations {
            out.push((owner.clone(), state.parsed_value_async().await?));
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
}

/// Sidecar for an exact projection revision holding stateful reducer leases.
pub(crate) struct Sidecar {
    pub(crate) states: Arc<States>,
}

impl Sidecar {
    pub(crate) fn new(states: Arc<States>) -> Option<Arc<Self>> {
        (!states.generations.is_empty()).then(|| Arc::new(Self { states }))
    }

    pub(crate) fn bytes(&self) -> usize {
        self.states.retained_bytes()
            + self
                .states
                .generations
                .values()
                .filter_map(|generation| {
                    generation
                        .snapshot
                        .get()?
                        .as_ref()
                        .ok()
                        .map(|raw| raw.get().len())
                })
                .sum::<usize>()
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
