use std::sync::Arc;

use arc_swap::ArcSwapOption;
use futures::future::BoxFuture;
use hya_domain::domain::{ActorClaim, Event, SessionId};
use tokio_util::sync::CancellationToken;

use super::{SessionEngine, observers::CachedObserverChains};
use crate::core_kernel::{CoreError, kernel::Emit};
use crate::engine::{hooks::activation_hook_generation, store_bridge::SessionStoreExt as _};

pub(super) struct TurnEmit<'a> {
    e: &'a SessionEngine,
    claim: Option<&'a ActorClaim>,
    s: SessionId,
    obs: ArcSwapOption<([u64; 3], CachedObserverChains)>,
}

impl<'a> TurnEmit<'a> {
    pub(super) fn new(e: &'a SessionEngine, claim: Option<&'a ActorClaim>, s: SessionId) -> Self {
        Self {
            e,
            claim,
            s,
            obs: ArcSwapOption::empty(),
        }
    }
}

impl Emit for TurnEmit<'_> {
    fn emit<'a>(&'a self, s: SessionId, evs: Vec<Event>) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(self.e.emit_batch_for_actor(self.claim, s, evs))
    }

    fn emit_before_tools<'a>(
        &'a self,
        s: SessionId,
        evs: Vec<Event>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            let envs = self
                .e
                .store
                .commit_before_tools(self.claim, s, evs, cancel)
                .await?;
            self.e.emit_committed(envs).await;
            Ok(())
        })
    }

    fn live(&self, event: Event) {
        let key = [
            self.e.runtime.plugin_hook_generation(),
            activation_hook_generation(self.s),
            self.e.session_bundle_hooks.generation(),
        ];
        if let Some(o) = self.obs.load().as_ref().filter(|o| o.0 == key) {
            self.e.publish_turn_live(event, o.1.upgrade());
        } else {
            let c = self.e.observer_chains(Some(self.s), true);
            self.obs.store(Some(Arc::new((key, c.downgrade()))));
            self.e.publish_turn_live(event, c);
        }
    }
}
