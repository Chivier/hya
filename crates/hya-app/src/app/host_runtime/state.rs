use super::AppHostRuntime;
use crate::tool::host_runtime::{BundleStateEntry, HostError, ports};
use hya_domain::domain::{FinishCause, OwnerRunId, SessionId};
use serde_json::Value;
use tokio::sync::watch;

impl ports::BundleState for AppHostRuntime {
    host_storage! {
        get_state(b: &'a str, s: &'a str, k: &'a str) -> Option<BundleStateEntry> => (&b, &s, &k);
        put_state(b: &'a str, s: &'a str, k: &'a str, v: Value, ev: Option<u64>) -> BundleStateEntry => (&b, &s, &k, v, ev);
    }
}

impl ports::TransientState for AppHostRuntime {
    fn get_transient_state(
        &self,
        b: &str,
        s: SessionId,
        k: &str,
    ) -> Result<Option<Value>, HostError> {
        Ok(self.engine()?.get_transient_state(b, s, k))
    }
    fn set_transient_state(
        &self,
        b: &str,
        s: SessionId,
        k: &str,
        v: Option<Value>,
    ) -> Result<(), HostError> {
        self.engine()?.set_transient_state(b, s, k, v);
        Ok(())
    }
    fn subscribe_transient_state(
        &self,
        b: &str,
        s: SessionId,
        k: &str,
    ) -> Result<watch::Receiver<Option<Value>>, HostError> {
        Ok(self.engine()?.subscribe_transient_state(b, s, k))
    }
}

impl ports::RuntimeStatus for AppHostRuntime {
    fn runtime_owner_id(&self) -> Option<OwnerRunId> {
        Some(self.storage.runtime_owner())
    }
    fn drain_cause(&self) -> Option<FinishCause> {
        self.engine().ok()?.drain_cause()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::AppHostRuntime;
    use crate::engine::{AgentCatalog, CategoryRegistry, EventBus, RuntimeRegistry, SessionEngine};
    use crate::provider_test_support::FakeProvider;
    use crate::tool::host_runtime::{BundleStateEntry, HostError, HostRuntime as _, NoHost, ports};
    use crate::tool::{PermissionPlane, PermissionPolicy, ToolRegistry};
    use hya_domain::domain::{OwnerRunId, SessionId};
    use hya_store::store::SessionStore;
    use serde_json::{Value, json};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn state_versions_watch_lifetime_and_restart_are_independent() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("state.db");
        let start = || async {
            let store = SessionStore::connect(database.to_str().unwrap())
                .await
                .unwrap();
            let owner = OwnerRunId::new();
            let host = Arc::new(AppHostRuntime::new(
                store.clone(),
                owner,
                dir.path().join("config.toml"),
                #[cfg(all(unix, feature = "native-v3"))]
                Default::default(),
                crate::fixtures::agent(crate::engine::BARE_AGENT_ID, "fake", dir.path().into()),
                Arc::new(CategoryRegistry::default()),
            ));
            let catalog = crate::bundle::BundleCatalog::from_verified_catalogs(&[]).unwrap();
            let engine = Arc::new(SessionEngine::new(
                store,
                FakeProvider::scripted(vec![]).router(),
                Arc::new(RuntimeRegistry::from_snapshot(
                    ToolRegistry::default().snapshot(),
                    Arc::new(AgentCatalog::new(Arc::new(catalog)).unwrap()),
                )),
                PermissionPlane::new(PermissionPolicy::default()).0,
                EventBus::default(),
            ));
            host.attach_engine(&engine);
            (host.ports(), engine, owner)
        };
        let (host, engine, owner) = start().await;
        assert_eq!(host.runtime_owner_id(), Some(owner));
        assert_eq!(host.status.drain_cause(), None);
        let no_host = ports::HostPorts::from_runtime(Arc::new(NoHost));
        assert!(no_host.runtime_owner_id().is_none() && no_host.drain_cause().is_none());
        let bundle = "test/storage";
        let first = host
            .state
            .put_state(bundle, "scope", "k", json!(1), Some(0))
            .await
            .unwrap();
        assert_eq!(first.version, 1);
        let second = host
            .put_state(bundle, "scope", "k", json!(2), Some(1))
            .await
            .unwrap();
        assert_eq!(second.version, 2);
        assert!(matches!(
            host.state
                .put_state(bundle, "scope", "k", json!(3), Some(1))
                .await,
            Err(HostError::Conflict(_))
        ));
        assert_eq!(
            host.get_state(bundle, "scope", "k").await.unwrap().as_ref(),
            Some(&second)
        );
        for (b, s, k) in [
            ("test/other", "scope", "k"),
            (bundle, "other", "k"),
            (bundle, "scope", "other"),
        ] {
            assert_eq!(host.state.get_state(b, s, k).await.unwrap(), None);
        }
        let session = SessionId::new();
        let mut changes = host
            .transient
            .subscribe_transient_state(bundle, session, "k")
            .unwrap();
        assert_eq!(*changes.borrow_and_update(), None);
        host.set_transient_state(bundle, session, "k", Some(json!("live")))
            .unwrap();
        assert!(changes.has_changed().unwrap());
        assert_eq!(*changes.borrow_and_update(), Some(json!("live")));
        host.transient
            .set_transient_state(bundle, session, "k", Some(json!("live")))
            .unwrap();
        assert!(!changes.has_changed().unwrap());
        for (b, s, k) in [
            ("test/other", session, "k"),
            (bundle, SessionId::new(), "k"),
            (bundle, session, "other"),
        ] {
            assert!(
                host.transient
                    .get_transient_state(b, s, k)
                    .unwrap()
                    .is_none()
            );
        }
        host.set_transient_state(bundle, session, "k", None)
            .unwrap();
        assert!(changes.has_changed().unwrap());
        assert!(changes.borrow_and_update().is_none());
        host.set_transient_state(bundle, session, "k", Some(json!("temporary")))
            .unwrap();
        assert_eq!(*changes.borrow_and_update(), Some(json!("temporary")));
        assert!(engine.store().replay(session).await.unwrap().is_empty());
        drop(engine);
        assert!(changes.has_changed().is_err());
        assert!(matches!(
            host.get_transient_state(bundle, session, "k"),
            Err(HostError::Unavailable(_))
        ));
        drop(host);
        let (after, _engine, new_owner) = start().await;
        assert_ne!(new_owner, owner);
        assert_eq!(
            after.get_state(bundle, "scope", "k").await.unwrap(),
            Some(second)
        );
        assert_eq!(
            after.get_transient_state(bundle, session, "k").unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn a_version_conflict_is_never_retried_by_the_facade() {
        #[derive(Default)]
        struct State(AtomicUsize);
        impl ports::BundleState for State {
            fn get_state<'a>(
                &'a self,
                _: &'a str,
                _: &'a str,
                _: &'a str,
            ) -> ports::Call<'a, Option<BundleStateEntry>> {
                unreachable!()
            }
            fn put_state<'a>(
                &'a self,
                _: &'a str,
                _: &'a str,
                _: &'a str,
                _: Value,
                version: Option<u64>,
            ) -> ports::Call<'a, BundleStateEntry> {
                assert_eq!(version, Some(2));
                self.0.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Err(HostError::Conflict("stale".into())) })
            }
        }
        let state = Arc::new(State::default());
        let host = ports::HostPorts {
            state: state.clone(),
            ..ports::HostPorts::from_runtime(Arc::new(NoHost))
        };
        let first = host.state.put_state("b", "s", "k", json!(1), Some(2)).await;
        assert_eq!(state.0.load(Ordering::SeqCst), 1);
        assert_eq!(
            host.put_state("b", "s", "k", json!(1), Some(2)).await,
            first
        );
        assert_eq!(first, Err(HostError::Conflict("stale".into())));
        assert_eq!(state.0.load(Ordering::SeqCst), 2);
    }
}
