use super::observers::ObserverChains;
use std::sync::Arc;

use super::{SessionEngine, host_runtime::StagedEvent};
use crate::core_kernel::CoreError;
use crate::engine::hooks::{activation_hook_for, scope_optional_activation_hooks};
use crate::engine::store_bridge::{
    SessionStoreExt as _, ToolResultBatch, commit_staged_tool_results,
};
use crate::store::StoreHealth;
use hya_domain::domain::{
    ActorClaim, Envelope, Event, EventSeq, Projection, SessionId, now_millis,
};
use tokio::sync::OwnedMutexGuard;
#[cfg(test)]
use tokio::sync::oneshot;

macro_rules! store_reads {
    ($($fn:ident -> $ret:ty;)*) => {
        $(pub async fn $fn(&self, s: SessionId) -> Result<$ret, CoreError> { Ok(self.store.$fn(s).await?) })*
    };
}

impl SessionEngine {
    store_reads! {
        replay -> Vec<Envelope>;
        session_exists -> bool;
        read_projection -> Projection;
        read_projection_shared -> Arc<Projection>;
    }
    pub fn in_event_observer_context(&self) -> bool {
        self.event_observers.in_callback_context()
    }
    pub async fn flush_event_observers(&self) {
        self.event_observers.flush().await;
    }
    pub fn dropped_observer_events(&self) -> (u64, u64) {
        self.event_observers.dropped_counts()
    }
    pub(super) async fn emit(&self, session: SessionId, event: Event) -> Result<(), CoreError> {
        self.emit_batch_for_actor(None, session, vec![event]).await
    }
    pub(super) async fn emit_interactive(
        &self,
        session: SessionId,
        event: Event,
    ) -> Result<(), CoreError> {
        let envs = self.store.append_interactive_event(session, event).await?;
        self.emit_committed(envs).await;
        Ok(())
    }
    pub async fn emit_for_actor(
        &self,
        claim: Option<&ActorClaim>,
        session: SessionId,
        event: Event,
    ) -> Result<(), CoreError> {
        self.emit_batch_for_actor(claim, session, vec![event]).await
    }
    pub(super) async fn emit_batch_for_actor(
        &self,
        claim: Option<&ActorClaim>,
        session: SessionId,
        events: Vec<Event>,
    ) -> Result<(), CoreError> {
        let envs = self.commit_events(claim, session, events).await?;
        self.emit_committed(envs).await;
        Ok(())
    }
    pub(super) async fn commit_events(
        &self,
        claim: Option<&ActorClaim>,
        session: SessionId,
        events: Vec<Event>,
    ) -> Result<Vec<Envelope>, CoreError> {
        Ok(match claim {
            Some(c) => self.store.commit_fenced(c, session, events).await?,
            None => self.store.append_events(session, events).await?,
        })
    }
    pub(crate) async fn validate_actor_claim(
        &self,
        claim: Option<&ActorClaim>,
    ) -> Result<(), CoreError> {
        if let Some(c) = claim {
            self.store.validate_actor_claim(c).await?;
        }
        Ok(())
    }
    pub(super) async fn emit_tool_result_with_staged(
        &self,
        claim: Option<&ActorClaim>,
        session: SessionId,
        mut result: ToolResultBatch,
        staged: Vec<StagedEvent>,
        on_committed: Option<Box<dyn FnOnce() + Send>>,
        completion: OwnedMutexGuard<()>,
    ) -> Result<(), CoreError> {
        let mut callbacks = Vec::new();
        for s in staged {
            result.staged.push(s.event);
            callbacks.extend(s.on_commit);
        }
        self.publish_tool_results(
            claim,
            session,
            vec![result],
            on_committed.into_iter().collect(),
            callbacks,
            completion,
        )
        .await
    }
    pub(super) async fn publish_tool_results(
        &self,
        claim: Option<&ActorClaim>,
        session: SessionId,
        results: Vec<ToolResultBatch>,
        artifacts: Vec<Box<dyn FnOnce() + Send>>,
        callbacks: Vec<Box<dyn FnOnce() + Send>>,
        completion: OwnedMutexGuard<()>,
    ) -> Result<(), CoreError> {
        let (engine, activation) = (self.clone(), activation_hook_for(session));
        if results.iter().all(|r| r.staged.is_empty()) && artifacts.is_empty() {
            self.store
                .commit_tool_results_then(claim, session, results, move |envs| {
                    scope_optional_activation_hooks(session, activation, async move {
                        let del = engine.publish_committed(envs);
                        callbacks.into_iter().for_each(|cb| cb());
                        drop(completion);
                        engine.deliver_committed(del).await;
                    })
                })
                .await?;
        } else {
            commit_staged_tool_results(
                &self.store,
                claim,
                session,
                results,
                move |envs| async move {
                    artifacts.into_iter().for_each(|a| a());
                    let fut = engine.emit_committed(envs);
                    scope_optional_activation_hooks(session, activation, fut).await;
                    callbacks.into_iter().for_each(|cb| cb());
                    drop(completion);
                },
            )
            .await?;
        }
        Ok(())
    }
    pub(super) async fn emit_committed(&self, envs: Vec<Envelope>) {
        let del = self.publish_committed(envs);
        self.deliver_committed(del).await;
    }
    fn record_mode_if_set(&self, env: &Envelope) {
        if let Event::SessionPermissionModeSet { session, mode } = &env.event {
            self.session_permissions
                .recorded
                .record_mode(*session, env.seq.0, Some(mode.as_str()));
        }
    }
    fn publish_committed(&self, envs: Vec<Envelope>) -> Vec<(ObserverChains, Envelope)> {
        envs.into_iter()
            .filter_map(|env| {
                self.record_mode_if_set(&env);
                let mut chains = self.observer_chains(env.event.session(), false);
                chains.enqueue_scoped_events(&env);
                if chains.is_empty() {
                    self.bus.publish(env);
                    None
                } else {
                    self.bus.publish(env.clone());
                    Some((chains, env))
                }
            })
            .collect()
    }
    async fn deliver_committed(&self, deliveries: Vec<(ObserverChains, Envelope)>) {
        if !deliveries.is_empty() {
            let wait = !self.in_event_observer_context()
                && matches!(self.store.health(), StoreHealth::Healthy);
            self.event_observers
                .deliver_committed(deliveries, wait)
                .await;
        }
    }
    pub fn publish_envelopes(&self, envs: Vec<Envelope>) {
        for env in envs {
            self.publish_envelope(env);
        }
    }
    pub(super) fn publish_turn_live(&self, event: Event, chains: ObserverChains) {
        let env = Envelope {
            seq: EventSeq(0),
            ts_millis: now_millis(),
            event,
        };
        self.event_observers.publish(&self.bus, env, chains);
    }
    pub(crate) fn publish_envelope(&self, env: Envelope) {
        self.record_mode_if_set(&env);
        let chains = self.observer_chains(env.event.session(), env.seq == EventSeq(0));
        self.event_observers.publish(&self.bus, env, chains);
    }
    pub(super) fn observer_chains(&self, session: Option<SessionId>, live: bool) -> ObserverChains {
        if self.visitor.is_some() {
            return ObserverChains::empty();
        }
        let activation = session.and_then(activation_hook_for);
        let native = activation
            .is_none()
            .then(|| match session {
                Some(s) => self.session_native_hook_chain(s),
                None => self.runtime.native_hook_chain(false),
            })
            .flatten();
        let (scoped, pin) = match activation {
            Some(c) => {
                let p = c.scope_pin();
                (Some(c), p)
            }
            None => session
                .and_then(|s| self.captured_session_hooks(s))
                .map_or((None, None), |(c, p)| (Some(c), p)),
        };
        ObserverChains::select(
            [
                Some(Arc::clone(&self.hooks)),
                native,
                self.runtime.global_plugin_chain(),
                scoped,
            ],
            live,
            pin,
        )
    }
}

#[cfg(test)]
#[tokio::test]
#[allow(clippy::unwrap_used)]
async fn staged_results_publish_between_artifact_and_receipt_then_unlock() {
    use hya_domain::domain::{MessageId, PartId, ToolCallId};
    use tokio::sync::Mutex;

    for valid in [false, true] {
        let engine = crate::engine::engine::fixture::engine().await;
        let session = SessionId::new();
        let other = SessionId::new();
        let completion = Arc::new(Mutex::new(()));
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut live = engine.bus().subscribe();
        let mut early = engine.bus().subscribe();
        let result = ToolResultBatch {
            events: vec![Event::ToolResult {
                session,
                message: MessageId::new(),
                part: PartId::new(),
                call: ToolCallId::new(),
                output: serde_json::json!("done"),
                time_ms: 1,
                authorization: None,
            }],
            blobs: vec![("snapshot".into(), vec![1])],
            staged: Vec::new(),
        };
        let artifact = {
            let log = Arc::clone(&log);
            let completion = Arc::clone(&completion);
            Box::new(move || {
                assert!(early.try_recv().is_err());
                assert!(completion.try_lock().is_err());
                log.lock().unwrap().push("artifact");
            })
        };
        let receipt = {
            let log = Arc::clone(&log);
            let completion = Arc::clone(&completion);
            Box::new(move || {
                assert!(completion.try_lock().is_err());
                let mut log = log.lock().unwrap();
                assert!(matches!(
                    live.try_recv().unwrap().event,
                    Event::ToolResult { .. }
                ));
                assert!(
                    matches!(live.try_recv().unwrap().event, Event::Extension {session, ..} if session==other)
                );
                assert!(live.try_recv().is_err());
                log.push("published");
                log.push("receipt");
                // A lost receipt consumer cannot undo the committed tool result.
                let (tx, rx) = oneshot::channel();
                drop(rx);
                assert!(tx.send(()).is_err());
            })
        };
        let staged = StagedEvent {
            event: crate::events::extension(
                other,
                if valid { "test/owner" } else { "" }.into(),
                "stage".into(),
                serde_json::Value::Null,
            ),
            on_commit: Some(receipt),
        };
        let outcome = engine
            .emit_tool_result_with_staged(
                None,
                session,
                result,
                vec![staged],
                Some(artifact),
                Arc::clone(&completion).lock_owned().await,
            )
            .await;
        assert_eq!(outcome.is_ok(), valid, "{outcome:?}");
        assert!(completion.try_lock().is_ok());
        let expected: &[&str] = if valid {
            &["artifact", "published", "receipt"]
        } else {
            &[]
        };
        assert_eq!(log.lock().unwrap().as_slice(), expected);
        for s in [session, other] {
            assert_eq!(engine.replay(s).await.unwrap().len(), usize::from(valid));
        }
        assert_eq!(
            engine.store().file_blob(session, "snapshot").await.unwrap(),
            valid.then_some(vec![1])
        );
    }
}
