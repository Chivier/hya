//! The CLI supplies its SQLite store and installed update command.
use super::AppStateBuilder;
use crate::store::SessionStore;
use hya_app::app::PreparedServer;
use hya_app::app::RuntimeConfig;
use hya_domain::domain::SessionId;
use std::{collections::HashSet, sync::Arc};

pub type ServerRuntime = hya_server::server::ServerRuntime<SessionStore>;

/// Transport adapter for a fully prepared application.
#[must_use]
pub struct ServerEngine(PreparedServer<SessionStore>);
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
        let database = self
            .0
            .built
            .store()
            .paths()
            .map(|paths| paths.database.clone());
        ServerRuntime::assemble(self.0, |builder| {
            configure(builder.with_update_control(Arc::new(
                crate::release::commands::CommandUpdates::new(database),
            )))
        })
    }
}
