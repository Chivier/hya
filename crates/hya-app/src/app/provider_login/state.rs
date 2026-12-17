//! Own sign-in state and serialize transitions with cancellation and host shutdown.
//! Starting an OAuth flow and persisting the result are the caller's responsibility.
use crate::provider::login::LoginWait;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
    time::Instant,
};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};

/// A step the person has to act on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginStep {
    /// Page to open, without secret query parameters.
    pub url: String,
    /// Code to type on that page (device-code flows).
    pub verification_code: Option<String>,
    /// How the flow waits after showing the page.
    pub wait: LoginWait,
    /// Whether the flow wants the page opened right away.
    pub open_browser: bool,
}

/// What a finished sign-in saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginOutcome {
    /// Account id under the provider.
    pub account: u32,
    /// Endpoint the account uses.
    pub endpoint: String,
    /// Models listed right after sign-in.
    pub models: Vec<String>,
}

/// Where a sign-in is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoginPhase {
    /// The flow is working without the person.
    Working,
    /// Past the cancellation point, including catalog discovery and refresh.
    Saving,
    /// The person has to act on the step.
    Waiting(LoginStep),
    /// Signed in.
    Succeeded(LoginOutcome),
    /// Stopped with an error; nothing was saved.
    Failed(String),
    /// Cancelled; nothing was saved.
    Cancelled,
}

impl LoginPhase {
    /// Whether the sign-in has ended.
    pub(super) fn finished(&self) -> bool {
        matches!(self, Self::Succeeded(_) | Self::Failed(_) | Self::Cancelled)
    }
}

/// One sign-in's state as a client reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginSnapshot {
    /// Sign-in id.
    pub id: String,
    /// Provider the account is saved under.
    pub provider: String,
    /// Flow in use.
    pub oauth_type: String,
    /// Grows with every change.
    pub revision: u64,
    /// Where the sign-in is.
    pub phase: LoginPhase,
}

/// A running or finished sign-in.
pub(super) struct Login {
    pub(super) state: watch::Sender<LoginSnapshot>,
    pub(super) answers: mpsc::Sender<BTreeMap<String, String>>,
    pub(super) task: Mutex<Option<JoinHandle<()>>>,
    pub(super) finished_at: Mutex<Option<Instant>>,
}

impl Login {
    /// Replaces the phase and bumps the revision, unless the sign-in has
    /// already ended (a late flow step must not undo a cancel).
    pub(super) fn set(&self, phase: LoginPhase) -> bool {
        let ended = phase.finished();
        let changed = self.state.send_if_modified(|s| {
            if s.phase.finished()
                || (s.phase == LoginPhase::Saving
                    && !matches!(phase, LoginPhase::Succeeded(_) | LoginPhase::Failed(_)))
            {
                return false;
            }
            s.phase = phase;
            s.revision += 1;
            true
        });
        if changed && ended {
            *lock(&self.finished_at) = Some(Instant::now());
        }
        changed
    }
}

/// The server's sign-ins.
#[derive(Default)]
pub struct ProviderLogins {
    pub(super) logins: Mutex<HashMap<String, Arc<Login>>>,
    // An aborted task releases its loopback socket only when Tokio drops its future.
    pub(super) flow: Arc<tokio::sync::Mutex<()>>,
}

impl Drop for ProviderLogins {
    fn drop(&mut self) {
        // Stop waiting for interactive input when the last host goes away.
        // The normal cancellation gate lets an in-progress save finish.
        for login in lock(&self.logins).values() {
            cancel(login);
        }
    }
}

impl std::fmt::Debug for ProviderLogins {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderLogins")
            .field("logins", &lock(&self.logins).len())
            .finish()
    }
}

/// Cancellation and the transition to Saving compete under the same state lock.
pub(super) fn cancel(login: &Login) {
    if login.set(LoginPhase::Cancelled)
        && let Some(task) = lock(&login.task).take()
    {
        task.abort();
    }
}

/// Locks a mutex, recovering the data if a panicking holder poisoned it.
pub(super) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
