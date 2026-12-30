//! Names, input contracts and model-facing declarations of standard tools.
use crate::tool::tool::obj_schema;
use crate::tool::{ToolError, ToolResultPolicy};
use hya_domain::domain::ToolSchema;
pub use hya_domain::domain::context::TODO_TOOL as TODO;
use serde_json::{Value, json};

pub const REWRITE: &str = "rewrite";
pub const BASH: &str = "bash";
pub const JOB: &str = "job";
pub const SKILL: &str = "skill";
pub const SKILL_PROMPT: &str = "load a skill's instructions";
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
pub const DEFAULT_WAIT_SECS: u64 = 300;
pub const MAX_WAIT_SECS: u64 = 3_600;
pub const DEFAULT_INPUT_SECS: u64 = 2;

#[derive(Clone, Copy)]
pub enum StandardTool {
    Read,
    Write,
    Edit,
    Bash,
    Grep,
    Job,
    Todo,
    Rewrite,
    Skill,
}

impl StandardTool {
    pub fn name(&self) -> &str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Edit => "edit",
            Self::Bash => BASH,
            Self::Grep => "grep",
            Self::Job => JOB,
            Self::Todo => TODO,
            Self::Rewrite => REWRITE,
            Self::Skill => SKILL,
        }
    }
    pub fn result_policy(&self) -> ToolResultPolicy {
        match self {
            Self::Edit => ToolResultPolicy::CodingWithDiff,
            Self::Read | Self::Write | Self::Bash | Self::Grep | Self::Job => {
                ToolResultPolicy::Coding
            }
            _ => ToolResultPolicy::Default,
        }
    }
    pub fn schema(&self) -> ToolSchema {
        let closed = |n, d, p, r: &[&str]| {
            let mut s = obj_schema(n, d, p, r);
            s.input_schema["additionalProperties"] = json!(false);
            s
        };
        match self {
            Self::Read => closed(
                "read",
                "Read UTF-8 files or directories (1-based offset, limit), images (PNG/JPEG/GIF/WebP, next step only), or URIs. artifact://, skill:// and local:// take one of ?lines=N[-M], ?head=N, ?tail=N, ?grep=regex or ?q=.path. Search artifact://ID?search=words (1-4 comma-separated IDs or recent).",
                json!({"path": {"type": "string", "description": "File or directory path (relative to the working directory or absolute) or handle URI"}, "offset": {"type": "integer", "minimum": 1, "description": "Optional 1-based starting line number (or entry number for directories)"}, "limit": {"type": "integer", "minimum": 1, "description": "Optional maximum number of lines (or directory entries) to return"}}),
                &["path"],
            ),
            Self::Write => closed(
                "write",
                "Create or overwrite a file, creating parent directories.\n\n`path` also accepts `local://<name>` for agent scratch payloads or any registered writable custom URI scheme. `artifact://` and `skill://` are read-only.",
                json!({"path": {"type": "string", "description": "File path (relative to the working directory or absolute), `local://<name>`, or writable handle URI"}, "content": {"type": "string", "description": "Full new file content"}}),
                &["path", "content"],
            ),
            Self::Edit => closed(
                "edit",
                "Edit one file or `local://` handle. Supply either `old` and `new` or a non-empty `edits` array of such pairs. Each `old` must match exactly once in the original text. Matches may touch but cannot overlap. Use an empty `new` to delete. Each pair and the whole call must change the text.",
                json!({
                    "path": {"type": "string", "description": "File path (relative to the working directory or absolute) or `local://<name>` handle"},
                    "old": {"type": "string", "minLength": 1},
                    "new": {"type": "string"},
                    "edits": {"type": "array", "minItems": 1, "items": {
                        "type": "object", "additionalProperties": false,
                        "properties": {"old": {"type": "string", "minLength": 1}, "new": {"type": "string"}},
                        "required": ["old", "new"]
                    }}
                }),
                &["path"],
            ),
            Self::Bash => closed(
                BASH,
                "Run `bash -c` in the workdir (`sh -c` fallback). Use documented command forms literally. When allowed, group independent read-only lookups in one response as separate calls. Wait for prerequisites and approvals before dependent actions or writes. Reuse evidence until the relevant state changes. Foreground calls return when the shell exits. On Linux and macOS, leftover children stop when hya exits. A timeout kills the process group and returns captured output. Large results may be excerpted. Use read on the returned handle or path. `background: true` returns a job id and a log under `.hya/jobs/`. Headless waits for finite jobs and delivers completion notices, up to the final window when budgeted. For a server or watcher that must survive headless exit, set `background: true, service: true`. Check readiness in a separate foreground call, for example by curling its port. Manage jobs with `job`.",
                json!({"command": {"type": "string", "description": "Shell command"}, "timeout": {"type": "integer", "minimum": 1, "maximum": 86_400, "description": format!("Seconds (foreground default {}). The run budget can shorten it. Optional for finite jobs. Omit with service: true.", DEFAULT_TIMEOUT_SECS)}, "cwd": {"type": "string", "description": "Optional working directory relative to the session workdir or absolute"}, "background": {"type": "boolean", "description": "Run as a background job and return at once (default false)"}, "service": {"type": "boolean", "description": "Survive headless exit. Requires background: true. Omit tty and timeout."}, "notify": {"type": "string", "description": "Background only: regex for output lines to notify on"}, "tty": {"type": "boolean", "description": "Finite background jobs only: enable job input in a terminal (default false)"}}),
                &["command"],
            ),
            Self::Job => closed(
                JOB,
                "Manage this session's background Bash jobs and detached tool calls. `list`: ids, status, service tags, logs. Use exec- IDs separately for detached calls with `wait` or `stop`; their results arrive as artifact notices. `wait`: return on finish, notify match, or timeout. Without `ids`, watch finite jobs, services with `notify`, and pending notices. Notices arrive automatically. `stop`: request cancellation of named jobs. `input`: type `text` into one `tty` job and return new output (\"\\n\" is Enter).",
                json!({"op": {"type": "string", "enum": ["list", "wait", "stop", "input"], "description": "list, wait, stop, or input"}, "ids": {"type": "array", "items": {"type": "string"}, "description": "Job ids; required for stop, one for input"}, "timeout": {"type": "integer", "minimum": 1, "maximum": MAX_WAIT_SECS, "description": format!("Seconds `wait` blocks (default {}) or `input` waits for output (default {})", DEFAULT_WAIT_SECS, DEFAULT_INPUT_SECS)}, "text": {"type": "string", "description": "Text for `input`"}}),
                &["op"],
            ),
            Self::Grep => closed(
                "grep",
                "Search permitted file contents with a regex or literal pattern, respecting .gitignore and .ignore files.",
                json!({"pattern": {"type": "string", "description": "Literal text when literal: true; otherwise Rust regex (no look-around or backreferences)."}, "path": {"type": "string", "description": "File or directory to search; defaults to the working directory"}, "glob": {"type": "string", "maxLength": 4096, "description": "File path filter (e.g. **/*.rs); prefix with ! to exclude"}, "ignoreCase": {"type": "boolean", "description": "Match without regard to letter case"}, "literal": {"type": "boolean", "description": "Treat the pattern as literal text"}, "context": {"type": "integer", "minimum": 0, "maximum": 5, "description": "Context lines around each match (0-5, default 0)"}, "limit": {"type": "integer", "minimum": 1, "description": "Maximum matched lines to return (1-200, default 50)"}}),
                &["pattern"],
            ),
            Self::Todo => {
                let id = json!({"type": "string", "description": "Item id from the todo list"});
                let content = json!({"type": "string", "pattern": r"\S"});
                let status = json!({"type": "string", "enum": ["pending", "in_progress", "blocked", "completed"]});
                closed(
                    TODO,
                    "Record checkable completion criteria (observable end states, e.g. \"report.json exists and validates\") and verified facts needed after earlier context is folded. Survives rewrites verbatim. Update statuses as they change and leave accurate items as written. Add takes content and optional status (pending by default). Edit and status take id and content, status, or both. Remove takes id. Operations apply atomically in order and return the full list with ids; pass empty ops to read it. Examples: {\"ops\":[{\"op\":\"add\",\"content\":\"report.json exists and validates\"}]}, {\"ops\":[{\"op\":\"status\",\"id\":\"#1\",\"status\":\"completed\"}]}, {\"ops\":[{\"op\":\"remove\",\"id\":\"#1\"}]}.",
                    json!({"ops": {"type": "array", "items": {"type": "object", "oneOf": [{"properties": {"op": {"const": "add"}, "content": content, "status": status}, "required": ["op", "content"], "additionalProperties": false}, {"properties": {"op": {"enum": ["edit", "status"]}, "id": id, "content": content, "status": status}, "required": ["op", "id"], "anyOf": [{"required": ["content"]}, {"required": ["status"]}], "additionalProperties": false}, {"properties": {"op": {"const": "remove"}, "id": id}, "required": ["op", "id"], "additionalProperties": false}]}}}),
                    &["ops"],
                )
            }
            Self::Rewrite => obj_schema(
                REWRITE,
                "Fold earlier steps before this call behind a compaction marker while keeping prior user messages, your todo list, and your summary (as your own text, not an observation).",
                json!({"summary": {"type": "string", "description": "What a later step needs to resume"}}),
                &["summary"],
            ),
            Self::Skill => obj_schema(
                SKILL,
                "Load a specialized skill listed in the system prompt.",
                json!({"name": {"type": "string", "description": "The name of the skill from available_skills"}}),
                &["name"],
            ),
        }
    }
}
pub fn rewrite_schema() -> ToolSchema {
    StandardTool::Rewrite.schema()
}
pub fn todo_schema() -> ToolSchema {
    StandardTool::Todo.schema()
}

fn action_fields(name: &str) -> Option<(&'static str, &'static [&'static str])> {
    match name {
        BASH => Some((
            "Run one foreground command. Issue independent reads as separate calls in the same response.",
            &["command"],
        )),
        "write" => Some((
            "Create or replace a file with the exact text requested.",
            &["path", "content"],
        )),
        _ => None,
    }
}

// Intersect the normal visibility decision with the two standard schemas.
// Never restore a hidden tool or reinterpret a plugin's own parameters.
pub fn action_schemas(tools: Vec<ToolSchema>) -> Vec<ToolSchema> {
    tools
        .into_iter()
        .filter_map(|mut schema| {
            let (description, fields) = action_fields(schema.name.as_str())?;
            if ![StandardTool::Bash, StandardTool::Write].iter().any(|t| {
                t.name() == schema.name.as_str() && t.schema().input_schema == schema.input_schema
            }) {
                return None;
            }
            let props = schema.input_schema.get_mut("properties")?.as_object_mut()?;
            props.retain(|k, _| fields.contains(&k.as_str()));
            for field in props.values_mut() {
                field.as_object_mut()?.remove("description");
            }
            schema.description = description.into();
            Some(schema)
        })
        .collect()
}

pub fn check_action(offered: &[ToolSchema], name: &str, input: &Value) -> Result<(), ToolError> {
    let Some((_, fields)) =
        action_fields(name).filter(|_| offered.iter().any(|s| s.name.as_str() == name))
    else {
        return Err(ToolError::Input(format!("unavailable action: {name}")));
    };
    if !input.as_object().is_some_and(|m| {
        m.len() == fields.len()
            && fields
                .iter()
                .all(|f| m.get(*f).is_some_and(Value::is_string))
    }) {
        return Err(ToolError::Input(format!(
            "{name} requires only these string fields: {}",
            fields.join(", ")
        )));
    }
    Ok(())
}

pub fn check_rewrite_input(input: &Value) -> Result<(), ToolError> {
    if !matches!(input.get("summary"), Some(Value::String(_))) {
        return Err(ToolError::Input(
            "`summary` is required and must be a string".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    #[test]
    fn edit_exposes_a_flat_provider_schema_for_both_input_forms() {
        let schema = StandardTool::Edit.schema().input_schema;
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["required"], json!(["path"]));
        assert_eq!(schema["additionalProperties"], false);
        for key in ["oneOf", "anyOf", "not"] {
            assert!(schema.get(key).is_none());
        }
        let fields = &schema["properties"];
        assert_eq!(fields.as_object().unwrap().len(), 4);
        for key in ["path", "old", "new"] {
            assert_eq!(fields[key]["type"], "string");
        }
        let edits = &fields["edits"];
        assert_eq!(edits["type"], "array");
        assert_eq!(edits["minItems"], 1);
        let item = &edits["items"];
        assert_eq!(item["type"], "object");
        assert_eq!(item["required"], json!(["old", "new"]));
        assert_eq!(item["additionalProperties"], false);
        assert_eq!(
            item["properties"],
            json!({"old": fields["old"], "new": fields["new"]})
        );
    }

    #[test]
    fn actions_preserve_visibility_and_only_project_standard_tools() {
        let mut changed = StandardTool::Write.schema();
        changed.input_schema["properties"]["content"]["type"] = json!("number");
        let mut alias = StandardTool::Bash.schema();
        alias.name = "shell".into();
        let projected = action_schemas(vec![
            StandardTool::Read.schema(),
            StandardTool::Todo.schema(),
            changed,
            alias,
            StandardTool::Bash.schema(),
        ]);
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].name.as_str(), "bash");
        assert_eq!(
            projected[0].input_schema["properties"],
            json!({"command":{"type":"string"}})
        );
        let cmd = json!({"command":"echo hello"});
        assert!(check_action(&projected, "bash", &cmd).is_ok());
        assert!(check_action(&projected, "shell", &cmd).is_err());
        assert!(check_action(&projected, "write", &json!({"path":"a","content":"b"})).is_err());
        assert!(check_action(&[], "bash", &cmd).is_err());
    }

    #[test]
    fn actions_reject_unadvertised_options_types_and_missing_parameters() {
        let tools = action_schemas(vec![
            StandardTool::Bash.schema(),
            StandardTool::Write.schema(),
        ]);
        assert_eq!(tools.len(), 2);
        assert_eq!(
            tools[1].input_schema["properties"]
                .as_object()
                .unwrap()
                .len(),
            2
        );
        assert!(check_action(&tools, "write", &json!({"path":"a","content":"b"})).is_ok());
        for (name, args) in [
            ("bash", json!({"command":"id","background":true})),
            ("bash", json!({"command":"id","cwd":"elsewhere"})),
            ("bash", json!({"command":["id"]})),
            ("write", json!({"path":"a"})),
            ("write", json!({"path":"a","content":null})),
            ("write", json!({"path":"a","content":"b","append":true})),
            ("edit", json!({})),
            ("skill", json!({"name":"example"})),
        ] {
            assert!(check_action(&tools, name, &args).is_err());
        }
    }

    #[test]
    fn rewrite_requires_a_summary() {
        assert!(check_rewrite_input(&json!({"summary": "done"})).is_ok());
        assert!(check_rewrite_input(&json!({})).is_err());
    }
}
