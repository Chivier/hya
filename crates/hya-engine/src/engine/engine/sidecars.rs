//! Per-session sidecar ownership, cancellation and replacement.
use super::locks::lock;
use crate::core_kernel::CoreError;
use crate::engine::store_bridge::claim_to_bundle;
use crate::engine::{
    TurnBinding,
    bundle_hooks::restricted_sidecar_hooks,
    hooks::HookChain,
    runtime_registry::BundleSourceIdentity,
    sidecar::{SidecarEnvironment, SidecarHandle, SidecarStart},
};
use crate::store::ports::ClaimFence;
use crate::tool::ResolvedTool;
use hya_domain::domain::{ActorClaim, AgentName, FinishReason, SessionId};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DrivenTurnEnd {
    Finished(FinishReason),
    Skipped,
    SidecarLost,
    SidecarLostStopFailed(String),
}

struct FencedSidecar {
    claim: ActorClaim,
    agent: AgentName,
    source: Option<(String, BundleSourceIdentity)>,
    handle: Box<dyn SidecarHandle>,
    tools: Arc<[ResolvedTool]>,
    hooks: Option<Arc<HookChain>>,
}
type SharedSidecar = (
    Arc<[ResolvedTool]>,
    Option<Arc<HookChain>>,
    Option<CancellationToken>,
);
impl FencedSidecar {
    fn share(&self) -> SharedSidecar {
        (
            Arc::clone(&self.tools),
            self.hooks.clone(),
            self.handle.loss_token(),
        )
    }
}

enum SidecarSlot {
    Starting {
        claim: ActorClaim,
        cancel: CancellationToken,
        done: Arc<Notify>,
    },
    Ready(FencedSidecar),
}

struct StartGuard<'a> {
    sidecars: &'a FencedSidecars,
    session: SessionId,
    claim: ActorClaim,
    cancel: CancellationToken,
    done: Arc<Notify>,
    armed: bool,
}
impl Drop for StartGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        {
            let mut slots = lock(&self.sidecars.slots);
            if matches!(slots.get(&self.session), Some(SidecarSlot::Starting { claim, .. }) if *claim == self.claim)
            {
                slots.remove(&self.session);
            }
        }
        self.done.notify_waiters();
    }
}

#[derive(Default)]
pub struct FencedSidecars {
    slots: Mutex<HashMap<SessionId, SidecarSlot>>,
}

impl FencedSidecars {
    fn take_if(
        &self,
        s: SessionId,
        pred: impl FnOnce(&FencedSidecar) -> bool,
    ) -> Option<FencedSidecar> {
        let mut slots = lock(&self.slots);
        if matches!(slots.get(&s), Some(SidecarSlot::Ready(k)) if pred(k))
            && let Some(SidecarSlot::Ready(sc)) = slots.remove(&s)
        {
            Some(sc)
        } else {
            None
        }
    }

    pub async fn release_checked(&self, claim: &ActorClaim) -> Result<(), CoreError> {
        loop {
            let (wait, stop) = {
                let mut slots = lock(&self.slots);
                match slots.get(&claim.actor_id) {
                    Some(SidecarSlot::Starting {
                        claim: c,
                        cancel,
                        done,
                    }) if c == claim => {
                        let (cancel, n) = (cancel.clone(), Arc::clone(done).notified_owned());
                        drop(slots);
                        cancel.cancel();
                        (Some(n), None)
                    }
                    Some(SidecarSlot::Ready(k)) if k.claim == *claim => (
                        None,
                        match slots.remove(&claim.actor_id) {
                            Some(SidecarSlot::Ready(s)) => Some(s),
                            _ => None,
                        },
                    ),
                    _ => return Ok(()),
                }
            };
            if let Some(n) = wait {
                n.await;
            } else if let Some(mut sc) = stop {
                return sc.handle.shutdown().await.inspect_err(|e| {
                    tracing::warn!(session = %claim.actor_id, %e, "fenced sidecar did not stop")
                });
            }
        }
    }

    pub async fn release(&self, claim: &ActorClaim) {
        let _ = self.release_checked(claim).await;
    }

    pub async fn close_session(&self, s: SessionId) {
        let c = match lock(&self.slots).get(&s) {
            Some(SidecarSlot::Starting { claim, .. }) => Some(*claim),
            Some(SidecarSlot::Ready(k)) => Some(k.claim),
            None => None,
        };
        if let Some(c) = c {
            self.release(&c).await;
        }
    }

    pub(super) async fn terminate_lost(&self, claim: ActorClaim) -> DrivenTurnEnd {
        if let Some(mut l) = self.take_if(claim.actor_id, |k| k.claim == claim)
            && let Err(e) = l.handle.terminate().await
        {
            tracing::warn!(session = %claim.actor_id, %e, "lost fenced sidecar did not terminate cleanly");
            return DrivenTurnEnd::SidecarLostStopFailed(e.to_string());
        }
        DrivenTurnEnd::SidecarLost
    }
}

pub(super) async fn start_sidecar(
    env: Option<&Arc<dyn SidecarEnvironment>>,
    b: &TurnBinding,
    sid: &str,
    start: SidecarStart,
    check_loss: bool,
    cancel: &CancellationToken,
) -> Result<Option<Box<dyn SidecarHandle>>, CoreError> {
    let Some(factory) = env.map(|e| e.factory_for(b, sid)).transpose()?.flatten() else {
        return Ok(None);
    };
    let mut handle = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(CoreError::Cancelled),
        r = factory.start(start) => r?,
    };
    let ready = tokio::select! {
        biased;
        () = cancel.cancelled() => Err(CoreError::Cancelled),
        r = handle.ready() => r,
    };
    if let Err(e) = ready {
        let _ = handle.terminate().await;
        return Err(e);
    }
    if check_loss && handle.loss_token().is_some_and(|t| t.is_cancelled()) {
        let _ = handle.terminate().await;
        return Err(CoreError::Cancelled);
    }
    Ok(Some(handle))
}

/// Only the factory and the right to recheck ownership cross the startup boundary.
pub(super) struct SidecarHost<'a> {
    pub(super) environment: Option<&'a Arc<dyn SidecarEnvironment>>,
    pub(super) claims: &'a dyn ClaimFence,
}

impl SidecarHost<'_> {
    pub(super) async fn ensure_fenced_sidecar(
        &self,
        session: SessionId,
        binding: &TurnBinding,
        agent: &AgentName,
        claim: ActorClaim,
        sidecars: &FencedSidecars,
        cancel: &CancellationToken,
    ) -> Result<Option<SharedSidecar>, CoreError> {
        let source = binding.sidecar_source_identity(agent.as_str());
        if let Some(mut stale) = sidecars.take_if(session, |k| {
            k.claim != claim || &k.agent != agent || k.source != source || !k.handle.is_healthy()
        }) {
            let _ = stale.handle.terminate().await;
        }
        if let Some(kept) = lock(&sidecars.slots).get(&session).and_then(|s| match s {
            SidecarSlot::Ready(sc) => Some(sc.share()),
            _ => None,
        }) {
            return Ok(Some(kept));
        }
        let (sc_cancel, done) = (cancel.child_token(), Arc::new(Notify::new()));
        lock(&sidecars.slots).insert(
            session,
            SidecarSlot::Starting {
                claim,
                cancel: sc_cancel.clone(),
                done: Arc::clone(&done),
            },
        );
        let mut guard = StartGuard {
            sidecars,
            session,
            claim,
            cancel: sc_cancel.clone(),
            done,
            armed: true,
        };
        let Some(handle) = start_sidecar(
            self.environment,
            binding,
            agent.as_str(),
            SidecarStart::persistent(),
            false,
            &sc_cancel,
        )
        .await?
        else {
            drop(guard);
            return Ok(None);
        };
        let sc = FencedSidecar {
            claim,
            agent: agent.clone(),
            source,
            tools: handle.tool_bindings(),
            hooks: handle.hook_dispatcher().map(restricted_sidecar_hooks),
            handle,
        };
        let res = {
            guard.armed = false;
            let mut slots = lock(&sidecars.slots);
            let starting = matches!(
                slots.get(&session),
                Some(SidecarSlot::Starting { claim: c, .. }) if *c == claim
            );
            if guard.cancel.is_cancelled() || !starting {
                if starting {
                    slots.remove(&session);
                }
                Err(sc)
            } else {
                let shared = sc.share();
                slots.insert(session, SidecarSlot::Ready(sc));
                Ok(shared)
            }
        };
        guard.done.notify_waiters();
        let shared = match res {
            Ok(s) => s,
            Err(mut sc) => {
                let _ = sc.handle.terminate().await;
                return Err(CoreError::Cancelled);
            }
        };
        if let Err(e) = self
            .claims
            .validate_bundle_claim(&claim_to_bundle(&claim))
            .await
        {
            if let Some(mut o) = sidecars.take_if(claim.actor_id, |k| k.claim == claim) {
                let _ = o.handle.terminate().await;
            }
            return Err(e.into());
        }
        Ok(Some(shared))
    }
}
