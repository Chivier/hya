//! Agent defaults and category fallbacks shared by the application and CLI.
//! Constructing a default agent does not resolve a configuration or start an engine.
use crate::engine::{AgentSpec, CategoryRegistry};
use crate::provider::ReasoningEffort;
use hya_domain::domain::{AgentName, ModelRef};
use std::{collections::HashMap, path::PathBuf};

const HARNESS_AGENT_BASE: &str = "You are hya, a coding agent.";
pub(super) const BUILTIN_DEFAULT_AGENT_ID: &str = crate::engine::MAIN_AGENT_ID;

pub fn agent_base_with_model(model: &str, reasoning: Option<ReasoningEffort>) -> AgentSpec {
    AgentSpec {
        name: AgentName::new(BUILTIN_DEFAULT_AGENT_ID),
        model: ModelRef::new(model),
        system_prompt: HARNESS_AGENT_BASE.into(),
        workdir: PathBuf::new(),
        reasoning,
    }
}

pub(super) fn caller_workdir() -> PathBuf {
    std::env::current_dir()
        .ok()
        .and_then(|c| std::path::absolute(c).ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn agent_with_model(model: &str, reasoning: Option<ReasoningEffort>) -> AgentSpec {
    AgentSpec {
        workdir: caller_workdir(),
        ..agent_base_with_model(model, reasoning)
    }
}

pub fn category_model_fallbacks(categories: &CategoryRegistry) -> HashMap<ModelRef, Vec<ModelRef>> {
    let mut out = HashMap::new();
    for (_, cs) in categories.resolution_candidates() {
        for (i, c) in cs.iter().enumerate() {
            if cs.len() - i > 1 {
                out.entry(c.clone()).or_insert_with(|| cs[i..].to_vec());
            }
        }
    }
    out
}
