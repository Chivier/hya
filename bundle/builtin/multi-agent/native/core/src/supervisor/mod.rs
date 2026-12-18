//! Resident team supervisor over the public ABI (ADR-0002, ADR-0015).
//!
//! Members are mail-woken episodes: idle at zero token cost, woken by
//! `hya/agent-channels` mail observed on the event bus, running at most one
//! fenced turn at a time (`run_turn` with `IfIdle`), coalescing mail that
//! arrives mid-turn into one follow-up turn. The team lead (`main`) is woken
//! by child mail and once more when the team quiesces, to synthesize.
//! Per-team accounting lives behind one `std::sync::Mutex` per team; no
//! critical section awaits.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, Weak};
use std::time::Duration;

use crate::runtime_types::{HostError, HostRuntime, TurnStatus};
use hya_bus::{ActorClaim, Envelope, FinishCause, MessageId, OwnerRunId, SessionId};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::governor::SubagentLimits;
use crate::handle_naming::HandleNamer;
use crate::model::{MailFact, TeamState, scope};

mod ending;
mod episode;
pub(crate) mod inbox;
pub(crate) mod mail;
mod recovery;
mod register;
mod report;
mod team;
mod user;
mod waiting;

pub use ending::resolve_member;
pub use episode::{ActivationResult, ActivationWaiter};
pub use inbox::{PolicySnapshot, PolicyState};
pub use register::{MemberSpec, SpawnedMember};
pub use user::USER_STEER_PREFIX;
pub use waiting::WaitAck;

use ending::Ending;
use team::{Team, TeamEvent};

/// How long [`Supervisor::stop`] waits for the episodes to end: the host's
/// turn drain deadline, which runs alongside it (`hya-engine` `turn_end.rs`).
const DRAIN_DEADLINE: Duration = Duration::from_secs(5);
/// How often an observed foreign turn is polled until it ends.
const TURN_POLL: Duration = Duration::from_millis(100);
/// Transient state key, on a team root, that tells the host whether the
/// team still owes its lead a wake-up turn ([`team::Team::wake_pending`]).
/// A prompt turn awaiting background work (`hya`
/// `CreateTurnRequest.await_background_work`) stays open while it is `true`;
/// `false` tells the host that no wake is pending.
pub const BACKGROUND_WORK_KEY: &str = "background_work";

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// [`Supervisor::hook_wake`]'s guard.
pub(crate) struct HookWake<'a> {
    supervisor: &'a Supervisor,
    session: SessionId,
}

impl Drop for HookWake<'_> {
    fn drop(&mut self) {
        lock(&self.supervisor.hook_wakes).remove(&self.session);
    }
}

/// Shared root-driver suppression across team generations.
pub(crate) struct RootDriver {
    pub(crate) runs: AtomicUsize,
    pub(crate) autonomous: AtomicBool,
}

/// A Workflow or headless driver owns root progress while this is held.
pub struct RootDriverActivity(team::TeamRegistration);

impl Drop for RootDriverActivity {
    fn drop(&mut self) {
        let last = self
            .0
            .lock()
            .root_driver
            .runs
            .fetch_sub(1, Ordering::AcqRel)
            == 1;
        if last
            && let Some(supervisor) = self.0.supervisor.upgrade()
            && let Some(team) = supervisor.team(self.0.root)
        {
            let mut state = team.lock();
            state.last_synth_work_seq = state.work_seq;
            if state.root_driver.autonomous.load(Ordering::Acquire)
                && let Some(main) = state.slots.get(&team.root)
                && main.has_work()
            {
                main.notify.notify_one();
            }
        }
    }
}

struct WaitStall {
    claim: ActorClaim,
    last_answer: Option<MessageId>,
}

/// The multi-agent supervisor. One per runtime, started by the bundle service.
pub struct Supervisor {
    host: RwLock<Option<Arc<dyn HostRuntime>>>,
    owner: RwLock<Option<OwnerRunId>>,
    limits: RwLock<SubagentLimits>,
    /// Output cap of a model-written terminal handoff.
    handoff_max_tokens: std::sync::atomic::AtomicU32,
    /// Whether `hya/agent-channels` was loaded at start.
    channels: AtomicBool,
    /// Whether the supervisor's event bus stream has closed.
    pub(crate) bus_closed: AtomicBool,
    pub(crate) namer: Arc<HandleNamer>,
    teams: Mutex<HashMap<SessionId, Arc<Team>>>,
    /// Member session -> its team, including killed generations.
    episodes: Mutex<HashMap<SessionId, Arc<Team>>>,
    root_drivers: Mutex<HashMap<SessionId, Weak<RootDriver>>>,
    /// Root-driver leases handed out by the bundle API, by id.
    leases: Mutex<HashMap<String, RootDriverActivity>>,
    /// Per-root serialization for claim commits, installs, revivals, and
    /// orphan takeovers so slow work on one root never blocks independent teams.
    root_writes: Mutex<HashMap<SessionId, Weak<tokio::sync::Mutex<()>>>>,
    /// Sessions running a turn this supervisor started, and whether the
    /// host admitted that turn yet.
    own_turns: Mutex<HashMap<SessionId, bool>>,
    /// Sessions whose wake text the host's `message.user.before` hooks are
    /// rewriting: not a user acting on them.
    hook_wakes: Mutex<HashSet<SessionId>>,
    /// Sessions running a turn started elsewhere, polled until it ends.
    foreign_turns: Mutex<HashSet<SessionId>>,
    recovered: Mutex<Vec<recovery::Staged>>,
    wait_stalls: Mutex<HashMap<(SessionId, SessionId), WaitStall>>,
    /// The acknowledgement of each `wait` invocation in flight.
    wait_acks: Mutex<HashMap<(SessionId, hya_bus::ToolCallId), WaitAck>>,
    /// Handles Workflow released, by team root.
    released: Mutex<HashMap<SessionId, Vec<String>>>,
    /// Team roots whose wake signal changed, for [`Self::publish_wakes`].
    wake_changes: tokio::sync::mpsc::UnboundedSender<SessionId>,
    wake_receiver: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<SessionId>>>,
    /// The [`BACKGROUND_WORK_KEY`] value last published for each root.
    wakes_published: Mutex<HashMap<SessionId, bool>>,
    tasks: TaskTracker,
    stop: CancellationToken,
    me: Weak<Supervisor>,
}

impl Supervisor {
    /// An unstarted supervisor.
    #[must_use]
    pub fn new() -> Arc<Self> {
        let (wake_changes, wake_receiver) = tokio::sync::mpsc::unbounded_channel();
        Arc::new_cyclic(|me| Self {
            host: RwLock::new(None),
            owner: RwLock::new(None),
            limits: RwLock::new(SubagentLimits::default()),
            handoff_max_tokens: std::sync::atomic::AtomicU32::new(
                crate::handoff::DEFAULT_HANDOFF_MAX_TOKENS,
            ),
            channels: AtomicBool::new(false),
            bus_closed: AtomicBool::new(false),
            namer: Arc::new(HandleNamer::default()),
            teams: Mutex::new(HashMap::new()),
            episodes: Mutex::new(HashMap::new()),
            root_drivers: Mutex::new(HashMap::new()),
            leases: Mutex::new(HashMap::new()),
            root_writes: Mutex::new(HashMap::new()),
            own_turns: Mutex::new(HashMap::new()),
            hook_wakes: Mutex::new(HashSet::new()),
            foreign_turns: Mutex::new(HashSet::new()),
            recovered: Mutex::new(Vec::new()),
            wait_stalls: Mutex::new(HashMap::new()),
            wait_acks: Mutex::new(HashMap::new()),
            released: Mutex::new(HashMap::new()),
            wake_changes,
            wake_receiver: Mutex::new(Some(wake_receiver)),
            wakes_published: Mutex::new(HashMap::new()),
            tasks: TaskTracker::new(),
            stop: CancellationToken::new(),
            me: me.clone(),
        })
    }

    /// The bound host.
    ///
    /// # Errors
    /// [`HostError::Unavailable`] before [`Self::start`] or after [`Self::stop`].
    pub fn host(&self) -> Result<Arc<dyn HostRuntime>, HostError> {
        self.host
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or_else(|| HostError::Unavailable("hya/multi-agent is not started".into()))
    }

    /// Acquire the per-root write lock for `root`, serializing claim commits,
    /// episode installs, revivals, and orphan takeovers within that team
    /// without blocking independent roots.
    pub(crate) async fn lock_root_write(
        &self,
        root: SessionId,
    ) -> tokio::sync::OwnedMutexGuard<()> {
        let mutex = {
            let mut writes = lock(&self.root_writes);
            if writes.len() > 64 {
                writes.retain(|_, weak| weak.strong_count() > 0);
            }
            if let Some(existing) = writes.get(&root).and_then(Weak::upgrade) {
                existing
            } else {
                let fresh = Arc::new(tokio::sync::Mutex::new(()));
                writes.insert(root, Arc::downgrade(&fresh));
                fresh
            }
        };
        mutex.lock_owned().await
    }

    pub(crate) fn owner(&self) -> Result<OwnerRunId, HostError> {
        self.owner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ok_or_else(|| HostError::Unavailable("hya/multi-agent is not started".into()))
    }

    /// Whether `hya/agent-channels` carries mail in this runtime.
    #[must_use]
    pub fn channels(&self) -> bool {
        self.channels.load(Ordering::Acquire)
    }

    /// Output cap of a model-written terminal handoff.
    pub(crate) fn handoff_max_tokens(&self) -> u32 {
        self.handoff_max_tokens.load(Ordering::Acquire)
    }

    /// Configured limits.
    #[must_use]
    pub fn limits(&self) -> SubagentLimits {
        *self
            .limits
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Bind `host`, subscribe to its bus, and fence claims a previous process
    /// left active. Recovered episodes start at [`Self::runtime_restored`].
    ///
    /// # Errors
    /// Host failures, or a host without a runtime owner id.
    pub async fn start(
        &self,
        host: Arc<dyn HostRuntime>,
        limits: SubagentLimits,
        handoff_max_tokens: u32,
    ) -> Result<(), HostError> {
        let owner = host
            .session_store()
            .runtime_owner_id()
            .await?
            .ok_or_else(|| {
                HostError::Unavailable("the host has no runtime owner id for claim fencing".into())
            })?;
        let bus = host.event_bus().subscribe().await?;
        self.bus_closed.store(false, Ordering::Release);
        self.channels.store(
            mail::channels_loaded(host.as_ref()).await?,
            Ordering::Release,
        );
        *self
            .limits
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = limits;
        self.handoff_max_tokens
            .store(handoff_max_tokens, Ordering::Release);
        *self
            .owner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(owner);
        *self
            .host
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&host));
        self.tasks
            .spawn(Self::run_bus(self.me.clone(), self.stop.clone(), bus));
        if let Some(changes) = lock(&self.wake_receiver).take() {
            self.tasks.spawn(Self::publish_wakes(
                self.me.clone(),
                self.stop.clone(),
                changes,
            ));
        }
        self.recover(host.as_ref(), owner).await
    }

    /// Install the episodes [`Self::start`] recovered (`runtime.restored`).
    ///
    /// # Errors
    /// Store failures while installing.
    pub async fn runtime_restored(&self) -> Result<usize, HostError> {
        self.start_recovered().await
    }

    /// End every episode with `cause`, wait for their endings up to the
    /// drain deadline, archive the members orphaned before the stop, and
    /// unbind. Episodes still ending then keep their claims, which the next
    /// start recovers.
    pub async fn stop(&self, cause: FinishCause) {
        let deadline = tokio::time::Instant::now() + DRAIN_DEADLINE;
        // Only members already orphaned now: a failed write below leaves an
        // orphan for the next start.
        let orphans = self.orphans().await.unwrap_or_else(|error| {
            tracing::error!(%error, "shutdown could not list orphaned members");
            Vec::new()
        });
        let teams: Vec<Arc<Team>> = lock(&self.teams).values().cloned().collect();
        let mut done = Vec::new();
        for team in teams {
            done.extend(team.kill(Ending::Shutdown(cause)).await);
        }
        let generations: Vec<Arc<Team>> = {
            let mut seen: Vec<Arc<Team>> = Vec::new();
            for team in lock(&self.episodes).values() {
                if !seen.iter().any(|known| Arc::ptr_eq(known, team)) {
                    seen.push(Arc::clone(team));
                }
            }
            seen
        };
        for team in generations {
            done.extend(team.kill(Ending::Shutdown(cause)).await);
        }
        let endings = futures::future::join_all(done.into_iter().map(episode::await_episode));
        match tokio::time::timeout_at(deadline, endings).await {
            Ok(results) => {
                for error in results.into_iter().filter_map(Result::err) {
                    tracing::error!(%error, "resident shutdown ending failed");
                }
            }
            Err(_) => tracing::error!("resident shutdown endings passed the drain deadline"),
        }
        self.end_orphans(orphans, cause).await;
        self.stop.cancel();
        lock(&self.leases).clear();
        self.tasks.close();
        if tokio::time::timeout_at(deadline, self.tasks.wait())
            .await
            .is_err()
        {
            tracing::error!("resident tasks still running at the drain deadline");
        }
        self.withdraw_wakes().await;
        *self
            .host
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    async fn run_bus(
        me: Weak<Self>,
        stop: CancellationToken,
        mut bus: tokio::sync::broadcast::Receiver<Envelope>,
    ) {
        loop {
            let received = tokio::select! {
                biased;
                () = stop.cancelled() => break,
                received = bus.recv() => received,
            };
            let Some(supervisor) = me.upgrade() else {
                break;
            };
            match received {
                Ok(envelope) => supervisor.route(&envelope),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    supervisor.recover_event_gap();
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    supervisor.bus_closed.store(true, Ordering::Release);
                    let teams: Vec<Arc<Team>> = lock(&supervisor.teams).values().cloned().collect();
                    for team in teams {
                        team.notify_waiters();
                    }
                    break;
                }
            }
        }
    }

    /// The wake signal of team root `root` changed.
    pub(crate) fn signal_wake(&self, root: SessionId) {
        let _ = self.wake_changes.send(root);
    }

    /// Publish each changed team root's wake signal as its
    /// [`BACKGROUND_WORK_KEY`] transient state, in order. The value comes
    /// from the root's live team when it is published, so a retired or
    /// killed generation never overrides the one that replaced it.
    async fn publish_wakes(
        me: Weak<Self>,
        stop: CancellationToken,
        mut changes: tokio::sync::mpsc::UnboundedReceiver<SessionId>,
    ) {
        let mut roots = Vec::new();
        loop {
            let root = tokio::select! {
                biased;
                () = stop.cancelled() => break,
                root = changes.recv() => root,
            };
            let Some(root) = root else { break };
            roots.push(root);
            while let Ok(root) = changes.try_recv() {
                if !roots.contains(&root) {
                    roots.push(root);
                }
            }
            let Some(supervisor) = me.upgrade() else {
                break;
            };
            for root in roots.drain(..) {
                supervisor.publish_wake(root).await;
            }
        }
    }

    async fn publish_wake(&self, root: SessionId) {
        let pending = self
            .team(root)
            .is_some_and(|team| team.wake.load(Ordering::Acquire));
        if lock(&self.wakes_published).insert(root, pending) == Some(pending) {
            return;
        }
        let Ok(host) = self.host() else { return };
        if let Err(error) = host
            .bundle_storage()
            .set_transient_state(
                crate::model::BUNDLE_ID,
                root,
                BACKGROUND_WORK_KEY,
                Some(serde_json::json!(pending)),
            )
            .await
        {
            lock(&self.wakes_published).remove(&root);
            tracing::warn!(%root, %error, "team wake signal not published");
        }
    }

    /// Withdraw every published wake signal at stop: a stopped supervisor
    /// wakes no lead, and whatever replaces it publishes its own.
    async fn withdraw_wakes(&self) {
        let Ok(host) = self.host() else { return };
        let roots: Vec<SessionId> = lock(&self.wakes_published)
            .drain()
            .map(|(root, _)| root)
            .collect();
        for root in roots {
            if let Err(error) = host
                .bundle_storage()
                .set_transient_state(crate::model::BUNDLE_ID, root, BACKGROUND_WORK_KEY, None)
                .await
            {
                tracing::warn!(%root, %error, "team wake signal not withdrawn");
            }
        }
    }

    pub(crate) fn recover_event_gap(&self) {
        let teams: Vec<Arc<Team>> = lock(&self.teams).values().cloned().collect();
        for team in teams {
            team.lock().mirror.mark_dirty();
            team.notify_waiters();
            team.enqueue(TeamEvent::Recover);
        }
    }

    fn route(&self, envelope: &Envelope) {
        if let hya_bus::Event::Extension {
            session,
            bundle,
            kind,
            payload,
        } = &envelope.event
        {
            if bundle == crate::model::BUNDLE_ID || bundle == crate::model::CHANNELS_BUNDLE_ID {
                if let Some(team) = self.team(*session) {
                    team.lock()
                        .mirror
                        .apply_root_extension(envelope.seq.0, bundle, kind, payload);
                    if waiting::is_wait_relevant(bundle, kind) {
                        team.notify_waiters();
                    }
                } else if let Some(team) = self.team_with_member(*session) {
                    team.lock().mirror.apply_member_extension(
                        *session,
                        envelope.seq.0,
                        bundle,
                        kind,
                        payload,
                    );
                    if waiting::is_member_wait_relevant(bundle, kind) {
                        team.notify_waiters();
                    }
                }
            }
            if bundle == crate::model::CHANNELS_BUNDLE_ID
                && kind == hya_bundle_team_contract::MAIL_CONSUMED_NOTICE_KIND
                && let Ok(notice) =
                    serde_json::from_value::<crate::contract::MailConsumedNotice>(payload.clone())
                && notice.incoming
            {
                self.on_mail_consumed(*session, notice.mark);
            }
        }
        if let Some((root, MailFact::Sent(mail))) = MailFact::from_event(&envelope.event) {
            if let Some(team) = lock(&self.teams).get(&root) {
                team.enqueue(TeamEvent::Mail {
                    seq: envelope.seq.0,
                    from: mail.from,
                    to: mail.to,
                });
            }
            return;
        }
        if matches!(
            crate::model::Fact::from_event(&envelope.event),
            Some((_, crate::model::Fact::AgentHeartbeat(_)))
        ) {
            return;
        }
        if let Some(actor) = envelope.event.session()
            && let Some(team) = self.team_with_member(actor)
        {
            team.enqueue(TeamEvent::Activity(actor));
        }
    }

    pub(crate) fn team(&self, root: SessionId) -> Option<Arc<Team>> {
        lock(&self.teams).get(&root).cloned()
    }

    pub(crate) fn is_live_team(&self, team: &Team) -> bool {
        lock(&self.teams)
            .get(&team.root)
            .is_some_and(|current| std::ptr::eq(current.as_ref(), team))
    }

    /// A member's team (any generation), or the team a lead leads.
    pub(crate) fn team_with_member(&self, session: SessionId) -> Option<Arc<Team>> {
        lock(&self.episodes)
            .get(&session)
            .cloned()
            .or_else(|| self.team(session))
    }

    /// Whether `session` runs a turn: one this supervisor started, or an
    /// observed foreign turn that has not ended yet.
    pub(crate) fn turn_active(&self, session: SessionId) -> bool {
        lock(&self.own_turns).contains_key(&session) || lock(&self.foreign_turns).contains(&session)
    }

    /// Mark `session`'s wake text as passing the `message.user.before` hooks
    /// until the guard drops.
    pub(crate) fn hook_wake(&self, session: SessionId) -> HookWake<'_> {
        lock(&self.hook_wakes).insert(session);
        HookWake {
            supervisor: self,
            session,
        }
    }

    /// Whether `message.user.before` on `session` sees a wake, not the user.
    pub fn is_hook_wake(&self, session: SessionId) -> bool {
        lock(&self.hook_wakes).contains(&session)
    }

    /// A turn on `session` was admitted (`turn.admit`). Turns this supervisor
    /// started are already tracked; any other turn on a team session is
    /// polled until it ends, so the work it held back is delivered then.
    pub fn on_turn_admitted(&self, session: SessionId, claim: Option<ActorClaim>) {
        if claim.is_some() {
            return;
        }
        // An own turn is admitted once; another admission while the
        // supervisor holds the session (before its wake runs, or after it
        // ended) is a turn started elsewhere.
        if let Some(admitted) = lock(&self.own_turns).get_mut(&session)
            && !std::mem::replace(admitted, true)
        {
            return;
        }
        let Some(team) = self.team_with_member(session) else {
            return;
        };
        if team.root == session {
            team.on_lead_turn_started(session);
        }
        self.watch_foreign_turn(session);
    }

    /// Track the root's own turn when a team forms inside it (a lead's
    /// `task` call): quiescence waits for that turn to end.
    pub(crate) async fn track_root_turn(
        &self,
        host: &dyn HostRuntime,
        root: SessionId,
    ) -> Result<(), HostError> {
        if !lock(&self.own_turns).contains_key(&root)
            && matches!(
                host.turn_runner().turn_status(root).await?,
                TurnStatus::Running
            )
        {
            self.watch_foreign_turn(root);
        }
        Ok(())
    }

    /// Track a turn started elsewhere until `turn_status` leaves `Running`.
    pub(crate) fn watch_foreign_turn(&self, session: SessionId) {
        if !lock(&self.foreign_turns).insert(session) {
            return;
        }
        if let Some(team) = self.team_with_member(session) {
            team.refresh_wake();
        }
        let me = self.me.clone();
        let stop = self.stop.clone();
        self.tasks.spawn(async move {
            let status = loop {
                tokio::select! {
                    biased;
                    () = stop.cancelled() => return,
                    () = tokio::time::sleep(TURN_POLL) => {}
                }
                let Some(supervisor) = me.upgrade() else {
                    return;
                };
                let Ok(host) = supervisor.host() else { return };
                match host.turn_runner().turn_status(session).await {
                    Ok(TurnStatus::Running) => {}
                    Ok(status) => break status,
                    Err(error) => {
                        tracing::warn!(%session, %error, "foreign turn status unavailable");
                        break TurnStatus::Idle;
                    }
                }
            };
            let Some(supervisor) = me.upgrade() else {
                return;
            };
            lock(&supervisor.foreign_turns).remove(&session);
            if let Some(team) = supervisor.team_with_member(session) {
                if matches!(status, TurnStatus::Failed(_)) && team.root == session {
                    team.on_lead_turn_failed(session);
                }
                team.on_turn_released(session);
            }
        });
    }

    /// Reserve a team for registration (creating it when absent).
    pub(crate) fn team_for(&self, root: SessionId) -> team::TeamRegistration {
        let mut teams = lock(&self.teams);
        let team = teams
            .entry(root)
            .or_insert_with(|| self.new_team(root))
            .clone();
        team::TeamRegistration::new(team)
    }

    fn new_team(&self, root: SessionId) -> Arc<Team> {
        let root_driver = {
            let mut drivers = lock(&self.root_drivers);
            let entry = drivers.entry(root).or_default();
            entry.upgrade().unwrap_or_else(|| {
                let active = Arc::new(RootDriver {
                    runs: AtomicUsize::new(0),
                    autonomous: AtomicBool::new(true),
                });
                *entry = Arc::downgrade(&active);
                active
            })
        };
        let (events, receiver) = tokio::sync::mpsc::unbounded_channel();
        let team = Arc::new(Team::new(
            root,
            self.me.clone(),
            root_driver,
            self.tasks.clone(),
            events,
        ));
        self.tasks.spawn(Arc::clone(&team).run_events(receiver));
        team.install_main();
        // Publish `false` at once: the host then trusts this team's signal.
        self.signal_wake(root);
        let initial = team.clone();
        self.tasks
            .spawn(async move { initial.publish_mark().await });
        team
    }

    pub(crate) fn retire_team(&self, team: &Team) {
        let mut teams = lock(&self.teams);
        if !teams
            .get(&team.root)
            .is_some_and(|current| std::ptr::eq(current.as_ref(), team))
        {
            return;
        }
        let mut state = team.lock();
        if state.phase.killed()
            || state.busy != 0
            || state.registrations != 0
            || !state.routing_mail.is_empty()
            || state.queued_wakes != 0
            || self.turn_active(team.root)
            || state
                .slots
                .values()
                .any(|slot| !slot.is_main || slot.has_work() || slot.report.is_some())
        {
            return;
        }
        state.mirror.mark_dirty();
        teams.remove(&team.root);
        for (session, slot) in &mut state.slots {
            let _ = slot.request_end(team, *session, Ending::Shutdown(FinishCause::Shutdown));
        }
        team.cancel.cancel();
        drop(state);
        drop(teams);
        team.notify_waiters();
    }

    /// Hold sole ownership of root continuations until the guard drops.
    ///
    /// # Errors
    /// Lineage read failures.
    pub async fn root_driver_activity(
        &self,
        session: SessionId,
    ) -> Result<RootDriverActivity, HostError> {
        let host = self.host()?;
        let (root, _) = lineage(host.as_ref(), session).await?;
        let team = self.team_for(root);
        {
            let mut state = team.lock();
            if state.root_driver.runs.load(Ordering::Acquire) == 0 && !self.turn_active(root) {
                state.root_driver.autonomous.store(false, Ordering::Release);
            }
            state.root_driver.runs.fetch_add(1, Ordering::AcqRel);
            // The driver blocks the lead's wake-ups.
            state.touch();
        }
        Ok(RootDriverActivity(team))
    }

    /// Open a root-driver lease for the bundle API; release it with
    /// [`Self::end_root_activity`].
    ///
    /// # Errors
    /// As [`Self::root_driver_activity`].
    pub async fn begin_root_activity(&self, session: SessionId) -> Result<String, HostError> {
        let activity = self.root_driver_activity(session).await?;
        let id = uuid::Uuid::now_v7().to_string();
        lock(&self.leases).insert(id.clone(), activity);
        Ok(id)
    }

    /// Release a root-driver lease; `false` when `id` is unknown.
    pub fn end_root_activity(&self, id: &str) -> bool {
        lock(&self.leases).remove(id).is_some()
    }

    /// Whether the team root `root` has an active root driver.
    #[must_use]
    pub fn root_driver_active(&self, root: SessionId) -> bool {
        lock(&self.root_drivers)
            .get(&root)
            .and_then(Weak::upgrade)
            .is_some_and(|driver| driver.runs.load(Ordering::Acquire) != 0)
    }

    /// Handles of `root` that Workflow released.
    #[must_use]
    pub fn released(&self, root: SessionId) -> Vec<String> {
        lock(&self.released).get(&root).cloned().unwrap_or_default()
    }

    /// Workflow finished with the parked member `handle` of `root`.
    pub fn release_member(&self, root: SessionId, handle: &str) {
        self.set_released(root, handle, true);
    }

    pub(crate) fn set_released(&self, root: SessionId, handle: &str, released: bool) {
        let mut map = lock(&self.released);
        let handles = map.entry(root).or_default();
        handles.retain(|known| known != handle);
        if released {
            handles.push(handle.to_owned());
        }
    }

    /// Number of in-memory member episodes.
    #[must_use]
    pub fn episode_count(&self) -> usize {
        lock(&self.episodes).len()
    }

    /// Whether the slot of `session` has work in flight; `None` when this
    /// process tracks no such slot.
    #[must_use]
    pub fn member_busy(&self, root: SessionId, session: SessionId) -> Option<bool> {
        let team = self
            .team_with_member(session)
            .filter(|team| team.root == root)?;
        let state = team.lock();
        let slot = state.slots.get(&session)?;
        Some(
            slot.status == team::SlotStatus::Busy
                || slot.has_work()
                || slot.report.is_some()
                || slot.ending.is_some()
                || self.turn_active(session),
        )
    }

    /// Whether the user stopped `session`'s slot.
    #[must_use]
    pub fn member_stopped_by_user(&self, session: SessionId) -> bool {
        self.team_with_member(session).is_some_and(|team| {
            team.lock()
                .slots
                .get(&session)
                .is_some_and(|slot| slot.user_stopped)
        })
    }

    /// The live claim of `member`'s episode.
    #[must_use]
    pub fn member_claim(&self, member: SessionId) -> Option<ActorClaim> {
        self.team_with_member(member)?
            .lock()
            .slots
            .get(&member)?
            .claim()
    }

    /// The team `session` leads or belongs to.
    fn team_of(&self, session: SessionId) -> Option<Arc<Team>> {
        self.team(session)
            .or_else(|| self.team_with_member(session))
    }

    /// The user stopped `session`'s turn (`turn.stop`): stop its slot and
    /// every slot below it; returns the stopped sessions.
    pub async fn stop_for_user(&self, session: SessionId) -> Vec<SessionId> {
        let stopped = self
            .team_of(session)
            .map(|team| team.stop_for_user(session))
            .unwrap_or_default();
        self.publish_user_stops(session).await;
        stopped
    }

    /// The user acted on `session` again: lift the stop below it.
    pub async fn resume_for_user(&self, session: SessionId) {
        if let Some(team) = self.team_of(session) {
            team.resume_for_user(session);
        }
        self.publish_user_stops(session).await;
    }

    /// Publish `(hya/multi-agent, root, "user_stopped")` for `session`'s team.
    async fn publish_user_stops(&self, session: SessionId) {
        let (Ok(host), Some(team)) = (self.host(), self.team_of(session)) else {
            return;
        };
        let mut handles: Vec<String> = team
            .lock()
            .slots
            .values()
            .filter(|slot| slot.user_stopped)
            .map(|slot| slot.handle.clone())
            .collect();
        handles.sort();
        if let Err(error) = host
            .bundle_storage()
            .set_transient_state(
                crate::model::BUNDLE_ID,
                team.root,
                crate::contract::USER_STOPPED_KEY,
                Some(serde_json::json!(handles)),
            )
            .await
        {
            tracing::warn!(root = %team.root, %error, "user-stopped handles not published");
        }
    }

    pub(crate) fn forget_wait_stalls(&self, session: SessionId) {
        lock(&self.wait_stalls)
            .retain(|(caller, member), _| *caller != session && *member != session);
        lock(&self.wait_acks).retain(|(caller, _), _| *caller != session);
    }

    /// Whether this episode's stopped turn was already reported to `caller`.
    #[must_use]
    pub fn wait_stall_reported(
        &self,
        caller: SessionId,
        claim: ActorClaim,
        last_answer: Option<MessageId>,
    ) -> bool {
        lock(&self.wait_stalls)
            .get(&(caller, claim.actor_id))
            .is_some_and(|stall| stall.claim == claim && stall.last_answer == last_answer)
    }

    /// Record a stall only while its episode still owns the member.
    pub fn record_wait_stall(
        &self,
        caller: SessionId,
        claim: ActorClaim,
        last_answer: Option<MessageId>,
    ) {
        if self.member_claim(claim.actor_id) == Some(claim) {
            lock(&self.wait_stalls)
                .insert((caller, claim.actor_id), WaitStall { claim, last_answer });
        }
    }

    /// Mail consumed in-turn by `session` as of `mark` (the team's work
    /// counter then): no synthesis wake replays it.
    pub fn on_mail_consumed(&self, session: SessionId, mark: u64) {
        if let Some(team) = self.team_with_member(session) {
            team.on_mail_consumed(session, mark);
        }
    }

    /// The team's work counter for `session`, published as `mail_mark`.
    #[must_use]
    pub fn mail_mark(&self, session: SessionId) -> Option<u64> {
        self.team_with_member(session)
            .map(|team| team.lock().work_seq)
    }
}

/// `(root, depth)` of `session`.
///
/// # Errors
/// Store failures.
pub async fn lineage(
    host: &dyn HostRuntime,
    session: SessionId,
) -> Result<(SessionId, u32), HostError> {
    let mut current = session;
    let mut depth = 0u32;
    for _ in 0..64 {
        let Some(meta) = host.session_store().session_metadata(current).await? else {
            return Err(HostError::NotFound(format!("session not found: {current}")));
        };
        match meta.parent {
            Some(parent) if parent != current => {
                current = parent;
                depth += 1;
            }
            _ => break,
        }
    }
    Ok((current, depth))
}

/// The team handle of `session` (`main` for the root).
///
/// # Errors
/// [`HostError::InvalidInput`] when `session` is not on the team roster.
pub fn handle_in(
    team: &TeamState,
    root: SessionId,
    session: SessionId,
) -> Result<String, HostError> {
    team.handle_of(root, session).ok_or_else(|| {
        HostError::InvalidInput(
            "this agent has no team handle; it must be spawned as a team member".into(),
        )
    })
}

pub(crate) fn is_root_handle(handle: &str) -> bool {
    handle == scope::ROOT_HANDLE
}
