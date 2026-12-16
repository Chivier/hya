use crate::engine::hooks::{HookChain, HookEntry};
use crate::tool::{
    Action, AskOutcome, Decision, PermissionInterceptor, PermissionToolCall, Resource,
};
use futures::future::BoxFuture;
use hya_domain::domain::SessionId;
use std::sync::Arc;

pub(crate) fn restricted_sidecar_hooks(entry: HookEntry) -> Arc<HookChain> {
    let refs =
        ["event", "tool.execute.before", "tool.execute.after"].map(|k| format!("sidecar/hook/{k}"));
    Arc::new(HookChain::new(vec![entry.restrict(&refs)]))
}

pub(crate) struct BundlePermissionInterceptor(Arc<HookChain>, String);
impl BundlePermissionInterceptor {
    pub(crate) fn new(chain: Arc<HookChain>, agent: String) -> Self {
        Self(chain, agent)
    }
}
impl PermissionInterceptor for BundlePermissionInterceptor {
    fn semantic_identity_v1(&self) -> Option<[u8; 32]> {
        self.0.permission_identity()
    }
    fn intercept<'a>(
        &'a self,
        s: Option<SessionId>,
        c: Option<&'a Arc<PermissionToolCall>>,
        a: Action,
        r: &'a Resource,
    ) -> BoxFuture<'a, Option<Decision>> {
        Box::pin(async move { self.intercept_with_expiry(s, c, a, r).await.0 })
    }
    fn intercept_with_expiry<'a>(
        &'a self,
        s: Option<SessionId>,
        c: Option<&'a Arc<PermissionToolCall>>,
        a: Action,
        r: &'a Resource,
    ) -> BoxFuture<'a, AskOutcome> {
        Box::pin(async move {
            self.0
                .permission_ask_with_expiry(s, Some(&self.1), c.map(|c| &**c), a, r)
                .await
        })
    }
}
