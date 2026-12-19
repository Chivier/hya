//! Model-facing `list_agents` and `search_agent`; `task` is in [`crate::spawn`],
//! `report`, `archive` and `wait` in [`crate::lifecycle`].

use std::sync::Arc;

use crate::tool_context::obj_schema;
use crate::tool_context::{Tool, ToolCtx};
use async_trait::async_trait;
use hya_bus::ToolError;
use hya_bus::ToolSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::supervisor::Supervisor;

/// List available agent definitions that the caller can spawn via `task`.
pub struct ListAgentsTool;

#[async_trait]
impl Tool for ListAgentsTool {
    fn name(&self) -> &str {
        "list_agents"
    }

    fn schema(&self) -> ToolSchema {
        obj_schema(
            "list_agents",
            "List the agent definitions available to spawn via the `task` tool. Returns each agent's name (the `subagent_type` to pass to `task`), description, logical model category, mode, and default thinking effort (`effort`; none means the model's default). Pass `effort` to `task` to override it for one spawn. Use this when the available roster is unknown, then put independent assignments in one task tasks[] batch; set subagent_type and effort per item.",
            json!({}),
            &[],
        )
    }

    async fn execute(&self, ctx: &ToolCtx<'_>, _input: Value) -> Result<Value, ToolError> {
        let mut agents = ctx.roster.clone();
        agents.sort_by(|left, right| left.name.cmp(&right.name));
        let rows: Vec<Value> = agents
            .iter()
            .map(|agent| {
                json!({
                    "name": agent.name,
                    "description": agent.description,
                    "category": agent.category,
                    "mode": agent.mode,
                    "effort": agent.effort,
                    "effort_source": agent.effort_source,
                })
            })
            .collect();
        let output = if agents.is_empty() {
            "No agents available.".to_string()
        } else {
            agents
                .iter()
                .map(|agent| {
                    let description = agent.description.as_deref().unwrap_or("");
                    let category = agent
                        .category
                        .as_deref()
                        .map(|category| format!(" [category: {category}]"))
                        .unwrap_or_default();
                    let effort = agent
                        .effort
                        .as_deref()
                        .map(|effort| format!(" [effort: {effort}]"))
                        .unwrap_or_default();
                    format!(
                        "- {} ({}){}{}: {}",
                        agent.name, agent.mode, category, effort, description
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        Ok(json!({
            "title": format!("{} agents available", agents.len()),
            "output": output,
            "agents": rows,
            "metadata": { "count": agents.len() },
        }))
    }
}

/// Search archived direct subagents by their final state handoff.
pub struct SearchAgentTool {
    supervisor: Arc<Supervisor>,
}

impl SearchAgentTool {
    /// Build the tool over the bundle's supervisor.
    #[must_use]
    pub fn new(supervisor: Arc<Supervisor>) -> Self {
        Self { supervisor }
    }
}

#[derive(Deserialize)]
struct SearchAgentInput {
    #[serde(default)]
    query: String,
}

#[async_trait]
impl Tool for SearchAgentTool {
    fn name(&self) -> &str {
        "search_agent"
    }

    fn schema(&self) -> ToolSchema {
        obj_schema(
            "search_agent",
            "Search YOUR OWN archived direct subagents by their final state \
             handoff (goal / current state / pending). Returns each agent's \
             handle and digest. Use `send` with the handle as `channel` to revive \
             the agent with its saved state.",
            json!({
                "query": {"type": "string", "description": "Free-text query over goal/state/pending digests; empty lists all"}
            }),
            &[],
        )
    }

    async fn execute(&self, ctx: &ToolCtx<'_>, input: Value) -> Result<Value, ToolError> {
        let input: SearchAgentInput =
            serde_json::from_value(input).map_err(|e| ToolError::Input(e.to_string()))?;
        let session = ctx
            .session
            .ok_or_else(|| ToolError::Input("search_agent runs only inside a session".into()))?;
        let runtime = self.supervisor.host()?;
        let rows = crate::service::search_archived(&*runtime, session, &input.query).await?;
        let rendered: Vec<String> = rows
            .iter()
            .map(|row| {
                format!(
                    "  {} ({}) · goal: {} · pending: {}{}",
                    row.handle,
                    row.agent_type,
                    row.goal,
                    row.pending,
                    if row.degraded {
                        " · degraded handoff"
                    } else {
                        ""
                    }
                )
            })
            .collect();
        let output = if rendered.is_empty() {
            "No archived agents match.".to_string()
        } else {
            rendered.join("\n")
        };
        Ok(json!({
            "title": format!("{} archived agent(s)", rows.len()),
            "output": output,
            "agents": rows.iter().map(|row| json!({
                "handle": row.handle,
                "agent_type": row.agent_type,
                "session": row.session,
                "goal": row.goal,
                "pending": row.pending,
                "degraded": row.degraded,
            })).collect::<Vec<_>>(),
        }))
    }
}
