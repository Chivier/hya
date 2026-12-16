//! An immutable index for one final binding, including composed session views.
//! Source arrays are shared, so indexing an API or hook does not clone its owner.
//! Only use this index on paths where catalog membership is required.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use super::{
    AgentCatalog, HookChain, HookEntry, RefRes, RuntimeSource, RuntimeSourceId, RuntimeSourceKind,
    SourceApis, TurnBinding, inv,
};
use crate::engine::hya_bus::{
    Discovery, Error, MAX_ACCEPT, MAX_MATCHES, MAX_OFFERS, Match, Offer, Spec,
};

struct SourceSlot {
    id: Arc<str>,
    agentless: bool,
    instance: u64,
    hooks: Arc<[HookEntry]>,
    apis: Option<Arc<SourceApis>>,
    offers: Arc<[Offer]>,
}

#[derive(Clone, Copy)]
struct Slot {
    source: usize,
    row: usize,
}

#[derive(Default)]
pub(super) struct SnapshotDirectory {
    active: HashMap<Arc<str>, usize>,
    sources: Vec<SourceSlot>,
    // Keep all majors in the same bucket so a visible, incompatible major
    // remains distinguishable from an entirely hidden operation.
    operations: HashMap<String, HashMap<String, Vec<Slot>>>,
}

impl RuntimeSource {
    pub fn with_bus(mut self, offers: Vec<Offer>) -> Self {
        self.offers = offers.into();
        self
    }

    pub(super) fn validate_bus(&self) -> RefRes<()> {
        if self.offers.is_empty() {
            return Ok(());
        }
        if self.id.kind != RuntimeSourceKind::Bundle || self.offers.len() > MAX_OFFERS {
            return Err(inv(format!("invalid capability source {}", self.id)));
        }
        let mut seen = HashSet::new();
        for Offer { spec, .. } in self.offers.iter() {
            if spec.validate().is_err()
                || !seen.insert((&spec.namespace, &spec.operation, spec.major, spec.revision))
            {
                return Err(inv(format!(
                    "invalid or duplicate capability in {}",
                    self.id
                )));
            }
        }
        Ok(())
    }

    pub(super) fn same_bus(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.offers, &other.offers)
            || (self.offers.len() == other.offers.len()
                && self
                    .offers
                    .iter()
                    .zip(other.offers.iter())
                    .all(|(a, b)| a.spec == b.spec && Arc::ptr_eq(&a.endpoint, &b.endpoint)))
    }
}

impl SnapshotDirectory {
    pub(super) fn build(
        catalog: &AgentCatalog,
        sources: &BTreeMap<RuntimeSourceId, RuntimeSource>,
    ) -> Self {
        let ids: HashMap<_, _> = catalog
            .bundles()
            .bundles()
            .iter()
            .map(|b| (b.identity().id.as_str(), b.agents().is_empty()))
            .collect();
        let mut dir = Self::default();
        // Preserve source and declaration order. Hash iteration never elects a provider.
        for (id, source) in sources {
            if id.kind != RuntimeSourceKind::Bundle {
                continue;
            }
            let Some(&agentless) = ids.get(id.configured_id()) else {
                continue;
            };
            let index = dir.sources.len();
            let provider: Arc<str> = Arc::from(id.configured_id());
            dir.active.insert(Arc::clone(&provider), index);
            for (row, offer) in source.offers.iter().enumerate() {
                dir.operations
                    .entry(offer.spec.namespace.clone())
                    .or_default()
                    .entry(offer.spec.operation.clone())
                    .or_default()
                    .push(Slot { source: index, row });
            }
            dir.sources.push(SourceSlot {
                id: provider,
                agentless,
                instance: source.bus_instance,
                hooks: Arc::clone(if source.native_hooks.is_empty() {
                    &source.hooks
                } else {
                    &source.native_hooks
                }),
                apis: source.apis.clone(),
                offers: Arc::clone(&source.offers),
            });
        }
        dir
    }

    pub(super) fn contains(&self, id: &str) -> bool {
        self.active.contains_key(id)
    }

    pub(super) fn agentless(&self, id: &str) -> bool {
        self.active
            .get(id)
            .is_some_and(|&i| self.sources[i].agentless)
    }

    pub(super) fn apis(&self, id: &str) -> Option<SourceApis> {
        let slot = *self.active.get(id)?;
        self.sources[slot].apis.as_deref().cloned()
    }

    pub(super) fn hooks(&self, id: &str) -> &[HookEntry] {
        self.active.get(id).map_or(&[], |&s| &self.sources[s].hooks)
    }

    fn resolve(
        &self,
        accept: &[Spec],
        preferred: Option<&str>,
        visible: impl Fn(&str, &Spec) -> bool,
    ) -> Result<Resolution<'_>, Error> {
        let first = accept.first().ok_or(Error::Invalid)?;
        if accept.len() > MAX_ACCEPT {
            return Err(Error::Limit);
        }
        if preferred.is_some_and(|p| p.trim().is_empty() || p.len() > 128) {
            return Err(Error::Invalid);
        }
        let mut schemas = HashMap::with_capacity(accept.len());
        for s in accept {
            s.validate()?;
            if s.namespace != first.namespace
                || s.operation != first.operation
                || s.major != first.major
                || schemas.insert(s.revision, &s.schema_sha256).is_some()
            {
                return Err(Error::Invalid);
            }
        }
        let bucket = self
            .operations
            .get(&first.namespace)
            .and_then(|ops| ops.get(&first.operation))
            .ok_or(Error::Missing)?;
        let mut seen = false;
        let mut matches = Vec::new();
        let mut highest = 0;
        let mut winner = None;
        for &Slot { source, row } in bucket {
            let slot = &self.sources[source];
            let offer = &slot.offers[row];
            let s = &offer.spec;
            if preferred.is_some_and(|p| p != &*slot.id) || !visible(&slot.id, s) {
                continue;
            }
            seen = true;
            if first.major != s.major || schemas.get(&s.revision).copied() != Some(&s.schema_sha256)
            {
                continue;
            }
            if matches.len() == MAX_MATCHES {
                return Err(Error::Limit);
            }
            if s.revision > highest {
                highest = s.revision;
                winner = Some((matches.len(), offer));
            } else if s.revision == highest {
                winner = None;
            }
            matches.push(Match {
                provider: slot.id.to_string(),
                spec: s.clone(),
            });
        }
        if matches.is_empty() {
            return Err(if seen {
                Error::Incompatible
            } else {
                Error::Missing
            });
        }
        Ok(Resolution { matches, winner })
    }
}

pub(crate) struct Resolution<'a> {
    matches: Vec<Match>,
    winner: Option<(usize, &'a Offer)>,
}

impl<'a> Resolution<'a> {
    pub(crate) fn discovery(self) -> Discovery {
        Discovery {
            matches: self.matches,
            selected_index: self.winner.map(|(i, _)| i),
        }
    }
    pub(crate) fn single(mut self) -> Result<(Match, &'a Offer), Error> {
        let (index, offer) = self.winner.ok_or(Error::Ambiguous)?;
        Ok((self.matches.swap_remove(index), offer))
    }
}

impl TurnBinding {
    /// Source selection for the legacy declared chain. Only the named bundle
    /// entries use the active set. Keep native and global sources unfiltered.
    pub fn declared_hook_chain(&self, process: &HookChain, agent: &str, point: &str) -> HookChain {
        let owner = point.split_once(':').map(|(o, _)| o);
        let is_owner = self
            .resolve_agent(agent)
            .is_some_and(|a| a.origin.bundle_id() == owner);
        let selected = self.bundle_hooks_for_agent(if is_owner {
            crate::engine::MAIN_AGENT_ID
        } else {
            agent
        });
        let agentless = self
            .bundle_catalog()
            .bundles()
            .iter()
            .filter(|b| b.agents().is_empty() && Some(b.identity().id.as_str()) != owner)
            .flat_map(|b| self.bundle_hook_entries(&b.identity().id).iter().cloned());
        let last = owner
            .into_iter()
            .flat_map(|o| self.bundle_hook_entries(o).iter().cloned());
        process.with_distinct_hooks(
            self.native_hooks()
                .cloned()
                .chain(self.global_plugin_hooks())
                .chain(agentless)
                .chain(selected)
                .chain(last),
        )
    }

    pub(crate) fn resolve_bus(
        &self,
        caller: &str,
        caller_instance: u64,
        accept: &[Spec],
        preferred: Option<&str>,
        allow: impl Fn(&str, &Spec) -> bool,
    ) -> Result<Resolution<'_>, Error> {
        let dir = &self.snapshot.directory;
        let trusted = |id: &str| {
            self.project_bundle_dirs()
                .get(id)
                .is_none_or(|p| self.allows_bundle_dir(p))
        };
        // An active old caller may outlive a global switch. Only its own
        // pinned view can authorize it, never a replacement with the same ID.
        let slot = *dir.active.get(caller).ok_or(Error::Denied)?;
        if caller_instance == 0 || dir.sources[slot].instance != caller_instance || !trusted(caller)
        {
            return Err(Error::Denied);
        }
        dir.resolve(accept, preferred, |id, s| {
            id != caller && trusted(id) && allow(id, s)
        })
    }
}
