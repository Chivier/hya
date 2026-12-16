use std::sync::Arc;

use crate::tool::{Action, Decision, PermissionInterceptor, PermissionToolCall, Resource};
use futures::future::BoxFuture;
use hya_domain::domain::SessionId;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::plugin::host::PluginHost;
use crate::plugin::messages::{
    HookName, PermissionApproveParams, PermissionAskParams, PermissionOutcomeWire, WireResource,
};

const IDENTITY_DOMAIN_V1: &[u8] = b"hya.plugin.permission-bridge.semantic-identity/v1";

pub struct PermissionBridge(Arc<PluginHost>);
impl PermissionBridge {
    #[must_use]
    pub fn new(host: Arc<PluginHost>) -> Self {
        Self(host)
    }
}

impl PermissionInterceptor for PermissionBridge {
    fn semantic_identity_v1(&self) -> Option<[u8; 32]> {
        self.0.permission_semantic_identity_v1()
    }
    fn intercept<'a>(
        &'a self,
        session: Option<SessionId>,
        _: Option<&'a Arc<PermissionToolCall>>,
        action: Action,
        resource: &'a Resource,
    ) -> BoxFuture<'a, Option<Decision>> {
        Box::pin(async move { self.0.permission_ask(session, action, resource).await })
    }
}

impl PluginHost {
    #[must_use]
    pub fn permission_semantic_identity_v1(&self) -> Option<[u8; 32]> {
        let ps: Vec<_> = self
            .plugins()
            .iter()
            .filter(|c| c.has_hook(HookName::PermissionAsk))
            .collect();
        let mut b = Vec::from(IDENTITY_DOMAIN_V1);
        b.push(1);
        b.extend_from_slice(&u64::try_from(ps.len()).ok()?.to_be_bytes());
        for p in ps {
            for (tag, data) in [(1u8, p.id().as_bytes()), (2u8, p.canonical_declaration())] {
                if tag == 1 {
                    b.push(1);
                }
                b.push(tag);
                b.extend_from_slice(&u64::try_from(data.len()).ok()?.to_be_bytes());
                b.extend_from_slice(data);
            }
        }
        Some(Sha256::digest(b).into())
    }

    pub async fn permission_ask(
        &self,
        session: Option<SessionId>,
        action: Action,
        resource: &Resource,
    ) -> Option<Decision> {
        self.ask_perm(
            HookName::PermissionAsk,
            &PermissionAskParams {
                session,
                action,
                resource: resource.into(),
            },
        )
        .await
    }
    pub async fn permission_approve(&self, params: PermissionApproveParams) -> Option<Decision> {
        self.ask_perm(HookName::PermissionApprove, &params).await
    }

    async fn ask_perm(&self, hook: HookName, params: &impl Serialize) -> Option<Decision> {
        let val = serde_json::to_value(params).ok()?;
        for c in self.plugins().iter().filter(|c| c.has_hook(hook)) {
            let Ok(reply) = c.call_hook_value(hook, val.clone()).await else {
                continue;
            };
            match serde_json::from_value::<PermissionOutcomeWire>(reply) {
                Ok(PermissionOutcomeWire::AllowOnce) => return Some(Decision::AllowOnce),
                Ok(PermissionOutcomeWire::AllowAlways) => return Some(Decision::AllowAlways),
                Ok(PermissionOutcomeWire::Reject { feedback }) => {
                    return Some(Decision::Reject { feedback });
                }
                Ok(PermissionOutcomeWire::Defer) | Err(_) => {}
            }
        }
        None
    }
}

impl From<&Resource> for WireResource {
    fn from(r: &Resource) -> Self {
        match r {
            Resource::Tool(s) => Self::Tool { value: s.clone() },
            Resource::Path(s) => Self::Path { value: s.clone() },
            Resource::Glob(s) => Self::Glob { value: s.clone() },
            Resource::Command(s) => Self::Command { value: s.clone() },
            Resource::Agent(s) => Self::Agent { value: s.clone() },
            Resource::Url(s) => Self::Url { value: s.clone() },
            Resource::WebSearch(s) => Self::WebSearch { value: s.clone() },
            Resource::Skill(s) => Self::Skill { value: s.clone() },
            Resource::Any => Self::Any,
        }
    }
}
