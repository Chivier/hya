//! Generation-aware composition of the application host.
//! The engine is attached weakly. Service implementations live in the
//! corresponding capability modules and never call through the legacy facade.

use super::pending::{PermissionRequests, QuestionRequests};
use crate::core_kernel::CoreError;
use crate::engine::SidecarEnvironment;
use crate::engine::{AgentSpec, CategoryRegistry, FencedSidecars, SessionEngine, StoreHostAdapter};
use crate::tool::host_runtime::{
    HostError, HostRuntimeContext, NativeDriver, TurnStartRequest, TurnStatus, ports,
};
use futures::future::BoxFuture;
#[cfg(all(unix, feature = "native-v3"))]
use hya_domain::domain::Envelope;
use hya_domain::domain::{Event, OwnerRunId, SessionId};
use hya_engine::storage::HostStorage;
#[cfg(test)]
use std::collections::BTreeSet;
use std::fmt::Display;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
#[cfg(all(test, unix, feature = "native-v3"))]
use std::sync::PoisonError;
use std::sync::{Arc, OnceLock, Weak};
use std::task::{Context, Poll};
#[cfg(all(unix, feature = "native-v3"))]
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

fn bad(m: impl Into<String>) -> HostError {
    HostError::InvalidInput(m.into())
}
fn unavail(e: impl Display) -> HostError {
    HostError::Unavailable(e.to_string())
}
fn denied(e: impl Display) -> HostError {
    HostError::PermissionDenied(e.to_string())
}
fn map_core(e: CoreError) -> HostError {
    match e {
        CoreError::Cancelled => HostError::Cancelled,
        CoreError::Invalid(m) => HostError::InvalidInput(m),
        CoreError::Store(err) => HostError::Storage(err.to_string()),
        CoreError::TurnAlreadyActive { .. } => unavail(e),
        CoreError::Tool(err) if matches!(&*err, crate::tool::ToolError::Overloaded(_)) => {
            unavail(err)
        }
        other => HostError::Internal(other.to_string()),
    }
}
pub(crate) struct AppHostRuntime {
    storage: StoreHostAdapter,
    config_file: PathBuf,
    runtime_context: Option<HostRuntimeContext>,
    auth_file: Option<PathBuf>,
    models_file: Option<PathBuf>,
    default_agent: AgentSpec,
    categories: Arc<CategoryRegistry>,
    tokio_handle: tokio::runtime::Handle,
    engine: OnceLock<Weak<SessionEngine>>,
    interactions: OnceLock<Weak<HostControls>>,
    sidecar_environment: OnceLock<Arc<dyn SidecarEnvironment>>,
    provider_kinds: OnceLock<Arc<arc_swap::ArcSwap<crate::app::provider_registry::ProviderKinds>>>,
    #[cfg(all(unix, feature = "native-v3"))]
    governor: super::governor::Control,
    #[cfg(test)]
    declared_hooks: std::sync::RwLock<BTreeSet<String>>,
    pub(crate) fenced_sidecars: Arc<FencedSidecars>,
}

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

struct HostContextFuture<F> {
    handle: tokio::runtime::Handle,
    future: std::mem::ManuallyDrop<F>,
}
impl<F: Future> Future for HostContextFuture<F> {
    type Output = F::Output;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };
        let _g = this.handle.enter();
        unsafe { Pin::new_unchecked(&mut *this.future) }.poll(cx)
    }
}
impl<F> Drop for HostContextFuture<F> {
    fn drop(&mut self) {
        let _g = self.handle.enter();
        unsafe { std::mem::ManuallyDrop::drop(&mut self.future) };
    }
}

impl AppHostRuntime {
    /// Project the same host allocation into narrow roles. No engine ownership
    /// is acquired here, including during generation refresh.
    pub(super) fn ports(self: &Arc<Self>) -> ports::HostPorts {
        ports::HostPorts::new(Arc::clone(self))
    }

    pub fn new(
        store: impl HostStorage + 'static,
        owner_run_id: OwnerRunId,
        config_file: PathBuf,
        #[cfg(all(unix, feature = "native-v3"))] governor: super::governor::Control,
        default_agent: AgentSpec,
        categories: Arc<CategoryRegistry>,
    ) -> Self {
        Self {
            storage: StoreHostAdapter::new(store, owner_run_id),
            config_file,
            runtime_context: None,
            auth_file: None,
            models_file: None,
            default_agent,
            categories,
            tokio_handle: tokio::runtime::Handle::current(),
            engine: OnceLock::new(),
            interactions: OnceLock::new(),
            sidecar_environment: OnceLock::new(),
            provider_kinds: OnceLock::new(),
            #[cfg(all(unix, feature = "native-v3"))]
            governor,
            #[cfg(test)]
            declared_hooks: Default::default(),
            fenced_sidecars: Arc::default(),
        }
    }

    pub(crate) fn with_runtime_context(mut self, context: HostRuntimeContext) -> Self {
        self.runtime_context = Some(context);
        self
    }

    pub(crate) fn attach_provider_kinds(
        &self,
        kinds: Arc<arc_swap::ArcSwap<crate::app::provider_registry::ProviderKinds>>,
    ) {
        let _ = self.provider_kinds.set(kinds);
    }

    #[cfg(test)]
    pub(crate) fn with_provider_kinds(
        self,
        kinds: Arc<crate::app::provider_registry::ProviderKinds>,
    ) -> Self {
        let _ = self
            .provider_kinds
            .set(Arc::new(arc_swap::ArcSwap::from(kinds)));
        self
    }

    #[cfg(all(unix, feature = "native-v3"))]
    pub(crate) fn governor(&self) -> &super::governor::Control {
        &self.governor
    }
    #[cfg(test)]
    pub(crate) fn with_account_files(mut self, auth_file: PathBuf, models_file: PathBuf) -> Self {
        self.auth_file = Some(auth_file);
        self.models_file = Some(models_file);
        self
    }
    #[cfg(all(test, unix, feature = "native-v3"))]
    pub(crate) fn declare_native_v3_hook_points(&self, pts: &[String]) {
        self.declared_hooks
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(pts.iter().cloned());
    }
    #[cfg(all(unix, feature = "native-v3"))]
    pub(crate) fn subscribe_native_events(
        &self,
        interest: Arc<dyn Fn(&Envelope) -> bool + Send + Sync>,
    ) -> Result<broadcast::Receiver<Envelope>, HostError> {
        Ok(self.engine()?.bus().subscribe_filtered(interest))
    }
    pub(crate) fn attach_engine(&self, engine: &Arc<SessionEngine>) {
        let _ = self.engine.set(Arc::downgrade(engine));
    }
    pub(crate) fn attach_sidecar_environment(&self, sidecar: Arc<dyn SidecarEnvironment>) {
        let _ = self.sidecar_environment.set(sidecar);
    }
    pub(crate) fn driver(&self, name: &str) -> Option<Arc<dyn NativeDriver>> {
        self.engine().ok()?.runtime_registry().native_driver(name)
    }
    pub(crate) fn engine(&self) -> Result<Arc<SessionEngine>, HostError> {
        self.engine
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(|| unavail("session engine is not attached"))
    }
    fn on_host<F: Future>(&self, future: F) -> HostContextFuture<F> {
        let obs = self
            .engine
            .get()
            .and_then(Weak::upgrade)
            .is_some_and(|e| e.in_event_observer_context());
        let handle = if obs {
            tokio::runtime::Handle::current()
        } else {
            self.tokio_handle.clone()
        };
        HostContextFuture {
            handle,
            future: std::mem::ManuallyDrop::new(future),
        }
    }
    fn pin_proj(&self, session: SessionId) -> Option<hya_session::store::ports::ProjectionPin> {
        self.engine()
            .ok()
            .filter(|e| e.has_active_service_work(session))
            .map(|e| e.store().pin_projection(session))
    }
}

impl super::job_sink::JobHost for AppHostRuntime {
    fn record_job_event(
        &self,
        session: SessionId,
        event: Event,
    ) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            ports::SessionCommit::append_events(self, session, None, vec![event])
                .await
                .map(|_| ())
        })
    }
    fn job_busy(&self, session: SessionId) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            matches!(
                ports::TurnControl::turn_status(self, session).await,
                Ok(TurnStatus::Running(_))
            )
        })
    }
    fn can_wake(&self, session: SessionId) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            matches!(ports::SessionRead::session_metadata(self, session).await, Ok(Some(m)) if !m.archived)
        })
    }
    fn try_start(&self, request: TurnStartRequest) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            ports::TurnControl::run_turn(self, request, CancellationToken::new())
                .await
                .map(|_| ())
        })
    }
}

macro_rules! host_storage {
    ($($fn_name:ident ( $($arg:ident : $ty:ty),* ) -> $ret:ty => ($($call:expr),*);)*) => {
        $(fn $fn_name<'a>(&'a self, $($arg: $ty),*) -> ports::Call<'a, $ret> {
            Box::pin(async move {
                $(let $arg = $arg.to_owned();)*
                self.on_host(async move { self.storage.$fn_name($($call),*).await }).await
            })
        })*
    };
}

macro_rules! host_on {
    ($self:ident; $($fn_name:ident ( $($arg:ident : $ty:ty),* ) -> $ret:ty { $($body:tt)* })*) => {
        $(fn $fn_name<'a>(&'a $self, $($arg: $ty),*) -> ports::Call<'a, $ret> {
            Box::pin(async move { $self.on_host(async move { $($body)* }).await })
        })*
    };
}

macro_rules! host_async {
    ($self:ident; $($fn_name:ident ( $($arg:ident : $ty:ty),* ) -> $ret:ty { $($body:tt)* })*) => {
        $(fn $fn_name<'a>(&'a $self, $($arg: $ty),*) -> ports::Call<'a, $ret> {
            Box::pin(async move { $($body)* })
        })*
    };
}

mod accounts;
mod catalog;
mod commit;
mod extensions;
mod interactions;
mod models;
mod sessions;
mod state;
mod turns;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
