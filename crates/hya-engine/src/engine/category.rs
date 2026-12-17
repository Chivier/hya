use crate::bundle::ModelPolicy;
use crate::engine::{agent_catalog::AgentDefinition as D, model_binding::AgentSpec};
use hya_domain::domain::ModelRef as M;
use std::collections::HashMap;

type OkFn<'a> = &'a dyn Fn(&M) -> bool;

pub fn resolve_configured_agent_model(
    p: &ModelPolicy,
    cats: &CategoryRegistry,
    ok: OkFn<'_>,
) -> Option<M> {
    p.model
        .as_deref()
        .map(M::new)
        .or_else(|| Some(cats.resolve_servable(p.category.as_deref()?, ok)?.model))
}
pub(crate) fn eligible_agent_model_preference<'a>(
    d: &D<'_>,
    pref: Option<&'a M>,
    ok: OkFn<'_>,
) -> Option<&'a M> {
    let free = d.model_policy.model.is_none() && d.model_policy.category.is_none();
    free.then(|| pref.filter(|m| ok(m))).flatten()
}
pub fn apply_agent_model_preference(
    mut a: AgentSpec,
    d: &D<'_>,
    pref: Option<&M>,
    ok: OkFn<'_>,
) -> AgentSpec {
    if let Some(m) = eligible_agent_model_preference(d, pref, ok) {
        a.model = m.clone();
    }
    a
}
#[derive(Clone, Debug)]
pub struct CategoryEntry {
    pub model: M,
    pub fallback: Vec<M>,
}
#[derive(Clone, Debug)]
pub struct ResolvedCategory {
    pub category: String,
    pub model: M,
    pub fallback_chain: Vec<M>,
}
#[derive(Clone, Debug, Default)]
pub struct CategoryRegistry {
    entries: HashMap<String, CategoryEntry>,
}
impl CategoryEntry {
    pub fn from_candidates(cs: &[String]) -> Option<Self> {
        let mut it = cs
            .iter()
            .map(|c| c.trim())
            .filter(|c| !c.is_empty())
            .map(M::new);
        Some(Self {
            model: it.next()?,
            fallback: it.collect(),
        })
    }
    fn chain(&self) -> Vec<M> {
        std::iter::once(&self.model)
            .chain(&self.fallback)
            .cloned()
            .collect()
    }
}
impl CategoryRegistry {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn from_entries(entries: HashMap<String, CategoryEntry>) -> Self {
        Self { entries }
    }
    pub fn resolution_candidates(&self) -> Vec<(String, Vec<M>)> {
        let mut out: Vec<_> = self
            .entries
            .iter()
            .map(|(k, e)| (k.clone(), e.chain()))
            .collect();
        out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        out
    }
    pub fn resolve(&self, cat: &str) -> Option<ResolvedCategory> {
        let e = self.entries.get(cat)?;
        Some(ResolvedCategory {
            category: cat.into(),
            model: e.model.clone(),
            fallback_chain: e.chain(),
        })
    }
    pub fn resolve_servable(&self, cat: &str, ok: impl Fn(&M) -> bool) -> Option<ResolvedCategory> {
        let mut r = self.resolve(cat)?;
        if let Some(m) = r.fallback_chain.iter().find(|c| ok(c)) {
            r.model = m.clone();
        }
        Some(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn category_failover_and_policy_precedence() {
        let e = CategoryEntry::from_candidates(&[" ".into(), "a/one".into(), "b/two".into()])
            .unwrap_or_else(|| unreachable!());
        let reg = CategoryRegistry::from_entries(HashMap::from([("fast".into(), e)]));
        assert_eq!(
            reg.resolve_servable("fast", |m| m.as_str() == "b/two")
                .map(|r| r.model.as_str().to_owned())
                .as_deref(),
            Some("b/two")
        );
        assert_eq!(
            reg.resolve_servable("fast", |_| false)
                .map(|r| r.model.as_str().to_owned())
                .as_deref(),
            Some("a/one")
        );
        let p = ModelPolicy {
            model: Some("c/direct".into()),
            category: Some("fast".into()),
            reasoning: None,
        };
        assert_eq!(
            resolve_configured_agent_model(&p, &reg, &|_| false)
                .as_ref()
                .map(M::as_str),
            Some("c/direct")
        );
    }
}
