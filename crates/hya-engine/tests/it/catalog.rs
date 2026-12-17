//! A policy-checked publisher used in place of the default ArcSwap catalog.
use super::*;
use hya_domain::domain::ToolSchema;
use hya_engine::engine::{CatalogPublisher, RuntimeRefreshError, RuntimeSnapshot};
use hya_tool_runtime::tool::{Tool, ToolCtx, ToolError};
use std::sync::RwLock;

pub struct LocalCatalog(RwLock<Arc<RuntimeSnapshot>>);

impl LocalCatalog {
    pub fn new(agents: AgentCatalog) -> Self {
        Self(RwLock::new(Arc::new(RuntimeSnapshot::initial(
            ToolRegistry::default().snapshot(),
            Arc::new(agents),
        ))))
    }
}

impl CatalogPublisher for LocalCatalog {
    fn load(&self) -> Arc<RuntimeSnapshot> {
        self.0.read().unwrap().clone()
    }
    fn validate(&self, next: &RuntimeSnapshot) -> Result<(), RuntimeRefreshError> {
        if next.tools().resolve("blocked").is_some() {
            return Err(RuntimeRefreshError::InvalidCandidate("local policy".into()));
        }
        Ok(())
    }
    fn publish(&self, next: Arc<RuntimeSnapshot>) {
        *self.0.write().unwrap() = next;
    }
}

struct Marker(&'static str);
impl Tool for Marker {
    fn name(&self) -> &str {
        self.0
    }
    fn schema(&self) -> ToolSchema {
        fixtures::object_tool(self.0, "marker")
    }
    fn execute<'a>(
        &'a self,
        _: &'a ToolCtx,
        input: serde_json::Value,
    ) -> futures::future::BoxFuture<'a, Result<serde_json::Value, ToolError>> {
        Box::pin(async move { Ok(input) })
    }
}

#[tokio::test]
async fn rejected_catalog_changes_have_no_side_effects_and_accepted_changes_respect_pins() {
    let engine = engine(Journal::default(), Arc::new(FakeProvider::default()));
    let dir = tempfile::tempdir().unwrap();
    let s = engine
        .create(fixtures::project(
            None,
            "main",
            "local",
            dir.path().to_string_lossy(),
        ))
        .await
        .unwrap();
    let initial = engine.current_generation();
    let prepared = std::sync::atomic::AtomicBool::new(false);
    let result = engine.runtime_registry().refresh_prepared(
        |candidate| candidate.register_tool(Arc::new(Marker("blocked"))),
        || {
            prepared.store(true, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        },
    );
    assert!(
        matches!(result, Err(RuntimeRefreshError::InvalidCandidate(ref s)) if s == "local policy")
    );
    assert!(!prepared.load(std::sync::atomic::Ordering::Relaxed));
    assert!(Arc::ptr_eq(&initial, &engine.current_generation()));
    assert!(engine.tool_schemas().is_empty());
    let next = engine
        .refresh_runtime(|candidate| candidate.register_tool(Arc::new(Marker("local_tool"))))
        .unwrap();
    assert_eq!(next.get(), initial.config_generation().get() + 1);
    assert!(
        engine
            .current_generation()
            .tools()
            .resolve("local_tool")
            .is_some()
    );
    assert!(
        engine
            .pinned_generation(s)
            .unwrap()
            .tools()
            .resolve("local_tool")
            .is_none()
    );
    engine.rebind_session_generation(s).unwrap();
    assert!(
        engine
            .pinned_generation(s)
            .unwrap()
            .tools()
            .resolve("local_tool")
            .is_some()
    );
}
