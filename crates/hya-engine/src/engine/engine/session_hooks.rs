use super::SessionEngine;
use crate::engine::catalog_scope::{ScopeKey, ScopePin};
use crate::engine::hooks::{HookChain, activation_hook_for};
use crate::engine::runtime_registry::TurnBinding;
use hya_domain::domain::SessionId;
use std::sync::Arc;

impl SessionEngine {
    pub(crate) fn captured_session_hooks(
        &self,
        s: SessionId,
    ) -> Option<(Arc<HookChain>, Option<ScopePin>)> {
        self.session_bundle_hooks
            .captured(s, self.runtime.scope_cache())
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
        self.session_bundle_hooks.replace(s, b, agent)
    }
    pub(crate) async fn follow_session_hooks(&self, s: SessionId, b: &TurnBinding) {
        let agent = self.session_bundle_hooks.agent(s);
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
        self.session_bundle_hooks
            .detach(key, preserve, &self.turn_gate.bundle_sessions)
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
            self.session_bundle_hooks
                .remove(s, self.runtime.scope_cache())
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
