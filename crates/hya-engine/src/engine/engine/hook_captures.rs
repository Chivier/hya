//! Atomic publication of the hooks captured for each session and catalog scope.
use super::bundle_sessions::BundleSessions;
use crate::engine::catalog_scope::{ScopeCache, ScopeKey, ScopePin};
use crate::engine::hooks::{HookChain, NativeHook};
use crate::engine::runtime_registry::{BoundAgentHook, TurnBinding};
use hya_domain::domain::{ConfigGeneration, SessionId};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};

type Identity = (Weak<dyn NativeHook>, Option<Arc<[String]>>);
fn same_hook(id: &Identity, h: &BoundAgentHook) -> bool {
    std::ptr::addr_eq(id.0.as_ptr(), Arc::as_ptr(&h.source)) && id.1 == h.hook_ids
}

#[derive(Clone)]
struct Captured {
    chain: Option<Arc<HookChain>>,
    members: Arc<[Identity]>,
    agent: String,
    scope: ScopeKey,
    generation: ConfigGeneration,
}
#[derive(Default)]
struct Captures {
    entries: HashMap<SessionId, Captured>,
    by_scope: HashMap<ScopeKey, HashSet<SessionId>>,
}

impl Captures {
    fn drop_member(&mut self, s: SessionId, scope: &ScopeKey) {
        if let Some(set) = self.by_scope.get_mut(scope)
            && set.remove(&s)
            && set.is_empty()
        {
            self.by_scope.remove(scope);
        }
    }
    fn insert(&mut self, s: SessionId, cap: Captured) -> Option<Captured> {
        let scope = cap.scope.clone();
        self.by_scope.entry(scope.clone()).or_default().insert(s);
        let prev = self.entries.insert(s, cap);
        if let Some(p) = &prev
            && p.scope != scope
        {
            self.drop_member(s, &p.scope);
        }
        prev
    }
    fn remove(&mut self, s: &SessionId) -> Option<Captured> {
        let r = self.entries.remove(s)?;
        self.drop_member(*s, &r.scope);
        Some(r)
    }
}

#[derive(Default)]
pub(super) struct SessionHookMap {
    edits: Mutex<()>,
    captures: RwLock<Captures>,
    generation: AtomicU64,
}
impl SessionHookMap {
    fn read(&self) -> std::sync::RwLockReadGuard<'_, Captures> {
        self.captures.read().unwrap_or_else(PoisonError::into_inner)
    }
    pub(super) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
    fn publish<R>(&self, edit: impl FnOnce(&mut Captures) -> R) -> R {
        let res = edit(
            &mut self
                .captures
                .write()
                .unwrap_or_else(PoisonError::into_inner),
        );
        self.generation.fetch_add(1, Ordering::Release);
        res
    }
}

impl SessionHookMap {
    pub(super) fn captured(
        &self,
        s: SessionId,
        cache: &Arc<ScopeCache>,
    ) -> Option<(Arc<HookChain>, Option<ScopePin>)> {
        #[cfg(test)]
        CAPTURE_LOCKS.with(|n| n.set(n.get() + 1));
        let adm = cache.admit();
        let cap = self.read();
        let c = cap.entries.get(&s)?;
        Some((c.chain.clone()?, cache.pin(c.scope.clone(), &adm)))
    }
    pub(super) fn agent(&self, s: SessionId) -> Option<String> {
        self.read().entries.get(&s).map(|c| c.agent.clone())
    }
    pub(super) fn remove(
        &self,
        s: SessionId,
        cache: &Arc<ScopeCache>,
    ) -> Option<(Arc<HookChain>, Option<ScopePin>)> {
        let adm = cache.admit();
        let edit = self.edits.lock().unwrap_or_else(PoisonError::into_inner);
        let r = self.publish(|c| c.remove(&s));
        drop(edit);
        r.and_then(|r| Some((r.chain?, cache.pin(r.scope, &adm))))
    }
    pub(super) fn replace(&self, s: SessionId, b: &TurnBinding, agent: &str) -> HookChain {
        let (hooks, scope, generation) = (
            b.scope_hooks_for_agent(agent),
            b.scope().key(),
            b.generation(),
        );
        let edit = self.edits.lock().unwrap_or_else(PoisonError::into_inner);
        let prev = self.read().entries.get(&s).cloned();
        if let Some(p) = &prev
            && p.chain.as_ref().map_or(0, |c| c.entries().len()) == hooks.len()
            && p.agent == agent
            && p.members.len() == hooks.len()
            && p.members.iter().zip(&hooks).all(|(m, h)| same_hook(m, h))
        {
            if p.scope != scope || p.generation != generation {
                self.publish(|c| {
                    c.insert(
                        s,
                        Captured {
                            scope,
                            generation,
                            ..p.clone()
                        },
                    )
                });
            }
            return HookChain::default();
        }
        let fresh = hooks
            .iter()
            .filter(|h| {
                prev.as_ref()
                    .is_none_or(|p| !p.members.iter().any(|m| same_hook(m, h)))
            })
            .map(|h| h.dispatcher.clone())
            .collect();
        let cap = Captured {
            chain: (!hooks.is_empty()).then(|| {
                Arc::new(HookChain::new(
                    hooks.iter().map(|h| h.dispatcher.clone()).collect(),
                ))
            }),
            members: hooks
                .iter()
                .map(|h| (Arc::downgrade(&h.source), h.hook_ids.clone()))
                .collect(),
            agent: agent.into(),
            scope,
            generation,
        };
        let retired = self.publish(|c| c.insert(s, cap));
        drop((edit, retired));
        HookChain::new(fresh)
    }
    pub(super) fn detach(
        &self,
        key: &ScopeKey,
        preserve: bool,
        pins: &BundleSessions,
    ) -> impl Send + use<> {
        let _edit = self.edits.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.read().by_scope.contains_key(key) {
            return Vec::new();
        }
        self.publish(|Captures { entries, by_scope }| {
            by_scope[key]
                .iter()
                .filter_map(|s| {
                    let cap = entries.get_mut(s)?;
                    let Some(pin) = preserve
                        .then(|| pins.known_root(*s).and_then(|r| pins.pin(r)))
                        .flatten()
                    else {
                        return cap.chain.take();
                    };
                    let chain = cap.chain.as_ref()?;
                    let kept: Vec<_> = chain
                        .entries()
                        .iter()
                        .filter(|e| pin.retains_hook(e.hook()))
                        .cloned()
                        .collect();
                    (kept.len() != chain.entries().len())
                        .then(|| {
                            std::mem::replace(
                                &mut cap.chain,
                                (!kept.is_empty()).then(|| Arc::new(HookChain::new(kept))),
                            )
                        })
                        .flatten()
                })
                .collect()
        })
    }
}

#[cfg(test)]
thread_local! { static CAPTURE_LOCKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::core_kernel::kernel::Emit;
    use crate::engine::engine::{read_in_code_tests::engine, stream_round::TurnEmit};
    use hya_domain::domain::Event;
    use std::time::Duration;

    #[tokio::test]
    async fn publish_reads_current_captures_while_scope_refresh_prepares_replacement() {
        let (engine, session, current) = (
            engine().await,
            SessionId::new(),
            Arc::new(HookChain::default()),
        );
        engine.session_bundle_hooks.publish(|c| {
            c.insert(
                session,
                Captured {
                    chain: Some(Arc::clone(&current)),
                    members: Arc::from([]),
                    agent: "test".into(),
                    scope: ScopeKey::Global,
                    generation: ConfigGeneration::INITIAL,
                },
            );
        });
        let ((editing, ready), (resume, waiting), captures) = (
            tokio::sync::oneshot::channel(),
            std::sync::mpsc::sync_channel(1),
            Arc::clone(&engine.session_bundle_hooks),
        );
        let refresh = tokio::task::spawn_blocking(move || {
            let edit = captures.edits.lock().unwrap();
            let mut replacement = captures.read().entries.get(&session).unwrap().clone();
            replacement.chain = None;
            editing.send(()).unwrap();
            waiting.recv_timeout(Duration::from_secs(5)).unwrap();
            let retired = captures.publish(|map| map.insert(session, replacement));
            drop((edit, retired));
        });
        ready.await.unwrap();
        let (mut bus, event, emit) = (
            engine.bus().subscribe(),
            Event::SessionTitled {
                session,
                title: "during refresh".into(),
            },
            TurnEmit::new(&engine, None, session),
        );
        emit.live(event.clone());
        assert_eq!(bus.try_recv().unwrap().event, event);
        let warmed = CAPTURE_LOCKS.get();
        emit.live(event.clone());
        assert_eq!(CAPTURE_LOCKS.get(), warmed);
        assert!(Arc::ptr_eq(
            &engine.captured_session_hooks(session).unwrap().0,
            &current
        ));
        resume.send(()).unwrap();
        refresh.await.unwrap();
        let warmed = CAPTURE_LOCKS.get();
        emit.live(event.clone());
        assert_eq!(CAPTURE_LOCKS.get(), warmed + 1);
        emit.live(event);
        assert_eq!(CAPTURE_LOCKS.get(), warmed + 1);
        assert!(engine.captured_session_hooks(session).is_none());
    }
}
