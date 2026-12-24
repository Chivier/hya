//! Adapt runtime sources to the index and apply session visibility on lookup.
use super::directory::{Resolution, SourceSlot};
use super::{RefRes, RuntimeSource, RuntimeSourceKind, TurnBinding, inv};
use crate::hooks::HookChain;
use crate::hya_bus::{Endpoint, Error, MAX_OFFERS, MountHandler, Offer, Spec, StreamHandler};
use crate::mount_table::{MountNode, MountStatus};
use std::{collections::HashSet, sync::Arc};

impl RuntimeSource {
    pub(super) fn directory_slot(&self) -> Option<SourceSlot> {
        if self.id.kind != RuntimeSourceKind::Bundle {
            return None;
        }
        Some(SourceSlot {
            id: Arc::from(self.id.configured_id()),
            instance: self.bus_instance,
            hooks: Arc::clone(if self.native_hooks.is_empty() {
                &self.hooks
            } else {
                &self.native_hooks
            }),
            apis: self.apis.clone(),
            offers: Arc::clone(self.offers.as_ref().ok()?),
            handlers: Arc::clone(&self.mount_handlers),
            streams: Arc::clone(&self.stream_handlers),
        })
    }

    /// Validate only when the offer set changes. Errors still surface in
    /// upsert_sources before any candidate can be published.
    pub fn with_bus(mut self, offers: Vec<Offer>) -> Self {
        self.offers = check_offers(offers, self.id.kind == RuntimeSourceKind::Bundle);
        self
    }

    /// Handlers of this source's system mounts, at most one per point.
    pub fn with_mount_handlers(mut self, handlers: Vec<MountHandler>) -> Self {
        self.mount_handlers = handlers.into();
        self
    }

    pub fn with_stream_handlers(mut self, handlers: Vec<StreamHandler>) -> Self {
        self.stream_handlers = handlers.into();
        self
    }

    pub(super) fn validate_bus(&self) -> RefRes<()> {
        self.offers
            .as_ref()
            .map(|_| ())
            .map_err(|reason| inv(format!("{reason} {}", self.id)))
    }

    pub(super) fn same_bus(&self, other: &Self) -> bool {
        let (Ok(a), Ok(b)) = (&self.offers, &other.offers) else {
            return false;
        };
        let (m, n) = (&self.mount_handlers, &other.mount_handlers);
        let (s, t) = (&self.stream_handlers, &other.stream_handlers);
        (Arc::ptr_eq(a, b)
            || (a.len() == b.len()
                && a.iter()
                    .zip(b.iter())
                    .all(|(a, b)| a.spec == b.spec && Arc::ptr_eq(&a.endpoint, &b.endpoint))))
            && m.len() == n.len()
            && m.iter()
                .zip(n.iter())
                .all(|(a, b)| a.point == b.point && Arc::ptr_eq(&a.endpoint, &b.endpoint))
            && s.len() == t.len()
            && s.iter().zip(t.iter()).all(|(a, b)| {
                a.point == b.point && a.spec == b.spec && Arc::ptr_eq(&a.endpoint, &b.endpoint)
            })
    }
}

fn check_offers(offers: Vec<Offer>, is_bundle: bool) -> Result<Arc<[Offer]>, &'static str> {
    if !offers.is_empty() && (!is_bundle || offers.len() > MAX_OFFERS) {
        return Err("invalid capability source");
    }
    let mut seen = HashSet::with_capacity(offers.len());
    for Offer { spec, .. } in &offers {
        if spec.validate().is_err()
            || !seen.insert((&spec.namespace, &spec.operation, spec.major, spec.revision))
        {
            return Err("invalid or duplicate capability in");
        }
    }
    Ok(offers.into())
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
            crate::MAIN_AGENT_ID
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

    /// Return the native bus instance ID for an active bundle provider in this pinned snapshot, or `0`.
    pub fn bus_instance(&self, provider: &str) -> u64 {
        self.snapshot.directory.instance_of(provider)
    }

    /// Find the providers of a contract. One that is disabled on the contract's
    /// mount point is hidden, whether or not it declares that mount.
    pub fn resolve_bus(
        &self,
        caller: &str,
        caller_instance: u64,
        accept: &[Spec],
        preferred: Option<&str>,
        allow: impl Fn(&str, &Spec) -> bool,
    ) -> Result<Resolution<'_>, Error> {
        let dir = &self.snapshot.directory;
        // An active old caller may outlive a global switch. Only its own
        // pinned view can authorize it, never a replacement with the same ID.
        self.admit_caller(caller, caller_instance)?;
        // Every accepted contract names the same operation, or none resolves.
        let policies = &self.snapshot.bus_policies;
        let disabled = accept
            .first()
            .filter(|_| !policies.is_empty())
            .and_then(|s| policies.get(&format!("{}/{}", s.namespace, s.operation)))
            .map(|policy| &policy.disable);
        dir.resolve(accept, preferred, |id, s| {
            id != caller
                && disabled.is_none_or(|ids| !ids.contains(id))
                && self.trusts(id)
                && allow(id, s)
        })
    }

    fn trusts(&self, provider: &str) -> bool {
        self.project_bundle_dirs()
            .get(provider)
            .is_none_or(|p| self.allows_bundle_dir(p))
    }

    fn admit_caller(&self, caller: &str, instance: u64) -> Result<(), Error> {
        if self.snapshot.directory.is_caller(caller, instance) && self.trusts(caller) {
            Ok(())
        } else {
            Err(Error::Denied)
        }
    }

    /// Resolve an `ExclusiveStack` mount point (e.g. `hya.api/workspace-files` or `<ns>/<op>`)
    /// from the pinned session snapshot, returning `(stack_cursor, node)`.
    pub fn resolve_mount_point(
        &self,
        caller: &str,
        caller_instance: u64,
        point: &str,
        preferred: Option<&str>,
        allow: impl Fn(&str) -> bool,
    ) -> Result<(usize, &MountNode), Error> {
        self.admit_caller(caller, caller_instance)?;
        let stack = self
            .snapshot
            .mount_table
            .exclusive(point)
            .ok_or(Error::Missing)?;
        if stack.status == MountStatus::Conflict {
            return Err(Error::Conflict);
        }
        let (cursor, node) = match preferred {
            Some(provider) => stack.by_provider(provider).ok_or(Error::Missing)?,
            None => (0, stack.active().ok_or(Error::Missing)?),
        };
        if node.provider_id == caller
            || !self.trusts(&node.provider_id)
            || !allow(&node.provider_id)
        {
            return Err(Error::Denied);
        }
        Ok((cursor, node))
    }

    /// Find the provider of exactly `spec` for a stream, like `resolve_bus`
    /// finds it for a call: neither the order of the mount nor a tie on it
    /// chooses the provider. One that is disabled on the mount is hidden.
    /// Returns the stack cursor, or `None` for a tied provider, which occupies
    /// no layer.
    pub fn resolve_stream_contract(
        &self,
        caller: &str,
        caller_instance: u64,
        spec: &Spec,
        preferred: Option<&str>,
        allow: impl Fn(&str, &Spec) -> bool,
    ) -> Result<(Option<usize>, &str), Error> {
        self.admit_caller(caller, caller_instance)?;
        let point = format!("{}/{}", spec.namespace, spec.operation);
        let stack = self
            .snapshot
            .mount_table
            .exclusive(&point)
            .ok_or(Error::Missing)?;
        let mounted = |id: &str| {
            let mut nodes = stack.stack.iter().chain(&stack.conflicted);
            nodes.any(|node| node.provider_id == id)
        };
        let provider = self
            .snapshot
            .directory
            .resolve_stream(spec, preferred, |id, s| {
                id != caller && mounted(id) && self.trusts(id) && allow(id, s)
            })?;
        let cursor = stack.by_provider(provider).map(|(cursor, _)| cursor);
        Ok((cursor, provider))
    }

    /// Advance `stack_cursor` by one along the pinned `ExclusiveStack` for `bus::invoke_next`.
    ///
    /// The caller must own the layer at `current_cursor`. Returns
    /// `Error::Missing` when that is already the bottom of the stack.
    pub fn resolve_mount_next(
        &self,
        caller: &str,
        caller_instance: u64,
        point: &str,
        current_cursor: usize,
        allow: impl Fn(&str) -> bool,
    ) -> Result<(usize, &MountNode), Error> {
        self.admit_caller(caller, caller_instance)?;
        let stack = self
            .snapshot
            .mount_table
            .exclusive(point)
            .ok_or(Error::Missing)?;
        if stack
            .stack
            .get(current_cursor)
            .is_none_or(|own| own.provider_id != caller || own.instance_id != caller_instance)
        {
            return Err(Error::Denied);
        }
        let node = stack.next_after(current_cursor).ok_or(Error::Missing)?;
        if !self.trusts(&node.provider_id) || !allow(&node.provider_id) {
            return Err(Error::Denied);
        }
        Ok((current_cursor + 1, node))
    }

    /// The contracts `provider` offers in this snapshot.
    pub fn bus_offers(&self, provider: &str) -> &[Offer] {
        self.snapshot.directory.offers(provider)
    }

    /// The capability handler `provider` exports for a system mount point.
    pub fn mount_handler(&self, provider: &str, point: &str) -> Option<&Arc<dyn Endpoint>> {
        self.snapshot.directory.handler(provider, point)
    }

    /// How `provider` opens streams on a mount point: at the `exact` contract
    /// if there is one, otherwise at its newest.
    pub fn stream_handler(
        &self,
        provider: &str,
        point: &str,
        exact: Option<&Spec>,
    ) -> Option<&StreamHandler> {
        self.snapshot
            .directory
            .streams(provider)
            .iter()
            .filter(|h| h.point == point && (exact.is_none() || h.spec.as_ref() == exact))
            .max_by_key(|h| h.spec.as_ref().map(|s| (s.major, s.revision)))
    }
}
