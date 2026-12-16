use crate::engine::{EventBus, SessionActivity, SessionActivityObserver};
use crate::tool::host_runtime::HostError;
use futures::future::BoxFuture;
use hya_domain::domain::SessionId;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio_util::sync::CancellationToken;

pub trait PushService: Send + Sync {
    fn cancel_session<'a>(&'a self, session: SessionId) -> BoxFuture<'a, Result<bool, HostError>>;
    fn wait_session_idle<'a>(&'a self, session: SessionId) -> BoxFuture<'a, Result<(), HostError>>;
}

#[derive(Default)]
pub(crate) struct ServiceActivity(Mutex<HashMap<SessionId, (usize, CancellationToken)>>);

impl ServiceActivity {
    fn lock(&self) -> MutexGuard<'_, HashMap<SessionId, (usize, CancellationToken)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
    pub(crate) fn acquire(self: &Arc<Self>, bus: EventBus, session: SessionId) -> ServiceLease {
        self.lock()
            .entry(session)
            .and_modify(|(n, _)| *n += 1)
            .or_insert_with(|| {
                bus.publish_activity(SessionActivity::ServiceLease(session, true));
                (1, CancellationToken::new())
            });
        ServiceLease {
            activity: self.clone(),
            bus,
            session,
            _work: None,
        }
    }
    pub(crate) fn contains(&self, s: SessionId) -> bool {
        self.lock().contains_key(&s)
    }
    pub(crate) async fn wait_idle(&self, s: SessionId) {
        let idle = self.lock().get(&s).map(|(_, t)| t.clone());
        if let Some(t) = idle {
            t.cancelled().await;
        }
    }
    pub(crate) fn sessions(&self) -> Vec<SessionId> {
        self.lock().keys().copied().collect()
    }
    pub(crate) fn observe(&self, obs: &Arc<SessionActivityObserver>, register: impl FnOnce()) {
        let active = self.lock();
        register();
        for &s in active.keys() {
            obs(SessionActivity::ServiceLease(s, true));
        }
    }
}

pub struct ServiceLease {
    activity: Arc<ServiceActivity>,
    bus: EventBus,
    session: SessionId,
    _work: Option<crate::engine::engine::bundle_sessions::BundleWork>,
}
impl ServiceLease {
    pub(crate) fn with_bundle_work(
        mut self,
        work: crate::engine::engine::bundle_sessions::BundleWork,
    ) -> Self {
        self._work = Some(work);
        self
    }
}
impl Drop for ServiceLease {
    fn drop(&mut self) {
        let mut active = self.activity.lock();
        let Some((n, idle)) = active.get_mut(&self.session) else {
            unreachable!("session of a live service lease must be indexed");
        };
        *n -= 1;
        if *n == 0 {
            idle.cancel();
            active.remove(&self.session);
            self.bus
                .publish_activity(SessionActivity::ServiceLease(self.session, false));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn idle_wait_completes_on_the_last_lease_release() {
        let (activity, bus, session) = (
            Arc::new(ServiceActivity::default()),
            EventBus::default(),
            SessionId::new(),
        );
        let (first, last, other) = (
            activity.acquire(bus.clone(), session),
            activity.acquire(bus.clone(), session),
            activity.acquire(bus, SessionId::new()),
        );
        let wait = activity.wait_idle(session);
        tokio::pin!(wait);
        assert!(futures::poll!(&mut wait).is_pending());
        drop(first);
        assert!(futures::poll!(&mut wait).is_pending());
        drop(last);
        assert!(futures::poll!(&mut wait).is_ready());
        assert!(activity.contains(other.session));
        activity.wait_idle(session).await;
    }
}
