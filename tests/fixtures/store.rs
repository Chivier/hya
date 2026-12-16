//! Helpers for test arrangements that require successful writes.
//! Pass the session explicitly, including for cross-session and invalid inputs.
use hya_native_v3_wire::domain::{Envelope, Event, EventSeq, SessionId};
use hya_store::store::SessionStore;

pub(crate) trait TestLog {
    async fn append_ok(&self, session: SessionId, event: &Event) -> (EventSeq, i64);
    async fn append_batch_ok(&self, session: SessionId, events: Vec<Event>) -> Vec<Envelope>;
}

#[allow(clippy::unwrap_used)]
impl TestLog for SessionStore {
    async fn append_ok(&self, session: SessionId, event: &Event) -> (EventSeq, i64) {
        self.append_event(session, event).await.unwrap()
    }

    async fn append_batch_ok(&self, session: SessionId, events: Vec<Event>) -> Vec<Envelope> {
        self.append_events(session, events).await.unwrap()
    }
}
