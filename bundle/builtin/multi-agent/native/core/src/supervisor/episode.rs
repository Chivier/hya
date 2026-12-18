//! The episode loop: park at zero cost, then run turns until nothing is
//! owed. One turn per wake; mail that arrives mid-turn sets `pending` and
//! is coalesced into one follow-up turn.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::runtime_types::{
    HostError, HostRuntime, ResolvedModelRoute, TurnAdmission, TurnRouteOutcome, TurnStart,
    TurnStartRequest,
};
use hya_bus::{ActorClaim, FinishCause, FinishReason, MemberId, MessageId, Role, SessionId};
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;

/// Match `SIDECAR_LOST` (with or without a `; sidecar did not stop: ...` suffix),
/// returning the optional diagnostic suffix.
fn sidecar_lost_suffix(message: &str) -> Option<&str> {
    if message == crate::runtime_types::SIDECAR_LOST {
        Some("")
    } else {
        message
            .strip_prefix(crate::runtime_types::SIDECAR_LOST)
            .filter(|rest| rest.starts_with("; "))
    }
}

struct WakeAdmission {
    team: Arc<Team>,
    host: Arc<dyn HostRuntime>,
    claim: Option<ActorClaim>,
    root: SessionId,
    session: SessionId,
    handle: String,
    cursor: u64,
    inbox_len: u64,
    prompt: WakePrompt,
    task_label: String,
    mark_running: bool,
    parent: Option<SessionId>,
    member_id: Option<MemberId>,
    started_ms: Option<u64>,
    heartbeat: Option<hya_bus::Event>,
    coalesced: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl TurnAdmission for WakeAdmission {
    async fn admit(&self) -> Result<Option<MessageId>, HostError> {
        // If newer mail arrived while `message.user.before` ran before acquiring
        // the turn lease, yield without writing so the next iteration coalesces
        // all queued mail into a single wake.
        if self
            .team
            .lock()
            .slots
            .get(&self.session)
            .is_some_and(|slot| {
                slot.claim() == self.claim
                    && slot.observed_inbox_len > self.inbox_len
                    && slot.ending.is_none()
            })
        {
            self.coalesced.store(true, Ordering::Release);
            return Ok(None);
        }
        let Some(message) = store::begin_work(
            self.host.as_ref(),
            self.claim,
            self.root,
            self.session,
            &self.handle,
            (self.cursor, self.inbox_len),
            &self.prompt,
            &self.task_label,
            self.mark_running,
            self.parent,
            self.member_id,
            self.heartbeat.as_ref(),
        )
        .await?
        else {
            return Ok(None);
        };
        let mut state = self.team.lock();
        let Some(slot) = state
            .slots
            .get_mut(&self.session)
            .filter(|slot| slot.claim() == self.claim)
        else {
            return Ok(None);
        };
        slot.cursor = slot.cursor.max(self.inbox_len);
        if self.mark_running {
            slot.marked_running = true;
        }
        // Liveness moves only for an admitted turn.
        if let Some(started_ms) = self.started_ms {
            slot.last_activity = Some(started_ms);
            slot.last_heartbeat = Some(Instant::now());
        }
        Ok(Some(message))
    }
}

use super::ending::{Ending, finish_episode};
use super::inbox::{self, wakes};
use super::report::{PendingReport, last_assistant_text};
use super::team::{EpisodeDone, SlotStatus, Team};
use super::{Supervisor, lock};
use crate::model::{ArchiveReason, MemberRunStatus, ReportOutcome, RosterStatus, TeamState, scope};
use crate::store::{self, Finalized, WakePrompt};

/// Owed to the lead when the team quiesces.
pub(crate) const SYNTHESIS_DIRECTIVE: &str = "TEAM QUIESCED — every team member is idle and no mail is in flight. \
Review the team's results (roster, channels, and your inbox) and produce the final synthesized answer. \
If more work is genuinely required, delegate it; otherwise conclude.";

/// Completion of one armed activation (Workflow stage).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActivationResult {
    /// Settled at rest with its final assistant text.
    Settled {
        /// Final text.
        final_text: String,
    },
    /// Reported to its parent.
    Reported {
        /// Outcome.
        outcome: ReportOutcome,
        /// Report text.
        text: String,
    },
    /// Ended before settling or reporting.
    Ended {
        /// Archive reason.
        reason: ArchiveReason,
        /// Member row status.
        status: MemberRunStatus,
        /// Ending note.
        note: String,
    },
}

/// An activation's result and the route attempts its turns finalized, in order.
pub type ActivationDone = Result<(ActivationResult, Vec<TurnRouteOutcome>), HostError>;

/// Await one activation; dropping it leaves the episode running.
pub struct ActivationWaiter {
    pub(crate) done: oneshot::Receiver<ActivationDone>,
}

impl ActivationWaiter {
    /// Wait for the activation's result.
    ///
    /// # Errors
    /// The episode's ending error, or `Unavailable` when it exited without one.
    pub async fn wait(self) -> ActivationDone {
        self.done.await.map_err(|_| {
            HostError::Unavailable("episode exited without its activation result".into())
        })?
    }
}

pub(crate) struct Activation {
    /// Inbox length after the activation's directive mail.
    pub(crate) boundary: u64,
    pub(crate) done: oneshot::Sender<ActivationDone>,
    /// Route attempts of the activation's turns, steps numbered across them.
    pub(crate) route_outcomes: Vec<TurnRouteOutcome>,
}

impl Activation {
    pub(crate) fn new(boundary: u64, done: oneshot::Sender<ActivationDone>) -> Self {
        Self {
            boundary,
            done,
            route_outcomes: Vec::new(),
        }
    }

    pub(crate) fn finish(self, result: Result<ActivationResult, HostError>) {
        let _ = self
            .done
            .send(result.map(|result| (result, self.route_outcomes)));
    }
}

/// A first directive or a harness notice delivered as the prompt when no
/// mail bundle carries it.
pub(crate) type Directive = (String, String);

pub(crate) struct RunPlan {
    handle: String,
    is_main: bool,
    parent: Option<SessionId>,
    member_id: Option<MemberId>,
    mark_running: bool,
    cursor: u64,
    synth: bool,
    initial: Option<Directive>,
    reports: Vec<Directive>,
    claim: Option<ActorClaim>,
    cancel: CancellationToken,
    guidance: Option<String>,
    route: Option<ResolvedModelRoute>,
    system: Option<String>,
    _turn: OwnTurn,
}

/// Marks a session as running a turn this supervisor started.
struct OwnTurn {
    supervisor: std::sync::Weak<Supervisor>,
    session: SessionId,
}

impl Drop for OwnTurn {
    fn drop(&mut self) {
        if let Some(supervisor) = self.supervisor.upgrade() {
            lock(&supervisor.own_turns).remove(&self.session);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Outcome {
    NotStarted,
    /// Newer mail arrived while hooks ran; re-plan immediately without waiting
    /// on a foreign turn.
    Coalesce,
    /// Another turn holds the session; the work stays owed.
    Busy,
    Finished {
        inbox_through: u64,
        /// The turn's closing heartbeat, recorded with the work completion.
        heartbeat_ms: Option<u64>,
    },
    Cancelled {
        cause: Option<FinishCause>,
        mail_owed: bool,
    },
}

enum Action {
    Run(Box<RunPlan>),
    Idle {
        handle: String,
        claim: Option<ActorClaim>,
        became_idle: bool,
    },
    End(Ending),
}

pub(crate) async fn await_episode(mut done: EpisodeDone) -> Result<(), HostError> {
    loop {
        if let Some(result) = done.borrow().clone() {
            return result;
        }
        done.changed()
            .await
            .map_err(|_| HostError::Unavailable("episode exited without its ending".into()))?;
    }
}

fn ending_requested(team: &Team, session: SessionId) -> bool {
    team.lock()
        .slots
        .get(&session)
        .is_some_and(|slot| slot.ending.is_some())
}

pub(crate) async fn episode_task(
    team: Arc<Team>,
    session: SessionId,
    claim: Option<ActorClaim>,
    notify: Arc<Notify>,
    cancel: CancellationToken,
) {
    loop {
        if cancel.is_cancelled() && !team.lock().phase.killed() && !ending_requested(&team, session)
        {
            team.kill(Ending::Shutdown(FinishCause::Shutdown)).await;
        }
        if !team.owns_slot(session, claim) {
            return;
        }
        let ending = team
            .lock()
            .slots
            .get(&session)
            .and_then(|slot| slot.ending.clone());
        if let Some(ending) = ending {
            match claim {
                Some(claim) => finish_episode(&team, claim, ending, None).await,
                None => team.complete_slot(session, None),
            }
            return;
        }
        if let (Some(claim), Some(pending)) = (claim, team.pending_report(session, claim)) {
            let ending = Ending::Reported(pending);
            match super::ending::commit_ending(&team, claim, &ending).await {
                Err(HostError::Cancelled) => {
                    if !ending_requested(&team, session) {
                        team.kill(Ending::Shutdown(FinishCause::Shutdown)).await;
                    }
                    continue;
                }
                Ok(Finalized::Refused(notice)) => {
                    team.refuse_report(session, claim, notice).await;
                }
                result => {
                    finish_episode(&team, claim, ending, Some(result)).await;
                    return;
                }
            }
        }
        tokio::select! {
            () = cancel.cancelled() => continue,
            () = notify.notified() => {}
        }
        loop {
            match team.next_action(session, claim) {
                Action::Run(plan) => {
                    let handle = plan.handle.clone();
                    let is_main = plan.is_main;
                    let result = match team.run_one_turn(session, *plan).await {
                        // The host reports a loss that raced the user's stop:
                        // the stop ended the turn, and the next wake starts
                        // a fresh sidecar.
                        Err(HostError::Unavailable(message))
                            if sidecar_lost_suffix(&message).is_some()
                                && team
                                    .lock()
                                    .slots
                                    .get(&session)
                                    .is_some_and(|slot| slot.user_stopped) =>
                        {
                            Err(HostError::Cancelled)
                        }
                        result => result,
                    };
                    if cancel.is_cancelled() && !ending_requested(&team, session) {
                        team.kill(Ending::Shutdown(FinishCause::Shutdown)).await;
                    }
                    match result {
                        Ok(Outcome::Busy) => {
                            if let Some(slot) = team.lock().slots.get_mut(&session) {
                                slot.pending = true;
                            }
                            if let Some(supervisor) = team.supervisor() {
                                supervisor.watch_foreign_turn(session);
                            }
                        }
                        Ok(Outcome::Cancelled {
                            mail_owed: true, ..
                        }) if !is_main => {
                            let mut state = team.lock();
                            if let Some(slot) = state
                                .slots
                                .get_mut(&session)
                                .filter(|slot| slot.claim() == claim && slot.ending.is_none())
                            {
                                slot.pending = true;
                            }
                        }
                        _ => {}
                    }
                    // Idle before the roster says so: observers gate on it.
                    team.finish_run(session, claim);
                    match result {
                        Ok(Outcome::NotStarted | Outcome::Coalesce | Outcome::Busy) => {}
                        Ok(Outcome::Finished {
                            inbox_through,
                            heartbeat_ms,
                        }) => {
                            let finished = team
                                .work_finished(claim, &handle, inbox_through, heartbeat_ms)
                                .await;
                            // The lead's idle activity is best effort.
                            if let (Some(claim), Err(error)) = (claim, finished) {
                                finish_episode(
                                    &team,
                                    claim,
                                    Ending::Failed(format!("work completion error: {error}")),
                                    None,
                                )
                                .await;
                                return;
                            }
                        }
                        Ok(Outcome::Cancelled { .. }) | Err(HostError::Cancelled) => {
                            if !ending_requested(&team, session) {
                                let _ = team
                                    .record_activity(claim, &handle, RosterStatus::Idle, None)
                                    .await;
                            }
                        }
                        Err(error) if is_main => {
                            // The lead is never archived: it parks until resumed.
                            team.on_lead_turn_failed(session);
                            let _ = team
                                .record_activity(
                                    None,
                                    &handle,
                                    RosterStatus::Idle,
                                    Some(format!("turn failed: {error}")),
                                )
                                .await;
                        }
                        Err(error) => {
                            let Some(claim) = claim else { return };
                            let note = match error {
                                HostError::Unavailable(message)
                                    if sidecar_lost_suffix(&message).is_some() =>
                                {
                                    let suffix = sidecar_lost_suffix(&message).unwrap_or("");
                                    format!("activation sidecar lost{suffix}")
                                }
                                error => format!("turn error: {error}"),
                            };
                            finish_episode(&team, claim, Ending::Failed(note), None).await;
                            return;
                        }
                    }
                    // An accepted report executes at rest before any follow-up turn.
                    if team.pending_report(session, claim).is_some()
                        || ending_requested(&team, session)
                    {
                        break;
                    }
                }
                Action::End(ending) => {
                    match claim {
                        Some(claim) => finish_episode(&team, claim, ending, None).await,
                        None => team.complete_slot(session, None),
                    }
                    return;
                }
                Action::Idle {
                    handle,
                    claim: slot_claim,
                    became_idle,
                } => {
                    if became_idle {
                        let _ = team
                            .record_activity(slot_claim, &handle, RosterStatus::Idle, None)
                            .await;
                    }
                    if let Err(error) = team.settle_activation(session, claim).await {
                        let Some(claim) = claim else { return };
                        finish_episode(
                            &team,
                            claim,
                            Ending::Failed(format!("activation completion error: {error}")),
                            None,
                        )
                        .await;
                        return;
                    }
                    break;
                }
            }
        }
    }
}

impl Team {
    fn next_action(&self, session: SessionId, claim: Option<ActorClaim>) -> Action {
        let supervisor = self.supervisor.clone();
        let mut state = self.lock();
        let lead_blocked = state.lead_failed
            || state
                .root_driver
                .runs
                .load(std::sync::atomic::Ordering::Acquire)
                != 0
            || !state
                .root_driver
                .autonomous
                .load(std::sync::atomic::Ordering::Acquire);
        let Some(slot) = state
            .slots
            .get_mut(&session)
            .filter(|slot| slot.claim() == claim)
        else {
            return Action::End(Ending::Shutdown(FinishCause::Shutdown));
        };
        if let Some(ending) = slot.ending.clone() {
            return Action::End(ending);
        }
        let runnable = slot.has_work() && !(slot.is_main && lead_blocked) && !slot.user_stopped;
        // A turn already running on the session (the lead's own turn) keeps
        // the work owed; its end re-wakes this slot.
        let reserved = runnable
            && supervisor.upgrade().is_some_and(|supervisor| {
                !supervisor.turn_active(session)
                    && match lock(&supervisor.own_turns).entry(session) {
                        std::collections::hash_map::Entry::Vacant(own) => {
                            own.insert(false);
                            true
                        }
                        std::collections::hash_map::Entry::Occupied(_) => false,
                    }
            });
        if !reserved {
            let handle = slot.handle.clone();
            let slot_claim = slot.claim();
            let became_idle = self.go_idle(&mut state, session);
            return Action::Idle {
                handle,
                claim: slot_claim,
                became_idle,
            };
        }
        let plan = RunPlan {
            handle: slot.handle.clone(),
            is_main: slot.is_main,
            parent: slot.parent,
            member_id: slot.member_id,
            mark_running: !slot.is_main && !slot.marked_running,
            cursor: slot.cursor,
            synth: std::mem::take(&mut slot.synth_pending),
            initial: slot.initial.take(),
            reports: std::mem::take(&mut slot.reports),
            claim: slot.claim(),
            cancel: slot.cancel.child_token(),
            guidance: slot.guidance.clone(),
            route: slot.route.clone(),
            system: slot.system.clone(),
            _turn: OwnTurn {
                supervisor,
                session,
            },
        };
        slot.pending = false;
        slot.last_heartbeat = Some(Instant::now());
        if slot.status == SlotStatus::Idle {
            slot.status = SlotStatus::Busy;
            state.busy += 1;
        }
        Action::Run(Box::new(plan))
    }

    /// A finished turn at rest: its closing `heartbeat`, the settled wake
    /// (members), and the idle activity, in one batch.
    async fn work_finished(
        &self,
        claim: Option<ActorClaim>,
        handle: &str,
        inbox_through: u64,
        heartbeat_ms: Option<u64>,
    ) -> Result<(), HostError> {
        let host = self.supervisor().ok_or(HostError::Cancelled)?.host()?;
        let mut events: Vec<(SessionId, hya_bus::Event)> = heartbeat_ms
            .map(|heartbeat_ms| (self.root, self.heartbeat(handle, heartbeat_ms)))
            .into_iter()
            .collect();
        if let Some(claim) = claim {
            events.push((
                self.root,
                crate::model::Fact::ResidentWorkFinished(crate::model::ResidentWorkFinished {
                    handle: handle.to_owned(),
                    epoch: claim.epoch,
                    inbox_through,
                })
                .into_event(self.root),
            ));
        }
        events.push((
            self.root,
            crate::model::Fact::AgentActivityChanged(crate::model::AgentActivityChanged {
                handle: handle.to_owned(),
                status: RosterStatus::Idle,
                current_task: None,
            })
            .into_event(self.root),
        ));
        store::commit(host.as_ref(), claim, Vec::new(), events)
            .await
            .map(drop)
    }

    /// Run exactly one turn for `session`, coalescing every owed input.
    async fn run_one_turn(
        self: &Arc<Self>,
        session: SessionId,
        plan: RunPlan,
    ) -> Result<Outcome, HostError> {
        let supervisor = self.supervisor().ok_or(HostError::Cancelled)?;
        let host = supervisor.host()?;
        let RunPlan {
            handle,
            is_main,
            parent,
            member_id,
            mark_running,
            mut cursor,
            synth,
            initial,
            reports,
            claim,
            cancel,
            guidance,
            route,
            system,
            _turn,
        } = plan;
        let team = store::team(host.as_ref(), self.root).await?;
        if !self.owns_slot(session, claim) {
            return Ok(Outcome::NotStarted);
        }
        let durable = team.roster.get(&handle).map(|_| team.cursor(&handle));
        if let Some(durable) = durable {
            cursor = cursor.max(durable);
            if let Some(slot) = self.lock().slots.get_mut(&session) {
                slot.cursor = slot.cursor.max(durable);
            }
        }
        let mut resumed = None;
        let mut prompt_answered = false;
        if claim.is_some()
            && let Some(work) = team
                .roster
                .get(&handle)
                .and_then(|entry| entry.resident_work)
        {
            cursor = cursor.max(work.inbox_through);
            let actor = store::projection(host.as_ref(), session).await?;
            let prompt = actor
                .session
                .messages
                .iter()
                .rev()
                .find(|message| message.role == Role::User)
                .map(|message| message.id)
                .ok_or_else(|| {
                    HostError::Internal("resident work has no admitted prompt".into())
                })?;
            prompt_answered = actor
                .session
                .messages
                .iter()
                .rev()
                .find(|message| message.role != Role::Assistant || !message.parts.is_empty())
                .is_some_and(|message| message.id != prompt);
            resumed = Some(prompt);
        }
        let inbox_len = team.inbox_len(&handle);
        let mail_owed =
            resumed.is_some() || team.unread(&handle, durable.unwrap_or(0)).next().is_some();
        let policy = inbox::policy(host.as_ref(), session).await;
        let new_mail: Vec<(String, String)> = team
            .unread(&handle, cursor)
            .filter(|mail| wakes(&team, mail, &handle, policy))
            .map(|mail| (mail.from.clone(), mail.body.clone()))
            .collect();
        if resumed.is_none()
            && !synth
            && new_mail.is_empty()
            && initial.is_none()
            && reports.is_empty()
        {
            if cancel.is_cancelled() {
                return Ok(Outcome::NotStarted);
            }
            if inbox_len > cursor {
                self.acknowledge(host.as_ref(), claim, &handle, inbox_len)
                    .await?;
            }
            if let Some(slot) = self
                .lock()
                .slots
                .get_mut(&session)
                .filter(|slot| slot.claim() == claim)
            {
                slot.cursor = slot.cursor.max(inbox_len);
            }
            return Ok(Outcome::NotStarted);
        }
        if cancel.is_cancelled() {
            return Ok(Outcome::Cancelled {
                cause: None,
                mail_owed,
            });
        }
        let exceeded = {
            let mut state = self.lock();
            state.turns_used = state.turns_used.saturating_add(1);
            let limit = supervisor.limits().per_team_turn_budget;
            limit != 0 && state.turns_used > limit
        };
        if exceeded {
            self.kill(Ending::Killed("per-team turn budget exceeded".into()))
                .await;
            return Ok(Outcome::Cancelled {
                cause: None,
                mail_owed,
            });
        }
        let task_label = if synth && is_main {
            "synthesizing".to_owned()
        } else if let Some((from, _)) = initial.as_ref().or(new_mail.first()) {
            format!("mail from {from}")
        } else if let Some((from, _)) = reports.first() {
            format!("report from {from}")
        } else {
            "working".to_owned()
        };
        let mut sections = Vec::new();
        if synth && is_main {
            sections.push(SYNTHESIS_DIRECTIVE.to_owned());
        }
        sections.extend(
            initial
                .iter()
                .chain(&new_mail)
                .map(|(from, body)| format!("[mail from {from}] {body}")),
        );
        sections.extend(
            reports
                .iter()
                .map(|(from, report)| format!("[report from {from}] {report}")),
        );
        if sections.is_empty() && prompt_answered {
            sections.push("Continue the unfinished work.".into());
        }
        let mut text = sections.join("\n\n");
        if !text.is_empty() {
            // Hooks see the whole wake before any delivery commits.
            let _wake = supervisor.hook_wake(session);
            text = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return Ok(Outcome::Cancelled { cause: None, mail_owed });
                }
                text = host.turn_runner().user_text(session, text) => text?,
            };
        }
        let prompt = match resumed {
            Some(message) => WakePrompt::Resume {
                message,
                append: text,
            },
            None => WakePrompt::Text(text),
        };
        let started_ms = self.turn_start_heartbeat(session, claim);
        let heartbeat = started_ms.map(|heartbeat_ms| self.heartbeat(&handle, heartbeat_ms));
        let coalesced = Arc::new(AtomicBool::new(false));
        let admission: Arc<dyn TurnAdmission> = Arc::new(WakeAdmission {
            team: Arc::clone(self),
            host: Arc::clone(&host),
            claim,
            root: self.root,
            session,
            handle: handle.clone(),
            cursor,
            inbox_len,
            prompt,
            task_label,
            mark_running,
            parent,
            member_id,
            started_ms,
            heartbeat,
            coalesced: Arc::clone(&coalesced),
        });
        let request = TurnStartRequest {
            session,
            prompt: None,
            agent: None,
            model: None,
            system_override: system,
            metadata: None,
            actor_claim: claim,
            guidance,
            route,
            start: TurnStart::IfIdle,
        };
        let finish = match host
            .turn_runner()
            .run_turn_with_admission(request, admission, cancel)
            .await
        {
            Ok(outcome)
                if outcome.finish_reason.is_none()
                    && outcome.message_id.is_none()
                    && outcome.error.is_none() =>
            {
                let mut state = self.lock();
                state.turns_used = state.turns_used.saturating_sub(1);
                if coalesced.load(Ordering::Acquire) {
                    return Ok(Outcome::Coalesce);
                }
                let owns = state
                    .slots
                    .get(&session)
                    .is_some_and(|slot| slot.claim() == claim);
                return Ok(if owns {
                    Outcome::Busy
                } else {
                    Outcome::NotStarted
                });
            }
            Ok(outcome) => {
                self.record_route_outcomes(session, claim, outcome.route_outcomes);
                match outcome.error {
                    Some(error) if outcome.finish_reason != Some(FinishReason::Cancelled) => {
                        return Err(HostError::Internal(error));
                    }
                    _ => outcome.finish_reason.unwrap_or(FinishReason::Cancelled),
                }
            }
            Err(HostError::Conflict(_)) => {
                let mut state = self.lock();
                state.turns_used = state.turns_used.saturating_sub(1);
                return Ok(Outcome::Busy);
            }
            Err(HostError::Cancelled) => FinishReason::Cancelled,
            Err(error) => return Err(error),
        };
        let heartbeat_ms = self.turn_finish_heartbeat(session, claim);
        // Re-read the turn's admitted policy snapshot after `run_turn` so
        // automatic final-answer reporting matches explicit `report` on turns
        // whose channel policy changed at admission.
        let post_turn_policy = inbox::policy(host.as_ref(), session).await;
        if finish == FinishReason::Stop && !is_main && inbox::report_allowed(post_turn_policy) {
            self.report_final_answer(session, claim, &handle).await?;
        }
        if finish != FinishReason::Cancelled {
            return Ok(Outcome::Finished {
                inbox_through: inbox_len,
                heartbeat_ms,
            });
        }
        if let Some(heartbeat_ms) = heartbeat_ms {
            self.record_heartbeat(claim, &handle, heartbeat_ms).await;
        }
        let actor = store::projection(host.as_ref(), session).await?;
        let team = store::team(host.as_ref(), self.root).await?;
        let mail_owed = team.roster.get(&handle).is_some_and(|entry| {
            entry.resident_work.is_some()
                || team.unread(&handle, entry.resident_cursor).next().is_some()
        });
        Ok(Outcome::Cancelled {
            mail_owed,
            cause: actor
                .session
                .messages
                .iter()
                .rev()
                .find(|message| message.role == Role::Assistant)
                .and_then(|message| message.cause),
        })
    }

    /// Resolve an armed activation once its member settles at rest.
    async fn settle_activation(
        &self,
        session: SessionId,
        claim: Option<ActorClaim>,
    ) -> Result<(), HostError> {
        let eligible = |slot: &super::team::Slot| {
            slot.claim() == claim
                && slot.status == SlotStatus::Idle
                && !slot.has_work()
                && !slot.user_stopped
                && slot.ending.is_none()
                && slot.report.is_none()
                && slot
                    .activation
                    .as_ref()
                    .is_some_and(|activation| slot.cursor >= activation.boundary)
        };
        if !self.lock().slots.get(&session).is_some_and(eligible) {
            return Ok(());
        }
        let host = self.supervisor().ok_or(HostError::Cancelled)?.host()?;
        let final_text = last_assistant_text(&*store::projection(host.as_ref(), session).await?);
        let team = store::team(host.as_ref(), self.root).await?;
        let mut state = self.lock();
        if let Some(slot) = state
            .slots
            .get_mut(&session)
            .filter(|slot| eligible(slot))
            .filter(|slot| {
                settled(
                    &team,
                    &slot.handle,
                    slot.activation.as_ref().map_or(0, |a| a.boundary),
                )
            })
        {
            slot.route = None;
            if let Some(activation) = slot.activation.take() {
                activation.finish(Ok(ActivationResult::Settled { final_text }));
            }
        }
        Ok(())
    }

    /// Add a turn's route attempts to the slot's armed activation; each
    /// turn numbers its steps from zero.
    fn record_route_outcomes(
        &self,
        session: SessionId,
        claim: Option<ActorClaim>,
        attempts: Vec<TurnRouteOutcome>,
    ) {
        let mut state = self.lock();
        if let Some(activation) = state
            .slots
            .get_mut(&session)
            .filter(|slot| slot.claim() == claim)
            .and_then(|slot| slot.activation.as_mut())
        {
            for mut attempt in attempts {
                attempt.step = u32::try_from(activation.route_outcomes.len()).unwrap_or(u32::MAX);
                activation.route_outcomes.push(attempt);
            }
        }
    }
}

fn settled(team: &TeamState, handle: &str, boundary: u64) -> bool {
    team.roster.get(handle).is_some_and(|entry| {
        entry.resident_work.is_none()
            && entry.resident_cursor >= boundary
            && team.unread(handle, entry.resident_cursor).next().is_none()
            && !team
                .roster
                .keys()
                .any(|path| scope::parent_path(path) == Some(handle))
    })
}

impl Team {
    pub(crate) fn pending_report(
        &self,
        session: SessionId,
        claim: Option<ActorClaim>,
    ) -> Option<PendingReport> {
        self.lock()
            .slots
            .get(&session)
            .filter(|slot| slot.claim() == claim && slot.ending.is_none())
            .and_then(|slot| slot.report.clone())
    }
}

/// The last assistant message id of `session`.
pub(crate) async fn last_answer(
    host: &dyn crate::runtime_types::HostRuntime,
    session: SessionId,
) -> Result<Option<MessageId>, HostError> {
    Ok(store::projection(host, session)
        .await?
        .session
        .messages
        .iter()
        .rev()
        .find(|message| message.role == Role::Assistant)
        .map(|message| message.id))
}
