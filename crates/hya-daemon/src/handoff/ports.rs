//! Present the concrete IPC endpoints to service hosts.
use super::{DrainClient, DrainingPeerHandle, DrainingPeers};
use anyhow::Result;
use async_trait::async_trait;
use hya_domain::domain::SessionId;
use hya_session::handoff::{DrainPins, DrainingPeer, PeerDirectory, ReloadUnpinResult};
use std::sync::Arc;

#[async_trait]
impl DrainingPeer for DrainingPeerHandle {
    fn instance_id(&self) -> &str {
        &self.instance_id
    }
    fn drain_url(&self) -> &str {
        &self.drain_url
    }
    async fn cancel_session(&self, session: SessionId) -> Result<bool> {
        DrainingPeerHandle::cancel_session(self, session).await
    }
    async fn unpin_and_reload_session(
        &self,
        session: SessionId,
        force_cancel: bool,
    ) -> Result<ReloadUnpinResult> {
        DrainingPeerHandle::unpin_and_reload_session(self, session, force_cancel).await
    }
}
impl PeerDirectory for DrainingPeers {
    fn peer_for_session(&self, session: SessionId) -> Option<Arc<dyn DrainingPeer>> {
        DrainingPeers::peer_for_session(self, session).map(|p| p as Arc<dyn DrainingPeer>)
    }
    fn all_drain_urls(&self) -> Vec<String> {
        DrainingPeers::all_drain_urls(self)
    }
    fn any_drain_url(&self) -> Option<String> {
        DrainingPeers::any_drain_url(self)
    }
    fn pinned_session_count(&self) -> usize {
        DrainingPeers::pinned_session_count(self)
    }
}
#[async_trait]
impl DrainPins for DrainClient {
    async fn pin_sessions(&self, sessions: Vec<SessionId>) {
        DrainClient::pin_sessions(self, sessions).await;
    }
    async fn unpin_sessions(&self, sessions: Vec<SessionId>) {
        DrainClient::unpin_sessions(self, sessions).await;
    }
    async fn unpin_pty(&self, pty_id: String) {
        DrainClient::unpin_pty(self, pty_id).await;
    }
    fn is_pinned(&self, session: SessionId) -> bool {
        DrainClient::is_pinned(self, session)
    }
    fn pinned_count(&self) -> usize {
        DrainClient::pinned_count(self)
    }
}
