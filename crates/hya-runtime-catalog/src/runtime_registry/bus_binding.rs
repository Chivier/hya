//! Adapt runtime sources to the index and apply session visibility on lookup.
use super::directory::{Resolution, SourceSlot};
use super::{RefRes, RuntimeSource, RuntimeSourceKind, TurnBinding, inv};
use crate::hooks::HookChain;
use crate::hya_bus::{Error, MAX_OFFERS, Offer, Spec};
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
        })
    }

    /// Validate only when the offer set changes. Errors still surface in
    /// upsert_sources before any candidate can be published.
    pub fn with_bus(mut self, offers: Vec<Offer>) -> Self {
        self.offers = check_offers(offers, self.id.kind == RuntimeSourceKind::Bundle);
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
        Arc::ptr_eq(a, b)
            || (a.len() == b.len()
                && a.iter()
                    .zip(b.iter())
                    .all(|(a, b)| a.spec == b.spec && Arc::ptr_eq(&a.endpoint, &b.endpoint)))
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

    pub fn resolve_bus(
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
        if !dir.is_caller(caller, caller_instance) || !trusted(caller) {
            return Err(Error::Denied);
        }
        dir.resolve(accept, preferred, |id, s| {
            id != caller && trusted(id) && allow(id, s)
        })
    }

    /// Resolve an `ExclusiveStack` mount point (e.g. `hya.api/workspace-files` or `<ns>/<op>`)
    /// from the pinned session snapshot, returning `(stack_cursor, node)`.
    pub fn resolve_mount_point(
        &self,
        caller: &str,
        caller_instance: u64,
        point: &str,
        preferred: Option<&str>,
        allow: impl Fn(&str, &str) -> bool,
    ) -> Result<(usize, &crate::mount_table::MountNode), Error> {
        let dir = &self.snapshot.directory;
        let trusted = |id: &str| {
            self.project_bundle_dirs()
                .get(id)
                .is_none_or(|p| self.allows_bundle_dir(p))
        };
        if !dir.is_caller(caller, caller_instance) || !trusted(caller) {
            return Err(Error::Denied);
        }
        let stack = self
            .snapshot
            .mount_table
            .exclusive(point)
            .ok_or(Error::Missing)?;
        if stack.status == crate::mount_table::MountStatus::Conflict {
            return Err(Error::Conflict);
        }
        let (cursor, node) = match preferred {
            Some(provider) => stack.by_provider(provider).ok_or(Error::Missing)?,
            None => (0, stack.active().ok_or(Error::Missing)?),
        };
        if node.provider_id == caller
            || !trusted(&node.provider_id)
            || !allow(&node.provider_id, point)
        {
            return Err(Error::Denied);
        }
        Ok((cursor, node))
    }

    /// Advance `stack_cursor` by one along the pinned `ExclusiveStack` for `bus::invoke_next`.
    ///
    /// Returns `Error::Missing` when already at the bottom of the stack.
    pub fn resolve_mount_next(
        &self,
        caller: &str,
        caller_instance: u64,
        point: &str,
        current_cursor: usize,
        allow: impl Fn(&str, &str) -> bool,
    ) -> Result<(usize, &crate::mount_table::MountNode), Error> {
        let dir = &self.snapshot.directory;
        let trusted = |id: &str| {
            self.project_bundle_dirs()
                .get(id)
                .is_none_or(|p| self.allows_bundle_dir(p))
        };
        if !dir.is_caller(caller, caller_instance) || !trusted(caller) {
            return Err(Error::Denied);
        }
        let stack = self
            .snapshot
            .mount_table
            .exclusive(point)
            .ok_or(Error::Missing)?;
        let next_cursor = current_cursor.checked_add(1).ok_or(Error::Missing)?;
        let node = stack.next_after(current_cursor).ok_or(Error::Missing)?;
        if !trusted(&node.provider_id) || !allow(&node.provider_id, point) {
            return Err(Error::Denied);
        }
        Ok((next_cursor, node))
    }
}
