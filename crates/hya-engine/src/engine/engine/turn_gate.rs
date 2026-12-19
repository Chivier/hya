use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use hya_domain::domain::{FinishCause, FinishReason, MessageId, SessionId, TurnId};
use std::time::Duration;
use tokio::sync::{Notify, OwnedMutexGuard, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::locks::lock;
use super::scoped_grants::{GrantLifetime, ScopedGrants};
use crate::core_kernel::CoreError;
use crate::engine::{EventBus, SessionActivity, SessionActivityObserver, TurnBinding};
use crate::store::ports::{ProjectionPin, ProjectionRetention};

tokio::task_local! { static HELD_TURNS: Vec<SessionId>; }

pub(super) struct ActiveTurn {
    pub(super) id: u64,
    pub(super) turn_id: TurnId,
    grant_lifetime: GrantLifetime,
    pub(super) cancel: CancellationToken,
    pub(super) cause: Option<FinishCause>,
    pub(super) message: Option<MessageId>,
    /// The public turn id clients name this turn by: its admitted user message.
    pub(super) prompt: Option<MessageId>,
    /// The `clientMessageId` the admission records `prompt` under, published
    /// with it: from then on a steer with this key names the prompt.
    pub(super) key: Option<String>,
    pub(super) answers_prompt: bool,
    pub(super) steering: Option<Arc<super::steering::Steering>>,
    message_lock: Arc<tokio::sync::Mutex<()>>,
    pub(super) binding: Option<TurnBinding>,
    _bundle_work: super::bundle_sessions::BundleWork,
}

#[derive(Default)]
pub(super) struct GateState {
    pub(super) active: HashMap<SessionId, ActiveTurn>,
    outcomes: HashMap<SessionId, (u64, watch::Sender<Option<TurnOutcome>>)>,
    pub(super) draining: Option<FinishCause>,
    /// When each session's latest turn or bundle activity ended, for recent
    /// ones (`SessionEngine::turn_released_at`).
    pub(super) released_at: HashMap<SessionId, Instant>,
    /// Bundle calls on each session in flight (`SessionEngine::note_bundle_activity`).
    pub(super) bundle_calls: HashMap<SessionId, usize>,
}

/// How long [`GateState::released_at`] keeps an entry once it holds many.
const RELEASED_KEEP: Duration = Duration::from_secs(600);
const RELEASED_PRUNE_AT: usize = 1024;

#[derive(Clone)]
pub struct TurnOutcome {
    pub finish: FinishReason,
    pub error_code: String,
    pub error_message: String,
}

impl TurnOutcome {
    pub(crate) fn from_result(r: &Result<FinishReason, CoreError>) -> Self {
        let (finish, error_code, error_message) = match r {
            Ok(f) => (*f, String::new(), String::new()),
            Err(CoreError::Cancelled) => (FinishReason::Cancelled, String::new(), String::new()),
            Err(e) => (
                FinishReason::Error,
                super::turn_failure::error_code(e).to_owned(),
                super::turn_failure::error_text(e),
            ),
        };
        Self {
            finish,
            error_code,
            error_message,
        }
    }
}

pub struct TurnOutcomeWatch {
    gate: Arc<TurnGate>,
    session: SessionId,
    outcomes: Option<watch::Receiver<Option<TurnOutcome>>>,
}

impl TurnOutcomeWatch {
    pub async fn wait_settled(
        &self,
        result: &Result<FinishReason, CoreError>,
    ) -> (u64, TurnOutcome) {
        loop {
            let rel = self.gate.released.notified();
            tokio::pin!(rel);
            rel.as_mut().enable();
            {
                let st = lock(&self.gate.state);
                if !st.active.contains_key(&self.session) {
                    let latest = self.outcomes.as_ref().and_then(|o| {
                        o.has_changed()
                            .ok()
                            .filter(|&c| c)
                            .and_then(|_| o.borrow().clone())
                    });
                    return (
                        st.outcomes[&self.session].0,
                        latest.unwrap_or_else(|| TurnOutcome::from_result(result)),
                    );
                }
            }
            rel.await;
        }
    }

    pub fn still_settled(&self, ep: u64) -> bool {
        let st = lock(&self.gate.state);
        !st.active.contains_key(&self.session) && st.outcomes[&self.session].0 == ep
    }
}

impl Drop for TurnOutcomeWatch {
    fn drop(&mut self) {
        let mut st = lock(&self.gate.state);
        drop(self.outcomes.take());
        if st
            .outcomes
            .get(&self.session)
            .is_some_and(|(_, tx)| tx.receiver_count() == 0)
        {
            st.outcomes.remove(&self.session);
        }
    }
}

pub(crate) struct TurnGate {
    pub(super) jobs: Arc<crate::tool::jobs::JobHub>,
    pub(super) bundle_sessions: Arc<super::bundle_sessions::BundleSessions>,
    pub(super) state: Mutex<GateState>,
    store: Arc<dyn ProjectionRetention>,
    grants: Arc<ScopedGrants>,
    bus: EventBus,
    next_id: AtomicU64,
    pub(super) released: Notify,
}

impl TurnGate {
    pub(crate) fn new(
        store: Arc<dyn ProjectionRetention>,
        grants: Arc<ScopedGrants>,
        bus: EventBus,
    ) -> Self {
        Self {
            jobs: Arc::default(),
            bundle_sessions: Arc::default(),
            state: Mutex::default(),
            store,
            grants,
            bus,
            next_id: AtomicU64::default(),
            released: Notify::new(),
        }
    }

    pub(crate) fn observe_activity(&self, obs: &Arc<SessionActivityObserver>) {
        let st = lock(&self.state);
        self.bus.observe_activity(obs);
        for &s in st.active.keys() {
            obs(SessionActivity::Turn(s, true));
        }
    }

    pub(crate) fn try_acquire(self: &Arc<Self>, s: SessionId) -> Result<TurnLease, CoreError> {
        let mut st = lock(&self.state);
        if st.draining.is_some() {
            return Err(CoreError::Cancelled);
        }
        if st.active.contains_key(&s) {
            return Err(CoreError::TurnAlreadyActive { session: s });
        }
        if self.store.projection_cache_under_pressure() {
            return Err(crate::tool::ToolError::Overloaded(
                "pinned projections reached the cache memory high-water mark".into(),
            )
            .into());
        }
        let _projection_pin = self.store.pin_projection(s);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let turn_id = TurnId::new();
        if let Some((ep, _)) = st.outcomes.get_mut(&s) {
            *ep = ep.wrapping_add(1);
        }
        st.active.insert(
            s,
            ActiveTurn {
                id,
                turn_id,
                grant_lifetime: self.grants.lifetime(s),
                cancel: CancellationToken::new(),
                cause: None,
                message: None,
                prompt: None,
                key: None,
                answers_prompt: false,
                steering: None,
                message_lock: Arc::default(),
                binding: None,
                _bundle_work: self.bundle_sessions.start(s, true),
            },
        );
        self.bus.publish_activity(SessionActivity::Turn(s, true));
        let hold = TurnHold {
            gate: Arc::clone(self),
            session: s,
            id,
            turn_id,
        };
        Ok(TurnLease {
            hold,
            _projection_pin,
        })
    }

    pub(crate) async fn acquire(
        self: &Arc<Self>,
        s: SessionId,
        c: &CancellationToken,
    ) -> Result<Option<TurnLease>, CoreError> {
        if HELD_TURNS.try_with(|h| h.contains(&s)).unwrap_or(false) {
            return Err(CoreError::TurnAlreadyActive { session: s });
        }
        loop {
            let rel = self.released.notified();
            tokio::pin!(rel);
            rel.as_mut().enable();
            match self.try_acquire(s) {
                Ok(l) => return Ok(Some(l)),
                Err(CoreError::TurnAlreadyActive { .. }) => {}
                Err(CoreError::Cancelled) => return Ok(None),
                Err(e) => return Err(e),
            }
            tokio::select! { biased; () = c.cancelled() => return Ok(None), () = &mut rel => {} }
        }
    }

    pub(super) fn grant_turn(
        &self,
        s: SessionId,
        g: &OwnedMutexGuard<()>,
    ) -> Option<(MessageId, Weak<()>)> {
        let st = lock(&self.state);
        let t = st.active.get(&s)?;
        Arc::ptr_eq(&t.message_lock, OwnedMutexGuard::mutex(g))
            .then_some((t.message?, t.grant_lifetime.weak()))
    }

    pub(crate) fn active_sessions(&self) -> Vec<SessionId> {
        lock(&self.state).active.keys().copied().collect()
    }

    pub(crate) async fn message_guard(&self, s: SessionId) -> Option<OwnedMutexGuard<()>> {
        let m = lock(&self.state).active.get(&s)?.message_lock.clone();
        Some(m.lock_owned().await)
    }

    pub(super) fn cancel_where(
        &self,
        s: SessionId,
        cause: FinishCause,
        pred: impl FnOnce(&ActiveTurn) -> bool,
    ) -> bool {
        let tok = {
            let mut st = lock(&self.state);
            let Some(t) = st.active.get_mut(&s).filter(|t| pred(t)) else {
                return false;
            };
            t.cause.get_or_insert(cause);
            t.cancel.clone()
        };
        tok.cancel();
        true
    }

    pub(super) fn begin_drain(&self, cause: FinishCause) -> Vec<SessionId> {
        let (sessions, tokens): (Vec<_>, Vec<_>) = {
            let mut st = lock(&self.state);
            st.draining.get_or_insert(cause);
            st.active
                .iter_mut()
                .map(|(&s, t)| {
                    t.cause.get_or_insert(cause);
                    (s, t.cancel.clone())
                })
                .unzip()
        };
        tokens.iter().for_each(CancellationToken::cancel);
        self.released.notify_waiters();
        sessions
    }

    pub(super) async fn wait_until(
        &self,
        dl: tokio::time::Instant,
        ready: impl Fn(&GateState) -> bool,
    ) -> bool {
        loop {
            let rel = self.released.notified();
            tokio::pin!(rel);
            rel.as_mut().enable();
            if ready(&lock(&self.state)) {
                return true;
            }
            if tokio::time::timeout_at(dl, rel).await.is_err() {
                return ready(&lock(&self.state));
            }
        }
    }

    fn release(&self, s: SessionId, id: u64) {
        {
            let mut st = lock(&self.state);
            if st.active.get(&s).is_none_or(|t| t.id != id) {
                return;
            }
            if let Some(t) = st.active.remove(&s)
                && let Some(inbox) = t.steering
            {
                inbox.close();
            }
            if st.released_at.len() >= RELEASED_PRUNE_AT {
                st.released_at.retain(|_, t| t.elapsed() < RELEASED_KEEP);
            }
            st.released_at.insert(s, Instant::now());
            self.bus.publish_activity(SessionActivity::Turn(s, false));
        }
        self.released.notify_waiters();
    }
}

/// A bundle call on a session that has not returned yet
/// ([`super::SessionEngine::note_bundle_activity`]).
#[must_use = "the call counts only while the guard is held"]
pub struct BundleActivityGuard {
    pub(super) gate: Arc<TurnGate>,
    pub(super) session: SessionId,
}
impl Drop for BundleActivityGuard {
    fn drop(&mut self) {
        {
            let mut st = lock(&self.gate.state);
            if let Some(n) = st.bundle_calls.get_mut(&self.session) {
                *n -= 1;
                if *n == 0 {
                    st.bundle_calls.remove(&self.session);
                }
            }
            // A bundle acts on its calls' outcome: mail it sent wakes the
            // recipient, a turn request that found the session busy is retried.
            st.released_at.insert(self.session, Instant::now());
        }
        self.gate.released.notify_waiters();
    }
}

pub(super) struct TurnHold {
    gate: Arc<TurnGate>,
    session: SessionId,
    id: u64,
    turn_id: TurnId,
}
impl Drop for TurnHold {
    fn drop(&mut self) {
        self.gate.release(self.session, self.id);
        self.gate.jobs.turn_released(self.session);
    }
}

#[must_use = "dropping the lease immediately ends the turn claim"]
pub struct TurnLease {
    hold: TurnHold,
    _projection_pin: ProjectionPin,
}

impl TurnLease {
    pub fn turn_id(&self) -> TurnId {
        self.hold.turn_id
    }

    fn edit(&self, f: impl FnOnce(&mut ActiveTurn)) {
        if let Some(t) = lock(&self.hold.gate.state)
            .active
            .get_mut(&self.hold.session)
            .filter(|t| t.id == self.hold.id)
        {
            f(t);
        }
    }
    pub(crate) fn record_outcome(&self, res: &Result<FinishReason, CoreError>) {
        if let Some((_, tx)) = lock(&self.hold.gate.state).outcomes.get(&self.hold.session) {
            tx.send_replace(Some(TurnOutcome::from_result(res)));
        }
    }
    pub(crate) fn set_message(&self, m: MessageId, ap: bool) {
        self.edit(|t| (t.message, t.answers_prompt) = (Some(m), ap));
    }
    /// Record the turn's public id, the user message it admitted. A steer that
    /// names it is answered as not steerable unless the turn has an inbox.
    pub fn set_prompt(&self, prompt: MessageId) {
        self.edit(|t| t.prompt = Some(prompt));
    }
    /// [`Self::set_prompt`] for a prompt its admission records under `key`.
    pub(super) fn set_keyed_prompt(&self, prompt: MessageId, key: Option<String>) {
        self.edit(|t| (t.prompt, t.key) = (Some(prompt), key));
    }
    pub(crate) fn set_binding(&self, b: TurnBinding) {
        self.edit(|t| t.binding = Some(b));
    }
    pub(super) fn enable_steering(&self, prompt: MessageId) {
        self.edit(|t| {
            t.steering
                .get_or_insert_with(|| Arc::new(super::steering::Steering::new(prompt)));
        });
    }
    pub(super) fn steering(&self) -> Option<Arc<super::steering::Steering>> {
        let mut result = None;
        self.edit(|t| result = t.steering.clone());
        result
    }
    pub(super) fn current_message(&self) -> Option<MessageId> {
        let mut result = None;
        self.edit(|t| result = t.message);
        result
    }
    pub(crate) fn session(&self) -> SessionId {
        self.hold.session
    }
    pub(crate) fn bind_cancel(&self, caller: &CancellationToken) -> CancellationToken {
        let tok = caller.child_token();
        let mut fire = false;
        {
            let mut st = lock(&self.hold.gate.state);
            let dr = st.draining;
            if let Some(t) = st
                .active
                .get_mut(&self.hold.session)
                .filter(|t| t.id == self.hold.id)
            {
                if let Some(c) = dr {
                    t.cause.get_or_insert(c);
                }
                fire = t.cancel.is_cancelled() || t.cause.is_some() || dr.is_some();
                t.cancel = tok.clone();
            }
        }
        if fire {
            tok.cancel();
        }
        tok
    }
}

impl fmt::Debug for TurnLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TurnLease")
            .field("session", &self.hold.session)
            .finish_non_exhaustive()
    }
}

pub(crate) async fn scope_held_turn<F: std::future::Future>(s: SessionId, fut: F) -> F::Output {
    let mut held = HELD_TURNS.try_with(Clone::clone).unwrap_or_default();
    held.push(s);
    HELD_TURNS.scope(held, fut).await
}
pub(super) fn held_session() -> Option<SessionId> {
    HELD_TURNS.try_with(|h| h.last().copied()).ok().flatten()
}

impl TurnGate {
    pub(super) fn watch(self: &Arc<Self>, s: SessionId) -> TurnOutcomeWatch {
        let rx = lock(&self.state)
            .outcomes
            .entry(s)
            .or_insert_with(|| (0, watch::channel(None).0))
            .1
            .subscribe();
        TurnOutcomeWatch {
            gate: self.clone(),
            session: s,
            outcomes: Some(rx),
        }
    }
}
