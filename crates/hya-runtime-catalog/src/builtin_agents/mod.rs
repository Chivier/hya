use crate::bundle::{AgentRole, PreparedAgent};
use hya_domain::domain::AgentName;
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

pub const BARE_AGENT_ID: &str = "hya-bare";
pub const MAIN_AGENT_ID: &str = "hya-main";

pub(crate) fn core_agent() -> &'static PreparedAgent {
    static AGENT: OnceLock<PreparedAgent> = OnceLock::new();
    AGENT.get_or_init(|| PreparedAgent {
        id: AgentName::new(BARE_AGENT_ID),
        description: Some("Minimal bare coding agent (standard kernel primitives)".into()),
        role: AgentRole::Main,
        color: None,
        prompt: None,
        prompt_source: None,
        prompt_digest: None,
        model_policy: Default::default(),
        workdir: None,
        resource_view: Default::default(),
        can_spawn: Vec::new(),
        private: false,
        advertise: Vec::new(),
        handoff: Default::default(),
        hook_refs: Vec::new(),
    })
}
pub(crate) fn core_agent_digest() -> &'static [u8; 32] {
    static DIGEST: OnceLock<[u8; 32]> = OnceLock::new();
    DIGEST.get_or_init(|| Sha256::digest(b"hya/bare:core-agent:hya-bare:v1").into())
}
