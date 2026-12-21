//! Spawning members: the `task` tool. It authorizes each target with the
//! host, resolves the child model with `resolve_agent_model`, and creates
//! the members through the supervisor.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::runtime_types::{AgentCallOptions, HostError};
use crate::tool_context::obj_schema;
use crate::tool_context::{Tool, ToolCtx};
use async_trait::async_trait;
use hya_bus::ToolError;
use hya_bus::bundle::PreparedAgent;
use hya_bus::{AgentName, ToolSchema};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::spawn_policy::{
    SpawnModelRequest, TASK_AGENT_ID, default_spawn_target, resolve_spawn_model,
};
use crate::supervisor::{MemberSpec, Supervisor};

/// Agent spawned when a call names none.
pub const DEFAULT_AGENT: &str = TASK_AGENT_ID;

/// Longest handle prefix.
pub const HANDLE_PREFIX_MAX_LEN: usize = 32;

/// Handle prefix for an agent id: lowercase ASCII alphanumerics, every
/// other run collapsed to one `-`, trimmed, capped at
/// [`HANDLE_PREFIX_MAX_LEN`]; `agent` when nothing is left.
#[must_use]
pub fn sanitize_handle_prefix(raw: &str) -> String {
    let mut prefix = String::new();
    for ch in raw.trim().chars() {
        let ch = ch.to_ascii_lowercase();
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            prefix.push(ch);
        } else if !prefix.is_empty() && !prefix.ends_with('-') {
            prefix.push('-');
        }
    }
    prefix.truncate(HANDLE_PREFIX_MAX_LEN);
    let prefix = prefix.trim_matches('-');
    if prefix.is_empty() {
        "agent".to_owned()
    } else {
        prefix.to_owned()
    }
}

/// Request-scoped agent overlay for one spawn.
#[derive(Clone, Debug, Default)]
pub struct InlineAgent {
    /// Overlay name.
    pub name: String,
    /// System prompt of the child.
    pub prompt: String,
    /// Not supported; rejected.
    pub description: Option<String>,
    /// Category layer of the model precedence.
    pub category: Option<String>,
    /// Model layer of the model precedence.
    pub model: Option<String>,
}

/// One parsed `task` member.
#[derive(Clone, Debug, Default)]
pub struct TaskMember {
    /// Short label.
    pub description: String,
    /// Work prompt.
    pub prompt: String,
    /// Agent id.
    pub subagent_type: String,
    /// Explicit model.
    pub model: Option<String>,
    /// Model category.
    pub category: Option<String>,
    /// Thinking effort.
    pub effort: Option<String>,
    /// Inline overlay.
    pub inline_agent: Option<InlineAgent>,
}

#[derive(Deserialize)]
struct InlineAgentInput {
    #[serde(default)]
    name: String,
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

impl InlineAgentInput {
    fn into_inline(self, subagent_type: &str) -> InlineAgent {
        let name = if self.name.trim().is_empty() {
            subagent_type.to_string()
        } else {
            self.name
        };
        InlineAgent {
            name,
            prompt: self.prompt,
            description: self.description.filter(|value| !value.trim().is_empty()),
            category: self.category,
            model: self.model,
        }
    }
}

#[derive(Deserialize)]
struct TaskMemberInput {
    #[serde(default)]
    description: String,
    prompt: String,
    #[serde(default)]
    subagent_type: String,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    inline_agent: Option<InlineAgentInput>,
    #[serde(default)]
    name: Option<Value>,
}

#[derive(Deserialize)]
struct TaskInput {
    #[serde(default)]
    description: String,
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    subagent_type: String,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    inline_agent: Option<InlineAgentInput>,
    #[serde(default)]
    #[serde(alias = "members")]
    tasks: Option<Vec<TaskMemberInput>>,
    #[serde(default)]
    context: String,
    #[serde(default)]
    name: Option<Value>,
}

const REMOVED_NAME: &str = "`name` was removed; the handle is derived from `subagent_type`. Choose the agent with `subagent_type` (e.g. `\"subagent_type\": \"scout\"`) and drop `name`: the harness names the member `<subagent_type>-<operator>` (`main/scout-suzuran`).";

fn reject_removed_name(name: Option<&Value>) -> Result<(), ToolError> {
    match name {
        Some(_) => Err(ToolError::Input(REMOVED_NAME.to_string())),
        None => Ok(()),
    }
}

struct TaskResult {
    title: String,
    parent_session: String,
    member: String,
    session: String,
    subagent_type: String,
    status: String,
    summary: String,
    model: Option<String>,
    command: Option<String>,
}

/// `task`: spawn subagents as live team members.
pub struct TaskTool {
    supervisor: Arc<Supervisor>,
}

impl TaskTool {
    /// The tool over `supervisor`.
    #[must_use]
    pub fn new(supervisor: Arc<Supervisor>) -> Self {
        Self { supervisor }
    }
}

fn spawn_error(error: HostError) -> ToolError {
    match error {
        HostError::Conflict(message) => ToolError::Overloaded(message),
        HostError::InvalidInput(message) if message.contains("depth") => {
            ToolError::Overloaded(message)
        }
        HostError::InvalidInput(message) => ToolError::Input(message),
        other => ToolError::Other(other.to_string()),
    }
}

fn parse_members(input: TaskInput) -> Result<(bool, Option<String>, Vec<TaskMember>), ToolError> {
    reject_removed_name(input.name.as_ref())?;
    let batch = input.tasks.is_some();
    if input.tasks.as_ref().is_some_and(Vec::is_empty) {
        return Err(ToolError::Input(
            "tasks must contain at least one task".to_string(),
        ));
    }
    let mut members: Vec<TaskMember> = input
        .tasks
        .unwrap_or_default()
        .into_iter()
        .map(|m| {
            reject_removed_name(m.name.as_ref())?;
            if m.prompt.trim().is_empty() {
                return Err(ToolError::Input(
                    "each task needs a non-empty prompt".to_string(),
                ));
            }
            let subagent_type = normalized_agent_target(&m.subagent_type);
            let inline_agent = m
                .inline_agent
                .map(|inline| inline.into_inline(&subagent_type));
            Ok(TaskMember {
                description: m.description,
                prompt: m.prompt,
                subagent_type,
                model: m.model,
                category: m.category,
                effort: m.effort,
                inline_agent,
            })
        })
        .collect::<Result<_, ToolError>>()?;
    if members.is_empty() {
        if input.description.trim().is_empty() || input.prompt.trim().is_empty() {
            return Err(ToolError::Input(
                "provide description and prompt".to_string(),
            ));
        }
        let subagent_type = normalized_agent_target(&input.subagent_type);
        let inline_agent = input
            .inline_agent
            .map(|inline| inline.into_inline(&subagent_type));
        members.push(TaskMember {
            description: input.description,
            prompt: input.prompt,
            subagent_type,
            model: input.model,
            category: input.category,
            effort: input.effort,
            inline_agent,
        });
    }
    if !input.context.trim().is_empty() {
        for member in &mut members {
            member.prompt = format!("{}\n\n{}", input.context, member.prompt);
        }
    }
    Ok((batch, input.command, members))
}

fn non_empty(value: Option<&String>) -> Option<String> {
    value
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// The `task` tool schema; `tools/task.json` mirrors its item schema.
fn task_schema() -> ToolSchema {
    obj_schema(
        "task",
        include_str!("task.txt"),
        json!({
            "context": {
                "type": "string",
                "description": "Shared goal, interfaces and constraints prepended to every task prompt. Put member-specific scope and acceptance in each item prompt."
            },
            "description": {
                "type": "string",
                "description": "A short (3-5 words) description of the task"
            },
            "prompt": {
                "type": "string",
                "description": "The task for the agent to perform"
            },
            "subagent_type": {
                "type": "string",
                "description": "The agent id to spawn (chooses the agent; it also names the member `<subagent_type>-<operator>`). Omitted or empty spawns `hya-task`."
            },
            "category": {
                "type": "string",
                "description": "Override the agent's logical model category (e.g. quick, deep) for this spawn; resolves to a concrete provider/model with failover"
            },
            "model": {
                "type": "string",
                "description": "Optional model request for this spawn; resolved automatically against the current catalog"
            },
            "effort": {
                "type": "string",
                "description": "Optional thinking effort override for this subagent. Omit to inherit the child agent's default effort (shown by list_agents) or an explicit model#effort override; a level the child's model does not support is lowered to the next one it does."
            },
            "command": {
                "type": "string",
                "description": "The command that triggered this task"
            },
            "inline_agent": {
                "type": "object",
                "description": "Request-scoped agent overlay for this spawn only. Supplies its own system prompt and name for the child and folds into the same model/category precedence chain; not retained for later reuse as an agent definition.",
                "properties": {
                    "name": { "type": "string", "description": "Agent name (defaults to subagent_type when omitted)" },
                    "prompt": { "type": "string", "description": "The system prompt / persona for the request-scoped overlay" },
                    "category": { "type": "string", "description": "Logical model category (request overlay; folds into spawn model precedence)" },
                    "model": { "type": "string", "description": "Concrete provider/model (request overlay; folds into spawn model precedence)" }
                }
            },
            "tasks": {
                "type": "array",
                "description": "Independent tasks to launch concurrently in one call. Each item needs a non-empty prompt; set agent and model overrides per item. No top-level description or prompt required.",
                "minItems": 1,
                "items": {
                    "type": "object",
                    "properties": {
                        "description": { "type": "string" },
                        "prompt": { "type": "string", "minLength": 1, "description": "Member-specific scope, non-goals and acceptance criteria" },
                        "subagent_type": { "type": "string" },
                        "category": { "type": "string" },
                        "model": { "type": "string" },
                        "effort": { "type": "string", "description": "Thinking effort for this member (see top-level `effort`)" },
                        "inline_agent": {
                            "type": "object",
                            "description": "Request-scoped agent overlay for this member spawn only. Supplies its own system prompt and name for the child and folds into the same model/category precedence chain; not retained for later reuse as an agent definition.",
                            "properties": {
                                "name": { "type": "string" },
                                "prompt": { "type": "string" },
                                "category": { "type": "string" },
                                "model": { "type": "string" }
                            }
                        }
                    },
                    "required": ["prompt"]
                }
            }
        }),
        &[],
    )
}

#[async_trait]
impl Tool for TaskTool {
    fn name(&self) -> &str {
        "task"
    }

    fn schema(&self) -> ToolSchema {
        task_schema()
    }

    async fn execute(&self, ctx: &ToolCtx<'_>, input: Value) -> Result<Value, ToolError> {
        for field in ["tasks", "members"] {
            if input.get(field).is_some_and(|value| !value.is_array()) {
                return Err(ToolError::Input(format!(
                    "{field} must be a non-empty array"
                )));
            }
        }
        let input: TaskInput =
            serde_json::from_value(input).map_err(|e| ToolError::Input(e.to_string()))?;
        let parent = ctx
            .session
            .ok_or_else(|| ToolError::Other("task tool requires a session".to_string()))?;
        let parent_session = parent.to_string();
        let (batch, command, mut members) = parse_members(input)?;
        let mut seen_task_auth: HashSet<&str> = HashSet::new();
        for member in &members {
            if seen_task_auth.insert(member.subagent_type.as_str()) {
                ctx.authorize_task(&member.subagent_type).await?;
            }
        }
        let host = self
            .supervisor
            .host()
            .map_err(|error| ToolError::Other(error.to_string()))?;
        let caller = host
            .session_store()
            .session_metadata(parent)
            .await
            .map_err(|error| ToolError::Other(error.to_string()))?
            .ok_or_else(|| ToolError::Other(format!("session not found: {parent}")))?
            .agent
            .ok_or_else(|| ToolError::Other("the calling session has no agent".to_string()))?;
        let roster_names: HashSet<&str> =
            ctx.roster.iter().map(|entry| entry.name.as_str()).collect();
        let catalog_reader = host.catalog_reader();
        let mut resolved_agents: HashMap<
            String,
            (Option<PreparedAgent>, Option<AgentCallOptions>),
        > = HashMap::new();
        for member in &members {
            if member
                .inline_agent
                .as_ref()
                .is_some_and(|inline| inline.description.is_some())
            {
                return Err(ToolError::UnsupportedInlineAgentField {
                    field: "description",
                });
            }
            if resolved_agents.contains_key(&member.subagent_type) {
                continue;
            }
            let agent = AgentName::new(&member.subagent_type);
            catalog_reader
                .authorize_agent_run(parent, &caller, &agent)
                .await
                .map_err(|error| match error {
                    // The host reports the catalog's `UNKNOWN_AGENT_ID` refusal.
                    HostError::PermissionDenied(message)
                        if message.starts_with("UNKNOWN_AGENT_ID") =>
                    {
                        ToolError::UnknownAgentId {
                            agent_id: member.subagent_type.clone(),
                        }
                    }
                    HostError::PermissionDenied(_) => ToolError::AgentSpawnNotAllowed {
                        caller: caller.as_str().to_owned(),
                        agent_id: member.subagent_type.clone(),
                    },
                    other => ToolError::Other(other.to_string()),
                })?;
            // Match `AgentCatalog::resolve_spawn` with zero extra host/DB
            // queries: `ctx`'s bound spawnable roster (`binding.spawnable_agents`)
            // already excludes `private: true` agents for wildcard `can_spawn: ["*"]`
            // callers while keeping explicitly granted targets.
            if !roster_names.contains(member.subagent_type.as_str()) {
                return Err(ToolError::AgentSpawnNotAllowed {
                    caller: caller.as_str().to_owned(),
                    agent_id: member.subagent_type.clone(),
                });
            }
            let target_name = AgentName::new(default_spawn_target(&member.subagent_type));
            let pair = match catalog_reader
                .agent_call_options(parent, &target_name)
                .await
            {
                Ok(options) => (None, options),
                Err(HostError::Unavailable(_)) => (
                    catalog_reader
                        .get_agent(&target_name, Some(parent))
                        .await
                        .map_err(spawn_error)?,
                    None,
                ),
                Err(error) => return Err(spawn_error(error)),
            };
            resolved_agents.insert(member.subagent_type.clone(), pair);
        }
        let model_catalog = host
            .model_caller()
            .model_catalog()
            .await
            .map_err(spawn_error)?;
        let mut specs = Vec::with_capacity(members.len());
        let mut effort_warnings = Vec::with_capacity(members.len());
        for member in &members {
            let agent = AgentName::new(&member.subagent_type);
            let (definition, call_options) = resolved_agents
                .get(&member.subagent_type)
                .map_or((None, None), |(def, opts)| (def.as_ref(), opts.as_ref()));
            let inline = member.inline_agent.as_ref();
            let resolved = resolve_spawn_model(
                &model_catalog,
                definition,
                call_options,
                SpawnModelRequest {
                    agent: agent.as_str().to_owned(),
                    model: non_empty(member.model.as_ref())
                        .or_else(|| non_empty(inline.and_then(|inline| inline.model.as_ref()))),
                    category: non_empty(member.category.as_ref())
                        .or_else(|| non_empty(inline.and_then(|inline| inline.category.as_ref()))),
                    effort: non_empty(member.effort.as_ref()),
                },
            )
            .map_err(|error| spawn_error(HostError::InvalidInput(error.to_string())))?;
            effort_warnings.push(resolved.effort_warning);
            specs.push(MemberSpec {
                agent,
                model: resolved.model,
                directive: member.prompt.clone(),
                deliver: true,
                subagent_type: member.subagent_type.clone(),
                description: member.description.clone(),
                tool_call: Some(ctx.call),
                guidance: ctx.guidance.as_deref().map(str::to_owned),
                route: None,
                system: inline
                    .map(|inline| inline.prompt.trim().to_owned())
                    .filter(|prompt| !prompt.is_empty()),
            });
        }
        let spawned = tokio::select! {
            biased;
            () = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
            spawned = self.supervisor.spawn_members(parent, ctx.actor_claim, specs) => spawned.map_err(spawn_error)?,
        };
        let outcomes: Vec<(String, String, String, String, Option<String>)> = spawned
            .into_iter()
            .zip(effort_warnings)
            .map(|(member, effort_warning)| {
                let mut summary = format!(
                    "Resident {} is live; results arrive as its report.",
                    member.handle
                );
                if let Some(warning) = effort_warning {
                    summary.push(' ');
                    summary.push_str(&warning);
                }
                (
                    member.handle.clone(),
                    member.session.to_string(),
                    "running".to_owned(),
                    summary,
                    Some(member.model.to_string()),
                )
            })
            .collect();
        if !batch && outcomes.len() == 1 {
            let member = members.remove(0);
            let (handle, session, status, summary, model) = outcomes
                .into_iter()
                .next()
                .ok_or_else(|| ToolError::Other("task spawner returned no outcome".to_string()))?;
            return Ok(render_single(TaskResult {
                title: member.description,
                parent_session,
                member: handle,
                session,
                subagent_type: member.subagent_type,
                status,
                summary,
                model,
                command,
            }));
        }
        let members_json: Vec<Value> = outcomes
            .into_iter()
            .enumerate()
            .map(|(i, (handle, session, status, summary, model))| {
                let member = members.get(i);
                json!({
                    "member": handle,
                    "session": session,
                    "sessionId": session,
                    "status": status,
                    "summary": summary,
                    "model": model,
                    "description": member.map(|m| m.description.as_str()).unwrap_or(""),
                    "subagent_type": member.map(|m| m.subagent_type.as_str()).unwrap_or(""),
                })
            })
            .collect();
        let title = format!(
            "{} subagent{}",
            members_json.len(),
            if members_json.len() == 1 { "" } else { "s" }
        );
        let running = members_json
            .iter()
            .filter(|m| m["status"] == "running")
            .count();
        let failed = members_json
            .iter()
            .filter(|m| {
                m["status"] != "running" && m["status"] != "done" && m["status"] != "completed"
            })
            .count();
        let state = if running > 0 {
            "running"
        } else if failed > 0 {
            "error"
        } else {
            "completed"
        };
        Ok(json!({
            "title": title,
            "metadata": {
                "parentSessionId": parent_session,
                "members": members_json,
                "status": state,
            },
            "output": format!(
                "<task state=\"{state}\">\n<task_result>\n{running} running, {failed} failed. Running agents report later; continue independent work, then use wait when blocked.\n{}\n</task_result>\n</task>",
                serde_json::to_string(&members_json).map_err(|error| ToolError::Other(error.to_string()))?
            ),
        }))
    }
}

fn normalized_agent_target(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        DEFAULT_AGENT.to_string()
    } else {
        value.to_string()
    }
}

fn render_single(result: TaskResult) -> Value {
    let state = if result.status == "done" || result.status == "completed" {
        "completed"
    } else if result.status == "running" {
        "running"
    } else {
        "error"
    };
    let tag = if state == "error" {
        "task_error"
    } else {
        "task_result"
    };
    let mut metadata = Map::from_iter([
        ("member".to_string(), json!(result.member)),
        (
            "parentSessionId".to_string(),
            json!(result.parent_session.clone()),
        ),
        ("sessionId".to_string(), json!(result.session.clone())),
        (
            "subagent_type".to_string(),
            json!(result.subagent_type.clone()),
        ),
        ("status".to_string(), json!(result.status.clone())),
    ]);
    if let Some(command) = result.command {
        metadata.insert("command".to_string(), json!(command));
    }
    let model_attr = result
        .model
        .as_deref()
        .map(|model| format!(" model=\"{model}\""))
        .unwrap_or_default();
    if let Some(model) = result.model {
        metadata.insert("model".to_string(), json!(model));
    }
    json!({
        "title": result.title,
        "metadata": metadata,
        "output": format!(
            "<task id=\"{}\"{} state=\"{}\">\n<{}>\n{}\n</{}>\n</task>",
            result.session, model_attr, state, tag, result.summary, tag
        ),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{HANDLE_PREFIX_MAX_LEN, sanitize_handle_prefix, task_schema};
    use serde_json::Value;

    /// The host sends the descriptor, not `schema()`, to providers.
    #[test]
    fn descriptor_items_match_schema() {
        let descriptor: Value =
            serde_json::from_str(include_str!("../../../tools/task.json")).unwrap();
        let schema = task_schema().input_schema;
        let items = &descriptor["parameters"]["properties"]["tasks"]["items"];
        assert!(items.is_object());
        assert_eq!(items, &schema["properties"]["tasks"]["items"]);
    }

    /// Ported from `crates/hya-tool/src/spawn.rs`.
    #[test]
    fn sanitized_prefixes_are_always_valid() {
        for raw in [
            "hya-implementer",
            "Dev Team/X",
            "__",
            "",
            "acme/scout",
            "Acme_Scout.v2",
            "dév",
            &"long-".repeat(20),
        ] {
            let prefix = sanitize_handle_prefix(raw);
            assert!(
                !prefix.is_empty()
                    && prefix.len() <= HANDLE_PREFIX_MAX_LEN
                    && prefix.bytes().all(|byte| byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || byte == b'-')
                    && !prefix.starts_with('-')
                    && !prefix.ends_with('-')
                    && !prefix.contains("--"),
                "{raw:?} → {prefix:?}"
            );
        }
        assert_eq!(sanitize_handle_prefix("Acme_Scout.v2"), "acme-scout-v2");
        assert_eq!(sanitize_handle_prefix("hya-implementer"), "hya-implementer");
        assert_eq!(sanitize_handle_prefix("Dev Team/X"), "dev-team-x");
        assert_eq!(sanitize_handle_prefix("__"), "agent");
    }
}
