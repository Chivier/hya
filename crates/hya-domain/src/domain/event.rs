//! Canonical streaming `Event` and ordered `Envelope`.

use serde::{Deserialize, Serialize};

use crate::domain::file_state::{FileChange, FileRestore};
use crate::domain::ids::{
    ConfigGeneration, EventSeq, MessageId, PartId, ProjectId, SessionId, ToolCallId,
};
use crate::domain::job::{JobEndReason, ResidualProcess};
use crate::domain::message::{
    FinishCause, FinishReason, Role, TokenUsage, ToolPartState, UsagePurpose,
};
use crate::domain::model::{AgentName, ModelRef, ToolName};
use crate::domain::permission::{
    PermissionBatch, PermissionGrant, PermissionRevocation, ToolAuthorization,
};

str_enum! {
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    SessionKind { #[default] Project => "project", Temporary => "temporary" };

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    CompactionStrategy {
        Native => "native", LocalSummarizer => "local_summarizer",
        SnapCompact => "snap_compact", Handoff => "handoff",
        #[default] Rewrite => "rewrite",
    };
}

pub_struct! {
    #[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
    ViewRef { cut: EventSeq, request_sha256: String };

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
    StepCut { through_part: PartId, kept_head: MessageId };

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    FileStamp { path: String, mtime_ns: Option<i64>, size: Option<u64> };

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    Envelope { seq: EventSeq, ts_millis: i64, event: Event };
}

fn default_step_finish_reason() -> FinishReason {
    FinishReason::Stop
}

event_enum! {
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    Event {
        SessionCreated {
            parent: Option<SessionId>, agent: AgentName, model: ModelRef, workdir: String,
            #[serde(default)] project: Option<ProjectId>, #[serde(default)] kind: SessionKind,
        },
        InitialContextRecorded { text: String },
        InitialContextInvalidated {},
        SessionAgentModelOverrideSet { agent: AgentName, model: Option<ModelRef> },
        SessionPermissionModeSet { mode: String },
        SessionTitled { title: String },
        SessionMetadataSet { metadata: serde_json::Value },
        SessionInstructionsSet { text: Option<String> },
        InteractionStarterRecorded { bundle: String },
        SessionArchived { archived: serde_json::Number },
        SessionUnarchived {},
        SessionEphemeralSet { ephemeral: bool },
        SessionRootsSet { roots: Vec<String> },
        AgentSwitched { agent: AgentName },
        ModelSwitched { model: ModelRef },
        ModelCleared {},
        CommandExecuted { command: String, arguments: String, message: MessageId },
        MessageStarted {
            message: MessageId, role: Role,
            #[serde(default, skip_serializing_if = "Option::is_none")] agent: Option<AgentName>,
            #[serde(default, skip_serializing_if = "Option::is_none")] model: Option<ModelRef>,
        },
        TurnBindingRecorded {
            message: MessageId, generation: ConfigGeneration,
            #[serde(default)] system_sha256: String, #[serde(default)] tools_sha256: String,
        },
        UserPromptContextRecorded {
            message: MessageId, files: Vec<serde_json::Value>, agents: Vec<serde_json::Value>,
        },
        MessageFinished {
            message: MessageId, role: Role, finish: FinishReason,
            #[serde(default, skip_serializing_if = "Option::is_none")] tokens: Option<TokenUsage>,
            #[serde(default, skip_serializing_if = "Option::is_none")] cause: Option<FinishCause>,
        },
        PartDeleted { message: MessageId, part: PartId },
        StepStarted {
            message: MessageId, step: u32,
            #[serde(default, skip_serializing_if = "Option::is_none")] view: Option<ViewRef>,
        },
        StepFinished {
            message: MessageId, step: u32,
            #[serde(default = "default_step_finish_reason")] finish: FinishReason,
            #[serde(default, skip_serializing_if = "Option::is_none")] error: Option<String>,
        },
        PermissionBatchDecided {
            message: MessageId, #[serde(flatten)] batch: Box<PermissionBatch>,
        },
        PermissionGrantIssued { grant: PermissionGrant },
        PermissionGrantBudgetChanged { id: String, budget: u32 },
        PermissionGrantRevoked { grant: PermissionGrant, reason: PermissionRevocation },
        TextStart { message: MessageId, part: PartId },
        TextDelta { message: MessageId, part: PartId, delta: String },
        TextReplace { message: MessageId, part: PartId, text: String },
        TextEnd { message: MessageId, part: PartId },
        ReasoningStart {
            message: MessageId, part: PartId,
            #[serde(default, skip_serializing_if = "Option::is_none")] reason: Option<String>,
        },
        ReasoningDelta { message: MessageId, part: PartId, delta: String },
        ReasoningEnd {
            message: MessageId, part: PartId,
            #[serde(default, skip_serializing_if = "Option::is_none")] provider_data: Option<serde_json::Value>,
        },
        ReasoningReplace { message: MessageId, part: PartId, text: String },
        ToolInputStart { message: MessageId, part: PartId, call: ToolCallId, name: ToolName },
        ToolInputDelta { message: MessageId, part: PartId, call: ToolCallId, name: ToolName, delta: String },
        ToolCallRequested {
            message: MessageId, part: PartId, call: ToolCallId, name: ToolName,
            input: serde_json::Value,
            #[serde(default, skip_serializing_if = "Option::is_none")] provider_data: Option<serde_json::Value>,
        },
        ToolResult {
            message: MessageId, part: PartId, call: ToolCallId,
            output: serde_json::Value, time_ms: u64,
            #[serde(default, skip_serializing_if = "Option::is_none")] authorization: Option<Box<ToolAuthorization>>,
        },
        ToolError {
            message: MessageId, part: PartId, call: ToolCallId, message_text: String,
            #[serde(default, skip_serializing_if = "Option::is_none")] value: Option<serde_json::Value>,
            #[serde(default, skip_serializing_if = "Option::is_none")] authorization: Option<Box<ToolAuthorization>>,
        },
        ToolPartUpdated { message: MessageId, part: PartId, state: ToolPartState },
        ContextCompacted {
            message: MessageId, strategy: CompactionStrategy,
            from_message: MessageId, to_message: MessageId, folded_count: u32,
            input_tokens_est: u64, threshold: u64,
            #[serde(default, skip_serializing_if = "Option::is_none")] step_cut: Option<StepCut>,
        },
        SessionForked {
            source: SessionId,
            #[serde(default, skip_serializing_if = "Option::is_none")] before_message: Option<MessageId>,
        },
        UsageRecorded {
            #[serde(default, skip_serializing_if = "Option::is_none")] message: Option<MessageId>,
            #[serde(default, skip_serializing_if = "Option::is_none")] step: Option<u32>,
            model: ModelRef, purpose: UsagePurpose, tokens: TokenUsage,
            /// USD cost of the call at recording time, if priced.
            #[serde(default, skip_serializing_if = "Option::is_none")] cost: Option<f64>,
        },
        TodosUpdated { todos: Vec<crate::domain::TodoItem> },
        FilesChanged {
            message: MessageId,
            #[serde(default, skip_serializing_if = "Option::is_none")] call: Option<ToolCallId>,
            files: Vec<FileChange>,
        },
        FilesObserved { external: bool, files: Vec<FileStamp> },
        JobStarted {
            id: String, command: String, cwd: String, pgid: u32, output_path: String,
            #[serde(default, skip_serializing_if = "Option::is_none")] call: Option<ToolCallId>,
            #[serde(default, skip_serializing_if = "std::ops::Not::not")] tty: bool,
            #[serde(default, skip_serializing_if = "std::ops::Not::not")] service: bool,
            #[serde(default, skip_serializing_if = "Option::is_none")] notify: Option<String>,
        },
        JobFinished {
            id: String,
            #[serde(default, skip_serializing_if = "Option::is_none")] exit_code: Option<i32>,
            reason: JobEndReason,
            #[serde(default, skip_serializing_if = "Option::is_none")] signal: Option<i32>,
            #[serde(default, skip_serializing_if = "std::ops::Not::not")] oom_killed: bool,
            #[serde(default, skip_serializing_if = "Vec::is_empty")] residual_processes: Vec<ResidualProcess>,
        },
        JobNotified { id: String },
        SessionReverted {
            message: MessageId,
            #[serde(default, skip_serializing_if = "Vec::is_empty")] files: Vec<FileRestore>,
        },
        SessionUnreverted {
            #[serde(default, skip_serializing_if = "Vec::is_empty")] files: Vec<FileRestore>,
        },
    } raw {
        Error {
            session: Option<SessionId>, code: String, message: String,
            #[serde(default, skip_serializing_if = "Option::is_none")] failed_message: Option<MessageId>,
        },
        Extension {
            session: SessionId, bundle: String, kind: String, payload: serde_json::Value,
        },
    }
}
