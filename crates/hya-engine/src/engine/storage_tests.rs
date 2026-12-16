use crate::engine::{
    AgentEffortSource, EventBus, SessionEngine, catalog_scope::resolve_project, test_support,
};
use crate::provider::{ProviderRouter, ReasoningEffort};
use crate::storage::StoragePorts;
use crate::store::ports::{EffortPreferences, ProjectCatalog};
use crate::store::{
    AgentEffortPreference, ModelEffortPreference, Project, ProjectSummary, SessionStore, StoreError,
};
use crate::tool::{PermissionPlane, PermissionPolicy};
use hya_domain::domain::ProjectId;
use std::sync::Arc;
use std::{path::Path, time::Duration};

struct Catalog(Vec<Project>);

#[async_trait::async_trait]
impl ProjectCatalog for Catalog {
    async fn get_project(&self, id: ProjectId) -> Result<Option<Project>, StoreError> {
        Ok(self.0.iter().find(|p| p.id == id).cloned())
    }
    async fn list_projects(&self) -> Result<Vec<ProjectSummary>, StoreError> {
        Ok(self
            .0
            .iter()
            .cloned()
            .map(|project| ProjectSummary {
                project,
                session_count: 0,
            })
            .collect())
    }
}

fn project(root: &Path, archived: bool) -> Project {
    Project {
        id: ProjectId::new(),
        name: String::from("team"),
        roots: vec![root.to_string_lossy().into_owned()],
        created_at_ms: 0,
        updated_at_ms: 0,
        archived,
    }
}

#[tokio::test]
async fn project_lookup_needs_only_the_catalog() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let nested = project(&root.path().join("team"), false);
    let expected = nested.id;
    let workdir = root.path().join("team/work");
    let catalog = Catalog(vec![
        project(root.path(), false),
        project(&workdir, true),
        nested,
    ]);
    assert_eq!(
        resolve_project(&catalog, &workdir).await?.map(|p| p.id),
        Some(expected)
    );
    Ok(())
}

struct Preferences(AgentEffortPreference);

#[async_trait::async_trait]
impl EffortPreferences for Preferences {
    fn read_timeout(&self) -> Duration {
        Duration::from_secs(1)
    }
    async fn get_agent_effort_preference(
        &self,
        id: &str,
    ) -> Result<Option<AgentEffortPreference>, StoreError> {
        Ok((id == self.0.agent_id).then(|| self.0.clone()))
    }
    async fn get_model_effort_preference(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Option<ModelEffortPreference>, StoreError> {
        Ok(None)
    }
    async fn list_agent_effort_preferences(
        &self,
    ) -> Result<Vec<AgentEffortPreference>, StoreError> {
        Ok(vec![self.0.clone()])
    }
}

#[tokio::test]
async fn engine_reads_projects_and_preferences_outside_the_event_log()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let project = project(dir.path(), false);
    let id = project.id;
    let log = SessionStore::connect_memory().await?;
    let engine = SessionEngine::new(
        StoragePorts {
            log: Arc::new(log.clone()),
            projects: Arc::new(Catalog(vec![project])),
            preferences: Arc::new(Preferences(AgentEffortPreference {
                agent_id: "build".into(),
                effort: "high".into(),
                updated_at: 0,
            })),
        },
        Arc::new(ProviderRouter::new()),
        test_support::runtime(test_support::stand_in_registry()),
        PermissionPlane::new(PermissionPolicy::default()).0,
        EventBus::default(),
    );
    assert_eq!(
        engine
            .catalog_scope_for_directory(Some(dir.path()))
            .await?
            .project_id(),
        Some(id)
    );
    assert_eq!(
        engine.agent_effort("build", None, None).await?,
        Some((ReasoningEffort::High, AgentEffortSource::Preference))
    );
    assert!(log.list_projects().await?.is_empty());
    assert!(log.list_agent_effort_preferences().await?.is_empty());
    Ok(())
}
