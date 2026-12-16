use super::AppHostRuntime;
use crate::tool::host_runtime::{HostError, SessionSummaryMeta, ports};
use hya_domain::domain::{Envelope, EventSeq, ProjectChanges, ProjectId, Projection, SessionId};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::broadcast;

impl ports::SessionRead for AppHostRuntime {
    host_storage! {
        session_exists(s: SessionId) -> bool => (s);
        read_events(s: SessionId, a: Option<EventSeq>, l: Option<usize>) -> Vec<Envelope> => (s, a, l);
        session_metadata(s: SessionId) -> Option<SessionSummaryMeta> => (s);
        project_changes(p: ProjectId, t: i64, l: usize, x: Option<SessionId>) -> ProjectChanges => (p, t, l, x);
        find_sessions_with_extension(b: &'a str, k: &'a str) -> Vec<SessionId> => (&b, &k);
        allowed_workspace_roots() -> Vec<PathBuf> => ();
    }
    host_on! { self;
        read_projection(session: SessionId) -> Arc<Projection> { let _p = self.pin_proj(session); self.storage.read_projection(session).await }
    }
}

impl ports::EventFeed for AppHostRuntime {
    fn subscribe(&self) -> Result<broadcast::Receiver<Envelope>, HostError> {
        Ok(self.engine()?.bus().subscribe())
    }
}
