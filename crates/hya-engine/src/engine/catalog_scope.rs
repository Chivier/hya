use crate::core_kernel::CoreError;
use crate::engine::runtime_registry::RuntimeRegistry;
use futures::future::BoxFuture;
pub use hya_runtime_catalog::catalog_scope::*;
pub use hya_runtime_catalog::runtime_registry::ScopeOverlay;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub async fn resolve_project(
    store: &dyn crate::store::ports::ProjectCatalog,
    w: &Path,
) -> Result<Option<crate::store::Project>, crate::core_kernel::CoreError> {
    let dir = canonical_project_path(w).map_err(|e| {
        crate::core_kernel::CoreError::Invalid(format!("resolve {}: {e}", w.display()))
    })?;
    let (mut best, mut depth) = (None, 0);
    for r in store
        .list_projects()
        .await?
        .into_iter()
        .filter(|r| !r.project.archived)
    {
        let d = r
            .project
            .roots
            .iter()
            .filter_map(|p| {
                canonical_project_path(Path::new(p))
                    .ok()
                    .filter(|c| dir.starts_with(c))
            })
            .map(|p| p.components().count())
            .max()
            .unwrap_or(0);
        if d > depth {
            (depth, best) = (d, Some(r.project));
        }
    }
    Ok(best)
}

/// Catalog refresh and trust checks supplied by the host for each scope.
pub trait RuntimeCatalogRefresh: Send + Sync {
    fn refresh_if_changed<'a>(
        &'a self,
        rt: &'a RuntimeRegistry,
    ) -> BoxFuture<'a, Result<bool, CoreError>>;
    fn input_generation(&self) -> Option<u64> {
        None
    }
    fn detach_scope(&self, _key: &ScopeKey) -> Option<Box<dyn Send>> {
        None
    }
    fn watch_scope(&self, _rt: &RuntimeRegistry, _scope: &CatalogScope, _w: &Path) {}
    fn invalidate_inputs(&self) {}
    fn enforces_project_trust(&self) -> bool {
        false
    }
    fn validate_scope_trust(&self, _w: &Path, _roots: &[PathBuf]) -> Result<(), CoreError> {
        Ok(())
    }
    fn validate_additional_root_trust(&self, root: &Path) -> Result<(), CoreError> {
        self.validate_scope_trust(root, &[])
    }
    fn refresh_explicit<'a>(
        &'a self,
        rt: &'a RuntimeRegistry,
    ) -> BoxFuture<'a, Result<bool, CoreError>> {
        self.refresh_if_changed(rt)
    }
    fn refresh_scope_explicit<'a>(
        &'a self,
        rt: &'a RuntimeRegistry,
        s: &'a CatalogScope,
    ) -> BoxFuture<'a, Result<bool, CoreError>> {
        self.refresh_scope(rt, s)
    }
    fn refresh_scope<'a>(
        &'a self,
        _rt: &'a RuntimeRegistry,
        _s: &'a CatalogScope,
    ) -> BoxFuture<'a, Result<bool, CoreError>> {
        Box::pin(async { Ok(false) })
    }
    fn diagnostics<'a>(&'a self, _s: &'a CatalogScope) -> BoxFuture<'a, Vec<String>> {
        Box::pin(async { Vec::new() })
    }
    /// Enabled bundles that the latest refresh could not load, by id, and why.
    fn bundle_errors<'a>(
        &'a self,
        _s: &'a CatalogScope,
    ) -> BoxFuture<'a, BTreeMap<String, String>> {
        Box::pin(async { BTreeMap::new() })
    }
}
