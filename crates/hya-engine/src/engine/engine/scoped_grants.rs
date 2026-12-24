#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct LiveParentRoots {
    pub(super) project: Option<ProjectId>,
    pub(super) roots: Vec<PathBuf>,
    pub(super) workdir: Option<PathBuf>,
}

use crate::tool::ProjectScope;
use crate::tool::permission_batch::{
    ApprovalGroupKey, ApprovalScope, CallApproval, GrantId, ScopedGrant,
};
use hya_domain::domain::permission::{
    PermissionGrant, PermissionGrantBinding, PermissionGrantRef, PermissionGrantScope,
    PermissionRevocation, PermissionSource,
};
use hya_domain::domain::{Event, PermissionRequestId, ProjectId, SessionId, ToolCallId};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, broadcast};

#[derive(Clone, Debug)]
pub struct SessionGrantChange {
    pub session: SessionId,
    pub id: GrantId,
    pub grant: ScopedGrant,
    pub kind: SessionGrantChangeKind,
}
#[derive(Clone, Copy, Debug)]
pub enum SessionGrantChangeKind {
    Created,
    Revoked,
    Exhausted,
    Updated,
}

#[derive(Default)]
pub(super) struct ScopedGrants {
    state: Mutex<State>,
    mutations: Mutex<HashMap<SessionId, Weak<AsyncMutex<()>>>>,
    events: OnceLock<broadcast::Sender<SessionGrantChange>>,
}

pub(super) struct GrantLifetime {
    token: Option<Arc<()>>,
    ledger: Weak<ScopedGrants>,
    session: SessionId,
}
impl GrantLifetime {
    pub(super) fn weak(&self) -> Weak<()> {
        Arc::downgrade(
            self.token
                .as_ref()
                .unwrap_or_else(|| unreachable!("grant token live until drop")),
        )
    }
}
impl Drop for GrantLifetime {
    fn drop(&mut self) {
        if let Some(ledger) = self.ledger.upgrade() {
            let mut st = ledger.state();
            drop(self.token.take());
            if let Some(grants) = st.grants.get_mut(&self.session) {
                grants.retain(|e| {
                    let ok = e.active();
                    if !ok {
                        ledger.publish(self.session, e, SessionGrantChangeKind::Revoked);
                    }
                    ok
                });
            }
        }
    }
}

#[derive(Default)]
struct State {
    loaded: HashSet<SessionId>,
    pending_budget: HashMap<SessionId, SessionId>,
    steps: HashMap<SessionId, Weak<()>>,
    grants: HashMap<SessionId, Vec<Entry>>,
}
pub(super) struct Entry {
    pub(super) id: GrantId,
    audit_id: String,
    binding: Option<PermissionGrantBinding>,
    budget_dirty: bool,
    grant: ScopedGrant,
    lifetime: Option<Weak<()>>,
    call: Option<ToolCallId>,
    roots: Vec<PathBuf>,
    project: Option<ProjectId>,
}
impl Entry {
    pub(super) fn audit(&self, budget: Option<u32>) -> PermissionGrant {
        PermissionGrant {
            id: self.audit_id.clone(),
            source: PermissionSource::User,
            scope: match self.grant.scope {
                ApprovalScope::Call => PermissionGrantScope::Call,
                ApprovalScope::Step => PermissionGrantScope::Step,
                ApprovalScope::Turn => PermissionGrantScope::Turn,
                ApprovalScope::Session => PermissionGrantScope::Session,
            },
            pattern: self.grant.pattern.clone(),
            snapshot_generation: self.grant.issued_at_generation,
            budget,
            binding: self.binding.clone(),
        }
    }
    pub(super) fn issued(&self) -> PermissionGrant {
        self.audit(self.grant.remaining_budget)
    }
    fn active(&self) -> bool {
        self.lifetime.as_ref().is_none_or(|t| t.strong_count() != 0)
            && self.grant.remaining_budget != Some(0)
    }
}

fn owners(session: SessionId, root: SessionId) -> impl Iterator<Item = SessionId> + Clone {
    [Some(session), (root != session).then_some(root)]
        .into_iter()
        .flatten()
}
impl State {
    fn owner_entries(
        &self,
        session: SessionId,
        root: SessionId,
    ) -> impl Iterator<Item = (SessionId, &Entry)> {
        owners(session, root).flat_map(move |o| {
            self.grants
                .get(&o)
                .into_iter()
                .flatten()
                .map(move |e| (o, e))
        })
    }
}

impl ScopedGrants {
    pub(super) fn mutation_for(&self, session: SessionId) -> Arc<AsyncMutex<()>> {
        let mut locks = super::locks::lock(&self.mutations);
        if let Some(lock) = locks.get(&session).and_then(Weak::upgrade) {
            return lock;
        }
        locks.retain(|_, lock| lock.strong_count() != 0);
        let lock = Arc::new(AsyncMutex::new(()));
        locks.insert(session, Arc::downgrade(&lock));
        lock
    }

    pub(super) async fn lock_grant_owners(
        &self,
        session: SessionId,
        root: SessionId,
    ) -> (OwnedMutexGuard<()>, Option<OwnedMutexGuard<()>>) {
        // A charge or checkpoint can mutate both owners. Take their locks in ID order.
        let first = self.mutation_for(session.min(root)).lock_owned().await;
        let second = if session != root {
            Some(self.mutation_for(session.max(root)).lock_owned().await)
        } else {
            None
        };
        (first, second)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
    pub(super) fn lifetime(self: &Arc<Self>, session: SessionId) -> GrantLifetime {
        GrantLifetime {
            token: Some(Arc::new(())),
            ledger: Arc::downgrade(self),
            session,
        }
    }
    pub(super) fn loaded(&self, s: SessionId) -> bool {
        self.state().loaded.contains(&s)
    }
    pub(super) fn pending_budget_root(&self, s: SessionId) -> Option<SessionId> {
        self.state().pending_budget.get(&s).copied()
    }
    pub(super) fn subscribe(&self) -> broadcast::Receiver<SessionGrantChange> {
        self.events
            .get_or_init(|| broadcast::channel(4096).0)
            .subscribe()
    }
    /// Undecodable records are skipped (fail closed): one bad record must not block the session.
    pub(super) fn restore(
        &self,
        session: SessionId,
        records: impl IntoIterator<Item = PermissionGrant>,
    ) {
        let mut entries = Vec::new();
        for rec in records {
            if rec.scope != PermissionGrantScope::Session || rec.budget == Some(0) {
                continue;
            }
            let Some(binding) = rec.binding else {
                continue;
            };
            let decoded = (|| -> Result<_, String> {
                let selector = serde_json::from_value(binding.selector.clone())
                    .map_err(|e| format!("invalid selector: {e}"))?;
                let uuid = rec
                    .id
                    .parse::<PermissionRequestId>()
                    .map_err(|e| format!("invalid ID: {e}"))?;
                let roots = binding
                    .roots
                    .iter()
                    .map(|r| {
                        serde_json::from_value::<std::ffi::OsString>(r.clone()).map(PathBuf::from)
                    })
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| format!("invalid root: {e}"))?;
                Ok((selector, uuid, roots))
            })();
            let (selector, uuid, roots) = match decoded {
                Ok(d) => d,
                Err(reason) => {
                    tracing::warn!(%session, grant = %rec.id, %reason, "ignoring persisted session grant");
                    continue;
                }
            };
            entries.push(Entry {
                id: GrantId(uuid.as_uuid().as_u128() as u64),
                audit_id: rec.id,
                grant: ScopedGrant::new(
                    selector,
                    ApprovalScope::Session,
                    rec.budget,
                    rec.snapshot_generation,
                ),
                lifetime: None,
                call: None,
                roots,
                project: binding.project,
                binding: Some(binding),
                budget_dirty: false,
            });
        }
        let mut st = self.state();
        st.loaded.insert(session);
        st.grants.entry(session).or_default().extend(entries);
    }
    pub(super) fn begin_step(self: &Arc<Self>, session: SessionId) -> GrantLifetime {
        let lt = self.lifetime(session);
        let mut st = self.state();
        st.steps.insert(session, lt.weak());
        if let Some(g) = st.grants.get_mut(&session) {
            g.retain(Entry::active);
        }
        lt
    }
    pub(super) fn prepare_issue(
        &self,
        session: SessionId,
        grant: ScopedGrant,
        call: Option<ToolCallId>,
        turn: Weak<()>,
        roots: Vec<PathBuf>,
        project: Option<ProjectId>,
    ) -> Option<Entry> {
        let st = self.state();
        let lifetime = match grant.scope {
            ApprovalScope::Call if call.is_none() => return None,
            ApprovalScope::Call | ApprovalScope::Step => Some(st.steps.get(&session)?.clone()),
            ApprovalScope::Turn => Some(turn),
            ApprovalScope::Session => None,
        };
        let audit_id = PermissionRequestId::new();
        let binding = (grant.scope == ApprovalScope::Session).then(|| PermissionGrantBinding {
            selector: serde_json::to_value(grant.selector())
                .unwrap_or_else(|e| unreachable!("selector serializes: {e}")),
            roots: roots
                .iter()
                .map(|r| {
                    serde_json::to_value(r.as_os_str())
                        .unwrap_or_else(|e| unreachable!("OsStr serializes: {e}"))
                })
                .collect(),
            project,
        });
        let entry = Entry {
            id: GrantId(audit_id.as_uuid().as_u128() as u64),
            audit_id: audit_id.to_string(),
            binding,
            budget_dirty: false,
            grant,
            lifetime,
            call,
            roots,
            project,
        };
        entry.active().then_some(entry)
    }
    pub(super) fn commit_issue(&self, session: SessionId, entry: Entry) {
        let mut st = self.state();
        self.publish(session, &entry, SessionGrantChangeKind::Created);
        st.grants.entry(session).or_default().push(entry);
    }
    pub(super) fn audit_refs(
        &self,
        ids: impl Iterator<Item = GrantId>,
        session: SessionId,
        root: SessionId,
    ) -> Vec<PermissionGrantRef> {
        let mut ids = ids.peekable();
        if ids.peek().is_none() {
            return Vec::new();
        }
        let st = self.state();
        let mut refs: Vec<_> = ids
            .filter_map(|id| {
                owners(session, root).find_map(|o| {
                    Some(PermissionGrantRef {
                        session: o,
                        id: st
                            .grants
                            .get(&o)?
                            .iter()
                            .find(|e| e.id == id)?
                            .audit_id
                            .clone(),
                    })
                })
            })
            .collect();
        refs.sort_unstable();
        refs.dedup();
        refs
    }
    pub(super) fn revocation(
        &self,
        session: SessionId,
        id: GrantId,
        session_only: bool,
    ) -> Option<PermissionGrant> {
        Some(
            self.state()
                .grants
                .get(&session)?
                .iter()
                .find(|e| e.id == id && (!session_only || e.grant.scope == ApprovalScope::Session))?
                .issued(),
        )
    }
    pub(super) fn charge_plan(
        &self,
        ids: &[GrantId],
        session: SessionId,
        root: SessionId,
    ) -> Option<Vec<Event>> {
        let st = self.state();
        let (mut avail, mut events) = (0, Vec::new());
        for (owner, e) in st
            .owner_entries(session, root)
            .filter(|(_, e)| e.active() && ids.contains(&e.id))
        {
            avail += 1;
            if e.grant.remaining_budget == Some(1) || e.grant.scope == ApprovalScope::Call {
                events.push(Event::PermissionGrantRevoked {
                    session: owner,
                    grant: e.audit(Some(0)),
                    reason: PermissionRevocation::Exhausted,
                });
            }
        }
        (avail == ids.len()).then_some(events)
    }
    pub(super) fn budget_checkpoint(&self, session: SessionId) -> Option<(SessionId, Vec<Event>)> {
        let st = self.state();
        let root = *st.pending_budget.get(&session)?;
        let events = st
            .owner_entries(session, root)
            .filter_map(|(o, e)| {
                Some(Event::PermissionGrantBudgetChanged {
                    session: o,
                    id: e.audit_id.clone(),
                    budget: e.grant.remaining_budget.filter(|_| e.budget_dirty)?,
                })
            })
            .collect();
        Some((root, events))
    }
    pub(super) fn finish_budget_checkpoint(&self, session: SessionId, root: SessionId) {
        let mut st = self.state();
        st.pending_budget.remove(&session);
        for o in owners(session, root) {
            if let Some(es) = st.grants.get_mut(&o) {
                for e in es {
                    e.budget_dirty = false;
                }
            }
        }
    }
    pub(super) fn has_step_grant(&self, session: SessionId) -> bool {
        self.state()
            .grants
            .get(&session)
            .into_iter()
            .flatten()
            .any(|e| {
                e.active() && matches!(e.grant.scope, ApprovalScope::Step | ApprovalScope::Call)
            })
    }
    /// Whether `session` itself holds an active Session grant for exactly this ask.
    pub(super) fn allows_exact(&self, session: SessionId, key: &ApprovalGroupKey) -> bool {
        self.state().grants.get(&session).is_some_and(|grants| {
            grants.iter().any(|e| {
                e.active() && e.grant.scope == ApprovalScope::Session && e.grant.matches(key)
            })
        })
    }
    pub(super) fn one_time(&self, session: SessionId) -> Vec<GrantId> {
        let state = self.state();
        let own = state.grants.get(&session).into_iter().flatten();
        own.filter(|e| matches!(e.grant.scope, ApprovalScope::Call | ApprovalScope::Step))
            .map(|e| e.id)
            .collect()
    }
    pub(super) fn has_inheritable_grants(&self, root: SessionId) -> bool {
        self.state().grants.get(&root).is_some_and(|grants| {
            grants.iter().any(|e| {
                e.active() && matches!(e.grant.scope, ApprovalScope::Turn | ApprovalScope::Session)
            })
        })
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply(
        &self,
        session: SessionId,
        root: SessionId,
        scope: &ProjectScope,
        call: ToolCallId,
        approval: &mut CallApproval,
        parent_roots: Option<&LiveParentRoots>,
        void: &[GrantId],
    ) {
        let st = self.state();
        let own = st.grants.get(&session).into_iter().flatten();
        // Inside the root session's workspace as it is now.
        let live = |p: &Path, e: &Entry| {
            parent_roots.is_some_and(|l| {
                let shared = l.roots.iter().any(|r| p.starts_with(r));
                match e.project {
                    Some(project) => l.project == Some(project) && shared,
                    None => shared || l.workdir.as_ref().is_some_and(|r| p.starts_with(r)),
                }
            })
        };
        // A path the grant covers: inside the roots it was issued for and still live.
        let inside = |p: &Path, e: &Entry| e.roots.iter().any(|r| p.starts_with(r)) && live(p, e);
        let inherited = (session != root)
            .then(|| st.grants.get(&root))
            .flatten()
            .into_iter()
            .flatten()
            .filter(|e| {
                matches!(e.grant.scope, ApprovalScope::Turn | ApprovalScope::Session)
                    && scope.roots().iter().all(|p| live(p, e))
            });
        approval.apply_grants(|key: &ApprovalGroupKey, target| {
            own.clone()
                .find(|e| {
                    e.active()
                        && !void.contains(&e.id)
                        && e.call.is_none_or(|c| c == call)
                        && e.grant.matches(key)
                })
                .or_else(|| {
                    inherited.clone().find(|e| {
                        e.active()
                            && e.grant.matches(key)
                            && target
                                .or_else(|| e.grant.directory())
                                .is_none_or(|p| inside(p, e))
                    })
                })
                .map(|e| e.id)
        });
    }
    pub(super) fn charge(&self, ids: &[GrantId], session: SessionId, root: SessionId) -> bool {
        if ids.is_empty() {
            return true;
        }
        let mut st = self.state();
        if st
            .owner_entries(session, root)
            .filter(|(_, e)| e.active() && ids.contains(&e.id))
            .count()
            != ids.len()
        {
            return false;
        }
        let mut partial = false;
        for owner in owners(session, root) {
            if let Some(grants) = st.grants.get_mut(&owner) {
                grants.retain_mut(|e| {
                    if ids.contains(&e.id) {
                        if let Some(b) = &mut e.grant.remaining_budget {
                            *b -= 1;
                            if *b == 0 {
                                self.publish(owner, e, SessionGrantChangeKind::Exhausted);
                            } else {
                                self.publish(owner, e, SessionGrantChangeKind::Updated);
                                if e.grant.scope != ApprovalScope::Call {
                                    e.budget_dirty = true;
                                    partial = true;
                                }
                            }
                        }
                        if e.grant.scope == ApprovalScope::Call {
                            return false;
                        }
                    }
                    e.active()
                });
            }
        }
        if partial {
            st.pending_budget.insert(session, root);
        }
        true
    }
    pub(super) fn revoke(&self, session: SessionId, id: GrantId, include_call: bool) -> bool {
        let mut st = self.state();
        let Some(grants) = st.grants.get_mut(&session) else {
            return false;
        };
        let orig = grants.len();
        grants.retain(|e| {
            if e.id != id || (!include_call && e.grant.scope == ApprovalScope::Call) {
                true
            } else {
                self.publish(session, e, SessionGrantChangeKind::Revoked);
                false
            }
        });
        grants.len() != orig
    }
    pub(super) fn list(&self, session: SessionId) -> Vec<(GrantId, ScopedGrant)> {
        self.state()
            .grants
            .get(&session)
            .into_iter()
            .flatten()
            .filter(|e| e.grant.scope != ApprovalScope::Call && e.active())
            .map(|e| (e.id, e.grant.clone()))
            .collect()
    }
    fn publish(&self, session: SessionId, e: &Entry, kind: SessionGrantChangeKind) {
        if e.grant.scope != ApprovalScope::Call
            && let Some(events) = self.events.get()
        {
            let _ = events.send(SessionGrantChange {
                session,
                id: e.id,
                grant: e.grant.clone(),
                kind,
            });
        }
    }
    pub(super) fn remove(&self, sessions: &[SessionId]) {
        let mut st = self.state();
        for s in sessions {
            st.steps.remove(s);
            st.loaded.remove(s);
            st.pending_budget.remove(s);
            if let Some(grants) = st.grants.remove(s) {
                for e in grants {
                    self.publish(*s, &e, SessionGrantChangeKind::Revoked);
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mutations_serialize_per_session() {
        let grants = ScopedGrants::default();
        let (a, b) = (SessionId::new(), SessionId::new());
        let first = grants.mutation_for(a).lock_owned().await;
        let mut same = std::pin::pin!(grants.mutation_for(a).lock_owned());
        let mut other = std::pin::pin!(grants.mutation_for(b).lock_owned());
        assert!(futures::poll!(&mut same).is_pending());
        let std::task::Poll::Ready(_other_guard) = futures::poll!(&mut other) else {
            panic!("another session was blocked");
        };
        drop(first);
        assert!(futures::poll!(&mut same).is_ready());
    }

    #[tokio::test]
    async fn grant_owner_locks_always_start_with_the_lower_id() {
        let grants = ScopedGrants::default();
        let mut ids = [SessionId::new(), SessionId::new()];
        ids.sort_unstable();
        let [low, high] = ids;
        let held = grants.mutation_for(high).lock_owned().await;
        let mut pair = std::pin::pin!(grants.lock_grant_owners(high, low));
        assert!(futures::poll!(&mut pair).is_pending());
        assert!(grants.mutation_for(low).try_lock_owned().is_err());
        drop(held);
        assert!(futures::poll!(&mut pair).is_ready());
    }

    #[test]
    fn mutation_table_prunes_dead_sessions() {
        let grants = ScopedGrants::default();
        let (live, dead, next) = (SessionId::new(), SessionId::new(), SessionId::new());
        let held = grants.mutation_for(live);
        drop(grants.mutation_for(dead));
        let _next = grants.mutation_for(next);
        let table = super::super::locks::lock(&grants.mutations);
        assert_eq!(table.len(), 2);
        assert!(!table.contains_key(&dead));
        assert!(Arc::ptr_eq(&held, &table[&live].upgrade().unwrap()));
    }

    #[test]
    fn restore_skips_undecodable_grants_and_loads_the_session() {
        let grant = |id: String, selector: serde_json::Value| PermissionGrant {
            id,
            source: PermissionSource::User,
            scope: PermissionGrantScope::Session,
            pattern: "git status *".into(),
            snapshot_generation: 1,
            budget: None,
            binding: Some(PermissionGrantBinding {
                selector,
                roots: vec![],
                project: None,
            }),
        };
        let selector = serde_json::json!({
            "tool": "Bash", "pattern": "git status *", "effect": "process_exec",
            "shell_prefix": true, "operation": null, "directory": null,
        });
        let (grants, session) = (ScopedGrants::default(), SessionId::new());
        grants.restore(
            session,
            [
                grant(PermissionRequestId::new().to_string(), "bad".into()),
                grant("not-a-uuid".into(), selector.clone()),
                grant(PermissionRequestId::new().to_string(), selector),
            ],
        );
        assert!(grants.loaded(session));
        let listed = grants.list(session);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].1.pattern, "git status *");
        let mut first = grants.subscribe();
        grants.remove(&[session]);
        assert_eq!(first.try_recv().unwrap().id, listed[0].0);
    }
}
