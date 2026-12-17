//! Runtime ownership during startup, turn drain, shutdown and handoff.
#[cfg(all(unix, feature = "native-v3"))]
use crate::app::tasks::spawn_service;
use crate::app::{
    HostControls, PersistentAgentModelControl, ProjectScopeRefresh, ProviderManager,
    control::McpControl, host_runtime::AppHostRuntime, tasks::TaskGroup,
};
use crate::core_kernel::CoreError;
use crate::engine::{AgentSpec, DRAIN_DEADLINE, SessionEngine, TurnDrainReport};
use crate::tool::{
    AskRequest, QuestionRequest,
    host_runtime::{HostRuntime, NativeDriver},
};
use anyhow::Context as _;
use hya_domain::domain::{FinishCause, ModelRef, OwnerRunId, SessionId};
use hya_session::store::application::RuntimeLifecycle;
use std::{collections::HashSet, path::Path, sync::Arc};

// I/O work drains separately from tasks cancelled during a runtime shutdown.
#[must_use]
#[derive(Default)]
pub(super) struct RuntimeTaskOwner {
    pub(super) work: TaskGroup,
    pub(super) io_tasks: tokio_util::task::TaskTracker,
}

pub(super) struct RuntimeOwnerGuard<S: RuntimeLifecycle> {
    store: S,
    owner: Option<OwnerRunId>,
}

impl<S: RuntimeLifecycle> RuntimeOwnerGuard<S> {
    // A cancelled recovery or any later startup error drops this guard.
    pub(super) async fn claim_and_recover(
        store: &S,
        owner_run_id: OwnerRunId,
        exclude_recovery: &HashSet<SessionId>,
    ) -> anyhow::Result<Self>
    where
        S: Clone,
    {
        store
            .claim_runtime_owner(owner_run_id)
            .context("claim runtime owner before startup recovery")?;
        let guard = Self {
            store: store.clone(),
            owner: Some(owner_run_id),
        };
        store
            .recover_interrupted_turns_excluding(owner_run_id, exclude_recovery)
            .await
            .context(if exclude_recovery.is_empty() {
                "close turns a stopped process left open"
            } else {
                "close non-pinned turns a stopped process left open"
            })?;

        Ok(guard)
    }

    pub(super) fn into_owner(mut self) -> Option<OwnerRunId> {
        self.owner.take()
    }
}

impl<S: RuntimeLifecycle> Drop for RuntimeOwnerGuard<S> {
    fn drop(&mut self) {
        if let Some(o) = self.owner.take()
            && let Err(e) = self.store.release_runtime_owner(o)
        {
            tracing::warn!(owner = ?o, error = %e, "failed to release runtime owner");
        }
    }
}

#[must_use]
pub struct BuiltSessionEngine<S> {
    pub(super) storage: S,
    pub(super) engine: Arc<SessionEngine>,
    pub(super) agent_model_control: PersistentAgentModelControl,
    pub(super) catalog_refresh: Arc<ProjectScopeRefresh>,
    pub(super) provider_manager: Arc<ProviderManager>,
    pub(super) asks: Option<tokio::sync::mpsc::UnboundedReceiver<AskRequest>>,
    pub(super) questions: Option<tokio::sync::mpsc::UnboundedReceiver<QuestionRequest>>,
    pub(super) mcp_control: Arc<dyn McpControl>,
    pub(super) host_runtime: Arc<dyn HostRuntime>,
    pub(super) app_host_runtime: Arc<AppHostRuntime>,
    pub(super) lifecycle: RuntimeTaskOwner,
    #[cfg(all(unix, feature = "native-v3"))]
    pub(super) deferred_services_ready: Option<tokio::sync::watch::Receiver<bool>>,
    pub(super) runtime_owner: Option<OwnerRunId>,
}

impl<S: RuntimeLifecycle> BuiltSessionEngine<S> {
    #[must_use]
    pub fn catalog_refresh(&self) -> Arc<ProjectScopeRefresh> {
        Arc::clone(&self.catalog_refresh)
    }
    #[must_use]
    pub fn provider_manager(&self) -> Arc<ProviderManager> {
        Arc::clone(&self.provider_manager)
    }
    #[must_use]
    pub fn owner_run_id(&self) -> Option<OwnerRunId> {
        self.runtime_owner
    }
    #[must_use]
    pub fn engine(&self) -> Arc<SessionEngine> {
        Arc::clone(&self.engine)
    }
    #[must_use]
    pub fn host_runtime(&self) -> Arc<dyn HostRuntime> {
        Arc::clone(&self.host_runtime)
    }
    #[must_use]
    pub fn agent_model_control(&self) -> PersistentAgentModelControl {
        self.agent_model_control.clone()
    }
    #[must_use]
    pub fn mcp_control(&self) -> Arc<dyn McpControl> {
        Arc::clone(&self.mcp_control)
    }

    pub fn attach_interactions(&self, controls: &Arc<HostControls>, handlers: &TaskGroup) {
        self.app_host_runtime
            .attach_interactions(controls, handlers);
    }

    /// Administrative access belongs to the runtime that opened this store.
    pub fn store(&self) -> &S {
        &self.storage
    }

    pub(crate) fn driver(&self, name: &str) -> Option<Arc<dyn NativeDriver>> {
        self.app_host_runtime.driver(name)
    }

    pub fn take_asks(&mut self) -> Option<tokio::sync::mpsc::UnboundedReceiver<AskRequest>> {
        self.asks.take()
    }

    pub fn take_questions(
        &mut self,
    ) -> Option<tokio::sync::mpsc::UnboundedReceiver<QuestionRequest>> {
        self.questions.take()
    }

    pub async fn effective_root_model(
        &self,
        agent: &AgentSpec,
        workdir: &Path,
    ) -> anyhow::Result<ModelRef> {
        let binding = self
            .engine
            .bind_root_runtime(workdir)
            .await
            .context("bind root runtime for Agent model resolution")?;
        self.agent_model_control
            .effective_model(&binding, agent.name.as_str(), &agent.model)
            .context("resolve effective root Agent model")
    }

    pub async fn notify_runtime_restored(&self) -> Result<(), CoreError> {
        #[cfg(all(unix, feature = "native-v3"))]
        if let Some(mut ready_rx) = self.deferred_services_ready.clone() {
            let (engine, stop) = (Arc::clone(&self.engine), self.lifecycle.work.stop.clone());
            spawn_service(
                "runtime_restored",
                self.lifecycle.work.tasks.track_future(async move {
                    while !*ready_rx.borrow_and_update() {
                        if stop.is_cancelled() || ready_rx.changed().await.is_err() {
                            return;
                        }
                    }
                    if !stop.is_cancelled()
                        && let Err(e) = engine.notify_runtime_restored().await
                    {
                        tracing::warn!(%e, "deferred runtime.restored hook failed");
                    }
                }),
            );
            return Ok(());
        }
        self.engine.notify_runtime_restored().await
    }

    /// Finish in-flight turns while bundle sources stay loaded, so projection
    /// reads that need their reducers still work until `shutdown`.
    pub fn drain_turns(
        &self,
        cause: FinishCause,
    ) -> impl std::future::Future<Output = TurnDrainReport> + Send + 'static + use<S> {
        let (engine, shutdown) = (self.engine.clone(), self.lifecycle.work.shutdown());
        async move {
            engine.begin_drain(cause);
            shutdown.await;
            engine.drain_turns(cause, DRAIN_DEADLINE).await
        }
    }

    pub fn drain(
        &self,
        cause: FinishCause,
    ) -> impl std::future::Future<Output = TurnDrainReport> + Send + 'static + use<S> {
        let (turns, engine, io_tasks) = (
            self.drain_turns(cause),
            self.engine.clone(),
            self.lifecycle.io_tasks.clone(),
        );
        async move {
            let r = turns.await;
            engine.runtime_registry().shutdown_sources().await;
            io_tasks.close();
            io_tasks.wait().await;
            r
        }
    }

    pub async fn shutdown(&mut self) -> Result<(), CoreError> {
        self.drain(FinishCause::Shutdown).await;
        self.finish_shutdown().await
    }

    pub async fn finish_shutdown(&mut self) -> Result<(), CoreError> {
        self.storage.drain_before_exit().await;
        if let Some(owner) = self.runtime_owner.take() {
            self.storage.release_runtime_owner(owner)?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    use hya_store::store::SessionStore;

    #[tokio::test]
    async fn failed_startup_releases_runtime_owner() {
        let store = SessionStore::connect_memory().await.unwrap();
        let first = OwnerRunId::new();

        {
            let _guard = RuntimeOwnerGuard::claim_and_recover(&store, first, &HashSet::new())
                .await
                .unwrap();
            assert!(store.claim_runtime_owner(OwnerRunId::new()).is_err());
        }
        let second = OwnerRunId::new();
        store.claim_runtime_owner(second).unwrap();
        store.release_runtime_owner(second).unwrap();
    }
}
