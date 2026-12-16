//! Values pinned when a turn selects an agent, model and provider catalog.
use crate::provider::{ModelRouting, ProviderCatalogSnapshot, ReasoningEffort};
use hya_domain::domain::{AgentName, ModelRef};
use std::{path::PathBuf, sync::Arc};

#[derive(Clone)]
pub(crate) struct CodeTool {
    pub(crate) name: Arc<str>,
    pub(crate) exclusive: bool,
}
#[derive(Clone, Debug, Default)]
pub struct SideCallOptions {
    pub system: Option<String>,
    pub model: Option<ModelRef>,
    pub reasoning: Option<ReasoningEffort>,
}
#[derive(Clone)]
pub struct AgentSpec {
    pub name: AgentName,
    pub model: ModelRef,
    pub system_prompt: String,
    pub workdir: PathBuf,
    pub reasoning: Option<ReasoningEffort>,
}
pub struct ProviderSnapshot {
    pub(super) generation: u64,
    pub(super) router: Arc<dyn ModelRouting>,
    pub(super) catalog: Arc<ProviderCatalogSnapshot>,
}
impl ProviderSnapshot {
    pub(super) fn initial(router: Arc<dyn ModelRouting>) -> Arc<Self> {
        let catalog = router.catalog_snapshot_arc().unwrap_or_else(|| {
            Arc::new(ProviderCatalogSnapshot::build(
                router.catalog(),
                Vec::new(),
                None,
            ))
        });
        Arc::new(Self {
            generation: 0,
            router,
            catalog,
        })
    }
    pub fn router(&self) -> &dyn ModelRouting {
        self.router.as_ref()
    }
    pub fn catalog(&self) -> &ProviderCatalogSnapshot {
        &self.catalog
    }
    pub(crate) fn router_arc(&self) -> &Arc<dyn ModelRouting> {
        &self.router
    }
    pub(crate) fn catalog_arc(&self) -> &Arc<ProviderCatalogSnapshot> {
        &self.catalog
    }
}
