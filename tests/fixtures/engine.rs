//! Common agent, session, and tool values for engine scenarios.
//! Keep non-default fields at the call site when testing special cases.
#![allow(dead_code)]

use hya_engine::engine::{AgentSpec, CreateSession};
use hya_native_v3_wire::domain::{
    AgentName, ModelRef, SessionId, SessionKind, ToolName, ToolSchema,
};
use std::path::PathBuf;

pub(crate) fn agent(
    name: impl Into<AgentName>,
    model: impl Into<ModelRef>,
    workdir: PathBuf,
) -> AgentSpec {
    AgentSpec {
        name: name.into(),
        model: model.into(),
        system_prompt: String::new(),
        workdir,
        reasoning: None,
    }
}

pub(crate) fn project(
    parent: Option<SessionId>,
    agent: impl Into<AgentName>,
    model: impl Into<ModelRef>,
    workdir: impl Into<String>,
) -> CreateSession {
    CreateSession {
        parent,
        agent: agent.into(),
        model: model.into(),
        workdir: workdir.into(),
        project: None,
        kind: SessionKind::Project,
        additional_roots: Vec::new(),
    }
}

pub(crate) fn tool(
    name: impl Into<ToolName>,
    description: impl Into<String>,
    input_schema: serde_json::Value,
) -> ToolSchema {
    ToolSchema {
        name: name.into(),
        description: description.into(),
        input_schema,
        output_schema: None,
    }
}

pub(crate) fn object_tool(name: impl Into<ToolName>, description: impl Into<String>) -> ToolSchema {
    tool(name, description, serde_json::json!({"type": "object"}))
}
