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
                Event::ReasoningStart {
                    session,
                    message,
                    part,
                    reason: None,
                },
            ),
            (
                at,
                Event::ReasoningDelta {
                    session,
                    message,
                    part,
                    delta: text.to_string(),
                },
            ),
        ];
        if close {
            events.push((
                at,
                Event::ReasoningEnd {
                    session,
                    message,
                    part,
                    provider_data: None,
                },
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
                Event::ReasoningDelta {
                    session,
                    message,
                    part,
                    delta: delta.to_string(),
                },
            )
        })
    }

    pub(crate) fn text(self, at: Duration, body: &str) -> Vec<(Duration, Event)> {
        let Self { session, message } = self;
        let part = PartId::new();
        vec![
            (
                at,
                Event::TextStart {
                    session,
                    message,
                    part,
                },
            ),
            (
                at,
                Event::TextDelta {
                    session,
                    message,
                    part,
                    delta: body.to_string(),
                },
            ),
            (
                at,
                Event::TextEnd {
                    session,
                    message,
                    part,
                },
            ),
        ]
    }

    pub(crate) fn tool_call(self, start: Duration, requested: Duration) -> Vec<(Duration, Event)> {
        let Self { session, message } = self;
        let (part, call, name) = (PartId::new(), ToolCallId::new(), ToolName::new("read"));
        vec![
            (
                start,
                Event::ToolInputStart {
                    session,
                    message,
                    part,
                    call,
                    name: name.clone(),
                },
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
            Event::MessageFinished {
                session,
                message,
                role: Role::Assistant,
                finish,
                tokens: None,
                cause: None,
            },
        )
    }
}
