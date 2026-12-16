//! Storage inputs for serving application requests. Keep the read side
//! separate from the log writer used to record permission decisions.
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use hya_session::store::application::{
    ModelEffortListing, ProjectAdministration, SavedPermissions, SessionDirectory,
};
use hya_session::store::ports::{
    EffortPreferences, EventWriter, ProjectCatalog, ProjectionRead, SessionHistory, SessionLineage,
};

use crate::store::SessionStore;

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
    database: Option<PathBuf>,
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
            database: None,
        }
    }
    pub fn sessions(&self) -> &dyn SessionQueries {
        self.log.as_ref()
    }
    pub fn preferences(&self) -> &dyn SessionEfforts {
        self.preferences.as_ref()
    }
    pub fn database(&self) -> Option<&Path> {
        self.database.as_deref()
    }
    pub(super) fn permission_storage(&self) -> PermissionStorage {
        PermissionStorage {
            log: self.log.clone(),
            projects: self.projects.clone(),
            saved: self.saved.clone(),
        }
    }
}

impl From<SessionStore> for ServiceStorage {
    fn from(store: SessionStore) -> Self {
        let database = store.paths().map(|p| p.database.clone());
        let store = Arc::new(store);
        Self {
            database,
            ..Self::new(store.clone(), store.clone(), store.clone(), store)
        }
    }
}

#[derive(Clone)]
pub(super) struct PermissionStorage {
    pub log: Arc<dyn ApplicationLog>,
    pub projects: Arc<dyn ProjectCatalog>,
    pub saved: Arc<dyn SavedPermissions>,
}
