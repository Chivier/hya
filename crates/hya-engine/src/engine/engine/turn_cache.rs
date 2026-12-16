//! Bounded memoization for one engine. Builders run outside the locks and own
//! all policy decisions. Values in this module do not hold an engine or registry.
use crate::core_kernel::CoreError;
use crate::engine::{
    TurnBinding,
    model_binding::{AgentSpec, CodeTool},
    runtime_registry::CompiledResourceView,
};
use hya_domain::domain::{ConfigGeneration, ModelRef, ToolSchema};
use std::{
    collections::HashMap,
    hash::Hash,
    path::PathBuf,
    sync::{Arc, PoisonError, RwLock},
};

fn insert<K: Eq + Hash, V>(cache: &RwLock<HashMap<K, V>>, key: K, value: V) {
    let mut entries = cache.write().unwrap_or_else(PoisonError::into_inner);
    // Tool implementations may release resources on drop. Retire outside the lock.
    let retired = (entries.len() >= 64).then(|| std::mem::take(&mut *entries));
    let previous = entries.insert(key, value);
    drop(entries);
    drop((previous, retired));
}

struct CachedOfferedTools {
    res: std::sync::Weak<CompiledResourceView>,
    tools: Vec<ToolSchema>,
}

type OfferedToolsKey = (usize, String, Option<(String, bool)>);

// Retain templates only for the lifetime of this engine family. Separate engines
// can share a catalog without sharing prompts, agent bindings or offered tools.
#[derive(Default)]
pub(super) struct TurnCaches {
    offered: RwLock<HashMap<OfferedToolsKey, CachedOfferedTools>>,
    agents: RwLock<HashMap<BoundAgentKey, CachedBoundAgent>>,
    prompts: RwLock<HashMap<u64, CachedPromptMeta>>,
}

#[cfg(test)]
impl TurnCaches {
    pub(super) fn counts(&self) -> (usize, usize, usize) {
        (
            self.agents
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .len(),
            self.offered
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .len(),
            self.prompts
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .len(),
        )
    }
}

struct CachedBoundAgent {
    input: AgentSpec,
    effective: AgentSpec,
    roster: Arc<[crate::tool::AgentDef]>,
    resources: Arc<CompiledResourceView>,
}

type BoundAgentKey = (
    u64,
    u64,
    PathBuf,
    crate::engine::catalog_scope::ScopeKey,
    String,
);

fn same_agent_spec(a: &AgentSpec, b: &AgentSpec) -> bool {
    a.name == b.name
        && a.model == b.model
        && a.system_prompt == b.system_prompt
        && a.workdir == b.workdir
        && a.reasoning == b.reasoning
}

type BoundAgentResources = (
    AgentSpec,
    Arc<[crate::tool::AgentDef]>,
    Arc<CompiledResourceView>,
);

struct CachedPromptMeta {
    generation: ConfigGeneration,
    tokenizer: String,
    system: String,
    tools: Vec<ToolSchema>,
    digests: (String, String),
    overhead_tokens: usize,
}

fn prompt_meta_key(
    generation: ConfigGeneration,
    tokenizer: &str,
    system: &str,
    tools: &[ToolSchema],
) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    generation.get().hash(&mut h);
    tokenizer.hash(&mut h);
    system.hash(&mut h);
    tools.len().hash(&mut h);
    for t in tools {
        t.name.as_str().hash(&mut h);
        t.description.len().hash(&mut h);
    }
    h.finish()
}

impl TurnCaches {
    pub(super) fn agent(
        &self,
        agent: &AgentSpec,
        bound_agent: &str,
        binding: &TurnBinding,
        build: impl FnOnce() -> Result<BoundAgentResources, CoreError>,
    ) -> Result<BoundAgentResources, CoreError> {
        let key = (
            binding.binding_revision(),
            binding.generation().get(),
            binding.workdir().to_path_buf(),
            binding.scope().key().clone(),
            bound_agent.to_owned(),
        );
        if let Some(hit) = self
            .agents
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .filter(|e| same_agent_spec(&e.input, agent))
            .map(|e| {
                (
                    e.effective.clone(),
                    Arc::clone(&e.roster),
                    Arc::clone(&e.resources),
                )
            })
        {
            return Ok(hit);
        }
        let (eff, roster, res) = build()?;
        insert(
            &self.agents,
            key,
            CachedBoundAgent {
                input: agent.clone(),
                effective: eff.clone(),
                roster: Arc::clone(&roster),
                resources: Arc::clone(&res),
            },
        );
        Ok((eff, roster, res))
    }

    pub(super) fn offered(
        &self,
        resources: &Arc<CompiledResourceView>,
        model: &ModelRef,
        code: Option<&CodeTool>,
        build: impl FnOnce() -> Vec<ToolSchema>,
    ) -> Vec<ToolSchema> {
        let key = (
            Arc::as_ptr(resources) as usize,
            model.as_str().to_owned(),
            code.map(|c| (c.name.to_string(), c.exclusive)),
        );
        let res = Arc::downgrade(resources);
        if let Some(hit) = self
            .offered
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .filter(|e| e.res.ptr_eq(&res))
            .map(|e| e.tools.clone())
        {
            return hit;
        }
        let tools = build();
        insert(
            &self.offered,
            key,
            CachedOfferedTools {
                res,
                tools: tools.clone(),
            },
        );
        tools
    }

    pub(super) fn prompt(
        &self,
        generation: ConfigGeneration,
        tokenizer: &str,
        system: &str,
        tools: &[ToolSchema],
        build: impl FnOnce() -> Result<((String, String), usize), CoreError>,
    ) -> Result<((String, String), usize), CoreError> {
        let key = prompt_meta_key(generation, tokenizer, system, tools);
        if let Some(hit) = self
            .prompts
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .filter(|e| {
                e.generation == generation
                    && e.tokenizer == tokenizer
                    && e.system == system
                    && e.tools == tools
            })
            .map(|e| (e.digests.clone(), e.overhead_tokens))
        {
            return Ok(hit);
        }
        let (digests, overhead_tokens) = build()?;
        insert(
            &self.prompts,
            key,
            CachedPromptMeta {
                generation,
                tokenizer: tokenizer.to_owned(),
                system: system.to_owned(),
                tools: tools.to_vec(),
                digests: digests.clone(),
                overhead_tokens,
            },
        );
        Ok((digests, overhead_tokens))
    }
}
