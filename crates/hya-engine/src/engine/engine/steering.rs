//! A lease-local inbox, not a second transcript. Receipt publication follows the
//! atomic segment/user-message commit; replay is the authority for retries.
use super::locks::lock;
use crate::core_kernel::CoreError;
use crate::engine::attachments::PromptAttachment;
use hya_domain::domain::{Event, MessageId, SessionId};
use serde_json::Value;
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;

pub(super) const BUNDLE: &str = "hya.steer";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SteerOutcome {
    Injected { turn: MessageId, message: MessageId },
    NoActiveTurn,
    TurnMismatch,
    NotSteerable,
}

pub(super) type Receipt = Result<SteerOutcome, CoreError>;
pub(super) struct Input {
    pub(super) message: MessageId,
    pub(super) client: Option<String>,
    pub(super) digest: String,
    pub(super) text: String,
    pub(super) attachments: Vec<PromptAttachment>,
    pub(super) replies: Vec<oneshot::Sender<Receipt>>,
}

#[derive(Default)]
pub(super) struct State {
    pub(super) preempt: CancellationToken,
    pub(super) inputs: Vec<Input>,
    pub(super) running: usize,
    pub(super) notices: Vec<(String, String)>,
    pub(super) closed: bool,
}

pub(super) struct Steering {
    pub(super) turn: MessageId,
    // Serialize submissions with the segment commit, never with a tool or model.
    pub(super) writer: tokio::sync::Mutex<()>,
    pub(super) state: Mutex<State>,
    pub(super) changed: Notify,
}

pub(super) fn event(session: SessionId, kind: &str, payload: Value) -> Event {
    Event::Extension {
        session,
        bundle: BUNDLE.into(),
        kind: kind.into(),
        payload,
    }
}

pub(super) struct Detached {
    inbox: Arc<Steering>,
    id: String,
    finished: bool,
}

impl Detached {
    pub(super) fn publish(&mut self, notice: String) {
        let mut state = lock(&self.inbox.state);
        state.running -= 1;
        state.notices.push((std::mem::take(&mut self.id), notice));
        self.finished = true;
        drop(state);
        self.inbox.changed.notify_one();
    }
}

impl Drop for Detached {
    fn drop(&mut self) {
        if !self.finished {
            self.publish(format!(
                "{} lost: execution owner stopped; do not retry automatically",
                self.id
            ));
        }
    }
}

/// One delivery cut. Calls that arrive after it interrupt the *next* request.
pub(super) struct Delivery {
    pub(super) inputs: Vec<Input>,
    pub(super) notices: Vec<(String, String)>,
}

impl Delivery {
    pub(super) fn acknowledge(self, turn: MessageId, result: Result<(), CoreError>) {
        for input in self.inputs {
            let outcome = result.clone().map(|()| SteerOutcome::Injected {
                turn,
                message: input.message,
            });
            for reply in input.replies {
                let _ = reply.send(outcome.clone());
            }
        }
    }

    /// Stop withdrew the inputs before their commit, as in `Steering::close`.
    pub(super) fn withdraw(self) {
        for reply in self.inputs.into_iter().flat_map(|i| i.replies) {
            let _ = reply.send(Ok(SteerOutcome::NoActiveTurn));
        }
    }
}

impl Steering {
    pub(super) fn new(turn: MessageId) -> Self {
        Self {
            turn,
            writer: tokio::sync::Mutex::new(()),
            state: Mutex::default(),
            changed: Notify::new(),
        }
    }

    pub(super) fn preempt(&self) -> CancellationToken {
        lock(&self.state).preempt.clone()
    }

    pub(super) fn observation_ready(&self) -> bool {
        !lock(&self.state).notices.is_empty()
    }

    pub(super) fn detached(self: &Arc<Self>, id: String) -> Detached {
        lock(&self.state).running += 1;
        Detached {
            inbox: self.clone(),
            id,
            finished: false,
        }
    }

    pub(super) fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        for input in state.inputs.drain(..) {
            for reply in input.replies {
                let _ = reply.send(Ok(SteerOutcome::NoActiveTurn));
            }
        }
    }

    pub(super) fn has_running(&self) -> bool {
        lock(&self.state).running > 0
    }

    /// Close the inbox and wait until every detached execution has reported.
    /// For a turn that ends without another model round to receive notices.
    pub(super) async fn settle(&self) {
        self.close();
        loop {
            let changed = self.changed.notified();
            if lock(&self.state).running == 0 {
                return;
            }
            changed.await;
        }
    }

    /// The writer guard stays with the caller until publication. An idempotent
    /// retry must see either the queued item or its committed receipt, never a gap.
    pub(super) async fn next(
        &self,
        cancel: &CancellationToken,
    ) -> Option<(tokio::sync::MutexGuard<'_, ()>, Delivery)> {
        loop {
            let changed = self.changed.notified();
            let guard = tokio::select! {
                biased;
                () = cancel.cancelled() => return None,
                guard = self.writer.lock() => guard,
            };
            {
                let mut state = lock(&self.state);
                if state.closed || cancel.is_cancelled() {
                    return None;
                }
                if !state.inputs.is_empty() || !state.notices.is_empty() {
                    let batch = Delivery {
                        inputs: std::mem::take(&mut state.inputs),
                        notices: std::mem::take(&mut state.notices),
                    };
                    state.preempt = CancellationToken::new();
                    return Some((guard, batch));
                }
                if state.running == 0 {
                    state.closed = true;
                    return None;
                }
            }
            drop(guard);
            tokio::select! {
                () = cancel.cancelled() => return None,
                () = changed => {}
            }
        }
    }
}
