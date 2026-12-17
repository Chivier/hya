//! The queues and notifications shared by server handlers and extension hosts.
//! A control handle can be bound before the host runtime exists.
use super::pending::{PermissionRequests, QuestionRequests};
use crate::engine::SessionEngine;
use futures::future::BoxFuture;
use hya_domain::domain::SessionId;
use std::sync::Arc;

type ChildSessionPin = Arc<dyn Fn(SessionId) -> BoxFuture<'static, ()> + Send + Sync>;

/// The server and native host must observe the same queues, catalog and handoff.
#[derive(Clone)]
pub struct HostControls {
    pub(crate) permissions: PermissionRequests,
    pub(crate) questions: QuestionRequests,
    pub(crate) rules: Option<Arc<dyn super::control::PermissionsControl>>,
    catalog: super::control::CatalogUpdates,
    projects: tokio::sync::broadcast::Sender<()>,
    pub(crate) vcs: Arc<dyn super::vcs::VersionControl>,
    child_session_pin: Option<ChildSessionPin>,
}

impl HostControls {
    pub fn new(store: impl Into<super::service_storage::ServiceStorage>) -> Self {
        Self {
            permissions: PermissionRequests::new(store.into().permission_storage()),
            questions: QuestionRequests::default(),
            rules: None,
            catalog: super::control::CatalogUpdates::default(),
            projects: tokio::sync::broadcast::channel(64).0,
            vcs: Arc::new(super::vcs::Git),
            child_session_pin: None,
        }
    }
}

impl HostControls {
    pub(super) fn child_session_pin(&self) -> Option<ChildSessionPin> {
        self.child_session_pin.clone()
    }
    pub fn permissions(&self) -> &PermissionRequests {
        &self.permissions
    }
    pub fn questions(&self) -> &QuestionRequests {
        &self.questions
    }
    pub fn rules(&self) -> Option<&dyn super::control::PermissionsControl> {
        self.rules.as_deref()
    }
    pub fn set_version_control(&mut self, vcs: Arc<dyn super::vcs::VersionControl>) {
        self.vcs = vcs;
    }
    pub fn set_rules(&mut self, rules: Arc<dyn super::control::PermissionsControl>) {
        self.rules = Some(rules);
    }
    pub fn bind_permissions(
        &mut self,
        requests: tokio::sync::mpsc::UnboundedReceiver<crate::tool::AskRequest>,
        engine: &Arc<SessionEngine>,
        handlers: &super::tasks::TaskGroup,
    ) {
        self.permissions.bind(requests, engine, handlers);
    }
    pub fn bind_questions(
        &mut self,
        requests: tokio::sync::mpsc::UnboundedReceiver<crate::tool::QuestionRequest>,
        handlers: &super::tasks::TaskGroup,
    ) {
        self.questions.bind(requests, handlers);
    }
    pub fn subscribe_projects(&self) -> tokio::sync::broadcast::Receiver<()> {
        self.projects.subscribe()
    }
    pub fn notify_projects_updated(&self) {
        let _ = self.projects.send(());
    }
    pub fn catalog(&self) -> &super::control::CatalogUpdates {
        &self.catalog
    }
    /// Called after creating a child and before admitting its first turn.
    /// The host can check whether this process is handing off live sessions.
    pub fn with_child_session_pin<F: Future<Output = ()> + Send + 'static>(
        mut self,
        pin: impl Fn(SessionId) -> F + Send + Sync + 'static,
    ) -> Self {
        self.child_session_pin = Some(Arc::new(move |id| Box::pin(pin(id))));
        self
    }
}
