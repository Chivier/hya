//! Message / Part tagged unions, finish classifications, and token counters.

use serde::{Deserialize, Serialize};

use crate::domain::ids::{MessageId, PartId, ToolCallId};
use crate::domain::model::{AgentName, ModelRef, ToolName};

/// Speaker role of a transcript message.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// User content.
    User,
    /// Assistant output.
    Assistant,
    /// System/summary/compact content.
    System,
}

/// Why a message or provider step ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    /// Normal completion.
    Stop,
    /// Model requested tools.
    ToolCalls,
    /// Output length limit.
    Length,
    /// Cancelled.
    Cancelled,
    /// Hard provider/tool failure.
    Error,
    /// The model refused to answer.
    Refusal,
}

/// Why an assistant message was ended by the harness rather than the model.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishCause {
    /// User stopped the turn.
    UserCancel,
    /// Graceful process shutdown.
    Shutdown,
    /// Team lead's turn failed.
    LeaderFailed,
    /// Startup crash recovery.
    Interrupted,
    /// Model provider failure.
    ProviderError,
    /// Archived mid-turn.
    Archived,
    /// Unknown forward-compat cause.
    #[serde(other)]
    Other,
}

/// Why a provider call was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsagePurpose {
    /// Assistant turn round.
    Turn,
    /// Session title generation.
    Title,
    /// Summarizer / compaction / handoff call.
    Compaction,
    /// Forward-compat unknown purpose.
    #[serde(other)]
    Other,
}

/// Lifecycle of a tool call: pending -> running -> completed | error.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum ToolPartState {
    /// Arguments not yet complete.
    Pending {
        /// Partial or null input JSON.
        input: serde_json::Value,
    },
    /// Executing or queued.
    Running {
        /// Full input JSON.
        input: serde_json::Value,
    },
    /// Completed successfully.
    Completed {
        /// Executed input.
        input: serde_json::Value,
        /// Output JSON.
        output: serde_json::Value,
        /// Wall time in ms.
        time_ms: u64,
    },
    /// Failed, denied, or blocked.
    Error {
        /// Associated input.
        input: serde_json::Value,
        /// Error message.
        message: String,
        /// Optional structured payload.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<serde_json::Value>,
    },
}

/// One content part of a model-facing message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Part {
    /// Plain text segment.
    Text {
        /// Part id.
        id: PartId,
        /// Full text.
        text: String,
    },
    /// Provider reasoning text.
    Reasoning {
        /// Part id.
        id: PartId,
        /// Reasoning text.
        text: String,
        /// Opaque provider state.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_data: Option<serde_json::Value>,
    },
    /// Media attachment for provider requests.
    Media {
        /// Part id.
        id: PartId,
        /// MIME type.
        media_type: String,
        /// Payload (URI or data).
        data: String,
        /// Optional original filename.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
    },
    /// Tool call with streaming state.
    Tool {
        /// Part id.
        id: PartId,
        /// Tool call correlation id.
        call_id: ToolCallId,
        /// Canonical tool name.
        name: ToolName,
        /// Current state.
        state: ToolPartState,
        /// Opaque provider metadata.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_data: Option<serde_json::Value>,
    },
}

/// A full model-facing message value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    /// User message.
    User {
        /// Message id.
        id: MessageId,
        /// Content parts.
        parts: Vec<Part>,
    },
    /// Assistant message.
    Assistant {
        /// Message id.
        id: MessageId,
        /// Agent name.
        agent: AgentName,
        /// Model route.
        model: ModelRef,
        /// Content parts.
        parts: Vec<Part>,
        /// Part index where the last step starts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_step_start: Option<usize>,
        /// Latest provider round usage for the active context.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_round: Option<TokenUsage>,
        /// Terminal finish reason.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        finish: Option<FinishReason>,
        /// Aggregated usage.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens: Option<TokenUsage>,
    },
    /// System message.
    System {
        /// Message id.
        id: MessageId,
        /// System content.
        content: String,
    },
}

pub_struct! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
    TokenUsage {
        #[serde(default, alias = "prompt")] input: u64,
        #[serde(default, alias = "completion")] output: u64,
        #[serde(default)] reasoning: u64,
        #[serde(default)] cache_read: u64,
        #[serde(default)] cache_write: u64,
        #[serde(default, skip_serializing_if = "is_false")] reasoning_unknown: bool,
    };
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(v: &bool) -> bool {
    !*v
}

impl TokenUsage {
    /// True when every counter is zero.
    #[must_use]
    pub fn is_zero(self) -> bool {
        (self.input | self.output | self.reasoning | self.cache_read | self.cache_write) == 0
    }
    /// Whole prompt size: `input + cache_read + cache_write`.
    #[must_use]
    pub fn prompt(self) -> u64 {
        self.input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }
    /// Take the per-field maximum with another cumulative sample.
    pub fn merge(&mut self, o: Self) {
        self.input = self.input.max(o.input);
        self.output = self.output.max(o.output);
        self.reasoning = self.reasoning.max(o.reasoning);
        self.cache_read = self.cache_read.max(o.cache_read);
        self.cache_write = self.cache_write.max(o.cache_write);
        self.reasoning_unknown |= o.reasoning_unknown;
    }
    /// Saturating sum with another round's usage.
    pub fn add(&mut self, o: Self) {
        self.input = self.input.saturating_add(o.input);
        self.output = self.output.saturating_add(o.output);
        self.reasoning = self.reasoning.saturating_add(o.reasoning);
        self.cache_read = self.cache_read.saturating_add(o.cache_read);
        self.cache_write = self.cache_write.saturating_add(o.cache_write);
        self.reasoning_unknown |= o.reasoning_unknown;
    }
}

impl Message {
    /// Id of this message, whatever its role.
    #[must_use]
    pub const fn id(&self) -> MessageId {
        match self {
            Self::User { id, .. } | Self::Assistant { id, .. } | Self::System { id, .. } => *id,
        }
    }
}
