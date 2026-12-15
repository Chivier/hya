//! Shared tool errors used by the tool plane and native rewrite contract.

use super::{Event, MessageId, PartId, SessionId, ToolCallId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

macro_rules! action_enum {
    ($($var:ident => $name:literal),+ $(,)?) => {
        /// Resource operation category used by permission rules and asks.
        #[derive(Clone, Debug, PartialEq, Eq, Hash)]
        pub enum Action { $(#[doc = concat!("Action `", $name, "`.")] $var,)+ /// Extensible bundle-owned action identifier.
            Custom(String), }
        impl Action {
            /// Construct an action identifier (normalized to lowercase).
            #[must_use]
            pub fn custom(name: impl Into<String>) -> Self {
                let name = name.into().to_ascii_lowercase();
                match name.as_str() { $($name => Self::$var,)+ _ => Self::Custom(name) }
            }
            /// Canonical lowercase wire and saved-grant identifier.
            #[must_use]
            pub fn as_str(&self) -> &str { match self { $(Self::$var => $name,)+ Self::Custom(n) => n.as_str() } }
        }
    };
}
action_enum! {
    Tool => "tool", Read => "read", Edit => "edit", Glob => "glob", Grep => "grep",
    Bash => "bash", Task => "task", Mcp => "mcp", WebFetch => "webfetch",
    WebSearch => "websearch", TodoWrite => "todowrite", Skill => "skill",
    ExternalDirectory => "externaldirectory",
}
impl Serialize for Action {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}
impl<'de> Deserialize<'de> for Action {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        if raw.trim().is_empty() {
            return Err(serde::de::Error::custom(
                "permission action identifier must not be empty",
            ));
        }
        Ok(Self::custom(raw))
    }
}

macro_rules! resource_enum {
    ($($var:ident),+ $(,)?) => {
        /// Object of a resource-level permission check.
        #[derive(Clone, Debug, PartialEq, Eq)]
        pub enum Resource { $(#[doc = concat!("Resource `", stringify!($var), "`.")] $var(String),)+ /// Matches every pattern (`"*"`).
            Any, }
        impl Resource {
            /// Single string used by the `*` wildcard rule matcher.
            #[must_use]
            pub fn pattern(&self) -> String { match self { $(Self::$var(s) => s.clone(),)+ Self::Any => "*".to_string() } }
        }
    };
}
resource_enum!(Tool, Path, Glob, Command, Agent, Url, WebSearch, Skill);

/// Denial or infrastructure failure from the permission plane.
#[derive(Error, Debug)]
pub enum PermissionError {
    /// Explicit deny or user reject.
    #[error(
        "permission denied: {action:?} on {resource:?}{}{}",
        .reason.as_deref().map_or(String::new(), |r| format!(" — {r}")),
        .feedback.as_deref().map_or(String::new(), |f| format!(" — user says: {f}"))
    )]
    Denied {
        /// Refused action.
        action: Action,
        /// Refused resource.
        resource: Resource,
        /// Optional policy explanation.
        reason: Option<String>,
        /// Optional human feedback.
        feedback: Option<String>,
    },
    /// Ask queue closed or dropped before a reply arrived.
    #[error("permission channel unavailable")]
    Unavailable,
}

/// Failure returned from tool execution.
#[derive(Error, Debug)]
pub enum ToolError {
    /// Invalid arguments.
    #[error("input: {0}")]
    Input(String),
    /// Permission denied or unavailable.
    #[error(transparent)]
    Permission(#[from] PermissionError),
    /// I/O failure.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// JSON failure.
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    /// Cooperative cancellation.
    #[error("cancelled")]
    Cancelled,
    /// Transient capacity pressure.
    #[error("overloaded: {0}")]
    Overloaded(String),
    /// Machine-stable control error.
    #[error("{code}: {message}")]
    Coded {
        /// Machine-stable control code.
        code: String,
        /// Bounded diagnostic.
        message: String,
    },
    /// Unknown agent id.
    #[error("UNKNOWN_AGENT_ID: `{agent_id}`")]
    UnknownAgentId {
        /// Requested agent id.
        agent_id: String,
    },
    /// Caller cannot spawn target agent.
    #[error("AGENT_SPAWN_NOT_ALLOWED: `{caller}` cannot spawn `{agent_id}`")]
    AgentSpawnNotAllowed {
        /// Calling agent id.
        caller: String,
        /// Refused target agent id.
        agent_id: String,
    },
    /// Unsupported inline agent overlay field.
    #[error("UNSUPPORTED_INLINE_AGENT_FIELD: `{field}`")]
    UnsupportedInlineAgentField {
        /// Unsupported field name.
        field: &'static str,
    },
    /// A tool-specific diagnostic with recovery information.
    #[error(transparent)]
    Diagnostic(Box<ToolFailure>),
    /// Catch-all message.
    #[error("{0}")]
    Other(String),
}

/// Stable failure categories shared by tools, recovery and the v2 API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    /// Invalid invocation.
    Input,
    /// File or stream access.
    Io,
    /// Authorization or policy.
    Permission,
    /// A precondition no longer holds.
    Conflict,
    /// Tool implementation or process failed.
    Execution,
    /// Deadline expired.
    Timeout,
    /// Transport failure.
    Network,
    /// Capacity or rate limit.
    Overloaded,
    /// Explicitly stopped.
    Cancelled,
    /// The enclosing turn stopped unexpectedly.
    Interrupted,
    /// Engine invariant or infrastructure failure.
    Internal,
    /// No reliable category is known.
    Unknown,
}

/// Structured diagnostic before the host binds the actual tool name.
/// The tool cannot override the call identity through its output or details.
#[derive(Debug, Clone, Error, Serialize)]
#[error("{message}")]
pub struct ToolFailure {
    #[serde(rename = "type")]
    kind: FailureKind,
    code: String,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retryable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    details: Option<Value>,
}

impl ToolFailure {
    /// Construct a diagnostic without assuming that retrying is safe.
    #[must_use]
    pub fn new(kind: FailureKind, code: &str, message: impl Into<String>) -> Self {
        Self {
            kind,
            code: code.into(),
            message: message.into(),
            hint: None,
            retryable: None,
            details: None,
        }
    }

    /// Category used to select the corresponding transport status.
    #[must_use]
    pub fn kind(&self) -> FailureKind {
        self.kind
    }

    /// Stable identifier for transports with a dedicated reason field.
    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }

    /// Suggest a corrective action known to the tool.
    #[must_use]
    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Whether repeating the identical operation is safe and likely useful.
    #[must_use]
    pub fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = Some(retryable);
        self
    }

    /// Attach tool-specific context without copying the full input.
    #[must_use]
    pub fn details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    /// Model-facing JSON and the value stored in the event log.
    #[must_use]
    pub fn value(&self, tool: &str) -> Value {
        let mut value = json!({ "error": self });
        value["error"]["tool"] = json!(tool);
        value
    }

    /// Produce a terminal event with the same message in both representations.
    #[must_use]
    pub fn event(
        self,
        session: SessionId,
        message: MessageId,
        part: PartId,
        call: ToolCallId,
        tool: &str,
    ) -> Event {
        Event::ToolError {
            session,
            message,
            part,
            call,
            value: Some(self.value(tool)),
            message_text: self.message,
            authorization: None,
        }
    }
}

impl From<ToolFailure> for ToolError {
    fn from(failure: ToolFailure) -> Self {
        Self::Diagnostic(Box::new(failure))
    }
}

impl ToolError {
    /// Use typed causes, never message parsing, to classify a tool failure.
    #[must_use]
    pub fn failure(&self) -> ToolFailure {
        use FailureKind as K;
        use ToolFailure as F;
        match self {
            Self::Diagnostic(f) => (**f).clone(),
            Self::Input(m) => F::new(K::Input, "INVALID_ARGUMENT", m).retryable(false),
            Self::Json(e) => F::new(K::Input, "INVALID_JSON", e.to_string()).retryable(false),
            Self::Permission(e) => match e {
                PermissionError::Denied { .. } => {
                    F::new(K::Permission, "PERMISSION_DENIED", e.to_string()).retryable(false)
                }
                PermissionError::Unavailable => {
                    F::new(K::Permission, "PERMISSION_UNAVAILABLE", e.to_string())
                }
            },
            Self::Io(e) => io_failure(e),
            Self::Cancelled => F::new(K::Cancelled, "CANCELLED", "cancelled").retryable(false),
            Self::Overloaded(m) => F::new(K::Overloaded, "OVERLOADED", m),
            Self::Coded { code, message } => F::new(K::Execution, code, message),
            Self::UnknownAgentId { agent_id } => F::new(
                K::Input,
                "UNKNOWN_AGENT_ID",
                format!("Unknown agent `{agent_id}`"),
            )
            .retryable(false),
            Self::AgentSpawnNotAllowed { caller, agent_id } => F::new(
                K::Permission,
                "AGENT_SPAWN_NOT_ALLOWED",
                format!("`{caller}` cannot spawn `{agent_id}`"),
            )
            .retryable(false),
            Self::UnsupportedInlineAgentField { field } => F::new(
                K::Input,
                "UNSUPPORTED_INLINE_AGENT_FIELD",
                format!("Unsupported inline agent field `{field}`"),
            )
            .retryable(false),
            Self::Other(m) => F::new(K::Unknown, "UNKNOWN_ERROR", m),
        }
    }
}

fn io_failure(e: &std::io::Error) -> ToolFailure {
    use FailureKind as K;
    use std::io::ErrorKind as E;
    let (kind, code) = match e.kind() {
        E::NotFound => (K::Io, "NOT_FOUND"),
        E::AlreadyExists => (K::Conflict, "ALREADY_EXISTS"),
        E::IsADirectory => (K::Io, "IS_DIRECTORY"),
        E::NotADirectory => (K::Io, "NOT_DIRECTORY"),
        E::PermissionDenied => (K::Permission, "PERMISSION_DENIED"),
        E::TimedOut => (K::Timeout, "TOOL_TIMEOUT"),
        E::ConnectionRefused => (K::Network, "CONNECTION_REFUSED"),
        E::ConnectionReset => (K::Network, "CONNECTION_RESET"),
        E::ConnectionAborted => (K::Network, "CONNECTION_ABORTED"),
        E::NetworkUnreachable => (K::Network, "NETWORK_UNREACHABLE"),
        _ => (K::Io, "IO_ERROR"),
    };
    ToolFailure::new(kind, code, e.to_string())
}
