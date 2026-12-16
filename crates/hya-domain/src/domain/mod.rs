//! Domain model shared by the host and the ABI v3 bundle SDK.

macro_rules! event_enum {
    ($(#[$meta:meta])* $name:ident {
        $($(#[$vm:meta])* $v:ident { $($(#[$fm:meta])* $f:ident : $t:ty),* $(,)? }),* $(,)?
    } raw {
        $($(#[$rm:meta])* $rv:ident { $($(#[$rfm:meta])* $rf:ident : $rt:ty),* $(,)? }),* $(,)?
    }) => {
        #[doc = concat!("Canonical streaming `", stringify!($name), "` enum.")]
        $(#[$meta])*
        pub enum $name {
            $(#[doc = concat!("Event `", stringify!($v), "`.")] $(#[$vm])* $v {
                /// Session id.
                session: SessionId,
                $(#[doc = concat!("Field `", stringify!($f), "`.")] $(#[$fm])* $f: $t,)*
            },)*
            $(#[doc = concat!("Event `", stringify!($rv), "`.")] $(#[$rm])* $rv {
                $(#[doc = concat!("Field `", stringify!($rf), "`.")] $(#[$rfm])* $rf: $rt,)*
            },)*
        }
        impl $name {
            /// The session this event belongs to, if any.
            #[must_use]
            pub fn session(&self) -> Option<SessionId> {
                match self {
                    $(Self::$v { session, .. } => Some(*session),)*
                    Self::Error { session, .. } => *session,
                    Self::Extension { session, .. } => Some(*session),
                }
            }
        }
    };
}

/// Prepared bundle data exchanged between host and native bundles.
pub mod bundle;
/// Reasoning replay and compacted-context markers.
pub mod context;
/// Token accounting and local token estimator.
pub mod context_tokens;
/// Declared tool effect classes and selectors.
pub mod effects;
/// Canonical streaming `Event` enum and ordered `Envelope`.
pub mod event;
/// Tool hook matchers and modes.
pub mod hook_matcher;
/// Strong id newtypes.
pub mod ids;
/// Background shell jobs started by the core `bash` tool.
pub mod job;
/// Model-facing `Message` / `Part` / finish and usage value types.
pub mod message;
/// Agent, model, and tool name newtypes plus `ToolSchema`.
pub mod model;
/// Durable permission audit payloads.
pub mod permission;
/// Recent activity of a Project's sessions (`ProjectChanges`).
pub mod project;
/// Idempotent event-log reducer (`Projection`).
pub mod projection;
/// File snapshot and revert value types.
pub mod revert;
/// Default session titles.
pub mod title;
/// Session todo rows.
pub mod todo;
/// Wire types for token accounting.
pub mod tokens;
/// Shared tool and permission errors.
pub mod tool_error;
/// Session-level billed-usage fold.
pub mod usage;

pub use event::{CompactionStrategy, Envelope, Event, SessionKind, StepCut};
pub use ids::{
    ActorClaim, ActorEpoch, ConfigGeneration, EventSeq, MemberId, MessageId, OperationId,
    OwnerRunId, PartId, PermissionRequestId, ProjectId, QuestionRequestId, SESSION_FENCE_CLAIMS,
    SessionId, ToolCallId, TurnId,
};
pub use job::{JobEndReason, JobProjection};
pub use message::{
    FinishCause, FinishReason, Message, Part, Role, TokenUsage, ToolPartState, UsagePurpose,
};
pub use model::{AgentName, ModelRef, ToolName, ToolSchema};
pub use project::{ProjectChanges, ProjectFileChange, ProjectSessionChange};
pub use projection::{
    MessageError, MessageProjection, PROJECTION_REDUCER_VERSION, PartProjection, Projection,
    ProjectionReducer, ProjectionReducerRegistry, SessionArchiveError, SessionProjection,
    session_archive_event,
};
pub use revert::{FileChange, FileChangeRecord, FileRestore, FileState, RevertProjection};
pub use todo::{TodoItem, TodoStatus};
pub use tool_error::{Action, PermissionError, Resource, ToolError};
pub use usage::{
    CostTotal, MessageUsage, OutputSplit, SessionUsage, UNATTRIBUTED_MODEL, UsageTotals,
};

/// Targeted state access for host projection reducers.
pub trait ProjectionExtensionState {
    /// Update one bundle's state.
    fn update_bundle(
        &mut self,
        bundle: &str,
        update: &mut dyn FnMut(std::collections::btree_map::Entry<'_, String, serde_json::Value>),
    );
    /// Replace tool eviction notices in newest-message order.
    fn replace_tool_outputs(&mut self, outputs: Vec<(PartId, String)>);
}

/// Unix-epoch milliseconds for `Envelope.ts_millis` and DB timestamps.
#[must_use]
pub fn now_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}
