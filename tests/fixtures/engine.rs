//! Common agent, session, and tool values for engine scenarios.
//! Keep non-default fields at the call site when testing special cases.
#![allow(dead_code)]

use hya_engine::engine::{AgentSpec, CreateSession, SessionEngine};
use hya_native_v3_wire::domain::bundle::{
    AgentRole, Bundle, BundleIdentity, BundleToolPlane, HandoffPolicy, ModelPolicy, PreparedAgent,
    ResourceView,
};
use hya_native_v3_wire::domain::{
    AgentName, FinishReason, MessageId, ModelRef, SessionId, SessionKind, ToolName, ToolSchema,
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

pub(crate) fn prepared_agent(id: &str, role: AgentRole) -> PreparedAgent {
    PreparedAgent {
        private: false,
        id: AgentName::new(id),
        role,
        description: None,
        color: None,
        prompt: None,
        prompt_source: None,
        prompt_digest: None,
        model_policy: ModelPolicy::default(),
        workdir: None,
        resource_view: ResourceView::default(),
        can_spawn: Vec::new(),
        hook_refs: Vec::new(),
        advertise: Vec::new(),
        handoff: HandoffPolicy::Model,
    }
}

pub(crate) fn agent_bundle(
    id: String,
    version: &str,
    digest: String,
    agent: PreparedAgent,
) -> Bundle {
    Bundle {
        profile: None,
        services: None,
        check: None,
        format_version: 5,
        identity: BundleIdentity {
            id,
            version: version.into(),
            publisher: "hya-tests".into(),
        },
        namespace: None,
        digest,
        agents: vec![agent],
        skills: Vec::new(),
        tools: Vec::new(),
        mcp: Vec::new(),
        hooks: Vec::new(),
        extensions: Vec::new(),
        tui: None,
        schemas: Vec::new(),
        process: None,
        apis: Vec::new(),
        commands: Vec::new(),
        runtime: None,
        permission_modes: Vec::new(),
        cli: Vec::new(),
        requires: Vec::new(),
        default_agent: None,
        overrides: None,
        tool_plane: BundleToolPlane::InternalPublic,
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

/// Successful admission and completion. Tests of cancellation or failure use the full API.
pub(crate) trait TestTurn {
    async fn admit_ok(&self, session: SessionId, text: String) -> MessageId;
    async fn run_turn_ok(&self, session: SessionId, agent: &AgentSpec) -> FinishReason;

    async fn expect_stop(&self, session: SessionId, agent: &AgentSpec) {
        assert_eq!(self.run_turn_ok(session, agent).await, FinishReason::Stop);
    }
}

#[allow(clippy::unwrap_used)]
impl TestTurn for SessionEngine {
    async fn admit_ok(&self, session: SessionId, text: String) -> MessageId {
        self.admit_user_prompt(session, text).await.unwrap()
    }

    async fn run_turn_ok(&self, session: SessionId, agent: &AgentSpec) -> FinishReason {
        self.run_turn(session, agent, tokio_util::sync::CancellationToken::new())
            .await
            .unwrap()
    }
}
