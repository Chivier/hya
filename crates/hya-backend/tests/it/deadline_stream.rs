//! Stream events shared by the collector and engine deadline tests.
//! Each harness drives the paused clock according to its own I/O needs.

use hya_native_v3_wire::domain::{
    Event, FinishReason, MessageId, PartId, Role, SessionId, ToolCallId, ToolName,
};
use std::time::Duration;

/// WrapUp starts 585 s into a 900 s budget, Final at 792 s.
pub(crate) const BUDGET: Duration = Duration::from_secs(900);
pub(crate) const WRAP_UP: Duration = Duration::from_secs(585);
pub(crate) const FINAL: Duration = Duration::from_secs(792);

pub(crate) fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

#[derive(Clone, Copy)]
pub(crate) struct Turn {
    pub(crate) session: SessionId,
    pub(crate) message: MessageId,
}

impl Turn {
    pub(crate) fn new() -> Self {
        Self {
            session: SessionId::new(),
            message: MessageId::new(),
        }
    }

    pub(crate) fn reasoning(
        self,
        at: Duration,
        part: PartId,
        text: &str,
        close: bool,
    ) -> Vec<(Duration, Event)> {
        let Self { session, message } = self;
        let mut events = vec![
            (
                at,
                crate::events::reasoning_start(session, message, part, None),
            ),
            (
                at,
                crate::events::reasoning_delta(session, message, part, text.to_string()),
            ),
        ];
        if close {
            events.push((
                at,
                crate::events::reasoning_end(session, message, part, None),
            ));
        }
        events
    }

    pub(crate) fn think_on(
        self,
        from: Duration,
        part: PartId,
        delta: &'static str,
    ) -> impl Iterator<Item = (Duration, Event)> + Send + 'static {
        let Self { session, message } = self;
        (1..).map(move |n| {
            (
                from + secs(5 * n),
                crate::events::reasoning_delta(session, message, part, delta.to_string()),
            )
        })
    }

    pub(crate) fn text(self, at: Duration, body: &str) -> Vec<(Duration, Event)> {
        let Self { session, message } = self;
        let part = PartId::new();
        vec![
            (at, crate::events::text_start(session, message, part)),
            (
                at,
                crate::events::text_delta(session, message, part, body.to_string()),
            ),
            (at, crate::events::text_end(session, message, part)),
        ]
    }

    pub(crate) fn tool_call(self, start: Duration, requested: Duration) -> Vec<(Duration, Event)> {
        let Self { session, message } = self;
        let (part, call, name) = (PartId::new(), ToolCallId::new(), ToolName::new("read"));
        vec![
            (
                start,
                crate::events::tool_input_start(session, message, part, call, name.clone()),
            ),
            (
                requested,
                Event::ToolCallRequested {
                    session,
                    message,
                    part,
                    call,
                    name,
                    input: serde_json::json!({"path": "a.txt"}),
                    provider_data: None,
                },
            ),
            self.finished(requested, FinishReason::ToolCalls),
        ]
    }

    pub(crate) fn finished(self, at: Duration, finish: FinishReason) -> (Duration, Event) {
        let Self { session, message } = self;
        (
            at,
            crate::events::finished(session, message, Role::Assistant, finish),
        )
    }
}
