//! Latest permission mode by event sequence. A stale replay must not overwrite a live event.
use crate::tool::SessionPermissionMode;
use hya_domain::domain::SessionId;
use std::{
    collections::HashMap,
    sync::{
        PoisonError, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};
type ModeEntry = (u64, u64, Option<SessionPermissionMode>);

#[derive(Default)]
pub(super) struct RecordedModes {
    modes: RwLock<HashMap<SessionId, ModeEntry>>,
    changes: AtomicU64,
}
impl RecordedModes {
    pub(super) fn record_mode(&self, s: SessionId, seq: u64, value: Option<&str>) {
        let mut modes = self.modes.write().unwrap_or_else(PoisonError::into_inner);
        if modes.get(&s).is_none_or(|m| m.0 < seq) {
            let rev = self.changes.fetch_add(1, Ordering::Relaxed) + 1;
            modes.insert(
                s,
                (seq, rev, value.map(SessionPermissionMode::from_recorded)),
            );
        }
    }
    pub(super) fn mode(
        &self,
        s: SessionId,
        root: SessionId,
    ) -> (u64, Option<SessionPermissionMode>) {
        let modes = self.modes.read().unwrap_or_else(PoisonError::into_inner);
        let (own, inh) = (modes.get(&s), modes.get(&root));
        (
            own.map_or(0, |m| m.1).max(inh.map_or(0, |m| m.1)),
            inh.and_then(|m| m.2.as_ref())
                .or_else(|| own.and_then(|m| m.2.as_ref()))
                .cloned(),
        )
    }

    pub(super) fn remove(&self, sessions: &[SessionId]) {
        let mut modes = self.modes.write().unwrap_or_else(PoisonError::into_inner);
        for session in sessions {
            modes.remove(session);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_replay_and_duplicate_events_do_not_overwrite_live_modes() {
        let modes = RecordedModes::default();
        let (root, child) = (SessionId::new(), SessionId::new());
        modes.record_mode(child, 11, Some("plan"));
        let first = modes.mode(child, root);
        assert_eq!(first.1, SessionPermissionMode::parse("plan"));
        modes.record_mode(child, 10, None);
        modes.record_mode(child, 11, Some("acme/policy/duplicate"));
        assert_eq!(modes.mode(child, root), first);
        modes.record_mode(root, 2, Some("acme/policy/restricted"));
        let inherited = modes.mode(child, root);
        assert!(inherited.0 > first.0);
        assert_eq!(
            inherited.1,
            SessionPermissionMode::parse("acme/policy/restricted")
        );
        modes.remove(&[root]);
        assert_eq!(modes.mode(child, root), first);
        modes.remove(&[child]);
        assert_eq!(modes.mode(child, root), (0, None));
    }
}
