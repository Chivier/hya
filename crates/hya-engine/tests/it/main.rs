//! A public client with no storage driver, built-in tools, native modules or network transports.
#![allow(clippy::unwrap_used)]

mod catalog;
#[path = "../../../../tests/fixtures/fake_provider.rs"]
mod fake;
#[path = "../../../../tests/fixtures/engine.rs"]
mod fixtures;
#[path = "../../../../tests/fixtures/memory_journal.rs"]
pub mod journal;

use fake::{FakeProvider, FakeStep};
use hya_bundle_catalog::bundle::BundleCatalog;
use hya_domain::domain::{Event, EventSeq, FinishReason, ModelRef, Projection, SessionId};
use hya_engine::engine::{AgentCatalog, EventBus, RuntimeRegistry, SessionEngine};
use hya_model::provider::{ModelRouting, ResolvedRoute};
use hya_session::store::{GuardedAppend, StoreError, ports::*};
use hya_tool_runtime::tool::{PermissionPlane, PermissionPolicy, ToolRegistry};
use journal::Journal;
use std::sync::Arc;
use tokio::sync::broadcast::error::TryRecvError;
use tokio_util::sync::CancellationToken;

struct OnlyLocal(Arc<FakeProvider>);
impl ModelRouting for OnlyLocal {
    fn route(&self, model: &ModelRef) -> Option<Arc<ResolvedRoute>> {
        if model.as_str() != "local" {
            return None;
        }
        ResolvedRoute::for_model(self.0.clone(), model)
    }
}

fn engine(log: Journal, provider: Arc<FakeProvider>) -> SessionEngine {
    let agents = AgentCatalog::new(Arc::new(BundleCatalog::default())).unwrap();
    let runtime = catalog::LocalCatalog::new(agents);
    SessionEngine::new(
        log,
        Arc::new(OnlyLocal(provider)),
        runtime,
        PermissionPlane::new(PermissionPolicy::default()).0,
        EventBus::new(128),
    )
}

#[tokio::test]
async fn driver_free_client_rejects_failed_writes_and_replays_a_turn() {
    let workdir = tempfile::tempdir().unwrap();
    let spec = || fixtures::project(None, "main", "local", workdir.path().to_string_lossy());
    let agent = fixtures::agent("main", "local", workdir.path().into());
    let provider = Arc::new(FakeProvider::scripted(FakeStep::text_round("hello")));
    let log = Journal::default();
    let first = engine(log.clone(), provider.clone());
    let mut bus = first.bus().subscribe();
    let s = SessionId::new();
    log.reject_next();
    let create = || first.create_with_options(Some(s), spec(), None, false, None);
    assert!(create().await.is_err());
    assert!(!log.session_exists(s).await.unwrap());
    assert!(matches!(bus.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(create().await.unwrap(), s);
    let created = bus.try_recv().unwrap();
    assert_eq!(created.seq, EventSeq(1));
    assert_eq!(created.event.session(), Some(s));
    assert!(matches!(bus.try_recv(), Err(TryRecvError::Empty)));

    log.reject_next();
    assert!(
        first
            .admit_user_prompt(s, "never commit".into())
            .await
            .is_err()
    );
    assert!(matches!(bus.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(log.replay(s).await.unwrap().len(), 1);
    first.admit_user_prompt(s, "hi".into()).await.unwrap();
    assert_eq!(
        first
            .run_turn(s, &agent, CancellationToken::new())
            .await
            .unwrap(),
        FinishReason::Stop
    );
    assert_eq!(provider.requests().len(), 1);
    let entries = log.replay(s).await.unwrap();
    assert!(entries.len() > 2);
    // Streaming can publish transient preview frames with sequence zero.
    // They must never consume a sequence in the journal.
    let mut published = vec![created];
    while let Ok(envelope) = bus.try_recv() {
        if envelope.seq.0 != 0 {
            published.push(envelope);
        }
    }
    assert!(
        entries
            .iter()
            .enumerate()
            .all(|(i, e)| e.seq.0 == i as u64 + 1)
    );
    assert_eq!(entries, published);
    assert_eq!(log.replay_page(s, 1, 0).await.unwrap(), entries[1..]);
    assert_eq!(log.replay_page(s, 1, 1).await.unwrap(), entries[1..2]);
    let expected = first.store().read_projection(s).await.unwrap();
    assert_eq!(expected, Projection::from_events(&entries));
    assert_eq!(expected.last_seq, entries.len() as u64);
    let bytes = serde_json::to_vec(&entries).unwrap();
    drop(first);
    drop(log);

    let restored = Journal::from_replay(s, serde_json::from_slice(&bytes).unwrap());
    let next = engine(restored, provider);
    assert_eq!(next.store().read_projection(s).await.unwrap(), expected);
    next.admit_user_prompt(s, "continue".into()).await.unwrap();
    assert!(next.store().read_projection(s).await.unwrap().last_seq > expected.last_seq);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_one_guarded_writer_commits_and_a_lost_race_leaves_no_blob() {
    let log = Journal::default();
    let s = SessionId::new();
    let start = Arc::new(tokio::sync::Barrier::new(2));
    let compete = |key: &'static str| {
        let start = start.clone();
        let log = log.clone();
        tokio::spawn(async move {
            let event = Event::SessionInstructionsSet {
                session: s,
                text: Some(key.into()),
            };
            start.wait().await;
            log.append_guarded(GuardedAppend {
                expect: vec![(s, EventSeq(0))],
                events: vec![(s, event)],
                blobs: vec![(s, key.into(), key.as_bytes().to_vec())],
                ..Default::default()
            })
            .await
        })
    };
    let (a, b) = tokio::join!(compete("a"), compete("b"));
    let results = [a.unwrap(), b.unwrap()];
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(r, Err(StoreError::StaleSessionSeq { actual: 1, .. })))
            .count(),
        1
    );
    let entries = log.replay(s).await.unwrap();
    assert_eq!(entries.len(), 1);
    let winner = Projection::from_events(&entries)
        .session
        .instructions
        .unwrap();
    assert_eq!(log.file_blob_inventory(s).await.unwrap().len(), 1);
    assert_eq!(
        log.file_blob(s, &winner).await.unwrap().unwrap(),
        winner.as_bytes()
    );
}

#[tokio::test]
async fn a_host_can_reuse_the_catalog_without_retaining_a_disconnected_engine() {
    use hya_engine::engine::{CatalogScope, catalog_scope::ScopeOverlay};
    use hya_engine::storage::StoragePorts;

    let log = Arc::new(Journal::default());
    let storage = StoragePorts {
        log: log.clone(),
        projects: log.clone(),
        preferences: log.clone(),
    };
    let weak_log = Arc::downgrade(&log);
    drop(log);
    let provider = Arc::new(FakeProvider::default());
    let weak_provider = Arc::downgrade(&provider);
    let agents = Arc::new(AgentCatalog::new(Arc::new(BundleCatalog::default())).unwrap());
    let runtime = Arc::new(RuntimeRegistry::new(
        ToolRegistry::default(),
        agents.clone(),
    ));
    let first = SessionEngine::new(
        storage,
        Arc::new(OnlyLocal(provider)),
        runtime.clone(),
        PermissionPlane::new(PermissionPolicy::default()).0,
        EventBus::new(16),
    );
    let clone = first.for_actions(false);
    let initial = clone.current_generation_id();
    drop(first);
    runtime
        .publish_scope(
            CatalogScope::Global.key(),
            ScopeOverlay::new(agents.clone()),
        )
        .unwrap();
    assert_eq!(clone.current_generation_id(), initial + 1);
    drop(clone);
    assert!(weak_log.upgrade().is_none());
    assert!(weak_provider.upgrade().is_none());
    runtime
        .publish_scope(CatalogScope::Global.key(), ScopeOverlay::new(agents))
        .unwrap();
}
