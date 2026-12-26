use arc_swap::ArcSwap;
use bytes::Bytes;
use hya_domain::domain::{Envelope, Event, SessionId};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, Weak};
use tokio::sync::broadcast;

pub const DEFAULT_BUS_CAPACITY: usize = 32_768;
const MAX_SESSION_BUS_CAPACITY: usize = 16_384;

/// A compaction started (`active`) or ended. Host-only: it is not an `Event`,
/// so it is never stored and never reaches native feeds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompactionProgress {
    pub session: SessionId,
    pub active: bool,
    pub manual: bool,
}

// Every frame lives in an `Arc`, and nearly all are events: boxing the
// envelope would add an allocation per event.
#[allow(clippy::large_enum_variant)]
pub enum BusFrame {
    Event(Envelope),
    Compaction(CompactionProgress),
}

pub struct BusEvent {
    pub frame: BusFrame,
    sse_frame: OnceLock<Option<Bytes>>,
}

impl BusEvent {
    pub fn new(frame: BusFrame) -> Self {
        Self {
            frame,
            sse_frame: OnceLock::new(),
        }
    }

    pub fn sse_bytes(&self, encode: impl FnOnce(&BusFrame) -> Option<Bytes>) -> Option<&Bytes> {
        self.sse_frame.get_or_init(|| encode(&self.frame)).as_ref()
    }
}

#[derive(Clone, Copy, Debug)]
pub enum SessionActivity {
    Turn(SessionId, bool),
    ServiceLease(SessionId, bool),
}
pub type SessionActivityObserver = dyn Fn(SessionActivity) + Send + Sync;
pub(crate) type EventInterest = dyn Fn(&Envelope) -> bool + Send + Sync;
type FilteredFeed = (Arc<EventInterest>, broadcast::Sender<Envelope>);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn is_live_delta(env: &Envelope) -> bool {
    env.seq.0 == 0
        && matches!(
            env.event,
            Event::TextDelta { .. } | Event::ReasoningDelta { .. } | Event::ToolInputDelta { .. }
        )
}

fn is_root_list_candidate(env: &Envelope) -> bool {
    env.seq.0 > 0
        && matches!(
            env.event,
            Event::SessionCreated { parent: None, .. }
                | Event::Extension { .. }
                | Event::SessionTitled { .. }
                | Event::AgentSwitched { .. }
                | Event::ModelSwitched { .. }
                | Event::ModelCleared { .. }
                | Event::SessionPermissionModeSet { .. }
                | Event::SessionArchived { .. }
                | Event::SessionUnarchived { .. }
        )
}

#[derive(Clone)]
pub struct EventBus {
    inner: Arc<EventBusInner>,
}
#[derive(Default)]
struct EventBusInner {
    tx: OnceLock<broadcast::Sender<Envelope>>,
    stream: OnceLock<broadcast::Sender<Envelope>>,
    stream_arc: OnceLock<broadcast::Sender<Arc<BusEvent>>>,
    root_list_arc: OnceLock<broadcast::Sender<Arc<BusEvent>>>,
    sessions: RwLock<SessionStreams>,
    has_sessions: AtomicBool,
    activities: OnceLock<Mutex<Vec<Weak<SessionActivityObserver>>>>,
    filtered: OnceLock<ArcSwap<Vec<FilteredFeed>>>,
    filtered_write: Mutex<()>,
    capacity: usize,
}
impl EventBus {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new(EventBusInner {
                capacity: capacity.max(1),
                ..Default::default()
            }),
        }
    }
    pub fn capacity(&self) -> usize {
        self.inner.capacity
    }
    fn sub<T: Clone>(&self, slot: &OnceLock<broadcast::Sender<T>>) -> broadcast::Receiver<T> {
        slot.get_or_init(|| broadcast::channel(self.inner.capacity).0)
            .subscribe()
    }
    pub fn publish(&self, env: Envelope) {
        if let Some(subs) = self.inner.filtered.get() {
            let list = subs.load();
            for (interest, tx) in list.iter() {
                if tx.receiver_count() > 0 && interest(&env) {
                    let _ = tx.send(env.clone());
                }
            }
        }
        let want_stream_arc = self
            .inner
            .stream_arc
            .get()
            .filter(|tx| tx.receiver_count() > 0);
        let want_root_list = is_root_list_candidate(&env)
            .then(|| {
                self.inner
                    .root_list_arc
                    .get()
                    .filter(|tx| tx.receiver_count() > 0)
            })
            .flatten();
        // A session has one channel per kind of subscriber: `false` for its own
        // stream, `true` for a stream that also carries descendant compaction.
        let session_txs = if self.inner.has_sessions.load(Ordering::Acquire) {
            env.event.session().map(|sid| {
                let map = self
                    .inner
                    .sessions
                    .read()
                    .unwrap_or_else(PoisonError::into_inner);
                [false, true].map(|descendants| {
                    map.get(&(sid, descendants))
                        .filter(|tx| tx.receiver_count() > 0)
                        .cloned()
                })
            })
        } else {
            None
        };
        let session_txs = session_txs.iter().flatten().flatten();
        let live_delta = is_live_delta(&env);
        let want_tx = (!live_delta)
            .then(|| self.inner.tx.get().filter(|tx| tx.receiver_count() > 0))
            .flatten();
        let want_stream = self.inner.stream.get().filter(|tx| tx.receiver_count() > 0);

        let need_arc = want_stream_arc.is_some()
            || want_root_list.is_some()
            || session_txs.clone().next().is_some();
        let need_val = want_tx.is_some() || want_stream.is_some();
        if need_arc {
            let send_arc = |arc: Arc<BusEvent>| {
                if let Some(tx) = want_stream_arc {
                    let _ = tx.send(Arc::clone(&arc));
                }
                if let Some(tx) = want_root_list {
                    let _ = tx.send(Arc::clone(&arc));
                }
                for tx in session_txs {
                    let _ = tx.send(Arc::clone(&arc));
                }
            };
            if !need_val {
                send_arc(Arc::new(BusEvent::new(BusFrame::Event(env))));
                return;
            }
            send_arc(Arc::new(BusEvent::new(BusFrame::Event(env.clone()))));
        }
        match (want_tx, want_stream) {
            (Some(a), Some(b)) => {
                let _ = a.send(env.clone());
                let _ = b.send(env);
            }
            (Some(tx), None) | (None, Some(tx)) => {
                let _ = tx.send(env);
            }
            (None, None) => {}
        }
    }
    /// Publish a host-only compaction frame to the stream subscribers: the
    /// global stream, the session's own stream, and every stream that asked for
    /// descendant compaction (its reader keeps the frames of its own subtree).
    /// The durable, value, and filtered (native) feeds never see it.
    pub fn publish_compaction(&self, progress: CompactionProgress) {
        let arc = Arc::new(BusEvent::new(BusFrame::Compaction(progress)));
        if let Some(tx) = self.inner.stream_arc.get() {
            let _ = tx.send(Arc::clone(&arc));
        }
        if self.inner.has_sessions.load(Ordering::Acquire) {
            let map = self
                .inner
                .sessions
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            for ((session, descendants), tx) in map.iter() {
                if *descendants || *session == progress.session {
                    let _ = tx.send(Arc::clone(&arc));
                }
            }
        }
    }
    pub(crate) fn observe_activity(&self, o: &Arc<SessionActivityObserver>) {
        lock(self.inner.activities.get_or_init(Mutex::default)).push(Arc::downgrade(o));
    }
    pub(crate) fn publish_activity(&self, act: SessionActivity) {
        if let Some(obs) = self.inner.activities.get() {
            lock(obs).retain(|w| {
                w.upgrade().is_some_and(|o| {
                    o(act);
                    true
                })
            });
        }
    }
    pub fn subscribe(&self) -> broadcast::Receiver<Envelope> {
        self.sub(&self.inner.tx)
    }
    pub fn subscribe_filtered(
        &self,
        interest: Arc<EventInterest>,
    ) -> broadcast::Receiver<Envelope> {
        let (tx, rx) = broadcast::channel(self.inner.capacity);
        let _guard = lock(&self.inner.filtered_write);
        let slot = self
            .inner
            .filtered
            .get_or_init(|| ArcSwap::from_pointee(Vec::new()));
        let mut next: Vec<FilteredFeed> = slot
            .load()
            .iter()
            .filter(|(_, s)| s.receiver_count() != 0)
            .cloned()
            .collect();
        next.push((interest, tx));
        slot.store(Arc::new(next));
        rx
    }
    pub fn subscribe_stream(&self) -> broadcast::Receiver<Envelope> {
        self.sub(&self.inner.stream)
    }
    pub fn subscribe_stream_arc(&self) -> broadcast::Receiver<Arc<BusEvent>> {
        self.sub(&self.inner.stream_arc)
    }
    pub fn subscribe_root_list_arc(&self) -> broadcast::Receiver<Arc<BusEvent>> {
        self.sub(&self.inner.root_list_arc)
    }
    pub fn subscribe_session_arc(&self, session: SessionId) -> broadcast::Receiver<Arc<BusEvent>> {
        self.subscribe_session_inner(session, false)
    }
    /// Session events plus the compaction frames of every session. The caller
    /// keeps the frames of its own subtree.
    pub fn subscribe_session_with_compaction_arc(
        &self,
        session: SessionId,
    ) -> broadcast::Receiver<Arc<BusEvent>> {
        self.subscribe_session_inner(session, true)
    }
    fn subscribe_session_inner(
        &self,
        session: SessionId,
        include_progress: bool,
    ) -> broadcast::Receiver<Arc<BusEvent>> {
        let mut map = self
            .inner
            .sessions
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        map.retain(|_, tx| tx.receiver_count() > 0);
        let cap = self.inner.capacity.clamp(1, MAX_SESSION_BUS_CAPACITY);
        let rx = map
            .entry((session, include_progress))
            .or_insert_with(|| broadcast::channel(cap).0)
            .subscribe();
        self.inner.has_sessions.store(true, Ordering::Release);
        rx
    }
    #[cfg(test)]
    pub(crate) fn receiver_count(&self) -> usize {
        self.inner
            .tx
            .get()
            .map_or(0, broadcast::Sender::receiver_count)
    }
}
impl Default for EventBus {
    fn default() -> Self {
        Self::new(DEFAULT_BUS_CAPACITY)
    }
}

type SessionStreams = HashMap<(SessionId, bool), broadcast::Sender<Arc<BusEvent>>>;

#[cfg(test)]
mod tests {
    use super::*;
    use hya_domain::domain::{EventSeq, MessageId, PartId};

    #[test]
    fn bus_capacity_clamping_and_post_subscribe_delivery() {
        assert_eq!(
            (
                EventBus::new(4096).capacity(),
                EventBus::default().capacity(),
                DEFAULT_BUS_CAPACITY,
                EventBus::new(0).capacity()
            ),
            (4096, 32_768, 32_768, 1)
        );
        let (bus, mut env) = (
            EventBus::new(2),
            Envelope {
                seq: EventSeq(1),
                ts_millis: 0,
                event: Event::Error {
                    session: None,
                    code: String::new(),
                    message: String::new(),
                    failed_message: None,
                },
            },
        );
        let pub_bus = bus.clone();
        pub_bus.publish(env.clone());
        assert_eq!(bus.receiver_count(), 0);
        let mut rx = bus.subscribe();
        assert_eq!(pub_bus.receiver_count(), 1);
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        env.seq = EventSeq(2);
        pub_bus.publish(env.clone());
        assert_eq!(rx.try_recv().ok(), Some(env));
    }

    #[test]
    fn session_and_root_list_channels_isolate_traffic() {
        let bus = EventBus::new(16);
        let (s1, s2) = (SessionId::new(), SessionId::new());
        let mut rx_s1 = bus.subscribe_session_arc(s1);
        let mut rx_root = bus.subscribe_root_list_arc();
        let mut rx_all = bus.subscribe_stream_arc();

        // Live delta on s2 should reach global stream only, not s1 or root_list.
        bus.publish(Envelope {
            seq: EventSeq(0),
            ts_millis: 1,
            event: crate::events::text_delta(s2, MessageId::new(), PartId::new(), "tok".into()),
        });
        assert!(matches!(
            rx_s1.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            rx_root.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        assert!(rx_all.try_recv().is_ok());

        // Durable title on s1 reaches s1, root_list, and global stream.
        bus.publish(crate::events::envelope(
            EventSeq(1),
            2,
            crate::events::title(s1, "hi".into()),
        ));
        assert!(rx_s1.try_recv().is_ok());
        assert!(rx_root.try_recv().is_ok());
        assert!(rx_all.try_recv().is_ok());
    }
}
