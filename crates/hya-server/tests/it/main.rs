//! Embed the service without a CLI, installed registry, or database driver.
#[path = "../../../../tests/fixtures/memory_application.rs"]
mod application;
#[allow(clippy::unwrap_used)]
#[path = "../../../../tests/fixtures/memory_journal.rs"]
pub mod journal;
#[path = "../../../../tests/fixtures/offline_catalogs.rs"]
mod offline_catalogs;

use std::sync::Arc;

use async_trait::async_trait;
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use hya_api::v2 as pb;
use hya_app::app::{
    PreparedServer, RuntimeFlags,
    bundle_control::{BundleControlError, RegistryControl},
    offline_runtime,
    provider_kinds::ProviderKinds,
};
use hya_server::server::{AppState, ServerRuntime, ShutdownReason, V2Grpc, router};
use journal::Journal;
use tower::ServiceExt as _;

struct Catalog;

#[async_trait]
impl RegistryControl for Catalog {
    async fn registries(&self) -> Result<Vec<pb::BundleRegistryInfo>, BundleControlError> {
        Ok(vec![pb::BundleRegistryInfo {
            name: "standalone".into(),
            url: "https://registry.invalid".into(),
            official: false,
        }])
    }
    async fn add_registry(
        &self,
        _: String,
        _: String,
    ) -> Result<pb::BundleRegistryInfo, BundleControlError> {
        Err(BundleControlError::new("read_only", "read-only catalog"))
    }
    async fn remove_registry(
        &self,
        _: String,
    ) -> Result<Vec<pb::BundleRegistryInfo>, BundleControlError> {
        Err(BundleControlError::new("read_only", "read-only catalog"))
    }
    async fn search_registries(
        &self,
        _: &str,
        _: Option<&str>,
    ) -> Result<pb::SearchRegistryBundlesResponse, BundleControlError> {
        Ok(Default::default())
    }
}

async fn get(state: &AppState, path: &str) -> anyhow::Result<(StatusCode, serde_json::Value)> {
    let req = Request::get(path)
        .header("host", "localhost")
        .body(Body::empty())?;
    let res = router(state.clone()).oneshot(req).await?;
    Ok((
        res.status(),
        serde_json::from_slice(&to_bytes(res.into_body(), 65536).await?)?,
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn independent_transports_share_only_the_supplied_application() -> anyhow::Result<()> {
    let runtime = offline_runtime(None, Arc::new(ProviderKinds::core()), Default::default())
        .with_flags(RuntimeFlags {
            pure: true,
            bare: true,
            ..Default::default()
        });
    let app = PreparedServer::build(Journal::default(), runtime).await?;
    let engine = Arc::downgrade(&app.built.engine());
    let mut service = ServerRuntime::assemble(app, |builder| {
        builder
            .with_instance_id("standalone-host".into())
            .with_registry_control(Arc::new(Catalog))
    })?;
    let publish = service.app_state().delegated_publisher();
    {
        let state = service.app_state();
        let (status, json) = get(state, "/v2/health").await?;
        assert_eq!(status, StatusCode::OK);
        let mut grpc = pb::process_client::ProcessClient::new(V2Grpc::new(state.clone()));
        let health = grpc
            .get_health(pb::GetHealthRequest::default())
            .await?
            .into_inner();
        assert!(health.ok);
        assert_eq!(health.instance_id, "standalone-host");
        assert_eq!(serde_json::to_value(&health)?, json);

        let (status, json) = get(state, "/v2/bundle-registries").await?;
        assert_eq!(status, StatusCode::OK);
        let mut catalog = pb::catalog_client::CatalogClient::new(V2Grpc::new(state.clone()));
        let listed = catalog
            .list_bundle_registries(pb::ListBundleRegistriesRequest::default())
            .await?
            .into_inner();
        assert_eq!(listed.registries.len(), 1);
        assert_eq!(listed.registries[0].name, "standalone");
        assert_eq!(serde_json::to_value(&listed)?, json);

        // Neither capability follows implicitly from installing the registry service.
        for path in ["/v2/bundles", "/v2/system/update/check"] {
            let (status, error) = get(state, path).await?;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {error}");
        }
    }
    service.drain(ShutdownReason::Stop, || {}).await;
    service.finish_shutdown().await?;
    drop(service);
    assert!(engine.upgrade().is_none());
    publish(&[]);
    Ok(())
}
