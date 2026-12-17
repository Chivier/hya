//! Project operations shared by the service adapters. Publish changes only
//! after the store commits, and invalidate bindings only for changed roots.
use super::vcs::Status;
use hya_api::error::Code;
use hya_domain::domain::ProjectId;
use hya_session::store::application::ProjectAdministration;
use hya_session::store::{Project, ProjectSummary};
use std::path::{Component, Path, PathBuf};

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

    pub async fn init_git(&self, id: ProjectId) -> Result<bool, ApiError> {
        let project = self.require(id).await?;
        let root = project
            .roots
            .first()
            .map(PathBuf::from)
            .ok_or_else(|| ApiError::internal("project has no roots"))?;
        let vcs = self.controls.vcs.clone();
        tokio::task::spawn_blocking(move || vcs.init_git(&root))
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
    }

    pub async fn vcs_status(&self, workdir: PathBuf) -> Result<Status, ApiError> {
        self.check_trust(&workdir.to_string_lossy())?;
        let vcs = self.controls.vcs.clone();
        tokio::task::spawn_blocking(move || vcs.status(&workdir))
            .await
            .map_err(|e| ApiError::internal(format!("read VCS status: {e}")))?
    }

    pub async fn vcs_diff(
        &self,
        workdir: PathBuf,
        requested: &[String],
    ) -> Result<String, ApiError> {
        self.check_trust(&workdir.to_string_lossy())?;
        let mut paths = Vec::new();
        for p in requested.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
            if Path::new(p).components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            }) {
                return Err(ApiError::invalid_argument(format!(
                    "diff path must be relative to the repository: {p}"
                )));
            }
            paths.push(p.to_owned());
        }
        let vcs = self.controls.vcs.clone();
        tokio::task::spawn_blocking(move || vcs.diff(&workdir, &paths))
            .await
            .map_err(|e| ApiError::internal(format!("read VCS diff: {e}")))?
    }

    pub async fn apply_patch(&self, workdir: PathBuf, patch: String) -> Result<(), ApiError> {
        self.check_trust(&workdir.to_string_lossy())?;
        let vcs = self.controls.vcs.clone();
        tokio::task::spawn_blocking(move || vcs.apply_patch(&workdir, &patch))
            .await
            .map_err(|e| ApiError::internal(format!("apply patch: {e}")))?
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
