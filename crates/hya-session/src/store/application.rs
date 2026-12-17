//! Application-specific capabilities. Interactive reads may use a reserved
//! reader pool. A backend that needs no scheduling hint can ignore it.
use super::ports::ProjectCatalog;
use super::{
    AgentModelPreference, ModelEffortPreference, PendingResume, Project, SavedPermission,
    SessionInfo, SessionPlacement, SessionPlacementObserver, StoreError,
};
use async_trait::async_trait;
use hya_domain::domain::{AgentName, OwnerRunId, ProjectId, SessionId};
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

/// Exclusive ownership of a live event log. All handles for the same log
/// must observe the claim. Recovery skips handoff sessions owned by a peer.
#[async_trait]
pub trait RuntimeLifecycle: Send + Sync {
    /// A hint for stores that retain materialized projections.
    fn with_projection_cache_budget(self, _bytes: std::num::NonZeroUsize) -> Self
    where
        Self: Sized,
    {
        self
    }
    fn claim_runtime_owner(&self, owner: OwnerRunId) -> Result<(), StoreError>;
    fn release_runtime_owner(&self, owner: OwnerRunId) -> Result<(), StoreError>;
    async fn recover_interrupted_turns_excluding(
        &self,
        owner: OwnerRunId,
        exclude: &std::collections::HashSet<SessionId>,
    ) -> Result<super::InterruptedTurnRecovery, StoreError>;
    /// Flush accepted work before the claim is released.
    async fn drain_before_exit(&self);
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
pub trait ModelEffortListing: Send + Sync {
    async fn list_model_effort_preferences(&self)
    -> Result<Vec<ModelEffortPreference>, StoreError>;
}

/// The model settings controller may edit preferences for its active owner.
/// Writes must respect the same ownership fence as session changes. A durable
/// commit must complete before the controller publishes an updated catalog.
#[async_trait]
pub trait AgentModelPreferences: ModelEffortListing {
    async fn list_agent_model_preferences(&self) -> Result<Vec<AgentModelPreference>, StoreError>;
    async fn upsert_agent_model_preference(
        &self,
        owner: OwnerRunId,
        entry: &AgentModelPreference,
    ) -> Result<(), StoreError>;
    async fn remove_agent_model_preference(
        &self,
        owner: OwnerRunId,
        agent: &AgentName,
    ) -> Result<(), StoreError>;
    async fn upsert_agent_effort_preference(
        &self,
        owner: OwnerRunId,
        agent_id: &str,
        effort: &str,
        updated_at: i64,
    ) -> Result<(), StoreError>;
    async fn clear_agent_effort_preference(
        &self,
        owner: OwnerRunId,
        agent_id: &str,
    ) -> Result<(), StoreError>;
    async fn upsert_model_effort_preference(
        &self,
        owner: OwnerRunId,
        provider_id: &str,
        model_id: &str,
        effort: &str,
        updated_at: i64,
    ) -> Result<(), StoreError>;
    async fn clear_model_effort_preference(
        &self,
        owner: OwnerRunId,
        provider_id: &str,
        model_id: &str,
    ) -> Result<(), StoreError>;
}
