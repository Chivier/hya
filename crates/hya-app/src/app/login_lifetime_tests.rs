#![allow(clippy::unwrap_used)]
use super::provider_login::{
    LoginPhase, LoginStart,
    fixture::{kinds, next},
};
use std::{sync::Arc, time::Duration};
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_for_a_login_does_not_own_its_application() {
    use crate::app::{PreparedServer, RuntimeFlags, offline_runtime};
    use hya_store::store::SessionStore;
    let runtime =
        offline_runtime(None, kinds(false), Default::default()).with_flags(RuntimeFlags {
            pure: true,
            bare: true,
            ..Default::default()
        });
    let store = SessionStore::connect_memory().await.unwrap();
    let mut app = PreparedServer::build(store, runtime).await.unwrap();
    let engine = Arc::downgrade(&app.built.engine());
    let manager = app.built.provider_manager();
    // Pin the test flow independently of any provider discovery at startup.
    manager.shared_kinds().store(kinds(false));
    let (tx, rx) = tokio::sync::oneshot::channel();
    let first = manager
        .start_login(
            LoginStart {
                provider: "acme".into(),
                oauth_type: "test-plan".into(),
                local: false,
                label: None,
                new_account: false,
                account: None,
                base_url: None,
                proxy: None,
            },
            move || {
                let _ = tx.send(());
            },
        )
        .unwrap();
    let current = next(manager.logins(), &first).await;
    assert!(
        matches!(current.phase, LoginPhase::Waiting(_)),
        "{current:?}"
    );
    drop(manager);
    app.built.shutdown().await.unwrap();
    drop(app);
    // The answer never arrives. The refresh callback must be dropped, never invoked.
    assert!(
        matches!(
            tokio::time::timeout(Duration::from_secs(3), rx).await,
            Ok(Err(_))
        ),
        "pending login kept its host alive or issued an unexpected refresh"
    );
    assert!(engine.upgrade().is_none());
}
