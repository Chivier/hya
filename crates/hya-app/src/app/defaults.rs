//! Initial agent catalog before applying any installed sources.
use crate::bundle::{BundleCatalog, PreparedCatalog};
use crate::engine::agent_catalog::AgentCatalog;
use std::sync::Arc;

pub fn builtin_agent_catalog() -> anyhow::Result<Arc<AgentCatalog>> {
    catalog_from_prepared(&[])
}

pub(super) fn catalog_from_prepared(
    prepared: &[&PreparedCatalog],
) -> anyhow::Result<Arc<AgentCatalog>> {
    Ok(Arc::new(AgentCatalog::new(Arc::new(
        BundleCatalog::from_verified_catalogs(prepared)?,
    ))?))
}

// Selecting built-in tools must not add them to catalog-only clients.
pub(super) mod tools {
    /// Default tools for this build, before adding any runtime sources.
    pub fn bare_tool_registry() -> crate::tool::ToolRegistry {
        #[cfg(feature = "builtins")]
        {
            hya_builtins::tools::standard_registry()
        }
        #[cfg(not(feature = "builtins"))]
        {
            crate::tool::ToolRegistry::default()
        }
    }
}
