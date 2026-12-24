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

/// Contract identity checked before allowing a cross-bundle `hya.reducer/<ns>` takeover.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReducerContract {
    /// Reducer schema version.
    pub schema_version: u32,
    /// Optional schema SHA-256 digest; required to match on cross-bundle takeover.
    pub schema_sha256: Option<[u8; 32]>,
}

/// Synchronous and async reducer interface injected into the store by the native loader.
///
/// Calls may run concurrently on independent chains. Apply must keep its base
/// readable and return a new lease, or return the base ID for a clean batch.
/// Snapshot bytes are JSON and must round-trip through restore.
pub trait StatefulReducer: Send + Sync {
    /// ID of the bundle that owns this reducer.
    fn bundle_id(&self) -> &str;
    /// Target event namespace this reducer folds (defaults to [`Self::bundle_id`]).
    /// When different from [`Self::bundle_id`], represents a cross-bundle
    /// `hya.reducer/<namespace>` takeover subject to contract verification.
    fn target_namespace(&self) -> &str {
        self.bundle_id()
    }
    /// Version of the snapshot schema and fold semantics.
    fn schema_version(&self) -> u32;
    /// Optional schema SHA-256 digest for cross-bundle takeover verification.
    fn schema_sha256(&self) -> Option<[u8; 32]> {
        None
    }
    /// Contract descriptor used for cross-bundle reducer takeover checks.
    fn contract(&self) -> ReducerContract {
        ReducerContract {
            schema_version: self.schema_version(),
            schema_sha256: self.schema_sha256(),
        }
    }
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

    /// Build a validated reducer registry checking cross-bundle `hya.reducer/<ns>`
    /// takeovers against the prior `(schema_version, schema_sha256)` contracts.
    pub fn new_with_contracts(
        reducers: Vec<Arc<dyn StatefulReducer>>,
        expected_contracts: &BTreeMap<String, ReducerContract>,
    ) -> Result<Self, StoreError> {
        Ok(Self {
            inner: Arc::new(Registry::new_with_contracts(reducers, expected_contracts)?),
        })
    }

    /// Extract active `(schema_version, schema_sha256)` reducer contracts by namespace.
    #[must_use]
    pub fn contracts(&self) -> BTreeMap<String, ReducerContract> {
        self.inner.contracts()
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
        Self::new_with_contracts(reducers, &BTreeMap::new())
    }

    /// Build a reducer registry validating any cross-bundle `hya.reducer/<ns>`
    /// takeover against the prior owner's `(schema_version, schema_sha256)` contract.
    ///
    /// `Event::Extension` stays isolated to its original `owner_bundle` unless
    /// the replacement explicitly targets `namespace` AND matches both
    /// `schema_version` and `schema_sha256` of `expected_contracts[namespace]`.
    pub fn new_with_contracts(
        reducers: Vec<Arc<dyn StatefulReducer>>,
        expected_contracts: &BTreeMap<String, ReducerContract>,
    ) -> Result<Self, StoreError> {
        let mut registry = Self {
            id: NEXT_REGISTRY_ID.fetch_add(1, Ordering::Relaxed),
            ..Self::default()
        };
        for reducer in reducers {
            let owner = reducer.bundle_id();
            let target = reducer.target_namespace();
            if owner.is_empty() || target.is_empty() || registry.by_owner.contains_key(target) {
                return Err(StoreError::Reducer(format!(
                    "invalid or duplicate reducer owner {owner:?} (namespace {target:?})"
                )));
            }
            if target != owner {
                let candidate = reducer.contract();
                let Some(expected) = expected_contracts.get(target) else {
                    return Err(StoreError::Reducer(format!(
                        "cross-bundle reducer takeover by {owner:?} for namespace {target:?} requires an explicit contract"
                    )));
                };
                if candidate.schema_version != expected.schema_version
                    || expected.schema_sha256.is_none()
                    || candidate.schema_sha256 != expected.schema_sha256
                {
                    return Err(StoreError::Reducer(format!(
                        "cross-bundle reducer takeover by {owner:?} for namespace {target:?} failed (schema_version, schema_sha256) contract check"
                    )));
                }
            }
            registry.by_owner.insert(target.to_owned(), reducer);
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

    /// Extract `(schema_version, schema_sha256)` contracts for all active namespaces.
    #[must_use]
    pub fn contracts(&self) -> BTreeMap<String, ReducerContract> {
        self.by_owner
            .iter()
            .map(|(ns, r)| (ns.clone(), r.contract()))
            .collect()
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

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod contract_tests {
    use super::*;

    struct StubReducer {
        bundle: &'static str,
        target: &'static str,
        version: u32,
        sha: Option<[u8; 32]>,
    }

    impl StatefulReducer for StubReducer {
        fn bundle_id(&self) -> &str {
            self.bundle
        }
        fn target_namespace(&self) -> &str {
            self.target
        }
        fn schema_version(&self) -> u32 {
            self.version
        }
        fn schema_sha256(&self) -> Option<[u8; 32]> {
            self.sha
        }
        fn observed_bundles(&self) -> &[String] {
            &[]
        }
        fn create_initial(&self, _: SessionId) -> Result<ReducerState, StoreError> {
            Ok(ReducerState {
                handle: StateHandle(1),
                retained_bytes: 0,
            })
        }
        fn restore_snapshot(
            &self,
            _: SessionId,
            _: u64,
            _: &[u8],
        ) -> Result<ReducerState, StoreError> {
            Ok(ReducerState {
                handle: StateHandle(1),
                retained_bytes: 0,
            })
        }
        fn apply_batch(
            &self,
            base: StateHandle,
            _: &[&Envelope],
        ) -> Result<ReducerBatch, StoreError> {
            Ok(ReducerBatch {
                state: ReducerState {
                    handle: base,
                    retained_bytes: 0,
                },
                dirty: false,
                tool_output_overrides: Vec::new(),
            })
        }
        fn snapshot(&self, _: StateHandle) -> Result<Arc<RawJson>, StoreError> {
            Err(StoreError::Reducer("unused".into()))
        }
        fn release_states(&self, _: &[StateHandle]) {}
    }

    #[test]
    fn cross_bundle_reducer_takeover_requires_matching_schema_version_and_sha256() {
        let orig = Arc::new(StubReducer {
            bundle: "acme/orig",
            target: "acme/orig",
            version: 2,
            sha: Some([7u8; 32]),
        });
        let base_reg = Registry::new(vec![orig]).expect("owner registration succeeds");
        let contracts = base_reg.contracts();

        // Matching (schema_version, schema_sha256) allows takeover.
        let ok_takeover = Arc::new(StubReducer {
            bundle: "other/replacement",
            target: "acme/orig",
            version: 2,
            sha: Some([7u8; 32]),
        });
        let reg = Registry::new_with_contracts(vec![ok_takeover], &contracts)
            .expect("matching contract takeover succeeds");
        assert!(reg.owns("acme/orig"));

        // Mismatched schema_sha256 is rejected.
        let bad_sha = Arc::new(StubReducer {
            bundle: "other/replacement",
            target: "acme/orig",
            version: 2,
            sha: Some([9u8; 32]),
        });
        assert!(Registry::new_with_contracts(vec![bad_sha], &contracts).is_err());

        // Mismatched schema_version is rejected.
        let bad_ver = Arc::new(StubReducer {
            bundle: "other/replacement",
            target: "acme/orig",
            version: 3,
            sha: Some([7u8; 32]),
        });
        assert!(Registry::new_with_contracts(vec![bad_ver], &contracts).is_err());

        // Missing prior contract is rejected.
        let no_contract = Arc::new(StubReducer {
            bundle: "other/replacement",
            target: "acme/orig",
            version: 2,
            sha: Some([7u8; 32]),
        });
        assert!(Registry::new_with_contracts(vec![no_contract], &BTreeMap::new()).is_err());
    }
}
