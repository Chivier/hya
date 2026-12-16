//! Connect the application engine to HTTP and gRPC and coordinate shutdown.
use super::{AppState, AppStateBuilder, ShutdownReason};
use crate::app::{
    BuiltSessionEngine, PermissionsManager, PreparedServer, ProjectScopeRefresh, ProviderManager,
    RuntimeConfig, config,
};
use crate::core_kernel::CoreError;
use crate::store::SessionStore;
use anyhow::Context;
use hya_native_v3_wire::domain::{FinishCause, OwnerRunId, SessionId};
use std::{collections::HashSet, sync::Arc};

#[must_use]
pub struct ServerRuntime {
    built: BuiltSessionEngine,
    state: AppState,
    pending_discovery: Vec<config::PendingCatalogDiscovery>,
}

/// Transport adapter for a fully prepared application.
#[must_use]
pub struct ServerEngine(PreparedServer);
impl ServerEngine {
    pub async fn build(store: SessionStore, runtime: RuntimeConfig) -> anyhow::Result<Self> {
        PreparedServer::build(store, runtime).await.map(Self)
    }

    pub(crate) async fn build_with_handoff(
        store: SessionStore,
        runtime: RuntimeConfig,
        exclude_recovery: &HashSet<SessionId>,
    ) -> anyhow::Result<Self> {
        PreparedServer::build_with_handoff(store, runtime, exclude_recovery)
            .await
            .map(Self)
    }

    pub fn assemble(
        self,
        configure: impl FnOnce(AppStateBuilder) -> AppStateBuilder,
    ) -> anyhow::Result<ServerRuntime> {
        let mut app = self.0;
        let asks = app.built.take_asks().context("asks receiver missing")?;
        let questions = app
            .built
            .take_questions()
            .context("questions receiver missing")?;
        let engine = app.built.engine();
        let perms = PermissionsManager::new(engine.clone(), app.built.catalog_refresh());
        let state = configure(
            AppState::builder(app.built.store().clone(), engine, app.agent)
                .with_update_control(Arc::new(crate::release::commands::CommandUpdates::new(
                    app.built
                        .store()
                        .paths()
                        .map(|paths| paths.database.clone()),
                )))
                .with_permissions_control(Arc::new(perms))
                .with_provider_control(app.built.provider_manager())
                .with_question_requests(questions)
                .with_mcp_control(app.built.mcp_control())
                .with_agent_model_control(app.built.agent_model_control())
                .with_default_agent(app.default_agent)
                .with_pure_guidance(app.pure)
                .with_permission_requests(asks),
        )
        .build();
        app.built
            .attach_interactions(&state.controls, &state.handlers);
        Ok(ServerRuntime {
            built: app.built,
            state,
            pending_discovery: app.pending_discovery,
        })
    }
}

impl ServerRuntime {
    pub(crate) fn owner_run_id(&self) -> Option<OwnerRunId> {
        self.built.owner_run_id()
    }
    pub(crate) fn catalog_refresh(&self) -> Arc<ProjectScopeRefresh> {
        self.built.catalog_refresh()
    }
    pub(crate) fn provider_manager(&self) -> Arc<ProviderManager> {
        self.built.provider_manager()
    }

    /// The daemon owns the physical store for fencing and writer handoff.
    pub(crate) fn store(&self) -> &SessionStore {
        self.built.store()
    }
    pub fn app_state(&self) -> &AppState {
        &self.state
    }

    pub fn spawn_provider_catalog_refresh(
        &mut self,
        report_error: impl FnOnce(anyhow::Error) + Send + 'static,
    ) {
        let pending = std::mem::take(&mut self.pending_discovery);
        if pending.is_empty() {
            return;
        }
        let (mgr, state) = (self.provider_manager(), self.state.clone());
        tokio::spawn(async move {
            match mgr.refresh_pending(pending).await {
                Ok(true) => state.notify_catalog_updated(),
                Ok(false) => {}
                Err(e) => report_error(e),
            }
        });
    }

    pub(crate) async fn resume_interrupted(&self) -> Result<Vec<SessionId>, CoreError> {
        let sessions = self.state.resume_interrupted_turns().await;
        self.built.notify_runtime_restored().await?;
        Ok(sessions)
    }

    pub async fn drain(&self, reason: ShutdownReason, on_fenced: impl FnOnce()) {
        self.state.streams().close(reason);
        self.state.begin_shutdown();
        on_fenced();
        self.built.drain(FinishCause::Shutdown).await;
        self.state.shutdown().await;
    }

    pub async fn finish_shutdown(&mut self) -> Result<(), CoreError> {
        self.built.finish_shutdown().await
    }
}
