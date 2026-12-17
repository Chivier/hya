//! Tests for zero-overhead `Arc<RuntimeGeneration>` isolation, subagent
//! inheritance, interrupt+restart rotation, explicit `/reload` rebinding,
//! and refcount-driven teardown of retired generation resources.

#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use hya_domain::domain::{Envelope, SessionId};
use hya_store::store::{
    ReducerBatch, ReducerRegistry, ReducerState, SessionStore, StateHandle, StatefulReducer,
    StoreError,
};
use serde_json::value::RawValue as RawJson;
use tokio_util::sync::CancellationToken;

use crate::engine::{
    AgentCatalog, CreateSession, EventBus, RuntimeConfigUpdate, RuntimeRegistry, RuntimeSource,
    RuntimeSourceId, RuntimeSourceKind, RuntimeSourceOwner, SessionEngine, SessionGenerationInfo,
    SessionRebindError,
};
use crate::provider::{ModelRouting, ProviderCatalogSnapshot, ProviderRouter, ReasoningEffort};
use crate::tool::{PermissionPlane, PermissionPolicy, ToolRegistry};

const OLD_COMPACT_CONTEXT: u32 = 4_000;
const OLD_BUNDLE_IDLE: Duration = Duration::from_secs(240);

struct DropProbe {
    dropped: Arc<AtomicBool>,
}

impl RuntimeSourceOwner for DropProbe {}

impl Drop for DropProbe {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::Release);
    }
}

struct TagReducer {
    bundle: &'static str,
    digest: &'static str,
    tag: &'static str,
    next: AtomicU64,
}

impl TagReducer {
    fn new(bundle: &'static str, digest: &'static str, tag: &'static str) -> Arc<Self> {
        Arc::new(Self {
            bundle,
            digest,
            tag,
            next: AtomicU64::new(1),
        })
    }
}

impl StatefulReducer for TagReducer {
    fn bundle_id(&self) -> &str {
        self.bundle
    }
    fn schema_version(&self) -> u32 {
        1
    }
    fn digest(&self) -> Option<&str> {
        Some(self.digest)
    }
    fn observed_bundles(&self) -> &[String] {
        &[]
    }
    fn create_initial(&self, _: SessionId) -> Result<ReducerState, StoreError> {
        Ok(ReducerState {
            handle: StateHandle(self.next.fetch_add(1, Ordering::Relaxed)),
            retained_bytes: 8,
        })
    }
    fn restore_snapshot(&self, _: SessionId, _: u64, _: &[u8]) -> Result<ReducerState, StoreError> {
        self.create_initial(SessionId::new())
    }
    fn apply_batch(&self, _: StateHandle, _: &[&Envelope]) -> Result<ReducerBatch, StoreError> {
        Ok(ReducerBatch {
            state: self.create_initial(SessionId::new())?,
            dirty: true,
            tool_output_overrides: vec![],
        })
    }
    fn snapshot(&self, _: StateHandle) -> Result<Arc<RawJson>, StoreError> {
        Ok(serde_json::value::to_raw_value(&self.tag)?.into())
    }
    fn release_states(&self, _: &[StateHandle]) {}
}

fn empty_bundle_source(
    id: &str,
    digest: [u8; 32],
    owner: Arc<dyn RuntimeSourceOwner>,
) -> RuntimeSource {
    RuntimeSource::new(RuntimeSourceId::bundle(id), digest, owner, Vec::new())
}

async fn make_engine(
    router: Arc<dyn ModelRouting>,
) -> (Arc<SessionEngine>, Arc<RuntimeRegistry>, SessionStore) {
    let store = SessionStore::connect(":memory:").await.unwrap();
    let bus = EventBus::new(64);
    let catalog =
        Arc::new(AgentCatalog::new(Arc::new(crate::bundle::BundleCatalog::default())).unwrap());
    let runtime = Arc::new(RuntimeRegistry::new(ToolRegistry::default(), catalog));
    let (permissions, _rx) = PermissionPlane::new(PermissionPolicy::default());
    let engine = Arc::new(
        SessionEngine::new(
            store.clone(),
            router,
            Arc::clone(&runtime),
            permissions,
            bus,
        )
        .with_global_reasoning(Some(ReasoningEffort::Low))
        .with_compact_max_context(OLD_COMPACT_CONTEXT)
        .with_bundle_session_idle(OLD_BUNDLE_IDLE),
    );
    (engine, runtime, store)
}

fn create_spec(parent: Option<SessionId>, workdir: &std::path::Path) -> CreateSession {
    super::engine::fixture::project(
        parent,
        "main",
        "hya/offline",
        workdir.to_string_lossy().into_owned(),
    )
}

#[tokio::test]
async fn on_demand_routing_drives_real_turns_until_session_rebind() {
    use super::engine::fixture::TestTurn as _;
    use crate::provider::{Provider, ResolvedRoute};
    use crate::provider_test_support::{FakeProvider, FakeStep};
    use hya_domain::domain::{FinishReason, ModelRef};

    // Deliberately has no provider list, catalog or router cache.
    struct OnDemand(Arc<dyn Provider>);
    impl ModelRouting for OnDemand {
        fn route(&self, model: &ModelRef) -> Option<Arc<ResolvedRoute>> {
            if model.as_str() != "hya/offline" {
                return None;
            }
            ResolvedRoute::for_model(self.0.clone(), model)
        }
    }
    let provider = || {
        Arc::new(FakeProvider::scripted(vec![
            FakeStep::Text("done".into()),
            FakeStep::Finish(FinishReason::Stop),
        ]))
    };
    let (v1, v2) = (provider(), provider());
    let (engine, _, _) = make_engine(Arc::new(OnDemand(v1.clone()))).await;
    let router = engine.provider_router();
    assert!(router.providers().is_empty());
    assert!(router.resolve(&"unknown".into()).is_none());
    assert!(
        router
            .capabilities(&"hya/offline".into())
            .unwrap()
            .streaming_tool_calls
    );
    let dir = tempfile::tempdir().unwrap();
    let session = engine.create(create_spec(None, dir.path())).await.unwrap();
    let agent = super::engine::fixture::agent("main", "hya/offline", dir.path().into());
    engine.publish_provider_catalog(
        Arc::new(OnDemand(v2.clone())),
        Arc::new(ProviderCatalogSnapshot::build([], [], None)),
    );
    for (before, after) in [(1, 0), (1, 1)] {
        engine.admit_ok(session, "hello".into()).await;
        let finish = engine
            .run_turn(session, &agent, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(finish, FinishReason::Stop);
        assert_eq!((v1.requests().len(), v2.requests().len()), (before, after));
        if after == 0 {
            engine.rebind_session_generation(session).unwrap();
        }
    }
}

#[tokio::test]
async fn live_upgrade_isolates_running_session_and_subagents_and_drops_on_rebind() {
    let dir = tempfile::tempdir().unwrap();
    let router_v1: Arc<dyn ModelRouting> = Arc::new(ProviderRouter::new());
    let (engine, runtime, store) = make_engine(Arc::clone(&router_v1)).await;

    // Publish Generation 1 with bundle owner probe + reducer v1.
    let v1_dropped = Arc::new(AtomicBool::new(false));
    let reg_v1 =
        ReducerRegistry::new(vec![TagReducer::new("acme.gen", "sha256:v1", "v1")]).unwrap();
    engine.publish_reducers(reg_v1.clone());
    runtime
        .refresh(|cand| {
            cand.replace_sources_of_kind(
                RuntimeSourceKind::Bundle,
                vec![empty_bundle_source(
                    "acme.gen",
                    [1u8; 32],
                    Arc::new(DropProbe {
                        dropped: Arc::clone(&v1_dropped),
                    }),
                )],
            )
        })
        .unwrap();
    let g1 = engine.current_generation_id();

    // Create root session S1 at G1.
    let s1 = engine.create(create_spec(None, dir.path())).await.unwrap();
    assert_eq!(
        engine.session_generation_info(s1),
        SessionGenerationInfo {
            runtime_generation: g1,
            latest_generation: g1,
            reload_pending: false,
        }
    );
    assert!(Arc::ptr_eq(
        &engine.provider_router_for_session(Some(s1)),
        &router_v1
    ));

    // Live upgrade to Generation 2: new provider router, new config, new reducer, new bundle source.
    let router_v2: Arc<dyn ModelRouting> = Arc::new(ProviderRouter::new());
    let reg_v2 =
        ReducerRegistry::new(vec![TagReducer::new("acme.gen", "sha256:v2", "v2")]).unwrap();
    engine.publish_provider_catalog(
        Arc::clone(&router_v2),
        Arc::new(ProviderCatalogSnapshot::build([], [], None)),
    );
    engine.publish_config_update(RuntimeConfigUpdate {
        global_reasoning: Some(Some(ReasoningEffort::High)),
        compact_max_context: Some(8_000),
        bundle_session_idle: Some(Duration::from_secs(120)),
        ..Default::default()
    });
    engine.store().set_reducer_registry(&reg_v2);
    let v2_dropped = Arc::new(AtomicBool::new(false));
    runtime
        .refresh(|cand| {
            cand.replace_sources_of_kind(
                RuntimeSourceKind::Bundle,
                vec![empty_bundle_source(
                    "acme.gen",
                    [2u8; 32],
                    Arc::new(DropProbe {
                        dropped: Arc::clone(&v2_dropped),
                    }),
                )],
            )
        })
        .unwrap();
    let g2 = engine.current_generation_id();
    assert!(g2 > g1);

    // 1. S1 stays pinned to G1 (provider router, reasoning, reducers, owner still alive).
    assert_eq!(
        engine.session_generation_info(s1),
        SessionGenerationInfo {
            runtime_generation: g1,
            latest_generation: g2,
            reload_pending: false,
        }
    );
    assert!(Arc::ptr_eq(
        &engine.provider_router_for_session(Some(s1)),
        &router_v1
    ));
    {
        let pinned = engine.pinned_generation(s1).unwrap();
        assert_eq!(pinned.global_reasoning(), Some(ReasoningEffort::Low));
        assert_eq!(pinned.compact_max_context(), OLD_COMPACT_CONTEXT);
        assert_eq!(pinned.bundle_session_idle(), OLD_BUNDLE_IDLE);
    }
    assert_eq!(store.session_reducer_registry(s1).id(), reg_v1.id());
    assert!(
        !v1_dropped.load(Ordering::Acquire),
        "G1 resources must remain live while S1 is pinned"
    );

    // 2. Subagent C1 spawned AFTER hot-reload inherits S1's G1 (not G2!).
    let c1 = engine
        .create(create_spec(Some(s1), dir.path()))
        .await
        .unwrap();
    assert_eq!(engine.session_generation_info(c1).runtime_generation, g1);
    assert!(Arc::ptr_eq(
        &engine.provider_router_for_session(Some(c1)),
        &router_v1
    ));
    assert_eq!(store.session_reducer_registry(c1).id(), reg_v1.id());
    store
        .append_event(
            c1,
            &crate::events::extension(c1, "acme.gen".into(), "ping".into(), serde_json::json!({})),
        )
        .await
        .unwrap();
    let c1_proj = store.read_projection_shared(c1).await.unwrap();
    assert_eq!(
        c1_proj.extensions.get("acme.gen").unwrap(),
        &serde_json::json!("v1")
    );

    // 3. Brand-new root session S2 gets G2 immediately.
    let s2 = engine.create(create_spec(None, dir.path())).await.unwrap();
    assert_eq!(
        engine.session_generation_info(s2),
        SessionGenerationInfo {
            runtime_generation: g2,
            latest_generation: g2,
            reload_pending: false,
        }
    );
    assert!(Arc::ptr_eq(
        &engine.provider_router_for_session(Some(s2)),
        &router_v2
    ));
    let latest = engine.pinned_generation(s2).unwrap();
    assert_eq!(latest.global_reasoning(), Some(ReasoningEffort::High));
    assert_eq!(latest.compact_max_context(), 8_000);
    assert_eq!(latest.bundle_session_idle(), Duration::from_secs(120));
    assert_eq!(engine.bundle_session_idle_secs(), 120);
    assert_eq!(store.session_reducer_registry(s2).id(), reg_v2.id());

    // 4. Busy rebind returns Err(Busy) and marks reload_pending without dropping G1.
    let cancel = CancellationToken::new();
    let lease = engine.begin_turn(s1, &cancel).await.unwrap().unwrap();
    assert!(engine.pinned_active_roots().contains(&s1));
    assert!(matches!(
        engine.rebind_session_generation(s1),
        Err(SessionRebindError::Busy)
    ));
    assert!(engine.session_generation_info(s1).reload_pending);
    assert!(!v1_dropped.load(Ordering::Acquire));

    // Drop the active turn lease so S1 becomes idle, then explicitly rebind S1 -> G2.
    drop(lease);
    assert!(!engine.pinned_active_roots().contains(&s1));
    let (prev, next) = engine.rebind_session_generation(s1).unwrap();
    assert_eq!((prev, next), (g1, g2));
    assert!(Arc::ptr_eq(&engine.pinned_generation(s1).unwrap(), &latest));
    assert_eq!(
        engine.session_generation_info(s1),
        SessionGenerationInfo {
            runtime_generation: g2,
            latest_generation: g2,
            reload_pending: false,
        }
    );
    assert!(Arc::ptr_eq(
        &engine.provider_router_for_session(Some(s1)),
        &router_v2
    ));
    assert_eq!(store.session_reducer_registry(s1).id(), reg_v2.id());
    assert_eq!(store.session_reducer_registry(c1).id(), reg_v2.id());

    // 5. With no pinned session referencing G1 anymore, G1's owner drops cleanly.
    assert!(
        v1_dropped.load(Ordering::Acquire),
        "G1 owner must drop once the last pinned session rebinds to G2"
    );
    assert!(!v2_dropped.load(Ordering::Acquire));
}

#[tokio::test]
async fn interrupt_and_restart_rotates_root_but_child_cancel_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let router_v1: Arc<dyn ModelRouting> = Arc::new(ProviderRouter::new());
    let (engine, _runtime, _store) = make_engine(Arc::clone(&router_v1)).await;

    let s1 = engine.create(create_spec(None, dir.path())).await.unwrap();
    let g1 = engine.session_generation_info(s1).runtime_generation;
    let c1 = engine
        .create(create_spec(Some(s1), dir.path()))
        .await
        .unwrap();

    // Publish Generation 2.
    let router_v2: Arc<dyn ModelRouting> = Arc::new(ProviderRouter::new());
    engine.publish_provider_catalog(
        Arc::clone(&router_v2),
        Arc::new(ProviderCatalogSnapshot::build([], [], None)),
    );
    let g2 = engine.current_generation_id();
    assert!(g2 > g1);

    // Cancelling a child subagent does NOT arm root rotation while root continues.
    engine.cancel_user_turn(c1);
    assert!(!engine.session_generation_info(s1).reload_pending);

    // Interrupting the root session arms rebind-on-next-start.
    let cancel = CancellationToken::new();
    let lease = engine.begin_turn(s1, &cancel).await.unwrap().unwrap();
    assert!(engine.cancel_user_turn(s1));
    assert!(engine.session_generation_info(s1).reload_pending);
    drop(lease);

    // Restarting a turn on S1 rotates S1 to G2 automatically!
    let restart_cancel = CancellationToken::new();
    let restart_lease = engine
        .begin_turn(s1, &restart_cancel)
        .await
        .unwrap()
        .unwrap();
    let _binding = engine.prepare_turn_runtime(&restart_lease).await.unwrap();
    assert_eq!(
        engine.session_generation_info(s1),
        SessionGenerationInfo {
            runtime_generation: g2,
            latest_generation: g2,
            reload_pending: false,
        }
    );
    assert!(Arc::ptr_eq(
        &engine.provider_router_for_session(Some(s1)),
        &router_v2
    ));
    drop(restart_lease);
}

#[tokio::test]
async fn concurrent_catalog_and_config_writes_share_one_generation_order() {
    let (engine, _, _) = make_engine(Arc::new(ProviderRouter::new())).await;
    let start = std::sync::Barrier::new(4);
    let initial = engine.current_generation_id();
    let mut committed = std::thread::scope(|scope| {
        let mut writers = vec![];
        for _ in 0..4 {
            writers.push(scope.spawn(|| {
                start.wait();
                let mut ids = Vec::new();
                for _ in 0..64 {
                    engine.publish_provider_catalog(
                        Arc::new(ProviderRouter::new()),
                        Arc::new(ProviderCatalogSnapshot::build([], [], None)),
                    );
                    let id = engine.publish_config_update(RuntimeConfigUpdate::default());
                    assert!(engine.current_generation_id() >= id);
                    ids.push(id);
                }
                ids
            }));
        }
        writers
            .into_iter()
            .flat_map(|t| t.join().unwrap())
            .collect::<Vec<_>>()
    });
    committed.sort_unstable();
    committed.dedup();
    assert_eq!(committed.len(), 256);
    let current = engine.current_generation();
    assert_eq!(current.id(), initial + 512);
    assert_eq!(current.provider_snapshot().generation, 256);
    assert!(Arc::ptr_eq(
        &engine.provider_snapshot(),
        current.provider_snapshot()
    ));
}

#[tokio::test]
async fn wait_free_generation_reads_scale_under_concurrent_publications() {
    let (engine, _runtime, _store) = make_engine(Arc::new(ProviderRouter::new())).await;
    let done = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..4 {
        let eng = Arc::clone(&engine);
        let done_flag = Arc::clone(&done);
        readers.push(std::thread::spawn(move || {
            let mut last = 0u64;
            let mut count = 0u64;
            while !done_flag.load(Ordering::Relaxed) || count < 25_000 {
                let id = eng.current_generation_id();
                assert!(id >= last, "generation ids must be monotonic");
                last = id;
                let g = eng.current_generation();
                assert!(g.id() >= last);
                let _r = eng.provider_router_for_session(None);
                count += 1;
                if count >= 25_000 && done_flag.load(Ordering::Relaxed) {
                    break;
                }
            }
            count
        }));
    }

    for _ in 0..64 {
        engine.publish_config_update(RuntimeConfigUpdate {
            global_reasoning: Some(Some(ReasoningEffort::Medium)),
            model_fallbacks: Some(BTreeMap::new().into_iter().collect()),
            ..Default::default()
        });
    }
    done.store(true, Ordering::Release);

    let total: u64 = readers.into_iter().map(|h| h.join().unwrap()).sum();
    assert!(total >= 100_000);
    assert!(engine.current_generation_id() >= 65);
}

mod hya_bus;
