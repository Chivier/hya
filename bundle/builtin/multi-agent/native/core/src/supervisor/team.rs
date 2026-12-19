//! One team's slots, budgets, quiescence, and user stops.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use crate::runtime_types::ResolvedModelRoute;
use hya_bus::{ActorClaim, AgentName, FinishCause, MemberId, SessionId};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::ending::Ending;
use super::episode::{Activation, episode_task};
use super::report::PendingReport;
use super::{RootDriver, Supervisor, lock};
use crate::claims::FencedActorLease;
use crate::model::{BUNDLE_ID, MailEndpoint, RosterStatus, TeamState, scope};

/// Minimum spacing between heartbeats of one busy slot.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SlotStatus {
    Idle,
    Busy,
}

#[derive(Clone)]
pub(crate) enum TeamPhase {
    Live,
    Killed(Ending),
}

impl TeamPhase {
    pub(crate) fn killed(&self) -> bool {
        matches!(self, Self::Killed(_))
    }
}

pub(crate) type EpisodeDone = watch::Receiver<Option<Result<(), crate::runtime_types::HostError>>>;

/// One member episode (or the lead) inside a team.
pub(crate) struct Slot {
    pub(crate) handle: String,
    pub(crate) agent: AgentName,
    pub(crate) is_main: bool,
    /// Parent session id, when known in memory (avoids `read_projection` in `begin_work`).
    pub(crate) parent: Option<SessionId>,
    /// Parent-log `MemberId`, when known in memory (avoids `team(parent)` in `begin_work`).
    pub(crate) member_id: Option<MemberId>,
    /// Whether `MemberStatusChanged(Running)` was already committed for this episode.
    pub(crate) marked_running: bool,
    pub(crate) status: SlotStatus,
    /// Mail arrived; a turn is owed.
    pub(crate) pending: bool,
    /// (Lead) a synthesis turn is owed.
    pub(crate) synth_pending: bool,
    /// First directive delivered as the prompt (no `hya/agent-channels`).
    pub(crate) initial: Option<super::episode::Directive>,
    /// Child reports delivered as the prompt (no `hya/agent-channels`).
    pub(crate) reports: Vec<super::episode::Directive>,
    /// The member's fence; the lead has none.
    pub(crate) lease: Option<FencedActorLease>,
    pub(crate) cancel: CancellationToken,
    pub(crate) ending: Option<Ending>,
    pub(crate) done: watch::Sender<Option<Result<(), crate::runtime_types::HostError>>>,
    /// Accepted report executing at rest.
    pub(crate) report: Option<PendingReport>,
    pub(crate) user_stopped: bool,
    /// Inbox messages already delivered to this slot.
    pub(crate) cursor: u64,
    /// Highest inbox length observed on the event bus for this slot.
    pub(crate) observed_inbox_len: u64,
    pub(crate) activation: Option<Activation>,
    pub(crate) guidance: Option<String>,
    pub(crate) route: Option<ResolvedModelRoute>,
    pub(crate) system: Option<String>,
    pub(crate) last_activity: Option<u64>,
    pub(crate) last_heartbeat: Option<Instant>,
    pub(crate) notify: Arc<Notify>,
}

impl Slot {
    pub(crate) fn new(handle: String, agent: AgentName, lease: Option<FencedActorLease>) -> Self {
        Self {
            handle,
            agent,
            is_main: false,
            parent: None,
            member_id: None,
            marked_running: false,
            status: SlotStatus::Idle,
            pending: false,
            synth_pending: false,
            initial: None,
            reports: Vec::new(),
            lease,
            cancel: CancellationToken::new(),
            ending: None,
            done: watch::channel(None).0,
            report: None,
            user_stopped: false,
            cursor: 0,
            observed_inbox_len: 0,
            activation: None,
            guidance: None,
            route: None,
            system: None,
            last_activity: None,
            last_heartbeat: None,
            notify: Arc::new(Notify::new()),
        }
    }

    pub(crate) fn claim(&self) -> Option<ActorClaim> {
        self.lease.as_ref().map(|lease| lease.claim)
    }

    /// Whether this slot owes a turn.
    pub(crate) fn has_work(&self) -> bool {
        self.ending.is_none()
            && (self.pending
                || self.synth_pending
                || self.initial.is_some()
                || !self.reports.is_empty())
    }

    /// Request the first ending; later requests only wait.
    pub(crate) fn request_end(
        &mut self,
        team: &Team,
        session: SessionId,
        ending: Ending,
    ) -> EpisodeDone {
        let done = self.done.subscribe();
        if self.ending.is_none() {
            if !self.is_main {
                team.cancel_turn(session, ending.cause());
            }
            self.ending = Some(ending);
            self.report = None;
            self.cancel.cancel();
            self.notify.notify_one();
        }
        done
    }
}

/// Per-member-session mirror entry guarded by that session's own `EventSeq`.
pub(crate) struct SessionMirror {
    pub(crate) state: TeamState,
    pub(crate) seq: u64,
    pub(crate) last_bus_seq: u64,
    pub(crate) dirty: bool,
}

impl SessionMirror {
    fn dirty_empty() -> Self {
        Self {
            state: TeamState::default(),
            seq: 0,
            last_bus_seq: 0,
            dirty: true,
        }
    }
}

/// Event-sourced in-memory mirror of a live team's folded state, updated
/// incrementally from the host event bus so `wait` evaluates targets in O(N)
/// RAM without per-wakeup reverse RPCs.
pub(crate) struct TeamMirror {
    pub(crate) root_state: TeamState,
    pub(crate) root_seq: u64,
    pub(crate) last_bus_seq: u64,
    pub(crate) dirty: bool,
    /// Monotonic counter incremented on every `mark_dirty()` so store reads
    /// started before a broadcast lag/gap cannot clear `dirty`.
    pub(crate) dirty_epoch: u64,
    /// Per-member-session mirrors (nested `members` and `handoff` generation),
    /// invalidated together with `root_state` on any broadcast lag/gap and
    /// guarded against stale overwrites by each session's `EventSeq`.
    pub(crate) member_states: HashMap<SessionId, SessionMirror>,
}

impl TeamMirror {
    pub(crate) fn new() -> Self {
        Self {
            root_state: TeamState::default(),
            root_seq: 0,
            last_bus_seq: 0,
            dirty: true,
            dirty_epoch: 0,
            member_states: HashMap::new(),
        }
    }

    /// Invalidate both root and all cached nested/member session mirrors (e.g.
    /// after broadcast `Lagged`, event conduit reconnect, or team teardown).
    /// Preserves each session's highest observed sequence numbers and advances
    /// `dirty_epoch` so in-flight pre-lag or stale store snapshots cannot
    /// overwrite newer state or clear `dirty`.
    pub(crate) fn mark_dirty(&mut self) {
        self.dirty = true;
        self.dirty_epoch = self.dirty_epoch.wrapping_add(1);
        for entry in self.member_states.values_mut() {
            entry.dirty = true;
        }
    }

    pub(crate) fn sync_from_store(&mut self, mut state: TeamState, seq: u64, read_epoch: u64) {
        let applied = if seq > self.root_seq
            || (self.dirty && seq == self.root_seq && read_epoch == self.dirty_epoch)
        {
            state.rebuild_member_index();
            self.root_state = state;
            self.root_seq = seq;
            true
        } else {
            false
        };
        if applied && read_epoch == self.dirty_epoch && self.root_seq >= self.last_bus_seq {
            self.dirty = false;
        }
    }

    /// Merge a fresh store snapshot for `session` guarded by its `EventSeq`
    /// and the `read_epoch` captured before the store read began.
    /// Returns the mirror's freshest `TeamState` and whether it is still dirty.
    pub(crate) fn sync_member_from_store(
        &mut self,
        session: SessionId,
        mut state: TeamState,
        seq: u64,
        read_epoch: u64,
    ) -> (TeamState, bool) {
        let entry = self
            .member_states
            .entry(session)
            .or_insert_with(SessionMirror::dirty_empty);
        let applied = if seq > entry.seq
            || (entry.dirty && seq == entry.seq && read_epoch == self.dirty_epoch)
        {
            state.rebuild_member_index();
            entry.state = state;
            entry.seq = seq;
            true
        } else {
            false
        };
        if applied && read_epoch == self.dirty_epoch && entry.seq >= entry.last_bus_seq {
            entry.dirty = false;
        }
        (entry.state.clone(), entry.dirty)
    }

    pub(crate) fn clean_member_members(
        &self,
        session: SessionId,
    ) -> Option<Arc<Vec<crate::model::MemberProjection>>> {
        let entry = self.member_states.get(&session)?;
        (!entry.dirty).then(|| Arc::clone(&entry.state.members))
    }

    pub(crate) fn clean_handoff_gen(&self, session: SessionId) -> Option<u32> {
        let entry = self.member_states.get(&session)?;
        (!entry.dirty).then(|| {
            entry
                .state
                .handoff
                .as_ref()
                .map_or(0, |handoff| handoff.generation)
        })
    }

    pub(crate) fn dirty_member_sessions(&self) -> Vec<SessionId> {
        self.member_states
            .iter()
            .filter_map(|(&session, entry)| entry.dirty.then_some(session))
            .collect()
    }

    pub(crate) fn apply_root_extension(
        &mut self,
        seq: u64,
        bundle: &str,
        kind: &str,
        payload: &serde_json::Value,
    ) {
        self.last_bus_seq = self.last_bus_seq.max(seq);
        if !self.dirty && seq > self.root_seq {
            crate::fold::fold_extension(&mut self.root_state, bundle, kind, payload);
            self.root_seq = seq;
        }
    }

    pub(crate) fn apply_member_extension(
        &mut self,
        session: SessionId,
        seq: u64,
        bundle: &str,
        kind: &str,
        payload: &serde_json::Value,
    ) {
        if bundle != BUNDLE_ID {
            return;
        }
        if !matches!(
            kind,
            "handoff_committed"
                | "member_spawned"
                | "member_status_changed"
                | "member_finished"
                | "subagent_reported"
        ) {
            return;
        }
        match self.member_states.get_mut(&session) {
            Some(entry) => {
                entry.last_bus_seq = entry.last_bus_seq.max(seq);
                if !entry.dirty && seq > entry.seq {
                    crate::fold::fold_extension(&mut entry.state, bundle, kind, payload);
                    entry.seq = seq;
                }
            }
            None => {
                // Record the bus sequence as dirty so the first reader syncs
                // the full authoritative sub-session projection from the host
                // rather than folding onto an empty state.
                let mut entry = SessionMirror::dirty_empty();
                entry.last_bus_seq = seq;
                self.member_states.insert(session, entry);
            }
        }
    }
}

/// Lock-guarded state of one team.
pub(crate) struct TeamCore {
    pub(crate) slots: HashMap<SessionId, Slot>,
    /// Non-idle slots; quiescence is `busy == 0`.
    pub(crate) busy: usize,
    pub(crate) registrations: usize,
    /// Terminal mail seqs keeping the lead alive until routed.
    pub(crate) routing_mail: HashSet<u64>,
    pub(crate) queued_wakes: usize,
    pub(crate) root_driver: Arc<RootDriver>,
    pub(crate) phase: TeamPhase,
    pub(crate) turns_used: u64,
    pub(crate) messages_used: u64,
    /// Bumped for every unit of new work.
    pub(crate) work_seq: u64,
    /// `work_seq` at the last synthesis (`u64::MAX`: none yet).
    pub(crate) last_synth_work_seq: u64,
    pub(crate) lead_failed: bool,
    pub(crate) mirror: TeamMirror,
}

pub(crate) enum TeamEvent {
    Mail {
        seq: u64,
        from: String,
        to: MailEndpoint,
    },
    Activity(SessionId),
    Recover,
}

impl TeamEvent {
    fn keeps_team_live(&self) -> bool {
        !matches!(self, Self::Activity(_))
    }
}

/// [`Team::lock`]'s guard. Dropping a guard that changed the team (or was
/// [`touched`](Self::touch)) re-evaluates [`Team::wake_pending`], so the
/// published `background_work` signal follows every state change.
pub(crate) struct TeamGuard<'a> {
    team: &'a Team,
    state: MutexGuard<'a, TeamCore>,
    changed: bool,
}

impl TeamGuard<'_> {
    /// Re-evaluate the wake signal on drop although nothing in the team
    /// changed: a turn this team waits on started or ended.
    pub(crate) fn touch(&mut self) {
        self.changed = true;
    }
}

impl std::ops::Deref for TeamGuard<'_> {
    type Target = TeamCore;
    fn deref(&self) -> &TeamCore {
        &self.state
    }
}

impl std::ops::DerefMut for TeamGuard<'_> {
    fn deref_mut(&mut self) -> &mut TeamCore {
        self.changed = true;
        &mut self.state
    }
}

impl Drop for TeamGuard<'_> {
    fn drop(&mut self) {
        if self.changed {
            let pending = self.team.wake_pending(&self.state);
            if self.team.wake.swap(pending, Ordering::AcqRel) != pending
                && let Some(supervisor) = self.team.supervisor()
            {
                supervisor.signal_wake(self.team.root);
            }
        }
    }
}

/// A team: its root, slots, and cancellation.
pub(crate) struct Team {
    pub(crate) root: SessionId,
    pub(crate) cancel: CancellationToken,
    pub(crate) wait_notify: Arc<Notify>,
    /// [`Self::wake_pending`] as of the last change, published by the
    /// supervisor as the root's `background_work` transient state.
    pub(crate) wake: AtomicBool,
    state: Mutex<TeamCore>,
    pub(crate) supervisor: Weak<Supervisor>,
    pub(crate) tasks: TaskTracker,
    events: tokio::sync::mpsc::UnboundedSender<TeamEvent>,
}

/// Keeps a selected team alive across claim writes and installation.
pub(crate) struct TeamRegistration(Arc<Team>);

impl TeamRegistration {
    pub(crate) fn new(team: Arc<Team>) -> Self {
        team.lock().registrations += 1;
        Self(team)
    }
}

impl std::ops::Deref for TeamRegistration {
    type Target = Arc<Team>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for TeamRegistration {
    fn drop(&mut self) {
        self.0.lock().registrations -= 1;
        if let Some(supervisor) = self.0.supervisor.upgrade() {
            supervisor.retire_team(&self.0);
        }
    }
}

fn now_ms() -> u64 {
    u64::try_from(hya_bus::now_millis()).unwrap_or(0).max(1)
}

impl Team {
    pub(crate) fn new(
        root: SessionId,
        supervisor: Weak<Supervisor>,
        root_driver: Arc<RootDriver>,
        tasks: TaskTracker,
        events: tokio::sync::mpsc::UnboundedSender<TeamEvent>,
    ) -> Self {
        Self {
            root,
            cancel: CancellationToken::new(),
            wait_notify: Arc::new(Notify::new()),
            wake: AtomicBool::new(false),
            state: Mutex::new(TeamCore {
                slots: HashMap::new(),
                busy: 0,
                registrations: 0,
                routing_mail: HashSet::new(),
                queued_wakes: 0,
                root_driver,
                phase: TeamPhase::Live,
                turns_used: 0,
                messages_used: 0,
                work_seq: 0,
                last_synth_work_seq: u64::MAX,
                lead_failed: false,
                mirror: TeamMirror::new(),
            }),
            supervisor,
            tasks,
            events,
        }
    }

    pub(crate) fn notify_waiters(&self) {
        self.wait_notify.notify_waiters();
    }

    pub(crate) fn lock(&self) -> TeamGuard<'_> {
        TeamGuard {
            team: self,
            state: lock(&self.state),
            changed: false,
        }
    }

    /// Re-evaluate the wake signal after a turn this team watches started
    /// or ended outside the team lock.
    pub(crate) fn refresh_wake(&self) {
        self.lock().touch();
    }

    /// Whether this team still owes its lead a wake-up turn, or runs work
    /// that can lead to one: a slot runs or owes a turn, mail or a report
    /// is on its way, a member is ending, or the lead's own turn holds back
    /// a synthesis that its end fires ([`Self::maybe_fire_quiescence`]).
    /// Work that never runs (a user-stopped slot, a blocked lead) does not
    /// count. The host keeps a turn awaiting background work open while
    /// this holds (`hya` `CreateTurnRequest.await_background_work`).
    pub(crate) fn wake_pending(&self, state: &TeamCore) -> bool {
        if state.phase.killed() {
            return false;
        }
        if state.busy != 0 || state.queued_wakes != 0 || !state.routing_mail.is_empty() {
            return true;
        }
        let Some(supervisor) = self.supervisor() else {
            return false;
        };
        let lead_blocked = state.lead_failed
            || state.root_driver.runs.load(Ordering::Acquire) != 0
            || !state.root_driver.autonomous.load(Ordering::Acquire);
        let mut lead_stopped = false;
        for (session, slot) in &state.slots {
            if slot.is_main {
                lead_stopped = slot.user_stopped;
                if slot.has_work() && !lead_blocked && !slot.user_stopped {
                    return true;
                }
            } else if supervisor.turn_active(*session)
                || slot.report.is_some()
                || slot.ending.is_some()
                || (slot.has_work() && !slot.user_stopped)
            {
                return true;
            }
        }
        !lead_blocked
            && !lead_stopped
            && state.work_seq != state.last_synth_work_seq
            && supervisor.turn_active(self.root)
    }

    pub(crate) fn supervisor(&self) -> Option<Arc<Supervisor>> {
        self.supervisor.upgrade()
    }

    pub(crate) fn turn_active(&self, session: SessionId) -> bool {
        self.supervisor()
            .is_some_and(|supervisor| supervisor.turn_active(session))
    }

    /// Ask the host to cancel `session`'s turn, without waiting.
    pub(crate) fn cancel_turn(&self, session: SessionId, cause: FinishCause) {
        let Some(host) = self
            .supervisor()
            .and_then(|supervisor| supervisor.host().ok())
        else {
            return;
        };
        self.tasks.spawn(async move {
            let reason = serde_json::to_value(cause)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned));
            if let Err(error) = host.turn_runner().cancel_turn(session, reason).await {
                tracing::warn!(%session, %error, "turn cancel failed");
            }
        });
    }

    /// The lead's slot, installed when the team is created.
    pub(crate) fn install_main(self: &Arc<Self>) {
        let mut slot = Slot::new(scope::ROOT_HANDLE.to_owned(), AgentName::new(""), None);
        slot.is_main = true;
        slot.cancel = self.cancel.child_token();
        let notify = Arc::clone(&slot.notify);
        let cancel = slot.cancel.clone();
        self.lock().slots.insert(self.root, slot);
        self.tasks.spawn(episode_task(
            Arc::clone(self),
            self.root,
            None,
            notify,
            cancel,
        ));
    }

    pub(crate) fn install_episode_quiet(self: &Arc<Self>, session: SessionId, mut slot: Slot) {
        let claim = slot.claim();
        slot.cancel = self.cancel.child_token();
        let cancel = slot.cancel.clone();
        let notify = Arc::clone(&slot.notify);
        let pending = slot.has_work();
        {
            let mut state = self.lock();
            assert!(
                !state.slots.contains_key(&session),
                "episode installed twice"
            );
            if let TeamPhase::Killed(ending) = &state.phase {
                let _ = slot.request_end(self, session, ending.clone());
            }
            state.work_seq = state.work_seq.saturating_add(1);
            state.slots.insert(session, slot);
        }
        if let Some(supervisor) = self.supervisor() {
            lock(&supervisor.episodes).insert(session, Arc::clone(self));
        }
        self.tasks.spawn(episode_task(
            Arc::clone(self),
            session,
            claim,
            Arc::clone(&notify),
            cancel,
        ));
        if pending {
            notify.notify_one();
        }
        self.notify_waiters();
    }

    pub(crate) async fn install_episode(self: &Arc<Self>, session: SessionId, slot: Slot) {
        self.install_episode_quiet(session, slot);
        self.publish_mark().await;
    }

    /// Publish the work counter as `(hya/multi-agent, root, "mail_mark")`.
    pub(crate) async fn publish_mark(&self) {
        let Some(host) = self
            .supervisor()
            .and_then(|supervisor| supervisor.host().ok())
        else {
            return;
        };
        let mark = self.lock().work_seq;
        if let Err(error) = host
            .bundle_storage()
            .set_transient_state(
                crate::model::BUNDLE_ID,
                self.root,
                crate::contract::MAIL_MARK_KEY,
                Some(serde_json::json!(mark)),
            )
            .await
        {
            tracing::debug!(root = %self.root, %error, "mail mark not published");
        }
    }

    pub(crate) fn enqueue(&self, event: TeamEvent) {
        let mut state = self.lock();
        if self.cancel.is_cancelled() {
            return;
        }
        if event.keeps_team_live() {
            state.queued_wakes += 1;
        }
        let _ = self.events.send(event);
    }

    pub(crate) async fn run_events(
        self: Arc<Self>,
        mut events: tokio::sync::mpsc::UnboundedReceiver<TeamEvent>,
    ) {
        loop {
            let event = tokio::select! {
                biased;
                () = self.cancel.cancelled() => break,
                event = events.recv() => event,
            };
            let Some(event) = event else { break };
            let wake = event.keeps_team_live();
            match event {
                TeamEvent::Mail { seq, from, to } => {
                    self.on_mail(&from, &to).await;
                    self.publish_mark().await;
                    self.lock().routing_mail.remove(&seq);
                    self.note_activity(self.root).await;
                }
                TeamEvent::Activity(actor) => self.note_activity(actor).await,
                TeamEvent::Recover => self.recover().await,
            }
            if wake {
                self.lock().queued_wakes -= 1;
                if let Some(supervisor) = self.supervisor() {
                    supervisor.retire_team(&self);
                }
            }
        }
    }

    /// Record activity under the slot's fence (best effort).
    pub(crate) async fn record_activity(
        &self,
        claim: Option<ActorClaim>,
        handle: &str,
        status: RosterStatus,
        current_task: Option<String>,
    ) -> Result<(), crate::runtime_types::HostError> {
        let host = self
            .supervisor()
            .ok_or(crate::runtime_types::HostError::Cancelled)?
            .host()?;
        crate::store::activity(
            host.as_ref(),
            claim,
            self.root,
            handle,
            status,
            current_task,
        )
        .await
    }

    pub(crate) async fn record_heartbeat(
        &self,
        claim: Option<ActorClaim>,
        handle: &str,
        heartbeat_ms: u64,
    ) {
        let Some(host) = self
            .supervisor()
            .and_then(|supervisor| supervisor.host().ok())
        else {
            return;
        };
        // A lost heartbeat is a dropped liveness hint, never an error.
        let _ = crate::store::commit(
            host.as_ref(),
            claim,
            Vec::new(),
            vec![(self.root, self.heartbeat(handle, heartbeat_ms))],
        )
        .await;
    }

    async fn note_activity(&self, session: SessionId) {
        let due = {
            let mut state = self.lock();
            state.slots.get_mut(&session).and_then(|slot| {
                let heartbeat_ms = now_ms();
                slot.last_activity = Some(heartbeat_ms);
                let due = slot.status == SlotStatus::Busy
                    && slot
                        .last_heartbeat
                        .is_none_or(|last| last.elapsed() >= HEARTBEAT_INTERVAL);
                due.then(|| {
                    slot.last_heartbeat = Some(Instant::now());
                    (slot.handle.clone(), slot.claim(), heartbeat_ms)
                })
            })
        };
        if let Some((handle, claim, heartbeat_ms)) = due {
            self.record_heartbeat(claim, &handle, heartbeat_ms).await;
        }
    }

    /// The `agent_heartbeat` of `handle` at `heartbeat_ms`.
    pub(crate) fn heartbeat(&self, handle: &str, heartbeat_ms: u64) -> hya_bus::Event {
        crate::model::Fact::AgentHeartbeat(crate::model::AgentHeartbeat {
            handle: handle.to_owned(),
            heartbeat_ms,
        })
        .into_event(self.root)
    }

    /// The heartbeat a turn's start records: now, while `session`'s slot
    /// still runs under `claim`. The slot shows it once the turn is admitted.
    pub(crate) fn turn_start_heartbeat(
        &self,
        session: SessionId,
        claim: Option<ActorClaim>,
    ) -> Option<u64> {
        self.owns_slot(session, claim).then(now_ms)
    }

    /// The heartbeat a turn's end records: the slot's last activity.
    pub(crate) fn turn_finish_heartbeat(
        &self,
        session: SessionId,
        claim: Option<ActorClaim>,
    ) -> Option<u64> {
        let mut state = self.lock();
        let slot = state
            .slots
            .get_mut(&session)
            .filter(|slot| slot.claim() == claim)?;
        slot.last_heartbeat = Some(Instant::now());
        Some(slot.last_activity.unwrap_or_else(now_ms))
    }

    pub(crate) fn owns_slot(&self, session: SessionId, claim: Option<ActorClaim>) -> bool {
        self.lock()
            .slots
            .get(&session)
            .is_some_and(|slot| slot.claim() == claim)
    }

    /// If the team just went idle with new work since the last synthesis,
    /// owe the lead a synthesis turn. Termination: the synthesis itself adds
    /// no work, so the next idle transition finds `work_seq` unchanged.
    pub(crate) fn maybe_fire_quiescence(&self, state: &mut TeamCore) {
        if state.phase.killed()
            || state.busy != 0
            || state
                .slots
                .values()
                .any(|slot| !slot.is_main && slot.has_work())
            || state.lead_failed
            || state.root_driver.runs.load(Ordering::Acquire) != 0
            || !state.root_driver.autonomous.load(Ordering::Acquire)
        {
            return;
        }
        if state
            .slots
            .get(&self.root)
            .is_some_and(|slot| slot.user_stopped)
        {
            return;
        }
        if state.slots.keys().any(|session| self.turn_active(*session)) {
            return;
        }
        if state.work_seq == state.last_synth_work_seq {
            return;
        }
        state.last_synth_work_seq = state.work_seq;
        if let Some(main) = state.slots.get_mut(&self.root) {
            main.synth_pending = true;
            main.pending = true;
            main.notify.notify_one();
        }
    }

    pub(crate) fn finish_run(&self, session: SessionId, claim: Option<ActorClaim>) {
        let mut state = self.lock();
        let has_work = match state
            .slots
            .get_mut(&session)
            .filter(|slot| slot.claim() == claim)
        {
            Some(slot) => {
                slot.status = SlotStatus::Idle;
                slot.has_work()
            }
            None => return,
        };
        state.busy = state.busy.saturating_sub(1);
        if !has_work {
            self.maybe_fire_quiescence(&mut state);
        }
        drop(state);
        self.notify_waiters();
        if let Some(supervisor) = self.supervisor() {
            supervisor.retire_team(self);
        }
    }

    /// Become idle (`true` when the slot was busy), re-checking quiescence.
    pub(crate) fn go_idle(&self, state: &mut TeamCore, session: SessionId) -> bool {
        let Some(slot) = state.slots.get_mut(&session) else {
            return false;
        };
        let became_idle = slot.status == SlotStatus::Busy;
        if became_idle {
            slot.status = SlotStatus::Idle;
            state.busy = state.busy.saturating_sub(1);
            self.maybe_fire_quiescence(state);
        }
        became_idle
    }

    /// In-turn consumption of the lead's mail as of `mark`: no replay as a
    /// synthesis wake; work counted after `mark` keeps its wake.
    pub(crate) fn on_mail_consumed(&self, session: SessionId, mark: u64) {
        let mut state = self.lock();
        if session != self.root {
            return;
        }
        if state.work_seq == mark
            && let Some(slot) = state.slots.get_mut(&session)
        {
            slot.pending = false;
        }
        if state.last_synth_work_seq == u64::MAX || state.last_synth_work_seq < mark {
            state.last_synth_work_seq = mark;
        }
    }

    /// A turn on `session` ended: deliver deferred work, re-check quiescence.
    pub(crate) fn on_turn_released(&self, session: SessionId) {
        let mut state = self.lock();
        if state.phase.killed() {
            return;
        }
        if let Some(slot) = state.slots.get(&session)
            && slot.has_work()
        {
            slot.notify.notify_one();
        }
        self.maybe_fire_quiescence(&mut state);
        drop(state);
        self.notify_waiters();
        if let Some(supervisor) = self.supervisor() {
            supervisor.retire_team(self);
        }
    }

    /// The lead's turn failed: no harness-started lead turn until it is resumed.
    pub(crate) fn on_lead_turn_failed(&self, session: SessionId) {
        let mut state = self.lock();
        if session != self.root {
            return;
        }
        state.lead_failed = true;
        if let Some(slot) = state.slots.get_mut(&session) {
            slot.synth_pending = false;
        }
    }

    /// A turn on the lead started from outside: the user resumed it.
    pub(crate) fn on_lead_turn_started(&self, session: SessionId) {
        let mut state = self.lock();
        if session == self.root {
            state.lead_failed = false;
            if state.root_driver.runs.load(Ordering::Acquire) == 0 {
                state.root_driver.autonomous.store(true, Ordering::Release);
            }
        }
    }

    /// `session`'s slot and every slot below it (the whole team for the lead).
    pub(crate) fn subtree(&self, state: &TeamCore, session: SessionId) -> Vec<SessionId> {
        let handle = state
            .slots
            .get(&session)
            .filter(|slot| !slot.is_main && session != self.root)
            .map(|slot| slot.handle.clone());
        if handle.is_none() && session != self.root {
            return Vec::new();
        }
        state
            .slots
            .iter()
            .filter(|(_, slot)| {
                handle.as_deref().is_none_or(|handle| {
                    slot.handle == handle || scope::is_below(&slot.handle, handle)
                })
            })
            .map(|(member, _)| *member)
            .collect()
    }

    /// The user cancelled `session`'s turn: stop it and every slot below it,
    /// unless nothing there runs or owes a turn.
    pub(crate) fn stop_for_user(&self, session: SessionId) -> Vec<SessionId> {
        let mut state = self.lock();
        if state.phase.killed() {
            return Vec::new();
        }
        let stopped = self.subtree(&state, session);
        let running = self.turn_active(session)
            || stopped.iter().any(|member| {
                self.turn_active(*member)
                    || state.slots.get(member).is_some_and(|slot| {
                        slot.status == SlotStatus::Busy || (slot.has_work() && !slot.user_stopped)
                    })
            });
        if !running {
            return Vec::new();
        }
        for member in &stopped {
            if let Some(slot) = state.slots.get_mut(member) {
                slot.user_stopped = true;
                slot.synth_pending = false;
            }
        }
        drop(state);
        self.notify_waiters();
        stopped
    }

    /// The user acted on `session` again: lift the stop, waking owed work.
    pub(crate) fn resume_for_user(&self, session: SessionId) {
        let mut state = self.lock();
        for member in self.subtree(&state, session) {
            if let Some(slot) = state.slots.get_mut(&member)
                && std::mem::take(&mut slot.user_stopped)
                && slot.has_work()
            {
                slot.notify.notify_one();
            }
        }
        drop(state);
        self.notify_waiters();
    }

    /// Wake an activated parent waiting for `child`'s archive.
    pub(crate) fn wake_activated_parent(&self, child: &str) {
        if let Some(parent) = scope::parent_path(child)
            && let Some(slot) = self
                .lock()
                .slots
                .values()
                .find(|slot| slot.handle == parent && slot.activation.is_some())
        {
            slot.notify.notify_one();
        }
    }

    /// Remove `session`'s slot (ended or completed).
    pub(crate) fn take_slot(&self, session: SessionId, claim: Option<ActorClaim>) -> Option<Slot> {
        let slot = {
            let mut state = self.lock();
            let std::collections::hash_map::Entry::Occupied(entry) = state.slots.entry(session)
            else {
                return None;
            };
            if entry.get().claim() != claim {
                return None;
            }
            let slot = entry.remove();
            if slot.status == SlotStatus::Busy {
                state.busy = state.busy.saturating_sub(1);
            }
            self.maybe_fire_quiescence(&mut state);
            slot
        };
        self.wake_activated_parent(&slot.handle);
        self.notify_waiters();
        if let Some(supervisor) = self.supervisor() {
            {
                let mut episodes = lock(&supervisor.episodes);
                if episodes
                    .get(&session)
                    .is_some_and(|team| std::ptr::eq(team.as_ref(), self))
                {
                    episodes.remove(&session);
                }
            }
            supervisor.forget_wait_stalls(session);
            if claim.is_some() {
                supervisor.retire_team(self);
            }
        }
        Some(slot)
    }

    pub(crate) fn complete_slot(&self, session: SessionId, claim: Option<ActorClaim>) {
        if let Some(slot) = self.take_slot(session, claim) {
            slot.done.send_replace(Some(Ok(())));
        }
    }
}

#[cfg(test)]
mod mirror_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::model::{
        Fact, HandoffCommitted, MemberFinished, MemberRunStatus, MemberSpawned, SubagentReported,
    };

    #[test]
    fn lag_invalidates_nested_caches_and_guards_overwrites_by_seq() {
        let mut mirror = TeamMirror::new();
        let parent = SessionId::new();
        let child = SessionId::new();
        let member_id = MemberId::new();

        // Populate root at seq 10 and nested parent at seq 5 (with child Running + handoff gen 1).
        let epoch0 = mirror.dirty_epoch;
        mirror.sync_from_store(TeamState::default(), 10, epoch0);
        assert!(!mirror.dirty);

        let mut parent_state = TeamState::default();
        let spawned = Fact::MemberSpawned(MemberSpawned {
            member: member_id,
            child: Some(child),
            subagent_type: AgentName::new("hya-task"),
            description: "grandchild".into(),
            depth: 2,
            directive: "do work".into(),
            tool_call: None,
        });
        let handoff1 = Fact::HandoffCommitted(HandoffCommitted {
            handle: "main/child".into(),
            generation: 1,
            doc: "gen1".into(),
            degraded: false,
        });
        crate::fold::fold_extension(
            &mut parent_state,
            BUNDLE_ID,
            spawned.kind(),
            &serde_json::to_value(match &spawned {
                Fact::MemberSpawned(v) => v,
                _ => unreachable!(),
            })
            .unwrap(),
        );
        crate::fold::fold_extension(
            &mut parent_state,
            BUNDLE_ID,
            handoff1.kind(),
            &serde_json::to_value(match &handoff1 {
                Fact::HandoffCommitted(v) => v,
                _ => unreachable!(),
            })
            .unwrap(),
        );
        let (_, dirty) = mirror.sync_member_from_store(parent, parent_state.clone(), 5, epoch0);
        assert!(!dirty);
        assert_eq!(mirror.clean_handoff_gen(parent), Some(1));
        assert_eq!(
            mirror.clean_member_members(parent).unwrap()[0].status,
            MemberRunStatus::Spawning
        );

        // Broadcast Lagged: both root AND nested/handoff caches must become dirty.
        mirror.mark_dirty();
        let epoch1 = mirror.dirty_epoch;
        assert_ne!(epoch1, epoch0);
        assert!(mirror.dirty);
        assert!(mirror.clean_member_members(parent).is_none());
        assert!(mirror.clean_handoff_gen(parent).is_none());
        assert_eq!(mirror.dirty_member_sessions(), vec![parent]);

        // Even with NO post-gap bus event (last_bus_seq == current_seq), a rejected
        // stale snapshot (seq < current_seq) MUST NOT clear `dirty`.
        let (_, member_still_dirty) =
            mirror.sync_member_from_store(parent, TeamState::default(), 4, epoch1);
        assert!(member_still_dirty);
        assert!(mirror.clean_member_members(parent).is_none());
        mirror.sync_from_store(TeamState::default(), 9, epoch1);
        assert!(mirror.dirty);
        assert_eq!(mirror.root_seq, 10);

        // A pre-lag in-flight store read (captured at epoch0) returning seq == current_seq
        // after `mark_dirty()` MUST NOT clear `dirty` (otherwise missed event N+1 is dropped).
        let (_, pre_lag_member_dirty) =
            mirror.sync_member_from_store(parent, parent_state.clone(), 5, epoch0);
        assert!(pre_lag_member_dirty);
        assert!(mirror.clean_member_members(parent).is_none());
        mirror.sync_from_store(TeamState::default(), 10, epoch0);
        assert!(mirror.dirty);

        // A post-gap bus event at seq 8 must record last_bus_seq=8 without clearing dirty.
        let reported = SubagentReported {
            member: member_id,
            child,
            outcome: crate::model::ReportOutcome::Done,
            report: "post-gap report".into(),
            handle: "main/child/grandchild".into(),
        };
        mirror.apply_member_extension(
            parent,
            8,
            BUNDLE_ID,
            "subagent_reported",
            &serde_json::to_value(&reported).unwrap(),
        );
        assert!(mirror.clean_member_members(parent).is_none());
        assert!(mirror.clean_handoff_gen(parent).is_none());

        // Stale store snapshot (seq 4 < cached seq 5) must NOT regress seq or overwrite state.
        let (synced_stale, still_dirty) =
            mirror.sync_member_from_store(parent, TeamState::default(), 4, epoch1);
        assert!(still_dirty);
        assert_eq!(synced_stale.members.len(), 1);
        assert_eq!(synced_stale.handoff.as_ref().unwrap().generation, 1);

        // Stale root snapshot (seq 9 < root_seq 10) must NOT regress root_seq.
        mirror.sync_from_store(TeamState::default(), 9, epoch1);
        assert_eq!(mirror.root_seq, 10);

        // Fresh store snapshot at seq 8 (>= last_bus_seq 8) with post-lag epoch1
        // replaces state and clears dirty.
        let mut fresh_parent = parent_state;
        crate::fold::fold_extension(
            &mut fresh_parent,
            BUNDLE_ID,
            "member_finished",
            &serde_json::to_value(MemberFinished {
                member: member_id,
                status: MemberRunStatus::Done,
                summary: "fresh grandchild report".into(),
                child: Some(child),
            })
            .unwrap(),
        );
        crate::fold::fold_extension(
            &mut fresh_parent,
            BUNDLE_ID,
            "handoff_committed",
            &serde_json::to_value(HandoffCommitted {
                handle: "main/child".into(),
                generation: 2,
                doc: "gen2".into(),
                degraded: false,
            })
            .unwrap(),
        );
        let (_, dirty_after) = mirror.sync_member_from_store(parent, fresh_parent, 8, epoch1);
        assert!(!dirty_after);
        assert_eq!(mirror.clean_handoff_gen(parent), Some(2));
        let rows = mirror.clean_member_members(parent).unwrap();
        assert_eq!(rows[0].status, MemberRunStatus::Done);
        assert_eq!(rows[0].summary, "fresh grandchild report");

        // Post-lag root snapshot at epoch1 clears root dirty.
        mirror.sync_from_store(TeamState::default(), 10, epoch1);
        assert!(!mirror.dirty);

        // Subsequent strictly newer bus event (seq 9) folds cleanly onto the synced mirror.
        mirror.apply_member_extension(
            parent,
            9,
            BUNDLE_ID,
            "handoff_committed",
            &serde_json::to_value(HandoffCommitted {
                handle: "main/child".into(),
                generation: 3,
                doc: "gen3".into(),
                degraded: false,
            })
            .unwrap(),
        );
        assert_eq!(mirror.clean_handoff_gen(parent), Some(3));
    }
}
