//! Common event constructors for replay and persistence tests.
//! Each test binary uses a different subset. Keep non-default metadata in
//! an explicit Event literal at the call site.
#![allow(dead_code)]

use hya_native_v3_wire::domain::{
    AgentName, Envelope, Event, EventSeq, FinishReason, MessageId, ModelRef, PartId, Role,
    SessionId, SessionKind, ToolCallId, ToolName,
};

macro_rules! events {
    ($($name:ident($($field:ident: $ty:ty),*) => $event:ident $( { $($empty:ident),* } )?;)*) => {$(
        pub(crate) fn $name($($field: $ty),*) -> Event {
            Event::$event { $($field,)* $($($empty: None,)*)? }
        }
    )*};
}

events! {
    title(session: SessionId, title: String) => SessionTitled;
    archive(session: SessionId, archived: serde_json::Number) => SessionArchived;
    started(session: SessionId, message: MessageId, role: Role) => MessageStarted { agent, model };
    finished(session: SessionId, message: MessageId, role: Role, finish: FinishReason) => MessageFinished { tokens, cause };
    text_start(session: SessionId, message: MessageId, part: PartId) => TextStart;
    text_delta(session: SessionId, message: MessageId, part: PartId, delta: String) => TextDelta;
    text_replace(session: SessionId, message: MessageId, part: PartId, text: String) => TextReplace;
    text_end(session: SessionId, message: MessageId, part: PartId) => TextEnd;
    part_deleted(session: SessionId, message: MessageId, part: PartId) => PartDeleted;
    step_started(session: SessionId, message: MessageId, step: u32) => StepStarted { view };
    reasoning_start(session: SessionId, message: MessageId, part: PartId, reason: Option<String>) => ReasoningStart;
    reasoning_delta(session: SessionId, message: MessageId, part: PartId, delta: String) => ReasoningDelta;
    reasoning_end(session: SessionId, message: MessageId, part: PartId, provider_data: Option<serde_json::Value>) => ReasoningEnd;
    tool_input_start(session: SessionId, message: MessageId, part: PartId, call: ToolCallId, name: ToolName) => ToolInputStart;
    extension(session: SessionId, bundle: String, kind: String, payload: serde_json::Value) => Extension;
}

pub(crate) fn envelope(seq: EventSeq, ts_millis: i64, event: Event) -> Envelope {
    Envelope {
        seq,
        ts_millis,
        event,
    }
}

pub(crate) fn project_session(
    session: SessionId,
    parent: Option<SessionId>,
    agent: impl Into<AgentName>,
    model: impl Into<ModelRef>,
    workdir: impl Into<String>,
) -> Event {
    Event::SessionCreated {
        session,
        parent,
        agent: agent.into(),
        model: model.into(),
        workdir: workdir.into(),
        project: None,
        kind: SessionKind::Project,
    }
}
