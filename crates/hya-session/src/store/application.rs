//! Application-specific capabilities. Interactive reads may use a reserved
//! reader pool. A backend that needs no scheduling hint can ignore it.
use super::ports::{EffortPreferences, ProjectCatalog};
use super::{
    ModelEffortPreference, PendingResume, Project, SavedPermission, SessionInfo, SessionPlacement,
    SessionPlacementObserver, StoreError,
};
use async_trait::async_trait;
use hya_domain::domain::{ProjectId, SessionId};
use std::collections::HashMap;
use std::sync::Arc;

tokio::task_local! {
    static INTERACTIVE_READ: ();
}

pub async fn with_interactive_reads<T>(future: impl std::future::Future<Output = T>) -> T {
    INTERACTIVE_READ.scope((), future).await
}

pub fn interactive_read() -> bool {
    INTERACTIVE_READ.try_with(|()| ()).is_ok()
}

/// Session lists, eligible resumptions and live placement changes.
#[async_trait]
pub trait SessionDirectory: Send + Sync {
    async fn list_sessions_in(
        &self,
        project: Option<ProjectId>,
    ) -> Result<Vec<SessionInfo>, StoreError>;
    async fn session_info(&self, session: SessionId) -> Result<Option<SessionInfo>, StoreError>;
    async fn list_pending_resumes(&self) -> Result<Vec<PendingResume>, StoreError>;
    fn observe_session_placements(&self, observer: &Arc<SessionPlacementObserver>);
    async fn session_placements(&self) -> Result<HashMap<SessionId, SessionPlacement>, StoreError>;
}

/// The previous and current roots must be compared in the same transaction.
pub struct ProjectUpdate {
    pub project: Project,
    pub roots_changed: bool,
}

/// Manage the workspace catalog independently from the event log.
#[async_trait]
pub trait ProjectAdministration: ProjectCatalog {
    async fn project_session_count(&self, id: ProjectId) -> Result<u64, StoreError>;
    async fn create_project(&self, name: &str, roots: &[String]) -> Result<Project, StoreError>;
    async fn update_project(
        &self,
        id: ProjectId,
        name: Option<&str>,
        roots: Option<&[String]>,
    ) -> Result<ProjectUpdate, StoreError>;
    async fn delete_project(&self, id: ProjectId) -> Result<bool, StoreError>;
    async fn ensure_project_for_path(&self, path: &str) -> Result<(Project, bool), StoreError>;
}

/// Manage remembered permission rules independently of run-time grants.
#[async_trait]
pub trait SavedPermissions: Send + Sync {
    async fn list_saved_permissions(
        &self,
        project_id: Option<&str>,
    ) -> Result<Vec<SavedPermission>, StoreError>;
    async fn saved_permission(&self, id: &str) -> Result<Option<SavedPermission>, StoreError>;
    async fn remove_saved_permission(&self, id: &str) -> Result<(), StoreError>;
    async fn save_permission(&self, entry: &SavedPermission) -> Result<(), StoreError>;
}

/// Enumerate configured model defaults when listing sessions.
#[async_trait]
pub trait ModelEffortListing: EffortPreferences {
    async fn list_model_effort_preferences(&self)
    -> Result<Vec<ModelEffortPreference>, StoreError>;
}
