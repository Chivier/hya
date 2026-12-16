use super::SessionEngine;
use crate::engine::catalog_scope::{ScopeKey, ScopePin};
use crate::engine::hooks::{HookChain, NativeHook, activation_hook_for};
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

impl SessionEngine {
    pub(crate) fn captured_session_hooks(
        &self,
        s: SessionId,
    ) -> Option<(Arc<HookChain>, Option<ScopePin>)> {
        #[cfg(test)]
        CAPTURE_LOCKS.with(|n| n.set(n.get() + 1));
        let (cache, adm) = (
            self.runtime.scope_cache(),
            self.runtime.scope_cache().admit(),
        );
        let cap = self.session_bundle_hooks.read();
        let c = cap.entries.get(&s)?;
        Some((c.chain.clone()?, cache.pin(c.scope.clone(), &adm)))
    }
    pub(crate) async fn swap_session_hooks(&self, s: SessionId, b: &TurnBinding, agent: &str) {
        self.replace_session_hooks(s, b, agent)
            .session_start(s)
            .await;
    }
    pub(crate) fn replace_session_hooks(
        &self,
        s: SessionId,
        b: &TurnBinding,
        agent: &str,
    ) -> HookChain {
        let (hooks, scope, generation, map) = (
            b.scope_hooks_for_agent(agent),
            b.scope().key(),
            b.generation(),
            &self.session_bundle_hooks,
        );
        let edit = map.edits.lock().unwrap_or_else(PoisonError::into_inner);
        let prev = map.read().entries.get(&s).cloned();
        if let Some(p) = &prev
            && p.chain.as_ref().map_or(0, |c| c.entries().len()) == hooks.len()
            && p.agent == agent
            && p.members.len() == hooks.len()
            && p.members.iter().zip(&hooks).all(|(m, h)| same_hook(m, h))
        {
            if p.scope != scope || p.generation != generation {
                map.publish(|c| {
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
        let retired = map.publish(|c| c.insert(s, cap));
        drop((edit, retired));
        HookChain::new(fresh)
    }
    pub(crate) async fn follow_session_hooks(&self, s: SessionId, b: &TurnBinding) {
        let agent = self
            .session_bundle_hooks
            .read()
            .entries
            .get(&s)
            .map(|c| c.agent.clone());
        if let Some(a) = agent {
            self.swap_session_hooks(s, b, &a).await;
        }
    }
    pub(super) fn release_scope_session_hooks(&self, key: &ScopeKey) {
        drop(self.detach_scope_session_hooks(key, false));
    }
    pub(super) fn detach_scope_session_hooks(
        &self,
        key: &ScopeKey,
        preserve: bool,
    ) -> impl Send + use<> {
        let map = &self.session_bundle_hooks;
        let _edit = map.edits.lock().unwrap_or_else(PoisonError::into_inner);
        if !map.read().by_scope.contains_key(key) {
            return Vec::new();
        }
        map.publish(|Captures { entries, by_scope }| {
            by_scope[key]
                .iter()
                .filter_map(|s| {
                    let cap = entries.get_mut(s)?;
                    let pins = &self.turn_gate.bundle_sessions;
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
    pub(crate) fn global_hooks(&self) -> HookChain {
        if self.visitor.is_some() {
            return HookChain::new(Vec::new());
        }
        HookChain::concat([
            self.hooks.as_ref(),
            &HookChain::new(self.runtime.global_plugin_hooks()),
        ])
    }
    pub(super) fn session_native_hook_chain(&self, s: SessionId) -> Option<Arc<HookChain>> {
        if self.visitor.is_some() {
            return None;
        }
        self.active_turn_binding(s).map_or_else(
            || {
                self.pinned_generation(s).map_or_else(
                    || self.runtime.native_hook_chain(true),
                    |g| g.snapshot.stateful_hooks(),
                )
            },
            |b| b.stateful_native_hook_chain(),
        )
    }
    pub async fn observe_pending_interaction(
        &self,
        session: SessionId,
        point: &str,
        payload: &serde_json::Value,
    ) {
        if let Some(chain) = self.session_hook_dispatcher(session) {
            chain
                .observe_pending_interaction(session, point, payload)
                .await;
        }
    }

    pub(super) fn idle_hooks(&self, s: SessionId) -> HookChain {
        let (g, n) = (self.global_hooks(), self.session_native_hook_chain(s));
        HookChain::concat([Some(&g), n.as_deref()].into_iter().flatten())
    }
    async fn fire_lifecycle(&self, s: SessionId, start: bool, remove: bool) {
        let idle = self.idle_hooks(s);
        if start {
            idle.session_start(s).await;
        } else {
            idle.session_end(s).await;
        }
        let bundle = if remove {
            let (cache, adm, map) = (
                self.runtime.scope_cache(),
                self.runtime.scope_cache().admit(),
                &self.session_bundle_hooks,
            );
            let edit = map.edits.lock().unwrap_or_else(PoisonError::into_inner);
            let r = map.publish(|c| c.remove(&s));
            drop(edit);
            r.and_then(|r| Some((r.chain?, cache.pin(r.scope, &adm))))
        } else {
            self.captured_session_hooks(s)
        };
        if let Some((h, _pin)) = bundle {
            if start {
                h.session_start(s).await;
            } else {
                h.session_end(s).await;
            }
        }
    }
    pub(super) async fn notify_session_lifecycle(&self, s: SessionId, start: bool) {
        self.fire_lifecycle(s, start, !start).await;
    }
    pub(super) async fn notify_session_end_keeping_state(&self, s: SessionId) {
        self.fire_lifecycle(s, false, false).await;
    }
    pub async fn capture_session_bundle_hooks(&self, s: SessionId, b: &TurnBinding, agent: &str) {
        self.swap_session_hooks(s, b, agent).await;
    }
    pub(crate) fn session_hook_dispatcher(&self, s: SessionId) -> Option<Arc<HookChain>> {
        if self.visitor.is_some() {
            return None;
        }
        let (cap, pin) = self
            .captured_session_hooks(s)
            .map_or((None, None), |(c, p)| (Some(c), p));
        let chain = HookChain::concat(
            [Some(&self.idle_hooks(s)), cap.as_deref()]
                .into_iter()
                .flatten(),
        );
        (!chain.is_empty()).then(|| Arc::new(chain.with_scope_pin(pin)))
    }
    pub(crate) fn active_hook_dispatcher(&self, s: SessionId) -> Option<Arc<HookChain>> {
        if self.visitor.is_some() {
            return None;
        }
        let act = activation_hook_for(s);
        let chain = HookChain::concat(
            [Some(self.hooks.as_ref()), act.as_deref()]
                .into_iter()
                .flatten(),
        );
        (!chain.is_empty()).then(|| Arc::new(chain))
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
