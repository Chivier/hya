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
/// Unified dynamic mount points, topologies, call chains, and effect ceilings.
pub mod bus_mount;
/// Reasoning replay and compacted-context markers.
pub mod context;
/// Token accounting and local token estimator.
pub mod context_tokens;
/// Declared tool effect classes and selectors.
pub mod effects;
/// Canonical streaming `Event` enum and ordered `Envelope`.
pub mod event;
mod file_state;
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
/// File snapshots and the state of a reverted session.
pub mod revert {
    pub use super::file_state::{FileChange, FileChangeRecord, FileRestore, FileState};
    pub use super::projection::RevertProjection;
}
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

pub use bus_mount::{
    CallChainId, CapabilitySpecDecl, EffectCeiling, ExecutionMode, MAX_BUS_HOPS,
    MAX_MOUNT_POINT_BYTES, MountConsumeDecl, MountExportDecl, MountPoint, MountPointError,
    MountTopology, PreparedBundleMounts, ScopeTier, SystemMountKind,
};
pub use event::{CompactionStrategy, Envelope, Event, SessionKind, StepCut};
pub use file_state::{FileChange, FileChangeRecord, FileRestore, FileState};
pub use ids::{
    ActorClaim, ActorEpoch, ConfigGeneration, EventSeq, MemberId, MessageId, OperationId,
    OwnerRunId, PartId, PermissionRequestId, ProjectId, QuestionRequestId, SESSION_FENCE_CLAIMS,
    SessionId, ToolCallId, TurnId,
};
pub use job::{JobEndReason, JobProjection, ResidualProcess};
pub use message::{
    FinishCause, FinishReason, Message, Part, Role, TokenUsage, ToolPartState, UsagePurpose,
};
pub use model::{AgentName, ModelRef, ToolName, ToolSchema};
pub use project::{ProjectChanges, ProjectFileChange, ProjectSessionChange};
pub use projection::{
    MessageError, MessageProjection, PROJECTION_REDUCER_VERSION, PartProjection, Projection,
    ProjectionExtensionState, ProjectionReducer, ProjectionReducerRegistry, RevertProjection,
    SessionArchiveError, SessionProjection, session_archive_event,
};
pub use todo::{TodoItem, TodoStatus};
pub use tool_error::{Action, PermissionError, Resource, ToolError};
pub use usage::{
    CostTotal, MessageUsage, OutputSplit, SessionUsage, UNATTRIBUTED_MODEL, UsageTotals,
};

/// Unix-epoch milliseconds for `Envelope.ts_millis` and DB timestamps.
#[must_use]
pub fn now_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}
