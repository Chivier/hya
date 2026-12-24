//! An immutable index for one final binding, including composed session views.
//! Source arrays are shared, so indexing an API or hook does not clone its owner.
//! Only use this index on paths where catalog membership is required.
use crate::agent_catalog::AgentCatalog;
use crate::bundle_apis::SourceApis;
use crate::hooks::HookEntry;
use crate::hya_bus::{
    Discovery, Endpoint, Error, MAX_ACCEPT, MAX_MATCHES, Match, MountHandler, Offer, Spec,
    StreamHandler,
};
use std::collections::{HashMap, hash_map::Entry};
use std::hash::BuildHasher;
use std::sync::Arc;

pub(super) struct SourceSlot {
    pub(super) id: Arc<str>,
    pub(super) instance: u64,
    pub(super) hooks: Arc<[HookEntry]>,
    pub(super) apis: Option<Arc<SourceApis>>,
    pub(super) offers: Arc<[Offer]>,
    pub(super) handlers: Arc<[MountHandler]>,
    pub(super) streams: Arc<[StreamHandler]>,
}

#[derive(Clone, Copy)]
struct Slot {
    source: usize,
    row: usize,
}

// A unique operation needs neither a copied string key nor a heap-allocated
// list. A shared bucket retains publication order, including equal digests.
struct Bucket {
    first: Slot,
    additional: Vec<Slot>,
}

impl Bucket {
    fn slots(&self) -> impl Iterator<Item = Slot> + '_ {
        std::iter::once(self.first).chain(self.additional.iter().copied())
    }
}

struct Active {
    index: usize,
    agentless: bool,
}

#[derive(Default)]
pub(super) struct SnapshotDirectory {
    active: HashMap<Arc<str>, Active>,
    sources: Vec<SourceSlot>,
    // Keep all majors in the same bucket so a visible, incompatible major
    // remains distinguishable from an entirely hidden operation.
    operations: HashMap<u64, Bucket>,
}

impl SnapshotDirectory {
    fn operation_key(&self, spec: &Spec) -> u64 {
        self.operations
            .hasher()
            .hash_one((&spec.namespace, &spec.operation))
    }

    pub(super) fn build(catalog: &AgentCatalog, sources: impl Iterator<Item = SourceSlot>) -> Self {
        let ids: HashMap<_, _> = catalog
            .bundles()
            .bundles()
            .iter()
            .map(|b| (b.identity().id.as_str(), b.agents().is_empty()))
            .collect();
        let mut dir = Self::default();
        let mut rows = 0;
        for source in sources {
            let Some(&agentless) = ids.get(source.id.as_ref()) else {
                continue;
            };
            let index = dir.sources.len();
            dir.active
                .insert(Arc::clone(&source.id), Active { index, agentless });
            rows += source.offers.len();
            dir.sources.push(source);
        }
        // Preserve source and declaration order. Hash iteration never elects a provider.
        dir.operations.reserve(rows);
        for (source, slot) in dir.sources.iter().enumerate() {
            for (row, offer) in slot.offers.iter().enumerate() {
                let target = Slot { source, row };
                match dir.operations.entry(dir.operation_key(&offer.spec)) {
                    Entry::Occupied(mut bucket) => bucket.get_mut().additional.push(target),
                    Entry::Vacant(entry) => {
                        entry.insert(Bucket {
                            first: target,
                            additional: Vec::new(),
                        });
                    }
                }
            }
        }
        dir
    }

    pub(super) fn contains(&self, id: &str) -> bool {
        self.active.contains_key(id)
    }

    pub(super) fn agentless(&self, id: &str) -> bool {
        self.active.get(id).is_some_and(|slot| slot.agentless)
    }

    pub(super) fn apis(&self, id: &str) -> Option<SourceApis> {
        let slot = self.active.get(id)?.index;
        self.sources[slot].apis.as_deref().cloned()
    }

    pub(super) fn hooks(&self, id: &str) -> &[HookEntry] {
        self.active
            .get(id)
            .map_or(&[], |s| &self.sources[s.index].hooks)
    }

    pub(super) fn instance_of(&self, id: &str) -> u64 {
        self.active
            .get(id)
            .map_or(0, |slot| self.sources[slot.index].instance)
    }

    /// The contracts one provider offers, in declaration order.
    pub(super) fn offers(&self, id: &str) -> &[Offer] {
        self.active
            .get(id)
            .map_or(&[], |s| &self.sources[s.index].offers)
    }

    pub(super) fn handler(&self, id: &str, point: &str) -> Option<&Arc<dyn Endpoint>> {
        let slot = self.active.get(id)?.index;
        self.sources[slot]
            .handlers
            .iter()
            .find(|h| h.point == point)
            .map(|h| &h.endpoint)
    }

    pub(super) fn streams(&self, id: &str) -> &[StreamHandler] {
        self.active
            .get(id)
            .map_or(&[], |s| &self.sources[s.index].streams)
    }

    pub(super) fn is_caller(&self, id: &str, instance: u64) -> bool {
        instance != 0
            && self
                .active
                .get(id)
                .is_some_and(|slot| self.sources[slot.index].instance == instance)
    }

    /// The one visible provider of exactly `spec` for streams, selected like
    /// `resolve` does for calls. A mount that only accepts streams has no
    /// offer, but its contract counts too.
    pub(super) fn resolve_stream(
        &self,
        spec: &Spec,
        preferred: Option<&str>,
        visible: impl Fn(&str, &Spec) -> bool,
    ) -> Result<&str, Error> {
        spec.validate()?;
        check_preferred(preferred)?;
        let same = |s: &Spec| s.namespace == spec.namespace && s.operation == spec.operation;
        let mut seen = false;
        let mut found = None;
        for slot in &self.sources {
            if preferred.is_some_and(|p| p != &*slot.id) {
                continue;
            }
            let offers = slot.offers.iter().map(|o| &o.spec);
            let streams = slot.streams.iter().filter_map(|h| h.spec.as_ref());
            let mut exact = false;
            for s in offers.chain(streams) {
                if same(s) && visible(&slot.id, s) {
                    seen = true;
                    exact |= s == spec;
                }
            }
            if exact && found.replace(&*slot.id).is_some() {
                return Err(Error::Ambiguous);
            }
        }
        found.ok_or(if seen {
            Error::Incompatible
        } else {
            Error::Missing
        })
    }

    pub(super) fn resolve(
        &self,
        accept: &[Spec],
        preferred: Option<&str>,
        visible: impl Fn(&str, &Spec) -> bool,
    ) -> Result<Resolution<'_>, Error> {
        let first = accept.first().ok_or(Error::Invalid)?;
        if accept.len() > MAX_ACCEPT {
            return Err(Error::Limit);
        }
        check_preferred(preferred)?;
        // At most eight revisions, usually one. Keep the request borrowed.
        for (index, s) in accept.iter().enumerate() {
            s.validate()?;
            if s.namespace != first.namespace
                || s.operation != first.operation
                || s.major != first.major
                || accept[..index].iter().any(|a| a.revision == s.revision)
            {
                return Err(Error::Invalid);
            }
        }
        let bucket = self
            .operations
            .get(&self.operation_key(first))
            .ok_or(Error::Missing)?;
        let mut seen = false;
        let mut matches = Resolution::default();
        let mut highest = 0;
        for Slot { source, row } in bucket.slots() {
            let slot = &self.sources[source];
            let offer = &slot.offers[row];
            let s = &offer.spec;
            // The keyed hash only narrows candidates. Resolve collisions before
            // applying visibility so an unrelated operation can never be disclosed.
            if s.namespace != first.namespace
                || s.operation != first.operation
                || preferred.is_some_and(|p| p != &*slot.id)
                || !visible(&slot.id, s)
            {
                continue;
            }
            seen = true;
            if first.major != s.major
                || !accept
                    .iter()
                    .any(|a| a.revision == s.revision && a.schema_sha256 == s.schema_sha256)
            {
                continue;
            }
            let index = matches.push((&slot.id, offer))?;
            if s.revision > highest {
                highest = s.revision;
                matches.winner = Some(index);
            } else if s.revision == highest {
                matches.winner = None;
            }
        }
        if matches.first.is_none() {
            return Err(if seen {
                Error::Incompatible
            } else {
                Error::Missing
            });
        }
        Ok(matches)
    }
}

fn check_preferred(preferred: Option<&str>) -> Result<(), Error> {
    if preferred.is_some_and(|p| p.trim().is_empty() || p.len() > 128) {
        return Err(Error::Invalid);
    }
    Ok(())
}

type Candidate<'a> = (&'a str, &'a Offer);

/// Keep the usual single hit inline. A caller that only needs the winner
/// never copies losing contracts. Still scan for ties and the 33rd match.
#[derive(Default)]
pub struct Resolution<'a> {
    first: Option<Candidate<'a>>,
    rest: Vec<Candidate<'a>>,
    winner: Option<usize>,
}

impl<'a> Resolution<'a> {
    fn push(&mut self, row: Candidate<'a>) -> Result<usize, Error> {
        if self.first.is_none() {
            self.first = Some(row);
            return Ok(0);
        }
        if self.rest.len() == MAX_MATCHES - 1 {
            return Err(Error::Limit);
        }
        self.rest.push(row);
        Ok(self.rest.len())
    }

    fn public((provider, offer): Candidate<'_>) -> Match {
        Match {
            provider: provider.into(),
            spec: offer.spec.clone(),
        }
    }

    pub fn discovery(self) -> Discovery {
        Discovery {
            matches: self
                .first
                .into_iter()
                .chain(self.rest)
                .map(Self::public)
                .collect(),
            selected_index: self.winner,
        }
    }

    pub fn single(self) -> Result<(Match, &'a Offer), Error> {
        let index = self.winner.ok_or(Error::Ambiguous)?;
        let row = self
            .first
            .into_iter()
            .chain(self.rest)
            .nth(index)
            .ok_or(Error::Missing)?;
        Ok((Self::public(row), row.1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hya_bus::{CallContext, Endpoint, Reply};
    use futures::future::BoxFuture;

    struct Probe;
    impl Endpoint for Probe {
        fn execute<'a>(
            &'a self,
            _: CallContext,
            _: Option<&'a Spec>,
            _: Vec<u8>,
        ) -> BoxFuture<'a, Result<Reply, Error>> {
            unreachable!("resolving contracts does not dispatch")
        }
    }

    #[test]
    fn hash_collisions_are_hidden_before_policy_and_selection() -> Result<(), Error> {
        let mut directory = SnapshotDirectory::default();
        let offer = |namespace: &str, operation: &str| Offer {
            spec: Spec {
                namespace: namespace.into(),
                operation: operation.into(),
                major: 1,
                revision: 1,
                schema_sha256: [1; 32],
            },
            endpoint: Arc::new(Probe),
        };
        let requested = offer("test/text", "normalize").spec;
        let key = directory.operation_key(&requested);
        directory.sources.push(SourceSlot {
            id: "test/provider".into(),
            instance: 1,
            hooks: Arc::default(),
            apis: None,
            offers: Arc::from([
                offer("other/text", "normalize"),
                offer("test/text", "trim"),
                offer("test/text", "normalize"),
            ]),
            handlers: Arc::default(),
            streams: Arc::default(),
        });
        let bucket = Bucket {
            first: Slot { source: 0, row: 0 },
            additional: vec![Slot { source: 0, row: 1 }],
        };
        directory.operations.insert(key, bucket);
        let resolve = |d: &SnapshotDirectory| {
            d.resolve(std::slice::from_ref(&requested), None, |_, spec| {
                assert_eq!(spec, &requested);
                true
            })
            .and_then(|r| r.single().map(|(m, _)| m.spec))
        };
        assert_eq!(resolve(&directory), Err(Error::Missing));
        directory
            .operations
            .get_mut(&key)
            .ok_or(Error::Missing)?
            .additional
            .push(Slot { source: 0, row: 2 });
        assert_eq!(resolve(&directory)?, requested);
        Ok(())
    }
}
