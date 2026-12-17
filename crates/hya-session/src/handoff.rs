//! Cross-generation operations used by server requests. A local host has no
//! predecessors. A process supervisor supplies the routing table and pin owner.
//! IPC, discovery, process lifetime and the upgrade protocol live in the daemon.
use anyhow::Result;
use async_trait::async_trait;
use hya_domain::domain::{Envelope, SessionId};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, sync::Arc};

/// Callback executed on $G_{new}$ whenever $G_{old}$ commits delegated events so $G_{new}$'s
/// `EventBus` and SSE/gRPC subscribers receive live updates seamlessly.
pub type EnvelopePublisher = Arc<dyn Fn(&[Envelope]) + Send + Sync>;

/// Serializable relay state transferred across Tier 2 binary upgrades so `hya://`
/// links and ephemeral keys survive seamlessly without rotating rooms.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RelayHandoffState {
    pub proxy_url: String,
    pub transport: String,
    pub extra_ca: Option<PathBuf>,
    pub ephemeral: bool,
    pub ephemeral_identity_json: Option<String>,
}

/// Result of asking draining $G_{old}$ to unpin a session for reload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReloadUnpinResult {
    pub unpinned: bool,
    pub busy: bool,
    pub unpinned_sessions: Vec<SessionId>,
}

/// A predecessor that still owns one or more sessions. Keep the selected
/// handle alive for the whole request, even if the directory changes.
#[async_trait]
pub trait DrainingPeer: Send + Sync {
    fn instance_id(&self) -> &str;
    fn drain_url(&self) -> &str;
    async fn cancel_session(&self, session: SessionId) -> Result<bool>;
    async fn unpin_and_reload_session(
        &self,
        session: SessionId,
        force_cancel: bool,
    ) -> Result<ReloadUnpinResult>;
}

/// Live ownership lookup on the successor.
pub trait PeerDirectory: Send + Sync {
    fn peer_for_session(&self, session: SessionId) -> Option<Arc<dyn DrainingPeer>>;
    fn all_drain_urls(&self) -> Vec<String>;
    fn any_drain_url(&self) -> Option<String> {
        self.all_drain_urls().into_iter().next()
    }
    fn pinned_session_count(&self) -> usize;
}

/// The default routing policy for a host without a supervisor.
pub struct LocalOnly;
impl PeerDirectory for LocalOnly {
    fn peer_for_session(&self, _: SessionId) -> Option<Arc<dyn DrainingPeer>> {
        None
    }
    fn all_drain_urls(&self) -> Vec<String> {
        Vec::new()
    }
    fn pinned_session_count(&self) -> usize {
        0
    }
}

/// Update the successor's routing table from a retiring process.
#[async_trait]
pub trait DrainPins: Send + Sync {
    async fn pin_sessions(&self, sessions: Vec<SessionId>);
    async fn unpin_sessions(&self, sessions: Vec<SessionId>);
    async fn unpin_pty(&self, pty_id: String);
    fn is_pinned(&self, session: SessionId) -> bool;
    fn pinned_count(&self) -> usize;
}
