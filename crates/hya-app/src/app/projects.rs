//! Project operations shared by the service adapters. Publish changes only
//! after the store commits, and invalidate bindings only for changed roots.
use hya_api::error::Code;
use hya_domain::domain::ProjectId;
use hya_session::store::application::ProjectAdministration;
use hya_session::store::{Project, ProjectSummary};
use std::path::Path;

use super::{HostControls, control::ApiError, service_storage::ServiceStorage};
use crate::engine::{
    SessionEngine,
    catalog_scope::{canonical_project_path, resolve_project},
};
use crate::tool::ProjectTrust;
use hya_session::store::normalize_project_path;

pub fn canonical_workdir(path: &str) -> Result<String, ApiError> {
    let p = normalize_project_path(path)?;
    canonical_project_path(Path::new(&p))
        .map_err(|e| ApiError::invalid_argument(format!("resolve {p}: {e}")))?
        .into_os_string()
        .into_string()
        .map_err(|_| ApiError::invalid_argument("workdir must be UTF-8"))
}

pub struct Projects<'a> {
    catalog: &'a dyn ProjectAdministration,
    controls: &'a HostControls,
    engine: &'a SessionEngine,
}

impl<'a> Projects<'a> {
    pub fn new(
        storage: &'a ServiceStorage,
        controls: &'a HostControls,
        engine: &'a SessionEngine,
    ) -> Self {
        Self {
            catalog: storage.projects.as_ref(),
            controls,
            engine,
        }
    }
    pub async fn get(&self, id: ProjectId) -> Result<Option<Project>, ApiError> {
        Ok(self.catalog.get_project(id).await?)
    }
    pub async fn list(&self) -> Result<Vec<ProjectSummary>, ApiError> {
        Ok(self.catalog.list_projects().await?)
    }
    pub async fn session_count(&self, id: ProjectId) -> Result<u64, ApiError> {
        Ok(self.catalog.project_session_count(id).await?)
    }
    pub async fn resolve(&self, directory: &Path) -> Result<Option<Project>, ApiError> {
        Ok(resolve_project(self.catalog, directory).await?)
    }
    pub async fn create(&self, name: &str, roots: &[String]) -> Result<Project, ApiError> {
        let project = self.catalog.create_project(name, roots).await?;
        self.controls.notify_projects_updated();
        Ok(project)
    }
    pub async fn update(
        &self,
        id: ProjectId,
        name: Option<&str>,
        roots: Option<&[String]>,
    ) -> Result<Project, ApiError> {
        let update = self.catalog.update_project(id, name, roots).await?;
        self.controls.catalog().invalidate();
        if name.is_some() || roots.is_some() {
            self.controls.notify_projects_updated();
        }
        if update.roots_changed {
            self.engine.invalidate_catalog_scope(id);
        }
        Ok(update.project)
    }
    pub async fn delete(&self, id: ProjectId) -> Result<(), ApiError> {
        if !self.catalog.delete_project(id).await? {
            return Err(ApiError::not_found(format!("project not found: {id}")));
        }
        self.controls.catalog().invalidate();
        self.controls.notify_projects_updated();
        self.engine.invalidate_catalog_scope(id);
        Ok(())
    }
    pub async fn require(&self, id: ProjectId) -> Result<Project, ApiError> {
        self.catalog
            .get_project(id)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("project not found: {id}")))
    }
    pub async fn ensure_for_path(&self, path: &str) -> Result<(Project, bool), ApiError> {
        let path = canonical_workdir(path)?;
        self.check_trust(&path)?;
        if let Some(p) = self.resolve(Path::new(&path)).await? {
            self.check_placement(&path, &p.roots)?;
            return Ok((p, false));
        }
        let (p, created) = self.catalog.ensure_project_for_path(&path).await?;
        self.check_placement(&path, &p.roots)?;
        if created {
            self.controls.notify_projects_updated();
        }
        Ok((p, created))
    }

    pub fn check_placement(&self, workdir: &str, roots: &[String]) -> Result<(), ApiError> {
        self.check_trust(workdir)?;
        for r in roots.iter().filter(|r| r.as_str() != workdir) {
            self.check_trust(r)?;
        }
        Ok(())
    }
    pub fn check_trust(&self, path: &str) -> Result<(), ApiError> {
        if let Some(c) = self.controls.rules()
            && c.get_project_trust(Path::new(path))
                .map_err(ApiError::internal)?
                .trust
                == Some(ProjectTrust::None)
        {
            return Err(ApiError::new(
                Code::ProjectUntrusted,
                "project trust is set to none; run `hya trust <path> limited|all` to allow opening",
            ));
        }
        Ok(())
    }
}
