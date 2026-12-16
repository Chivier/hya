use super::SessionEngine;
use crate::{core_kernel::CoreError, tool::GrantScope};
use hya_domain::domain::{Projection, SessionId, SessionKind};
use std::path::{Component, Path, PathBuf};

#[derive(Clone)]
pub(crate) struct SessionWorkspace {
    pub(crate) roots: Vec<PathBuf>,
    pub(crate) grant_scope: GrantScope,
    pub(crate) grant_base: Vec<PathBuf>,
    pub(crate) additional_roots: Vec<PathBuf>,
}

impl SessionEngine {
    pub(crate) async fn session_workspace(
        &self,
        session: SessionId,
        proj: &Projection,
        workdir: &Path,
    ) -> Result<SessionWorkspace, CoreError> {
        let mut roots = vec![workdir.to_path_buf()];
        let mut grant_scope = GrantScope::Session(session);
        if let (SessionKind::Project, Some(project)) = (proj.session.kind, proj.session.project) {
            match self.projects.get_project(project).await {
                Ok(Some(found)) => {
                    extend_roots(&mut roots, &found.roots);
                    grant_scope = GrantScope::Project(project.to_string());
                }
                Ok(None) => {
                    tracing::warn!(%session, %project, "session project was deleted; ignoring its roots");
                }
                Err(error) => {
                    tracing::warn!(%session, %project, %error, "reading the session project failed; ignoring its roots");
                }
            }
        }
        let mut grant_base = roots.clone();
        let parent;
        let additional = if proj.session.parent.is_some() {
            let (root, _) = self.session_lineage(session).await?;
            parent = self.store.read_projection_core(root).await?;
            if let Some(root_workdir) = super::session_state::projection_workdir(&parent) {
                grant_base[0] = root_workdir;
            }
            &parent.session.additional_roots
        } else {
            &proj.session.additional_roots
        };
        let additional_roots: Vec<PathBuf> = intact_session_roots(additional).collect();
        for root in &additional_roots {
            if !roots.contains(root) {
                roots.push(root.clone());
            }
        }
        Ok(SessionWorkspace {
            roots,
            grant_scope,
            grant_base,
            additional_roots,
        })
    }

    pub(super) fn normalize_additional_roots(
        &self,
        workdir: &Path,
        project_roots: &[PathBuf],
        supplied: &[String],
    ) -> Result<Vec<String>, CoreError> {
        if supplied.is_empty() {
            return Ok(Vec::new());
        }
        let mut base = vec![workdir.to_path_buf()];
        base.extend_from_slice(project_roots);
        let base = crate::tool::ProjectScope::new(workdir, &base);
        let valid = self.validate_additional_roots(supplied)?;
        // A root inside another session root would stay a root after being replaced by a symlink.
        Ok(valid
            .iter()
            .filter(|root| {
                let root = Path::new(root);
                !base.roots().iter().any(|r| root.starts_with(r))
                    && !valid
                        .iter()
                        .any(|other| Path::new(other) != root && root.starts_with(other))
            })
            .cloned()
            .collect())
    }

    pub fn validate_additional_roots(&self, supplied: &[String]) -> Result<Vec<String>, CoreError> {
        let mut roots = Vec::with_capacity(supplied.len());
        for raw in supplied {
            let path = Path::new(raw);
            if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
                return Err(CoreError::Invalid(format!(
                    "additional root must be absolute with no '..' components: {raw}"
                )));
            }
            let canonical = path.canonicalize().map_err(|error| {
                CoreError::Invalid(format!("invalid additional root {raw}: {error}"))
            })?;
            if !canonical.is_dir() {
                return Err(CoreError::Invalid(format!(
                    "additional root is not a directory: {raw}"
                )));
            }
            if let Some(refresh) = &self.catalog_refresh {
                refresh
                    .validate_additional_root_trust(&canonical)
                    .map_err(|e| CoreError::ProjectUntrusted(e.to_string()))?;
            }
            let canonical = canonical.into_os_string().into_string().map_err(|_| {
                CoreError::Invalid(format!("additional root is not valid UTF-8: {raw}"))
            })?;
            if !roots.contains(&canonical) {
                roots.push(canonical);
            }
        }
        Ok(roots)
    }
}

/// The stored session roots that still canonicalize to themselves. A root that was replaced by
/// a symlink, moved, or deleted is left out; it is never followed.
pub(super) fn intact_session_roots(stored: &[String]) -> impl Iterator<Item = PathBuf> + '_ {
    stored
        .iter()
        .map(PathBuf::from)
        .filter(|root| std::fs::canonicalize(root).is_ok_and(|c| c == *root))
}

fn extend_roots(merged: &mut Vec<PathBuf>, roots: &[String]) {
    for root in roots.iter().map(PathBuf::from) {
        if !merged.contains(&root) {
            merged.push(root);
        }
    }
}
