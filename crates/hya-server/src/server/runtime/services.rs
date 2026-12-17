//! Borrow just the application handles needed by each request.
use super::ServerState;
use crate::server::error::ApiError;
use hya_app::app::projects::Projects;
use hya_domain::domain::{Projection, SessionId};
use std::sync::Arc;

impl ServerState {
    pub(in crate::server) fn command_catalog(&self) -> crate::app::commands::CommandCatalog<'_> {
        crate::app::commands::CommandCatalog {
            engine: &self.engine,
            trust_configured: self.controls.rules().is_some(),
            user_root: self.user_command_root.as_deref(),
        }
    }
    pub(in crate::server) fn turns(&self) -> crate::app::turns::Turns<'_> {
        crate::app::turns::Turns {
            catalog: self.command_catalog(),
            agent: &self.agent,
            queries: self.storage.sessions(),
            runs: &self.runs,
        }
    }
    pub(in crate::server) fn sessions(&self) -> crate::app::sessions::Sessions<'_> {
        crate::app::sessions::Sessions {
            engine: &self.engine,
            storage: &self.storage,
            controls: &self.controls,
            runs: &self.runs,
        }
    }
    pub(in crate::server) fn session_defaults(&self) -> crate::app::sessions::SessionDefaults<'_> {
        crate::app::sessions::SessionDefaults {
            fallback: &self.agent,
            preferred: &self.default_agent,
            models: self.agent_model_control.as_deref(),
            scratch_root: self.scratch_root.as_deref(),
        }
    }
    pub(in crate::server) fn projects(&self) -> Projects<'_> {
        Projects::new(&self.storage, &self.controls, &self.engine)
    }
    pub(crate) async fn proj(&self, s: SessionId) -> Result<Arc<Projection>, ApiError> {
        Ok(self.engine.read_projection_shared(s).await?)
    }
    pub(crate) async fn proj_core(&self, s: SessionId) -> Result<Arc<Projection>, ApiError> {
        Ok(self.store().read_projection_core(s).await?)
    }
    pub(crate) async fn require_session(&self, s: SessionId) -> Result<(), ApiError> {
        Ok(self.sessions().require(s).await?)
    }
    pub(crate) async fn require_proj_core(
        &self,
        s: SessionId,
    ) -> Result<Arc<Projection>, ApiError> {
        let p = self.proj_core(s).await?;
        if p.session.id.is_none() {
            return Err(ApiError::session_not_found(&s.to_string()));
        }
        Ok(p)
    }
    pub fn session_runs(&self) -> hya_app::app::runs::SessionRuns<'_> {
        self.runs.for_engine(&self.engine)
    }
    pub(crate) async fn delete_session(&self, session: SessionId) -> Result<bool, ApiError> {
        if let Some(peer) = self.draining_peers.peer_for_session(session) {
            let _ = peer.unpin_and_reload_session(session, true).await;
        }
        let Some(removed) = self.session_runs().delete_session(session).await? else {
            return Ok(false);
        };
        self.forget_sessions(&removed);
        Ok(true)
    }
}
