//! Startup: fence the claims a previous process left active, terminalize
//! their interrupted work, and stage their episodes. The episodes start at
//! `runtime.restored`, after the restore turns own their root leases.

use crate::runtime_types::{HostError, HostRuntime};
use hya_bus::{OwnerRunId, SessionId};

use super::team::Slot;
use super::{Supervisor, lineage, lock};
use crate::claims::{FencedActorLease, list_active_actor_claims, take_over_actor_claim};
use crate::store::{self, Recovered};

pub(crate) struct Staged {
    root: SessionId,
    handle: String,
    agent: hya_bus::AgentName,
    lease: FencedActorLease,
    pending: bool,
}

impl Supervisor {
    pub(crate) async fn recover(
        &self,
        host: &dyn HostRuntime,
        owner: OwnerRunId,
    ) -> Result<(), HostError> {
        let mut first_error = None;
        for stale in list_active_actor_claims(host, None).await? {
            if stale.claim.owner_run_id == owner {
                continue;
            }
            let actor = stale.claim.actor_id;
            if let Err(error) = self.recover_one(host, owner, stale).await {
                tracing::error!(%actor, %error, "resident startup recovery failed for member; isolating");
                first_error.get_or_insert(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    async fn recover_one(
        &self,
        host: &dyn HostRuntime,
        owner: OwnerRunId,
        stale: crate::claims::FencedActorLease,
    ) -> Result<(), HostError> {
        let actor = stale.claim.actor_id;
        let (root, _) = lineage(host, actor).await?;
        let lease = take_over_actor_claim(host, &stale, root, owner).await?;
        let team = store::team(host, root).await?;
        let Some(entry) = team
            .roster
            .values()
            .find(|entry| entry.session == actor && entry.mode.is_resident())
            .cloned()
        else {
            // Archived before the claim release committed.
            if team.archived.values().any(|entry| entry.session == actor) {
                super::ending::release(host, &lease).await;
                return Ok(());
            }
            return Err(HostError::Internal(format!(
                "active resident claim {actor} has no durable roster entry"
            )));
        };
        let work = store::recover_member(host, lease.claim, stale.claim.epoch, root, &entry.handle)
            .await?;
        let cursor = entry.resident_cursor;
        let pending = matches!(
            work,
            Recovered::Queued | Recovered::Aborted { queued_after: true }
        ) || team.unread(&entry.handle, cursor).next().is_some();
        lock(&self.recovered).push(Staged {
            root,
            handle: entry.handle,
            agent: entry.agent_type,
            lease,
            pending,
        });
        Ok(())
    }

    /// Install the staged episodes, isolating per-member errors and preserving
    /// any entry whose installation failed so a later retry never drops pending
    /// recovered slots.
    pub(crate) async fn start_recovered(&self) -> Result<usize, HostError> {
        let host = self.host()?;
        let staged = std::mem::take(&mut *lock(&self.recovered));
        let mut count = 0;
        let mut roots = Vec::new();
        let mut retained = Vec::new();
        let mut first_error = None;
        for member in staged {
            let root = member.root;
            let actor = member.lease.claim.actor_id;
            let registration = self.team_for(root);
            let _write = self.lock_root_write(root).await;
            // A restore turn may have ended or replaced the claim meanwhile.
            let current = match crate::claims::read_actor_claim(host.as_ref(), actor).await {
                Ok(current) => current,
                Err(error) => {
                    tracing::error!(%root, %actor, %error, "recovered member claim check failed; preserving pending entry");
                    retained.push(member);
                    first_error.get_or_insert(error);
                    continue;
                }
            };
            if current.is_none_or(|current| current.claim != member.lease.claim) {
                continue;
            }
            if registration.lock().slots.contains_key(&actor) {
                let error = HostError::Internal(format!("resident {actor} already has an episode"));
                tracing::error!(%root, %actor, %error, "duplicate recovered episode skipped");
                first_error.get_or_insert(error);
                continue;
            }
            let team = match store::team(host.as_ref(), root).await {
                Ok(team) => team,
                Err(error) => {
                    tracing::error!(%root, %actor, %error, "recovered team read failed; preserving pending entry");
                    retained.push(member);
                    first_error.get_or_insert(error);
                    continue;
                }
            };
            let mut slot = Slot::new(member.handle.clone(), member.agent, Some(member.lease));
            slot.cursor = team.cursor(&member.handle);
            slot.pending =
                member.pending || team.unread(&member.handle, slot.cursor).next().is_some();
            registration.install_episode(actor, slot).await;
            count += 1;
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        if !retained.is_empty() {
            let mut pending = lock(&self.recovered);
            retained.append(&mut *pending);
            *pending = retained;
        }
        // A restore turn admitted before its team existed went unwatched:
        // watch it now, so its end re-wakes the lead as any other turn's does.
        for root in roots {
            if let Err(error) = self.track_root_turn(host.as_ref(), root).await {
                tracing::error!(%root, %error, "track_root_turn failed after recovery");
                first_error.get_or_insert(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(count),
        }
    }

    /// Text for the restore prompt of `session` (`session.restore`): the
    /// members whose last turn the shutdown cancelled.
    ///
    /// # Errors
    /// Store failures.
    pub async fn restore_suffix(&self, session: SessionId) -> Result<Option<String>, HostError> {
        let host = self.host()?;
        let team = store::team(host.as_ref(), session).await?;
        let candidates: Vec<(String, SessionId)> = team
            .roster
            .values()
            .map(|entry| (entry.handle.clone(), entry.session))
            .chain(
                team.archived
                    .values()
                    .filter(|entry| entry.reason == crate::model::ArchiveReason::Shutdown)
                    .map(|entry| (entry.handle.clone(), entry.session)),
            )
            .collect();
        let mut interrupted = Vec::new();
        for (handle, child) in candidates {
            if child == session {
                continue;
            }
            let projection = store::projection(host.as_ref(), child).await?;
            if projection
                .session
                .messages
                .iter()
                .rev()
                .find(|message| message.role == hya_bus::Role::Assistant)
                .is_some_and(|message| {
                    message.finish == Some(hya_bus::FinishReason::Cancelled)
                        && message.cause == Some(hya_bus::FinishCause::Shutdown)
                })
            {
                interrupted.push(handle);
            }
        }
        Ok((!interrupted.is_empty()).then(|| {
            format!(
                "Interrupted subagents: {}. Their recovery is managed by the supervisor.",
                interrupted.join(", ")
            )
        }))
    }
}
