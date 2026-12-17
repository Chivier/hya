//! Shared session-tree and working-directory lookups.
use super::SessionEngine;
use crate::core_kernel::CoreError;
use crate::engine::model_binding::AgentSpec;
use hya_domain::domain::{Projection, SessionId};
use std::path::PathBuf;

impl SessionEngine {
    /// Return direct children from the same log used for lifecycle writes.
    pub async fn list_child_sessions(
        &self,
        parent: SessionId,
    ) -> Result<Vec<SessionId>, CoreError> {
        Ok(self.store.list_child_sessions(parent).await?)
    }
    /// Every descendant of `root` with its parent; a parent precedes its children.
    pub async fn list_descendant_sessions(
        &self,
        root: SessionId,
    ) -> Result<Vec<(SessionId, SessionId)>, CoreError> {
        Ok(self.store.list_descendant_sessions(root).await?)
    }
    pub(crate) async fn session_lineage(
        &self,
        session: SessionId,
    ) -> Result<(SessionId, u32), CoreError> {
        let (mut cur, mut depth) = (session, 0u32);
        for _ in 0..1024 {
            let parent = match self.store.cached_parent_fast(cur) {
                Some(p) => p,
                None => self.store.read_projection_core(cur).await?.session.parent,
            };
            let Some(p) = parent else {
                break;
            };
            cur = p;
            depth = depth.saturating_add(1);
        }
        Ok((cur, depth))
    }
    pub(super) async fn bundle_root(&self, s: SessionId) -> Result<SessionId, CoreError> {
        if let Some(r) = self.turn_gate.bundle_sessions.known_root(s) {
            return Ok(r);
        }
        let (r, _) = self.session_lineage(s).await?;
        self.turn_gate.bundle_sessions.register(s, r);
        Ok(r)
    }
}
pub(crate) fn projection_workdir(p: &Projection) -> Option<PathBuf> {
    p.session.workdir.as_ref().map(PathBuf::from)
}
pub(crate) fn session_workdir(agent: &AgentSpec, p: &Projection) -> PathBuf {
    projection_workdir(p).unwrap_or_else(|| agent.workdir.clone())
}

impl SessionEngine {
    /// Combine the supplied session fold with the folds of all of its descendants.
    pub async fn session_total_cost(
        &self,
        projection: &hya_domain::domain::Projection,
    ) -> Result<hya_domain::domain::CostTotal, CoreError> {
        let mut cost = projection.session.cost;
        if let Some(root) = projection.session.id {
            for (child, _) in self.store.list_descendant_sessions(root).await? {
                cost.merge(self.store.read_projection_core(child).await?.session.cost);
            }
        }
        Ok(cost)
    }
}
