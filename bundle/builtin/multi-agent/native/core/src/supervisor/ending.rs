//! Endings: the first terminal request owns an episode's ending; later
//! callers wait for it. Archive, budget kill, teardown, and shutdown.

use std::collections::{BTreeMap, HashMap};

use crate::runtime_types::{HostError, HostRuntime};
use hya_bus::bundle::HandoffPolicy;
use hya_bus::{ActorClaim, FinishCause, SessionId};

use super::episode::{ActivationResult, await_episode};
use super::report::PendingReport;
use super::team::{EpisodeDone, Team, TeamPhase};
use super::{Supervisor, handle_in, lineage, lock, mail};
use crate::claims::{
    FencedActorLease, list_active_actor_claims, read_actor_claim, release_actor_claim,
    take_over_actor_claim,
};
use crate::handoff::{
    TerminalHandoffOptions, degraded_terminal_handoff, generate_terminal_handoff,
};
use crate::model::{ArchiveReason, MemberRunStatus, ReportOutcome, RosterStatus, TeamState, scope};
use crate::store::{self, Archive, Finalized};
use crate::wait::ArchiveReceipt;

#[derive(Clone, Debug)]
pub(crate) enum Ending {
    Reported(PendingReport),
    Failed(String),
    Archived(String),
    Killed(String),
    Teardown,
    Shutdown(FinishCause),
}

impl Ending {
    pub(crate) fn cause(&self) -> FinishCause {
        match self {
            Self::Archived(_) | Self::Teardown => FinishCause::Archived,
            Self::Shutdown(cause) => *cause,
            Self::Killed(_) | Self::Failed(_) => FinishCause::Other,
            Self::Reported(_) => FinishCause::UserCancel,
        }
    }

    fn forced_fields(&self) -> (ArchiveReason, MemberRunStatus, String) {
        match self {
            Self::Archived(note) => (
                ArchiveReason::ArchivedByParent,
                MemberRunStatus::Cancelled,
                note.clone(),
            ),
            Self::Killed(note) => (ArchiveReason::Killed, MemberRunStatus::Failed, note.clone()),
            Self::Teardown => (
                ArchiveReason::RootTeardown,
                MemberRunStatus::Cancelled,
                "root turn teardown".into(),
            ),
            Self::Shutdown(cause) => (
                ArchiveReason::Shutdown,
                MemberRunStatus::Cancelled,
                match cause {
                    FinishCause::UserCancel => "stopped: cancelled by the user",
                    FinishCause::LeaderFailed => "stopped: the team lead failed",
                    _ => "stopped: shutdown",
                }
                .into(),
            ),
            Self::Reported(_) | Self::Failed(_) => {
                unreachable!("a report or failure is not a forced ending")
            }
        }
    }
}

async fn handoff_policy(
    host: &dyn HostRuntime,
    session: SessionId,
    agent: &hya_bus::AgentName,
) -> HandoffPolicy {
    match host.catalog_reader().get_agent(agent, Some(session)).await {
        Ok(Some(agent)) => agent.handoff,
        _ => HandoffPolicy::default(),
    }
}

/// Write `ending` of `claim`'s episode; the claim stays held.
pub(crate) async fn commit_ending(
    team: &Team,
    claim: ActorClaim,
    ending: &Ending,
) -> Result<Finalized, HostError> {
    let supervisor = team.supervisor().ok_or(HostError::Cancelled)?;
    let host = supervisor.host()?;
    let options = TerminalHandoffOptions {
        max_output_tokens: supervisor.handoff_max_tokens(),
        ..TerminalHandoffOptions::default()
    };
    let child = claim.actor_id;
    let (handle, cancel, agent, lease) = {
        let state = team.lock();
        let (slot, lease) = state
            .slots
            .get(&child)
            .and_then(|slot| {
                Some((
                    slot,
                    slot.lease.clone().filter(|lease| lease.claim == claim)?,
                ))
            })
            .ok_or_else(|| HostError::InvalidInput("episode ownership changed".into()))?;
        (
            slot.handle.clone(),
            slot.cancel.clone(),
            slot.agent.clone(),
            lease,
        )
    };
    let root_team = store::team(host.as_ref(), team.root).await?;
    let expected_work = root_team
        .roster
        .get(&handle)
        .map(|entry| (entry.resident_cursor, entry.resident_work));
    let handoff = match ending {
        Ending::Reported(_)
            if handoff_policy(host.as_ref(), child, &agent).await == HandoffPolicy::Model =>
        {
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(HostError::Cancelled),
                handoff = generate_terminal_handoff(host.as_ref(), child, options, cancel.clone()) => handoff,
            }
        }
        _ => degraded_terminal_handoff(host.as_ref(), child).await,
    };
    let (reason, member_status, mut report, mut note, check_gate) = match ending {
        Ending::Reported(pending) => (
            ArchiveReason::Reported,
            match pending.outcome {
                ReportOutcome::Done => MemberRunStatus::Done,
                ReportOutcome::Failed => MemberRunStatus::Failed,
            },
            Some((pending.outcome, pending.report.clone())),
            pending.report.clone(),
            true,
        ),
        Ending::Failed(note) => (
            ArchiveReason::Reported,
            MemberRunStatus::Failed,
            Some((ReportOutcome::Failed, note.clone())),
            note.clone(),
            false,
        ),
        ending => {
            let (reason, status, note) = ending.forced_fields();
            (reason, status, None, note, false)
        }
    };
    if check_gate && let Some(reason) = store::gate_refusal(&root_team, &handle) {
        return Ok(Finalized::Refused(format!(
            "Your report was not accepted: {reason}. Read and answer it, then call report again."
        )));
    }
    // For forced/failed endings (where the episode is definitely terminating),
    // stop any retained fenced sidecar before committing the archive so a
    // failed sidecar shutdown is preserved durably on `MemberFinished.summary`.
    if !matches!(ending, Ending::Reported(_))
        && let Err(error) = host.turn_runner().stop_fenced_sidecar(claim).await
    {
        let diagnostic = format!("; sidecar did not stop: {error}");
        if !note.contains("sidecar did not stop") {
            note.push_str(&diagnostic);
            if let Some((_, report_text)) = &mut report {
                report_text.clone_from(&note);
            }
        }
    }
    let channels = mail::channels_loaded(host.as_ref()).await?;
    let parent = scope::parent_path(&handle).unwrap_or(scope::ROOT_HANDLE);
    let parent_session = root_team
        .roster
        .get(parent)
        .map_or(team.root, |entry| entry.session);
    let finalized = store::finalize(
        host.as_ref(),
        &lease,
        team.root,
        &handle,
        Archive {
            actor: child,
            generation: handoff.generation,
            doc: handoff.doc,
            degraded: handoff.degraded,
            reason,
            note,
            member_status,
            report,
            report_mail: channels,
            check_gate,
            expected_work,
            usage: handoff.usage,
        },
    )
    .await?;
    // Without `hya/agent-channels` the parent reads the report in its next wake.
    if !channels
        && let Finalized::Committed {
            report: Some((_, text)),
        } = &finalized
    {
        let mut state = team.lock();
        if let Some(slot) = state.slots.get_mut(&parent_session) {
            slot.reports.push((handle.clone(), text.clone()));
            slot.notify.notify_one();
        }
    }
    Ok(finalized)
}

fn activation_result(ending: &Ending, finalized: &Finalized) -> ActivationResult {
    if let Finalized::Committed {
        report: Some((outcome, text)),
    } = finalized
    {
        return ActivationResult::Reported {
            outcome: *outcome,
            text: text.clone(),
        };
    }
    match ending {
        Ending::Failed(note) => ActivationResult::Ended {
            reason: ArchiveReason::Reported,
            status: MemberRunStatus::Failed,
            note: note.clone(),
        },
        Ending::Reported(pending) => ActivationResult::Reported {
            outcome: pending.outcome,
            text: pending.report.clone(),
        },
        forced => {
            let (reason, status, note) = forced.forced_fields();
            ActivationResult::Ended {
                reason,
                status,
                note,
            }
        }
    }
}

/// Finish once, even on a failed write: a still-active claim is then an
/// orphan that a later archive takes over.
pub(crate) async fn finish_episode(
    team: &Team,
    claim: ActorClaim,
    mut ending: Ending,
    committed: Option<Result<Finalized, HostError>>,
) {
    if committed.is_none()
        && let Some(slot) = team
            .lock()
            .slots
            .get_mut(&claim.actor_id)
            .filter(|slot| slot.claim() == Some(claim))
    {
        ending = slot.ending.get_or_insert(ending).clone();
    }
    let result = match committed {
        Some(result) => result,
        None => commit_ending(team, claim, &ending).await,
    };
    let supervisor = team.supervisor();
    let host = supervisor
        .as_ref()
        .and_then(|supervisor| supervisor.host().ok());
    let lease = team
        .lock()
        .slots
        .get(&claim.actor_id)
        .and_then(|slot| slot.lease.clone());
    let result = match result {
        Ok(Finalized::Refused(notice)) => Err(HostError::Conflict(notice)),
        // A committed archive released the claim in its batch.
        Ok(Finalized::AlreadyArchived) => {
            if let (Some(host), Some(lease)) = (&host, &lease)
                && let Err(error) = release_actor_claim(host.as_ref(), lease).await
            {
                tracing::warn!(session = %claim.actor_id, %error, "archived member claim not released");
            }
            Ok(Finalized::AlreadyArchived)
        }
        Ok(finalized) => Ok(finalized),
        Err(error) => Err(error),
    };
    if let Err(error) = &result {
        tracing::error!(session = %claim.actor_id, %error, "episode terminal transition failed; leaving orphan");
    }
    let _write = match &supervisor {
        Some(supervisor) => Some(supervisor.lock_root_write(team.root).await),
        None => None,
    };
    if let Some(slot) = team.take_slot(claim.actor_id, Some(claim)) {
        if let Some(activation) = slot.activation {
            activation.finish(
                result
                    .as_ref()
                    .map(|finalized| activation_result(&ending, finalized))
                    .map_err(Clone::clone),
            );
        }
        slot.done.send_replace(Some(result.map(drop)));
    }
}

impl Team {
    /// Request every ending; the team leaves the live map at once.
    fn request_end(&self, ending: Ending) -> (bool, Vec<EpisodeDone>) {
        let mut state = self.lock();
        state.mirror.mark_dirty();
        let first = !state.phase.killed();
        if first {
            state.phase = TeamPhase::Killed(ending.clone());
        }
        let TeamPhase::Killed(ending) = state.phase.clone() else {
            unreachable!("the phase was just set")
        };
        if matches!(ending, Ending::Teardown | Ending::Shutdown(_)) {
            self.cancel_turn(self.root, ending.cause());
        }
        let sessions: Vec<SessionId> = state.slots.keys().copied().collect();
        let done = sessions
            .into_iter()
            .filter_map(|session| {
                state
                    .slots
                    .get_mut(&session)
                    .map(|slot| slot.request_end(self, session, ending.clone()))
            })
            .collect();
        self.cancel.cancel();
        drop(state);
        self.notify_waiters();
        (first, done)
    }

    pub(crate) async fn kill(&self, ending: Ending) -> Vec<EpisodeDone> {
        let Some(supervisor) = self.supervisor() else {
            return Vec::new();
        };
        {
            let mut teams = lock(&supervisor.teams);
            if teams
                .get(&self.root)
                .is_some_and(|current| std::ptr::eq(current.as_ref(), self))
            {
                teams.remove(&self.root);
            }
        }
        let (first, done) = self.request_end(ending.clone());
        if first {
            let (status, note) = match ending {
                Ending::Killed(note) => (RosterStatus::Failed, Some(note)),
                _ => (RosterStatus::Idle, None),
            };
            if let Err(error) = self
                .record_activity(None, scope::ROOT_HANDLE, status, note)
                .await
            {
                tracing::error!(root = %self.root, %error, "team lead terminal activity failed");
            }
        }
        done
    }
}

/// Resolve a model-supplied member reference (handle, leaf, relative leaf,
/// or session id) against the roster and archive. The lead resolves too.
///
/// # Errors
/// [`HostError::InvalidInput`] listing the caller's live subagents.
pub fn resolve_member(
    team: &TeamState,
    root: SessionId,
    caller: &str,
    raw: &str,
) -> Result<(String, SessionId, bool), HostError> {
    let token = raw.trim().trim_start_matches('@');
    let live = |handle: &str| {
        team.roster
            .get(handle)
            .map(|entry| (handle.to_owned(), entry.session, true))
    };
    let archived = |handle: &str| {
        team.archived
            .get(handle)
            .map(|entry| (handle.to_owned(), entry.session, false))
    };
    let found = if token.is_empty() {
        None
    } else if let Ok(session) = token.parse::<SessionId>() {
        if session == root {
            Some((scope::ROOT_HANDLE.to_owned(), root, true))
        } else {
            team.roster
                .values()
                .find(|entry| entry.session == session)
                .map(|entry| (entry.handle.clone(), session, true))
                .or_else(|| {
                    team.archived
                        .values()
                        .find(|entry| entry.session == session)
                        .map(|entry| (entry.handle.clone(), session, false))
                })
        }
    } else if token == scope::ROOT_HANDLE {
        Some((scope::ROOT_HANDLE.to_owned(), root, true))
    } else {
        let relative = scope::join_path(caller, token);
        let unique = |keys: &mut dyn Iterator<Item = &String>| match (keys.next(), keys.next()) {
            (Some(only), None) => Some(only.clone()),
            _ => None,
        };
        live(token)
            .or_else(|| archived(token))
            .or_else(|| live(&relative))
            .or_else(|| archived(&relative))
            .or_else(|| {
                unique(&mut team.roster.keys().filter(|key| scope::leaf(key) == token))
                    .and_then(|key| live(&key))
            })
            .or_else(|| {
                unique(&mut team.archived.keys().filter(|key| scope::leaf(key) == token))
                    .and_then(|key| archived(&key))
            })
    };
    found.ok_or_else(|| {
        let mine: Vec<&str> = team
            .live_below(caller)
            .map(|entry| entry.handle.as_str())
            .collect();
        let listed = if mine.is_empty() {
            "none".to_owned()
        } else {
            mine.join(", ")
        };
        HostError::InvalidInput(format!(
            "no subagent `{token}` on your team; your live subagents: {listed}. \
             Name one by the handle or session id the `task` result returned"
        ))
    })
}

fn deepest_first(mut members: Vec<(String, SessionId)>) -> Vec<(String, SessionId)> {
    members.sort_by_key(|(path, _)| std::cmp::Reverse(scope::depth(path)));
    members
}

impl Supervisor {
    /// The `archive` tool: archive one of `caller`'s subagents, its live
    /// descendants first (deepest first).
    ///
    /// # Errors
    /// [`HostError::InvalidInput`] for an unknown, archived, lead, or foreign target.
    pub async fn archive_member(
        &self,
        caller: SessionId,
        target: &str,
        reason: &str,
    ) -> Result<ArchiveReceipt, HostError> {
        let note = if reason.trim().is_empty() {
            "archived by parent".to_owned()
        } else {
            format!("archived by parent: {}", reason.trim())
        };
        self.archive_member_noted(caller, target, note).await
    }

    /// Archive `target` for the user (`/archive`).
    ///
    /// # Errors
    /// As [`Self::archive_member`].
    pub async fn archive_member_for_user(
        &self,
        root: SessionId,
        target: &str,
    ) -> Result<ArchiveReceipt, HostError> {
        self.archive_member_noted(root, target, "archived by the user".into())
            .await
    }

    async fn archive_member_noted(
        &self,
        caller: SessionId,
        target: &str,
        note: String,
    ) -> Result<ArchiveReceipt, HostError> {
        let host = self.host()?;
        let (root, _) = lineage(host.as_ref(), caller).await?;
        let team = store::team(host.as_ref(), root).await?;
        let caller_path = handle_in(&team, root, caller)?;
        let (handle, session, live) = resolve_member(&team, root, &caller_path, target)?;
        if session == root || handle == scope::ROOT_HANDLE {
            return Err(HostError::InvalidInput(
                "`main` is the team lead; the lead is never archived".into(),
            ));
        }
        if !live {
            return Err(HostError::InvalidInput(format!(
                "`{handle}` is already archived; send it mail (`send` to `{handle}`) to wake it"
            )));
        }
        if !scope::is_below(&handle, &caller_path) {
            let parent = scope::parent_path(&handle).unwrap_or(scope::ROOT_HANDLE);
            return Err(HostError::InvalidInput(format!(
                "`{handle}` is not one of your subagents; only its parent `{parent}` or an ancestor can archive it"
            )));
        }
        let descendants = deepest_first(
            team.live_below(&handle)
                .map(|entry| (entry.handle.clone(), entry.session))
                .collect(),
        );
        for (path, member) in &descendants {
            self.stop_and_archive_live(root, path, *member, &note, None)
                .await?;
        }
        let cancelled_turn = self
            .stop_and_archive_live(root, &handle, session, &note, None)
            .await?;
        Ok(ArchiveReceipt {
            handle,
            session,
            cancelled_turn,
            descendants: descendants.into_iter().map(|(path, _)| path).collect(),
        })
    }

    /// Stop one live member and archive it; `true` when a turn was cancelled.
    async fn stop_and_archive_live(
        &self,
        root: SessionId,
        handle: &str,
        child: SessionId,
        note: &str,
        captured: Option<EpisodeDone>,
    ) -> Result<bool, HostError> {
        if child == root || handle == scope::ROOT_HANDLE {
            return Err(HostError::InvalidInput(
                "the team lead is never archived".into(),
            ));
        }
        let write = self.lock_root_write(root).await;
        let requested = self.team_with_member(child).and_then(|team| {
            let mut state = team.lock();
            let cancelled = self.turn_active(child);
            state.slots.get_mut(&child).map(|slot| {
                (
                    slot.request_end(&team, child, Ending::Archived(note.into())),
                    cancelled,
                )
            })
        });
        if let Some((done, cancelled)) = requested {
            drop(write);
            return await_episode(done).await.map(|()| cancelled);
        }
        if let Some(done) = captured {
            drop(write);
            return await_episode(done).await.map(|()| false);
        }
        self.archive_orphan(root, handle, child, &Ending::Archived(note.into()))
            .await?;
        drop(write);
        if let Some(team) = self.team(root) {
            team.wake_activated_parent(handle);
        }
        Ok(false)
    }

    /// Take over an orphan's claim (no live episode) and archive it. The
    /// caller holds `writes`.
    async fn archive_orphan(
        &self,
        root: SessionId,
        handle: &str,
        actor: SessionId,
        ending: &Ending,
    ) -> Result<(), HostError> {
        let host = self.host()?;
        if self.team_with_member(actor).is_some() {
            return Err(HostError::InvalidInput(
                "a live episode owns this archive; request its ending".into(),
            ));
        }
        let Some(previous) = read_actor_claim(host.as_ref(), actor).await? else {
            let team = store::team(host.as_ref(), root).await?;
            if team
                .archived
                .get(handle)
                .is_some_and(|entry| entry.session == actor)
            {
                return Ok(());
            }
            return Err(HostError::StaleClaim(format!(
                "`{handle}` has no active claim"
            )));
        };
        let lease =
            take_over_actor_claim(host.as_ref(), &previous, previous.root, self.owner()?).await?;
        let handoff = degraded_terminal_handoff(host.as_ref(), actor).await;
        let (reason, member_status, note) = ending.forced_fields();
        let finalized = store::finalize(
            host.as_ref(),
            &lease,
            root,
            handle,
            Archive {
                actor,
                generation: handoff.generation,
                doc: handoff.doc,
                degraded: handoff.degraded,
                reason,
                note,
                member_status,
                report: None,
                report_mail: false,
                check_gate: false,
                expected_work: None,
                usage: None,
            },
        )
        .await?;
        debug_assert!(!matches!(finalized, Finalized::Refused(_)));
        if finalized == Finalized::AlreadyArchived {
            release(host.as_ref(), &lease).await;
        }
        Ok(())
    }

    /// Members with an active claim that no episode owns, deepest first: the
    /// orphans a shutdown archives once the live teams have ended.
    pub(crate) async fn orphans(&self) -> Result<Vec<(SessionId, String, SessionId)>, HostError> {
        let host = self.host()?;
        let mut orphans = Vec::new();
        for lease in list_active_actor_claims(host.as_ref(), None).await? {
            let actor = lease.claim.actor_id;
            if self.team_with_member(actor).is_some() {
                continue;
            }
            let team = store::team(host.as_ref(), lease.root).await?;
            if let Some(handle) = team
                .roster
                .iter()
                .find(|(path, entry)| !super::is_root_handle(path) && entry.session == actor)
                .map(|(path, _)| path.clone())
            {
                orphans.push((lease.root, handle, actor));
            }
        }
        orphans.sort_by_key(|(_, path, _)| std::cmp::Reverse(scope::depth(path)));
        Ok(orphans)
    }

    /// Archive `orphans` with a shutdown ending.
    pub(crate) async fn end_orphans(
        &self,
        orphans: Vec<(SessionId, String, SessionId)>,
        cause: FinishCause,
    ) {
        for (root, handle, actor) in orphans {
            let _write = self.lock_root_write(root).await;
            if let Err(error) = self
                .archive_orphan(root, &handle, actor, &Ending::Shutdown(cause))
                .await
            {
                tracing::error!(%root, %actor, %error, "shutdown orphan reconciliation failed");
            }
        }
    }

    /// Archive every live member of `root` that no episode owns.
    pub(crate) async fn reconcile_root(
        &self,
        root: SessionId,
        ending: Ending,
    ) -> Result<(), HostError> {
        let host = self.host()?;
        let team = store::team(host.as_ref(), root).await?;
        let members = deepest_first(
            team.roster
                .iter()
                .filter(|(path, _)| !super::is_root_handle(path))
                .map(|(path, entry)| (path.clone(), entry.session))
                .collect(),
        );
        for (handle, member) in members {
            let _write = self.lock_root_write(root).await;
            self.archive_orphan(root, &handle, member, &ending).await?;
        }
        Ok(())
    }

    /// `session.close.before` for a deleted root: end every episode of the
    /// team, then archive members no episode owns.
    ///
    /// # Errors
    /// [`HostError::Unavailable`] when the episodes have not ended by the
    /// drain deadline (nothing is deleted then); store failures while
    /// reconciling.
    pub async fn teardown_root(&self, root: SessionId) -> Result<(), HostError> {
        let mut done = match self.team(root) {
            Some(team) => team.kill(Ending::Teardown).await,
            None => Vec::new(),
        };
        {
            let _write = self.lock_root_write(root).await;
            let generations: Vec<_> = lock(&self.episodes)
                .values()
                .filter(|team| team.root == root)
                .cloned()
                .collect();
            for team in generations {
                done.extend(team.kill(Ending::Teardown).await);
            }
        }
        // A member turn that does not unwind must not hold the deletion open.
        let results = tokio::time::timeout(
            super::DRAIN_DEADLINE,
            futures::future::join_all(done.into_iter().map(await_episode)),
        )
        .await
        .map_err(|_| {
            HostError::Unavailable(
                "session deletion timed out waiting for resident endings; no sessions were deleted"
                    .into(),
            )
        })?;
        self.reconcile_root(root, Ending::Teardown).await?;
        for result in results {
            if let Err(error) = result {
                tracing::error!(%root, %error, "root teardown reconciled a failed ending");
            }
        }
        Ok(())
    }

    /// End `handle` and its descendants (a Workflow member release), waiting
    /// for each episode's own ending.
    ///
    /// # Errors
    /// [`HostError::InvalidInput`] for an unknown handle.
    pub async fn end_member(&self, root: SessionId, handle: &str) -> Result<(), HostError> {
        const NOTE: &str = "Workflow run cancelled";
        self.set_released(root, handle, true);
        let host = self.host()?;
        let (live, mut captured) = {
            let episodes = lock(&self.episodes);
            let mut live = None;
            let mut captured: HashMap<String, (SessionId, EpisodeDone)> = HashMap::new();
            for (session, team) in episodes.iter().filter(|(_, team)| team.root == root) {
                let mut state = team.lock();
                if let Some(slot) = state.slots.get_mut(session)
                    && (slot.handle == handle || scope::is_below(&slot.handle, handle))
                {
                    slot.user_stopped = true;
                    team.cancel_turn(*session, FinishCause::Archived);
                    if slot.handle == handle {
                        live = Some(*session);
                    }
                    captured.insert(slot.handle.clone(), (*session, slot.done.subscribe()));
                }
            }
            (live, captured)
        };
        let team = store::team(host.as_ref(), root).await?;
        let child = live.or_else(|| team.roster.get(handle).map(|entry| entry.session));
        let mut descendants: BTreeMap<String, SessionId> = team
            .live_below(handle)
            .map(|entry| (entry.handle.clone(), entry.session))
            .collect();
        let archived = team.archived.contains_key(handle);
        descendants.extend(
            captured
                .iter()
                .filter(|(path, _)| scope::is_below(path, handle))
                .map(|(path, (session, _))| (path.clone(), *session)),
        );
        for (path, session) in deepest_first(descendants.into_iter().collect()) {
            let done = captured.remove(&path).map(|(_, done)| done);
            self.stop_and_archive_live(root, &path, session, NOTE, done)
                .await?;
        }
        match child {
            Some(child) => {
                let done = captured.remove(handle).map(|(_, done)| done);
                self.stop_and_archive_live(root, handle, child, NOTE, done)
                    .await?;
            }
            None if !archived => {
                return Err(HostError::InvalidInput(format!(
                    "unknown resident `{handle}`"
                )));
            }
            None => {}
        }
        loop {
            let team = store::team(host.as_ref(), root).await?;
            let late = deepest_first(
                team.live_below(handle)
                    .map(|entry| (entry.handle.clone(), entry.session))
                    .collect(),
            );
            if late.is_empty() {
                return Ok(());
            }
            for (path, session) in late {
                self.stop_and_archive_live(root, &path, session, NOTE, None)
                    .await?;
            }
        }
    }
}

pub(crate) async fn release(host: &dyn HostRuntime, lease: &FencedActorLease) {
    if let Err(error) = release_actor_claim(host, lease).await {
        tracing::warn!(actor = %lease.claim.actor_id, %error, "member claim not released");
    }
}
