//! Retention decisions shared by hosts. A host owns the timers, viewer
//! exclusion and handoff to any predecessor that still owns a session.
use super::{Sessions, is_temp_chat};
use crate::app::runs::RunGuard;
use crate::core_kernel::CoreError;
use crate::engine::EphemeralReap;
use hya_domain::domain::{Event, SessionId};

/// Only commit a deletion after confirming no new viewer has arrived.
#[must_use]
pub enum ReapPlan<'a> {
    Keep,
    Retry,
    /// The host performs its normal subtree deletion, including any handoff.
    TemporaryChat,
    /// A specific unused leaf, guarded against new turns.
    Ephemeral(ReservedLeaf<'a>),
}

pub struct ReservedLeaf<'a> {
    candidate: EphemeralReap<'a>,
    reservation: RunGuard,
}

impl ReservedLeaf<'_> {
    /// Invalidate host caches only after a successful conditional delete,
    /// while the run reservation still excludes competing turns.
    pub async fn commit(self, on_deleted: impl FnOnce()) -> Result<bool, CoreError> {
        let removed = self.candidate.commit().await?;
        if removed {
            on_deleted();
        }
        drop(self.reservation);
        Ok(removed)
    }
}

impl<'a> Sessions<'a> {
    /// Propose startup checks without replaying large active transcripts.
    /// Hosts must recheck each hint after their own grace period.
    pub async fn scan_unwatched(&self, mut schedule: impl FnMut(SessionId)) {
        let queries = self.storage.sessions();
        let Ok(rows) = queries.list_sessions_in(None).await else {
            return;
        };
        for row in rows {
            let id = row.session;
            let due = if row.events > 256 {
                queries.replay_page(id, 0, 16).await.is_ok_and(|page| {
                    page.iter().any(|e| matches!(&e.event, Event::SessionMetadataSet { metadata, .. } if is_temp_chat(Some(metadata))))
                })
            } else {
                queries
                    .read_projection_core(id)
                    .await
                    .is_ok_and(|p| is_temp_chat(p.session.metadata.as_ref()) || p.session.ephemeral)
            };
            if due {
                schedule(id);
            }
        }
    }

    /// A dropped plan releases the reservation without touching the log.
    pub async fn prepare_reap(&self, session: SessionId) -> Result<ReapPlan<'a>, CoreError> {
        let Ok(p) = self.proj_core(session).await else {
            return Ok(ReapPlan::Keep);
        };
        if is_temp_chat(p.session.metadata.as_ref()) {
            return Ok(ReapPlan::TemporaryChat);
        }
        if !p.session.ephemeral {
            return Ok(ReapPlan::Keep);
        }
        let Some(reservation) = self.session_runs().reserve_quiet(session) else {
            return Ok(ReapPlan::Retry);
        };
        let Some(candidate) = self.engine.prepare_ephemeral_reap(session).await? else {
            return Ok(ReapPlan::Keep);
        };
        Ok(ReapPlan::Ephemeral(ReservedLeaf {
            candidate,
            reservation,
        }))
    }
}
