//! A round rebind replaces the turn's activation hook chain; the new chain
//! keeps the catalog scope pinned for the observer work it queues.

#![allow(clippy::unwrap_used)]

use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use futures::future::BoxFuture;
use hya_native_v3_wire::domain::{
    AgentName, FinishReason, MessageId, ModelRef, SessionId, SessionKind,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::SessionEngine;
use crate::core_kernel::CoreError;
use crate::engine::hooks::activation_hook_for;
use crate::engine::{
    AgentSpec, BoundSidecarFactory, CreateSession, EventBus, HookEntry, NativeHook,
    RuntimeRegistry, SidecarEnvironment, SidecarHandle, SidecarStart, TurnBinding,
};
use crate::provider::{
    Capabilities, CompletionRequest, EventStream, Provider, ProviderError, ProviderRouter,
};
use crate::provider_test_support::{FakeProvider, FakeStep};
use crate::tool::host_runtime::HookPoint;
use crate::tool::{PermissionPlane, PermissionPolicy};

/// Records, per model call, whether the activation chain holds a scope pin,
/// and publishes a new runtime generation during the first round so the
/// next round rebinds.
struct PinProbe {
    inner: FakeProvider,
    runtime: OnceLock<Arc<RuntimeRegistry>>,
    seen: Mutex<Vec<Option<bool>>>,
}

#[async_trait]
impl Provider for PinProbe {
    fn id(&self) -> &str {
        self.inner.id()
    }
    fn capabilities(&self, m: &ModelRef) -> Option<Capabilities> {
        self.inner.capabilities(m)
    }
    async fn stream(
        &self,
        req: CompletionRequest,
        s: SessionId,
        m: MessageId,
    ) -> Result<EventStream, ProviderError> {
        let pinned = activation_hook_for(s).map(|c| c.scope_pin().is_some());
        let first = {
            let mut seen = self.seen.lock().unwrap();
            seen.push(pinned);
            seen.len() == 1
        };
        if first {
            let rt = self.runtime.get().unwrap();
            rt.refresh(|c| {
                c.remove_tool("grep");
                Ok(())
            })
            .unwrap();
        }
        self.inner.stream(req, s, m).await
    }
}

/// A sidecar whose hook dispatcher puts an activation chain on the turn.
struct HookSidecar;

impl NativeHook for HookSidecar {
    fn id(&self) -> &str {
        "hook-sidecar"
    }
    fn hook_points(&self) -> &[HookPoint] {
        &[]
    }
}
impl SidecarEnvironment for HookSidecar {
    fn factory_for(
        &self,
        _: &TurnBinding,
        _: &str,
    ) -> Result<Option<Arc<dyn BoundSidecarFactory>>, CoreError> {
        Ok(Some(Arc::new(Self)))
    }
}
impl BoundSidecarFactory for HookSidecar {
    fn start<'a>(
        &'a self,
        _: SidecarStart,
    ) -> BoxFuture<'a, Result<Box<dyn SidecarHandle>, CoreError>> {
        Box::pin(async { Ok(Box::new(Self) as Box<dyn SidecarHandle>) })
    }
}
impl SidecarHandle for HookSidecar {
    fn ready<'a>(&'a mut self) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async { Ok(()) })
    }
    fn shutdown<'a>(&'a mut self) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async { Ok(()) })
    }
    fn hook_dispatcher(&self) -> Option<HookEntry> {
        Some(HookEntry::new(Arc::new(Self)))
    }
}

#[tokio::test]
async fn a_round_rebind_keeps_the_scope_pin_on_the_activation_chain() {
    let provider = Arc::new(PinProbe {
        inner: FakeProvider::scripted_turns(vec![FakeStep::tool_round(
            "read",
            json!({"path": "x"}),
        )]),
        runtime: OnceLock::new(),
        seen: Mutex::default(),
    });
    let engine = SessionEngine::new(
        crate::store::SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new().with(provider.clone())),
        crate::engine::test_support::runtime(crate::engine::test_support::stand_in_registry()),
        PermissionPlane::new(PermissionPolicy::default()).0,
        EventBus::default(),
    )
    .with_sidecar_environment(Arc::new(HookSidecar));
    provider
        .runtime
        .set(engine.runtime_registry())
        .ok()
        .unwrap();
    let agent = AgentSpec {
        name: AgentName::new("hya-main"),
        model: ModelRef::new("fake"),
        system_prompt: String::new(),
        workdir: std::env::temp_dir(),
        reasoning: None,
    };
    let session = engine
        .create(CreateSession {
            parent: None,
            agent: agent.name.clone(),
            model: agent.model.clone(),
            workdir: agent.workdir.to_string_lossy().into_owned(),
            additional_roots: Vec::new(),
            project: None,
            kind: SessionKind::Project,
        })
        .await
        .unwrap();
    engine
        .admit_user_prompt(session, "read x".into())
        .await
        .unwrap();
    assert_eq!(
        engine
            .run_turn(session, &agent, CancellationToken::new())
            .await
            .unwrap(),
        FinishReason::Stop
    );
    assert_eq!(*provider.seen.lock().unwrap(), [Some(true), Some(true)]);
}
