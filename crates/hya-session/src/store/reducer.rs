//! Immutable reducer routing shared between session generations, loaders and replay.
use super::StoreError;
use futures::future::BoxFuture;
use hya_domain::domain::{Envelope, Event, PartId, SessionId};
use serde_json::value::RawValue as RawJson;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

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
    inner: Arc<Registry>,
}

impl ReducerRegistry {
    /// Share the exact registry captured by a projection cache or session pin.
    pub fn shared(&self) -> &Arc<Registry> {
        &self.inner
    }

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

    pub fn from_arc(inner: Arc<Registry>) -> Self {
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

/// An owner, if present, runs before its observers in bundle ID order.
#[derive(Default)]
pub struct Route {
    pub owned: bool,
    pub reducers: Vec<Arc<dyn StatefulReducer>>,
}

#[derive(Default)]
pub struct Registry {
    id: u64,
    by_owner: BTreeMap<String, Arc<dyn StatefulReducer>>,
    routes: BTreeMap<String, Route>,
}

impl Registry {
    pub fn owners(&self) -> &BTreeMap<String, Arc<dyn StatefulReducer>> {
        &self.by_owner
    }

    pub fn new(reducers: Vec<Arc<dyn StatefulReducer>>) -> Result<Self, StoreError> {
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
            registry.routes.insert(
                owner.clone(),
                Route {
                    owned: true,
                    reducers: vec![Arc::clone(reducer)],
                },
            );
        }
        for (owner, reducer) in &registry.by_owner {
            for observed in reducer.observed_bundles().iter().collect::<BTreeSet<_>>() {
                if observed != owner {
                    registry
                        .routes
                        .entry(observed.clone())
                        .or_default()
                        .reducers
                        .push(Arc::clone(reducer));
                }
            }
        }
        Ok(registry)
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn owns(&self, bundle: &str) -> bool {
        self.by_owner.contains_key(bundle)
    }

    pub fn is_empty(&self) -> bool {
        self.by_owner.is_empty()
    }

    pub fn signature(&self) -> String {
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

    pub fn route<'a>(&self, event: &'a Envelope) -> Option<(&'a str, &Route)> {
        let Event::Extension { bundle, .. } = &event.event else {
            return None;
        };
        Some((bundle, self.routes.get(bundle)?))
    }
}
