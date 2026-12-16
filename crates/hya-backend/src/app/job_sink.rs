//! Host sink for the background job registry (`crate::tool::jobs`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use futures::future::BoxFuture;
use hya_native_v3_wire::domain::{Event, SessionId};

use crate::tool::host_runtime::{HostError, TurnStart, TurnStartRequest};
use crate::tool::jobs::{JobSink, WakeOutcome};

pub(super) trait JobHost: Send + Sync {
    fn record_job_event(
        &self,
        session: SessionId,
        event: Event,
    ) -> BoxFuture<'_, Result<(), HostError>>;
    fn job_busy(&self, session: SessionId) -> BoxFuture<'_, bool>;
    fn can_wake(&self, session: SessionId) -> BoxFuture<'_, bool>;
    fn try_start(&self, request: TurnStartRequest) -> BoxFuture<'_, Result<(), HostError>>;
}

pub(super) struct AppJobSink(Weak<dyn JobHost>, AtomicBool);

impl AppJobSink {
    fn new<H: JobHost + 'static>(host: &Arc<H>) -> Self {
        // Use the original allocation. A new adapter with only a weak owner
        // would vanish as soon as we returned.
        let weak = Arc::downgrade(host);
        Self(weak, AtomicBool::new(true))
    }
    pub(super) fn attach<H: JobHost + 'static>(
        host: &Arc<H>,
        engine: &crate::engine::SessionEngine,
    ) {
        engine.attach_job_sink(Arc::new(Self::new(host)));
    }
}

impl JobSink for AppJobSink {
    fn auto_wake(&self) -> bool {
        self.1.load(Ordering::Relaxed)
    }
    fn set_auto_wake(&self, on: bool) {
        self.1.store(on, Ordering::Relaxed);
    }
    fn record(&self, session: SessionId, event: Event) -> BoxFuture<'static, ()> {
        let host = self.0.clone();
        Box::pin(async move {
            let Some(h) = host.upgrade() else { return };
            if let Err(e) = h.record_job_event(session, event).await {
                tracing::warn!(%session, "background job event was not recorded: {e}");
            }
        })
    }
    fn busy(&self, session: SessionId) -> BoxFuture<'static, bool> {
        let host = self.0.clone();
        Box::pin(async move {
            let Some(h) = host.upgrade() else {
                return false;
            };
            h.job_busy(session).await
        })
    }
    fn wake(&self, session: SessionId, prompt: String) -> BoxFuture<'static, WakeOutcome> {
        let host = self.0.clone();
        Box::pin(async move {
            let Some(h) = host.upgrade() else {
                return WakeOutcome::Failed;
            };
            if !h.can_wake(session).await {
                return WakeOutcome::Failed;
            }
            let req = TurnStartRequest {
                session,
                prompt: Some(prompt),
                agent: None,
                model: None,
                system_override: None,
                metadata: None,
                actor_claim: None,
                guidance: None,
                route: None,
                start: TurnStart::IfIdle,
            };
            match h.try_start(req).await {
                Ok(()) => WakeOutcome::Ran,
                Err(HostError::Conflict(_)) => WakeOutcome::Busy,
                Err(e) => {
                    tracing::warn!(%session, "background job wake turn failed: {e}");
                    WakeOutcome::Failed
                }
            }
        })
    }
}

#[cfg(test)]
mod port_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct Fake {
        open: AtomicBool,
        starts: AtomicUsize,
        records: AtomicUsize,
    }
    impl JobHost for Fake {
        fn record_job_event(&self, _: SessionId, _: Event) -> BoxFuture<'_, Result<(), HostError>> {
            self.records.fetch_add(1, Ordering::Relaxed);
            Box::pin(async { Ok(()) })
        }
        fn job_busy(&self, _: SessionId) -> BoxFuture<'_, bool> {
            Box::pin(async { true })
        }
        fn can_wake(&self, _: SessionId) -> BoxFuture<'_, bool> {
            Box::pin(async { self.open.load(Ordering::Relaxed) })
        }
        fn try_start(&self, r: TurnStartRequest) -> BoxFuture<'_, Result<(), HostError>> {
            assert_eq!(r.start, TurnStart::IfIdle);
            assert_eq!(r.prompt.as_deref(), Some("done"));
            let attempt = self.starts.fetch_add(1, Ordering::Relaxed);
            Box::pin(async move {
                match attempt {
                    0 => Err(HostError::Conflict("busy".into())),
                    1 => Ok(()),
                    _ => Err(HostError::Unavailable("stopped".into())),
                }
            })
        }
    }
    #[tokio::test]
    async fn narrow_sink_preserves_idle_gate_and_weak_lifetime() {
        let host = Arc::new(Fake {
            open: AtomicBool::new(false),
            starts: AtomicUsize::new(0),
            records: AtomicUsize::new(0),
        });
        let sink = AppJobSink::new(&host);
        let id = SessionId::new();
        let event = || Event::SessionTitled {
            session: id,
            title: "job".into(),
        };
        assert_eq!(Arc::strong_count(&host), 1);
        assert!(sink.auto_wake());
        sink.set_auto_wake(false);
        assert!(!sink.auto_wake());
        sink.set_auto_wake(true);
        assert!(sink.busy(id).await);
        sink.record(id, event()).await;
        assert_eq!(host.records.load(Ordering::Relaxed), 1);
        assert_eq!(sink.wake(id, "done".into()).await, WakeOutcome::Failed);
        assert_eq!(host.starts.load(Ordering::Relaxed), 0);
        host.open.store(true, Ordering::Relaxed);
        assert_eq!(sink.wake(id, "done".into()).await, WakeOutcome::Busy);
        assert_eq!(host.starts.load(Ordering::Relaxed), 1);
        assert_eq!(sink.wake(id, "done".into()).await, WakeOutcome::Ran);
        assert_eq!(sink.wake(id, "done".into()).await, WakeOutcome::Failed);
        assert_eq!(host.starts.load(Ordering::Relaxed), 3);
        assert_eq!(Arc::strong_count(&host), 1);
        drop(host);
        assert!(!sink.busy(id).await);
        assert_eq!(sink.wake(id, "done".into()).await, WakeOutcome::Failed);
        sink.record(id, event()).await;
    }
}
