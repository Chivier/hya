//! Helpers for test arrangements that require successful writes.
//! Pass the session explicitly, including for cross-session and invalid inputs.
use hya_domain::domain::{Envelope, Event, EventSeq, SessionId};
use hya_session::store::ports::EventWriter;

pub(crate) trait TestLog {
    async fn append_ok(&self, session: SessionId, event: &Event) -> (EventSeq, i64);
    async fn append_batch_ok(&self, session: SessionId, events: Vec<Event>) -> Vec<Envelope>;
}

#[allow(clippy::unwrap_used)]
impl<T: EventWriter + ?Sized> TestLog for T {
    async fn append_ok(&self, session: SessionId, event: &Event) -> (EventSeq, i64) {
        self.append_event(session, event).await.unwrap()
    }

    async fn append_batch_ok(&self, session: SessionId, events: Vec<Event>) -> Vec<Envelope> {
        self.append_events(session, events).await.unwrap()
    }
}
