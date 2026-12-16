//! Bounded delivery of committed and live events. The worker owns hook chains
//! and scope pins for each queued batch without retaining an engine or a store.
use crate::engine::bus::EventBus;
use crate::engine::catalog_scope::ScopePin;
use crate::engine::hooks::HookChain;
use hya_domain::domain::{Envelope, EventSeq};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;
use tokio::runtime::{Builder, Handle, Id};
use tokio::sync::{mpsc, oneshot};

const OBSERVER_QUEUE_CAP: usize = 4096;
const OBSERVER_BATCH_MAX: usize = 64;
const OBSERVER_BATCH_WAIT: Duration = Duration::from_millis(1);

pub(super) struct ObserverChainSet<T> {
    chains: [Option<T>; 4],
    filtered_live: bool,
    scope_pin: Option<ScopePin>,
}
pub(super) type ObserverChains = ObserverChainSet<Arc<HookChain>>;
pub(super) type CachedObserverChains = ObserverChainSet<Weak<HookChain>>;

impl CachedObserverChains {
    pub(super) fn upgrade(&self) -> ObserverChains {
        ObserverChainSet {
            chains: std::array::from_fn(|i| self.chains[i].as_ref().and_then(Weak::upgrade)),
            filtered_live: self.filtered_live,
            scope_pin: self.scope_pin.clone(),
        }
    }
}
impl ObserverChains {
    pub(super) fn downgrade(&self) -> CachedObserverChains {
        ObserverChainSet {
            chains: std::array::from_fn(|i| self.chains[i].as_ref().map(Arc::downgrade)),
            filtered_live: self.filtered_live,
            scope_pin: self.scope_pin.clone(),
        }
    }
    pub(super) fn enqueue_scoped_events(&mut self, env: &Envelope) {
        for c in &mut self.chains {
            if c.as_ref().is_some_and(|h| !h.enqueue_scoped_events(env)) {
                *c = None;
            }
        }
    }
    pub(super) fn is_empty(&self) -> bool {
        self.chains.iter().all(Option::is_none)
    }
}

enum ObserverTask {
    Deliver(ObserverChains, Box<Envelope>),
    Flush(oneshot::Sender<()>),
}
pub(super) struct EventObserverDispatcher {
    sender: mpsc::Sender<ObserverTask>,
    runtime_id: Arc<OnceLock<Id>>,
    dropped_live: AtomicU64,
    dropped_durable: AtomicU64,
}

impl EventObserverDispatcher {
    pub(super) fn new() -> Self {
        let ((sender, mut rx), runtime_id) =
            (mpsc::channel(OBSERVER_QUEUE_CAP), Arc::new(OnceLock::new()));
        let wid = Arc::clone(&runtime_id);
        let _ = std::thread::Builder::new()
            .name("hya-event-observers".into())
            .spawn(move || {
                let Ok(rt) = Builder::new_current_thread().enable_all().build() else {
                    return;
                };
                let _ = wid.set(rt.handle().id());
                rt.block_on(async {
                    while let Some(task) = rx.recv().await {
                        match task {
                            ObserverTask::Deliver(chains, env) => {
                                let mut batch = Vec::with_capacity(OBSERVER_BATCH_MAX);
                                batch.push((chains, env));
                                let mut flush = None;
                                while batch.len() < OBSERVER_BATCH_MAX {
                                    match rx.try_recv() {
                                        Ok(ObserverTask::Deliver(c, e)) => batch.push((c, e)),
                                        Ok(ObserverTask::Flush(done)) => {
                                            flush = Some(done);
                                            break;
                                        }
                                        Err(_) => break,
                                    }
                                }
                                let _ = tokio::task::spawn_blocking(move || {
                                    for (chains, env) in batch {
                                        let _pin = chains.scope_pin;
                                        for c in chains.chains.into_iter().flatten() {
                                            c.dispatch_legacy_event(&env);
                                        }
                                    }
                                })
                                .await;
                                if let Some(done) = flush {
                                    let _ = done.send(());
                                }
                            }
                            ObserverTask::Flush(done) => {
                                let _ = done.send(());
                            }
                        }
                    }
                });
            });
        Self {
            sender,
            runtime_id,
            dropped_live: AtomicU64::new(0),
            dropped_durable: AtomicU64::new(0),
        }
    }
    pub(super) fn in_callback_context(&self) -> bool {
        self.runtime_id
            .get()
            .is_some_and(|id| Handle::try_current().is_ok_and(|c| c.id() == *id))
    }
    fn dropped(&self, live: bool) {
        let counter = if live {
            &self.dropped_live
        } else {
            &self.dropped_durable
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
    pub(super) async fn flush(&self) {
        if self.in_callback_context() {
            return;
        }
        let (tx, rx) = oneshot::channel();
        if self.sender.send(ObserverTask::Flush(tx)).await.is_ok() {
            let _ = rx.await;
        }
    }
}

struct UndeliveredBatch<'a>(&'a AtomicU64, u64);
impl Drop for UndeliveredBatch<'_> {
    fn drop(&mut self) {
        if self.1 != 0 {
            self.0.fetch_add(self.1, Ordering::Relaxed);
        }
    }
}

impl ObserverChains {
    pub(super) fn empty() -> Self {
        Self {
            chains: [None, None, None, None],
            filtered_live: false,
            scope_pin: None,
        }
    }
    pub(super) fn select(
        hooks: [Option<Arc<HookChain>>; 4],
        live: bool,
        pin: Option<ScopePin>,
    ) -> Self {
        let mut has_obs = false;
        let chains = hooks.map(|c| {
            c.filter(|h| {
                if live {
                    has_obs |= h.observes(false);
                }
                h.observes(live)
            })
        });
        ObserverChains {
            scope_pin: chains[3].as_ref().and(pin),
            filtered_live: live && has_obs && chains.iter().all(Option::is_none),
            chains,
        }
    }
}

impl EventObserverDispatcher {
    pub(super) fn dropped_counts(&self) -> (u64, u64) {
        (
            self.dropped_live.load(Ordering::Relaxed),
            self.dropped_durable.load(Ordering::Relaxed),
        )
    }
    pub(super) async fn deliver_committed(
        &self,
        deliveries: Vec<(ObserverChains, Envelope)>,
        wait: bool,
    ) {
        let sender = &self.sender;
        let mut rem = UndeliveredBatch(&self.dropped_durable, deliveries.len() as u64);
        let mut until = wait.then(|| tokio::time::Instant::now() + OBSERVER_BATCH_WAIT);
        for (chains, env) in deliveries {
            let permit = if let Some(deadline) = until {
                match tokio::time::timeout_at(deadline, sender.reserve()).await {
                    Ok(Ok(p)) => Some(p),
                    Ok(Err(_)) => break,
                    Err(_) => {
                        until = None;
                        None
                    }
                }
            } else {
                sender.try_reserve().ok()
            };
            if let Some(p) = permit {
                p.send(ObserverTask::Deliver(chains, Box::new(env)));
                rem.1 -= 1;
            }
        }
    }
    pub(super) fn publish(&self, bus: &EventBus, env: Envelope, mut chains: ObserverChains) {
        chains.enqueue_scoped_events(&env);
        let live = env.seq == EventSeq(0);
        if chains.filtered_live {
            self.dropped(true);
        }
        if !chains.is_empty() {
            if let Ok(permit) = self.sender.try_reserve() {
                bus.publish(env.clone());
                permit.send(ObserverTask::Deliver(chains, Box::new(env)));
                return;
            }
            self.dropped(live);
        }
        bus.publish(env);
    }
}
