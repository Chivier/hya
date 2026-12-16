//! Generation-aware composition of the application host.
//! The engine is attached weakly. Service implementations live in the
//! corresponding capability modules and never call through the legacy facade.

use super::pending::{PermissionRequests, QuestionRequests};
use crate::app::bundle_runtime::sidecar::environment::BundleSidecarEnvironment;
use crate::core_kernel::CoreError;
use crate::engine::{AgentSpec, CategoryRegistry, FencedSidecars, SessionEngine, StoreHostAdapter};
use crate::store::SessionStore;
use crate::tool::host_runtime::{
    HostError, HostRuntimeContext, NativeDriver, TurnStartRequest, TurnStatus, ports,
};
use futures::future::BoxFuture;
#[cfg(unix)]
use hya_domain::domain::Envelope;
use hya_domain::domain::{Event, OwnerRunId, SessionId};
use serde_json::Value;
#[cfg(test)]
use std::collections::BTreeSet;
use std::fmt::Display;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
#[cfg(all(test, unix))]
use std::sync::PoisonError;
use std::sync::{Arc, OnceLock, Weak};
use std::task::{Context, Poll};
#[cfg(unix)]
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
    interactions: OnceLock<HostControls>,
    sidecar_environment: OnceLock<Arc<BundleSidecarEnvironment>>,
    provider_kinds: OnceLock<Arc<arc_swap::ArcSwap<crate::app::provider_kinds::ProviderKinds>>>,
    #[cfg(unix)]
    governor: super::governor::Control,
    #[cfg(unix)]
    pub(crate) bus_waits: Arc<super::native_v3::bus::Waits>,
    #[cfg(unix)]
    pub(crate) bus_policy: Arc<super::native_v3::bus::Policy>,
    #[cfg(test)]
    declared_hooks: std::sync::RwLock<BTreeSet<String>>,
    pub(crate) fenced_sidecars: Arc<FencedSidecars>,
}

/// The server and native host must observe the same queues, catalog and handoff.
#[derive(Clone)]
pub(crate) struct HostControls {
    pub(crate) permissions: PermissionRequests,
    pub(crate) questions: QuestionRequests,
    pub(crate) rules: Option<Arc<dyn super::control::PermissionsControl>>,
    pub(crate) catalog_updates: tokio::sync::broadcast::Sender<Value>,
    pub(crate) metadata_epoch: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) drain_client: Arc<std::sync::Mutex<Option<Arc<crate::daemon_handoff::DrainClient>>>>,
}

pub(super) struct HostContextFuture<F> {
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
        store: SessionStore,
        owner_run_id: OwnerRunId,
        config_file: PathBuf,
        #[cfg(unix)] governor: super::governor::Control,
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
            #[cfg(unix)]
            governor,
            #[cfg(unix)]
            bus_waits: Arc::default(),
            #[cfg(unix)]
            bus_policy: Arc::new(super::native_v3::bus::Policy::from_path(None)),
            #[cfg(test)]
            declared_hooks: Default::default(),
            fenced_sidecars: Arc::default(),
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn with_bus_policy(mut self, path: Option<std::path::PathBuf>) -> Self {
        self.bus_policy = Arc::new(super::native_v3::bus::Policy::from_path(path));
        self
    }

    #[cfg(unix)]
    pub(crate) fn bus_enabled(&self) -> bool {
        self.bus_policy.enabled()
    }

    pub(crate) fn with_runtime_context(mut self, context: HostRuntimeContext) -> Self {
        #[cfg(unix)]
        if matches!(
            context.process_kind,
            crate::tool::host_runtime::HostProcessKind::Server
        ) {
            self.bus_policy = Arc::new(super::native_v3::bus::Policy::from_env());
        }
        self.runtime_context = Some(context);
        self
    }

    pub(crate) fn attach_provider_kinds(
        &self,
        kinds: Arc<arc_swap::ArcSwap<crate::app::provider_kinds::ProviderKinds>>,
    ) {
        let _ = self.provider_kinds.set(kinds);
    }

    #[cfg(test)]
    pub(crate) fn with_provider_kinds(
        self,
        kinds: Arc<crate::app::provider_kinds::ProviderKinds>,
    ) -> Self {
        let _ = self
            .provider_kinds
            .set(Arc::new(arc_swap::ArcSwap::from(kinds)));
        self
    }

    #[cfg(unix)]
    pub(crate) fn governor(&self) -> &super::governor::Control {
        &self.governor
    }
    #[cfg(test)]
    pub(crate) fn with_account_files(mut self, auth_file: PathBuf, models_file: PathBuf) -> Self {
        self.auth_file = Some(auth_file);
        self.models_file = Some(models_file);
        self
    }
    #[cfg(all(test, unix))]
    pub(crate) fn declare_native_v3_hook_points(&self, pts: &[String]) {
        self.declared_hooks
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(pts.iter().cloned());
    }
    #[cfg(unix)]
    pub(crate) fn subscribe_native_events(
        &self,
        interest: Arc<dyn Fn(&Envelope) -> bool + Send + Sync>,
    ) -> Result<broadcast::Receiver<Envelope>, HostError> {
        Ok(self.engine()?.bus().subscribe_filtered(interest))
    }
    pub(crate) fn attach_engine(&self, engine: &Arc<SessionEngine>) {
        let _ = self.engine.set(Arc::downgrade(engine));
    }
    pub(crate) fn attach_sidecar_environment(&self, sidecar: Arc<BundleSidecarEnvironment>) {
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
    pub(super) fn on_host<F: Future>(&self, future: F) -> HostContextFuture<F> {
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
    fn pin_proj(&self, session: SessionId) -> Option<crate::store::ProjectionPinGuard> {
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
