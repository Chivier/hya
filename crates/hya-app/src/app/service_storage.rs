//! Storage inputs for serving application requests. Keep the read side
//! separate from the log writer used to record permission decisions.
use std::sync::Arc;

use hya_session::store::application::{
    ModelEffortListing, ProjectAdministration, SavedPermissions, SessionDirectory,
};
use hya_session::store::ports::{
    EffortPreferences, EventWriter, ProjectCatalog, ProjectionRead, SessionHistory, SessionLineage,
};

pub trait SessionQueries:
    ProjectionRead + SessionHistory + SessionLineage + SessionDirectory
{
}
impl<T: ProjectionRead + SessionHistory + SessionLineage + SessionDirectory + ?Sized> SessionQueries
    for T
{
}

pub trait SessionEfforts: ModelEffortListing + EffortPreferences {}
impl<T: ModelEffortListing + EffortPreferences + ?Sized> SessionEfforts for T {}

pub trait ApplicationLog: SessionQueries + EventWriter {}
impl<T: SessionQueries + EventWriter + ?Sized> ApplicationLog for T {}

#[derive(Clone)]
pub struct ServiceStorage {
    log: Arc<dyn ApplicationLog>,
    pub(super) projects: Arc<dyn ProjectAdministration>,
    preferences: Arc<dyn SessionEfforts>,
    saved: Arc<dyn SavedPermissions>,
}

impl ServiceStorage {
    pub fn new(
        log: Arc<dyn ApplicationLog>,
        projects: Arc<dyn ProjectAdministration>,
        preferences: Arc<dyn SessionEfforts>,
        saved: Arc<dyn SavedPermissions>,
    ) -> Self {
        Self {
            log,
            projects,
            preferences,
            saved,
        }
    }
    pub fn sessions(&self) -> &dyn SessionQueries {
        self.log.as_ref()
    }
    pub fn preferences(&self) -> &dyn SessionEfforts {
        self.preferences.as_ref()
    }
    pub(super) fn permission_storage(&self) -> PermissionStorage {
        PermissionStorage {
            log: self.log.clone(),
            projects: self.projects.clone(),
            saved: self.saved.clone(),
        }
    }
}

impl<T> From<T> for ServiceStorage
where
    T: ApplicationLog + ProjectAdministration + SessionEfforts + SavedPermissions + 'static,
{
    fn from(store: T) -> Self {
        let store = Arc::new(store);
        Self::new(store.clone(), store.clone(), store.clone(), store)
    }
}

#[derive(Clone)]
pub(super) struct PermissionStorage {
    pub log: Arc<dyn ApplicationLog>,
    pub projects: Arc<dyn ProjectCatalog>,
    pub saved: Arc<dyn SavedPermissions>,
}
