//! Prepared bundle values with no dependency on session execution.
#![allow(dead_code)]

use hya_domain::domain::AgentName;
use hya_domain::domain::bundle::{
    AgentRole, Bundle, BundleIdentity, BundleToolPlane, HandoffPolicy, ModelPolicy, PreparedAgent,
    ResourceView,
};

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
        mounts: None,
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
