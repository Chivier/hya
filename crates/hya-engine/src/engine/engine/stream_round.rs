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

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::super::{fixture::engine, hook_captures::SessionHookMap};
    use super::*;
    use crate::engine::hooks::HookChain;
    use std::time::Duration;

    #[tokio::test]
    async fn publish_reads_current_captures_while_scope_refresh_prepares_replacement() {
        let (engine, session, current) = (
            engine().await,
            SessionId::new(),
            Arc::new(HookChain::default()),
        );
        let ((editing, ready), (resume, waiting), captures) = (
            tokio::sync::oneshot::channel(),
            std::sync::mpsc::sync_channel(1),
            Arc::clone(&engine.session_bundle_hooks),
        );
        let initial = Arc::clone(&current);
        let refresh = tokio::task::spawn_blocking(move || {
            captures.refresh_fixture(session, initial, || {
                editing.send(()).unwrap();
                waiting.recv_timeout(Duration::from_secs(5)).unwrap();
            });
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
        let warmed = SessionHookMap::capture_lock_count();
        emit.live(event.clone());
        assert_eq!(SessionHookMap::capture_lock_count(), warmed);
        assert!(Arc::ptr_eq(
            &engine.captured_session_hooks(session).unwrap().0,
            &current
        ));
        resume.send(()).unwrap();
        refresh.await.unwrap();
        let warmed = SessionHookMap::capture_lock_count();
        emit.live(event.clone());
        assert_eq!(SessionHookMap::capture_lock_count(), warmed + 1);
        emit.live(event);
        assert_eq!(SessionHookMap::capture_lock_count(), warmed + 1);
        assert!(engine.captured_session_hooks(session).is_none());
    }
}
