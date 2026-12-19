//! Materialize agent specifications, prompts and tool rosters from a bound catalog.
use super::{AgentSpec, SideCallOptions};
use crate::core_kernel::CoreError;
use crate::engine::{
    CategoryRegistry, TurnBinding, agent_catalog::AgentDefinition,
    runtime_registry::CompiledResourceView,
};
use crate::provider::ReasoningEffort;
use crate::tool::{AgentDef, ResolvedTool};
use hya_domain::domain::{AgentName, ModelRef};
use std::collections::BTreeSet;
use std::sync::Arc;

pub(super) fn effective_agent_for_binding_with_sidecar_tools(
    agent: &AgentSpec,
    id: &str,
    b: &TurnBinding,
    guidance: Option<&str>,
    sidecar: &[ResolvedTool],
    inherited_denials: &BTreeSet<String>,
) -> Result<(AgentSpec, Arc<CompiledResourceView>), CoreError> {
    let (eff, policy) = (
        agent_with_guidance_layer(agent_from_definition(agent, id, b)?, guidance),
        b.agent_resource_policy(id)
            .map_err(CoreError::bundle)?
            .with_inherited_denials(inherited_denials.clone()),
    );
    let res = if sidecar.is_empty() {
        b.compile_agent_resources(&policy)
    } else {
        b.compile_agent_resources_with_sidecar_tools(&policy, sidecar)
    }
    .map_err(CoreError::bundle)?;
    Ok((agent_with_bound_skills(eff, res.as_ref()), res))
}
pub(super) fn agent_from_definition(
    agent: &AgentSpec,
    id: &str,
    b: &TurnBinding,
) -> Result<AgentSpec, CoreError> {
    let def = b
        .resolve_agent(id)
        .ok_or_else(|| CoreError::AgentDefinitionMissing {
            agent_id: id.to_string(),
        })?;
    let mut eff = agent.clone();
    eff.name = AgentName::new(def.stable_id);
    eff.workdir = b.workdir().to_path_buf();
    if let Some(p) = def.prompt {
        eff.system_prompt = p.to_string();
    }
    if let Some(r) = def
        .model_policy
        .reasoning
        .as_deref()
        .and_then(ReasoningEffort::parse)
    {
        eff.reasoning = Some(r);
    }
    Ok(eff)
}
fn append_section(mut agent: AgentSpec, extra: Option<&str>) -> AgentSpec {
    let Some(extra) = extra.map(str::trim).filter(|t| !t.is_empty()) else {
        return agent;
    };
    let base = agent.system_prompt.trim_end();
    agent.system_prompt = if base.is_empty() {
        extra.to_string()
    } else {
        format!("{base}\n\n{extra}")
    };
    agent
}
pub(super) fn agent_with_guidance_layer(agent: AgentSpec, g: Option<&str>) -> AgentSpec {
    append_section(agent, g)
}
pub(super) fn agent_with_bound_skills(eff: AgentSpec, res: &CompiledResourceView) -> AgentSpec {
    append_section(eff, res.skills_prompt_section().as_deref())
}
pub(super) fn agent_roster(b: &TurnBinding, caller: &str) -> Result<Arc<[AgentDef]>, CoreError> {
    Ok(b.spawnable_agents(caller)
        .map_err(CoreError::bundle)?
        .iter()
        .map(|a| {
            let authored = a.model_policy.reasoning.clone();
            AgentDef {
                name: a.stable_id.to_string(),
                description: a.description.map(str::to_string),
                category: a.model_policy.category.clone(),
                mode: a.selector_mode().to_string(),
                effort_source: authored.as_ref().map(|_| "authored".to_string()),
                effort: authored,
            }
        })
        .collect::<Vec<_>>()
        .into())
}
pub(super) fn side_call_options_from_definition(
    def: &AgentDefinition<'_>,
    categories: &CategoryRegistry,
    pref: Option<&ModelRef>,
    is_servable: &dyn Fn(&ModelRef) -> bool,
) -> SideCallOptions {
    SideCallOptions {
        system: def.prompt.map(str::to_string),
        model: crate::engine::category::resolve_configured_agent_model(
            &def.model_policy,
            categories,
            is_servable,
        )
        .or_else(|| {
            crate::engine::category::eligible_agent_model_preference(def, pref, is_servable)
                .cloned()
        }),
        reasoning: def
            .model_policy
            .reasoning
            .as_deref()
            .and_then(ReasoningEffort::parse),
    }
}
