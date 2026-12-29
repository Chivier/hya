//! The action under review and the transcript rows that give it context.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One tool call as the host presents it to the session's approver.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PlannedAction {
    /// Tool name the agent called, such as `bash` or `apply_patch`.
    pub tool: String,
    /// Host permission action, lowercase: `bash`, `edit`, `webfetch`, `mcp`,
    /// `externaldirectory`, `tool`, and so on.
    pub action: String,
    /// Host resource kind, lowercase: `command`, `path`, `url`, `tool`, ...
    #[serde(default)]
    pub resource_kind: String,
    /// Resource identifier: the command text, path pattern, URL or tool name.
    #[serde(default)]
    pub resource: String,
    /// Concrete path when the resource names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Effective tool arguments, or `None` when the host omitted them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Value>,
    /// The host truncated or omitted the arguments.
    #[serde(default)]
    pub truncated: bool,
}

impl PlannedAction {
    /// The command line for process execution, when there is one.
    pub fn command(&self) -> Option<&str> {
        self.arguments
            .as_ref()
            .and_then(|args| args.get("command"))
            .and_then(Value::as_str)
            .or_else(|| (self.resource_kind == "command").then_some(self.resource.as_str()))
            .filter(|command| !command.is_empty())
    }

    /// Text the routing heuristics inspect: command, resource, path and arguments.
    pub fn haystack(&self) -> String {
        let mut text = String::new();
        for part in [
            self.command(),
            Some(self.resource.as_str()),
            self.path.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            text.push_str(part);
            text.push('\n');
        }
        if let Some(args) = &self.arguments {
            text.push_str(&args.to_string());
        }
        text
    }
}

/// Who wrote a transcript row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// A user message. Only these rows can carry authorization.
    User,
    /// Agent text.
    Assistant,
    /// A tool call or its output.
    Tool,
}

/// One row of the session transcript shown to the reviewer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TranscriptRow {
    /// Author of the row.
    pub role: Role,
    /// Row text; for tool rows, the call and an excerpt of its output.
    pub text: String,
    /// Tool name for tool rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
}
