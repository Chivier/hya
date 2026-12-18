use crate::builtin_agents::{BARE_AGENT_ID, core_agent, core_agent_digest};
use crate::bundle::{AgentRole, BundleCatalog, BundleError as E, ModelPolicy, SPAWN_ANY_AGENT};
use hya_domain::domain::{AgentName, ModelRef};
use std::{borrow::Cow, collections::BTreeMap, sync::Arc};

const ID_DOMAIN: &[u8] = b"hya.core.agent-catalog.semantic-identity/v1";
type R<T> = Result<T, E>;

/// Model assignments declared for the core and each bundle, before runtime binding.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AgentModelConfiguration {
    pub builtin: BTreeMap<String, ModelRef>,
    pub bundles: BTreeMap<String, BTreeMap<String, ModelRef>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentOrigin<'a> {
    Builtin,
    Bundle { bundle_id: &'a str },
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentDefinition<'a> {
    pub stable_id: &'a str,
    pub private: bool,
    pub description: Option<&'a str>,
    pub role: AgentRole,
    pub color: Option<&'a str>,
    pub prompt: Option<&'a str>,
    pub model_policy: Cow<'a, ModelPolicy>,
    pub workdir: Option<&'a str>,
    pub origin: AgentOrigin<'a>,
}
#[derive(Debug)]
pub struct AgentCatalog {
    bundles: Arc<BundleCatalog>,
}
impl AgentOrigin<'_> {
    pub const fn is_builtin(&self) -> bool {
        matches!(self, Self::Builtin)
    }
    pub const fn bundle_id(&self) -> Option<&str> {
        match self {
            Self::Builtin => None,
            Self::Bundle { bundle_id } => Some(bundle_id),
        }
    }
}
impl AgentDefinition<'_> {
    pub const fn selector_mode(&self) -> &'static str {
        self.role.selector_mode()
    }
}
impl AgentCatalog {
    pub fn new(bundles: Arc<BundleCatalog>) -> R<Self> {
        for b in bundles.bundles() {
            if let Some(a) = b.agents().iter().find(|a| a.id.as_str() == BARE_AGENT_ID) {
                return Err(E::BuiltinAgentIdShadowed {
                    bundle_id: b.identity().id.clone(),
                    agent_id: a.id.as_str().into(),
                });
            }
        }
        Ok(Self { bundles })
    }
    fn declared_default(&self) -> Option<&str> {
        let bs = self.bundles.bundles();
        bs.iter()
            .find_map(|b| b.default_agent())
            .map(AgentName::as_str)
    }
    fn has_core(&self) -> bool {
        self.declared_default().is_none()
    }
    pub fn default_agent_id(&self) -> &str {
        self.declared_default().unwrap_or(BARE_AGENT_ID)
    }
    pub fn bundles(&self) -> &Arc<BundleCatalog> {
        &self.bundles
    }
    pub fn semantic_identity_v1(&self) -> Option<Vec<u8>> {
        let bid = match self.bundles.semantic_identity_v1() {
            Some(id) => id,
            None if self.bundles.bundles().is_empty() => &[],
            None => return None,
        };
        let core: &[u8] = if self.has_core() {
            core_agent_digest()
        } else {
            &[]
        };
        let mut out = Vec::new();
        for s in [ID_DOMAIN, core, bid] {
            out.extend_from_slice(&(s.len() as u64).to_be_bytes());
            out.extend_from_slice(s);
        }
        Some(out)
    }
    pub fn resolve(&self, r: &str) -> Option<AgentDefinition<'_>> {
        let (a, origin) = if r == BARE_AGENT_ID && self.has_core() {
            (core_agent(), AgentOrigin::Builtin)
        } else {
            let (bundle_id, a) = self.bundles.resolve_agent_entry(r)?;
            (a, AgentOrigin::Bundle { bundle_id })
        };
        Some(AgentDefinition {
            stable_id: a.id.as_str(),
            private: a.private,
            description: a.description.as_deref(),
            role: a.role,
            color: a.color.as_deref(),
            prompt: a.prompt.as_deref(),
            model_policy: Cow::Borrowed(&a.model_policy),
            workdir: a.workdir.as_deref(),
            origin,
        })
    }
    pub(crate) fn require(&self, r: &str) -> R<AgentDefinition<'_>> {
        self.resolve(r)
            .ok_or_else(|| E::UnknownAgentId { agent_id: r.into() })
    }
    pub fn all(&self) -> Vec<AgentDefinition<'_>> {
        let ids = self.has_core().then_some(BARE_AGENT_ID).into_iter().chain(
            self.bundles
                .bundles()
                .iter()
                .flat_map(|b| b.agents())
                .map(|a| a.id.as_str()),
        );
        let mut out: Vec<_> = ids.filter_map(|id| self.resolve(id)).collect();
        out.sort_unstable_by(|a, b| a.stable_id.cmp(b.stable_id));
        out
    }
    pub fn selectable(&self) -> Vec<AgentDefinition<'_>> {
        self.all().into_iter().filter(|a| !a.private).collect()
    }
    pub fn resolve_spawn(&self, c: &str, r: &str) -> R<AgentDefinition<'_>> {
        self.resolve_run(c, r, true)
    }
    pub fn resolve_agent_run(&self, c: &str, r: &str) -> R<AgentDefinition<'_>> {
        self.resolve_run(c, r, false)
    }
    pub fn spawnable(&self, c: &str) -> R<Vec<AgentDefinition<'_>>> {
        Ok(match self.spawn_scope(c)? {
            None => self.selectable(),
            Some(xs) => xs.iter().filter_map(|t| self.resolve(t.as_str())).collect(),
        })
    }
    /// Whether `c` names `r` in its `can_spawn` list; `["*"]` names no agent.
    pub fn names_in_can_spawn(&self, c: &str, r: &str) -> bool {
        let (Ok(Some(xs)), Some(t)) = (self.spawn_scope(c), self.resolve(r)) else {
            return false;
        };
        xs.iter().any(|i| i.as_str() == t.stable_id)
    }
    fn resolve_run(&self, c: &str, r: &str, deny_priv: bool) -> R<AgentDefinition<'_>> {
        let (scope, t) = (self.spawn_scope(c)?, self.require(r)?);
        let ok = match scope {
            Some(xs) => xs.iter().any(|i| i.as_str() == t.stable_id),
            None => !deny_priv || !t.private,
        };
        ok.then_some(t).ok_or_else(|| E::AgentSpawnNotAllowed {
            caller: c.into(),
            agent_id: r.into(),
        })
    }
    fn spawn_scope(&self, c: &str) -> R<Option<&[AgentName]>> {
        if c == BARE_AGENT_ID && self.has_core() {
            return Ok(None);
        }
        let (_, a) = self
            .bundles
            .resolve_agent_entry(c)
            .ok_or_else(|| E::UnknownAgentId { agent_id: c.into() })?;
        Ok(match a.can_spawn.as_slice() {
            [only] if only.as_str() == SPAWN_ANY_AGENT => None,
            listed => Some(listed),
        })
    }
}
