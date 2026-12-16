pub use hya_runtime_catalog::catalog_scope::*;
use std::path::Path;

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
