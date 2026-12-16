use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hya_domain::domain::SessionId;
use tokio::sync::Notify;
use tokio::time::Instant as Deadline;
use tokio_util::sync::CancellationToken;

use super::locks::lock;
use crate::core_kernel::CoreError;
use crate::tool::{ResolvedTool, ToolError};

pub(super) const DEPTH_COUNT: usize = 3;
const HASHLINE_READERS: u32 = 32;
const DEFAULT_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug)]
pub struct DepthCapacity {
    pub streams: u32,
    pub steps: u32,
    pub tools: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct StreamGovernorPolicy {
    pub depths: [DepthCapacity; DEPTH_COUNT],
    pub queue_capacity: u32,
    pub wait_timeout: Duration,
    pub session_tools: u32,
}

impl Default for StreamGovernorPolicy {
    fn default() -> Self {
        let cpus = u32::try_from(
            std::thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(2),
        )
        .unwrap_or(2);
        let d0 = DepthCapacity {
            streams: 64,
            steps: 128,
            tools: 128,
        };
        let d1 = DepthCapacity {
            streams: cpus.saturating_mul(16).clamp(200, 256),
            steps: cpus.saturating_mul(24).clamp(400, 512),
            tools: cpus.saturating_mul(24).clamp(400, 512),
        };
        let d2 = DepthCapacity {
            streams: cpus.saturating_mul(8).clamp(64, 128),
            steps: cpus.saturating_mul(12).clamp(128, 256),
            tools: cpus.saturating_mul(16).clamp(128, 256),
        };
        Self {
            depths: [d0, d1, d2],
            queue_capacity: 4096,
            wait_timeout: DEFAULT_WAIT_TIMEOUT,
            session_tools: 32,
        }
    }
}

impl StreamGovernorPolicy {
    fn deadline(&self, depth: u32) -> Option<Deadline> {
        // Descendants can queue behind model requests that outlast the default timeout.
        (depth == 0 || self.wait_timeout != DEFAULT_WAIT_TIMEOUT)
            .then(|| Deadline::now() + self.wait_timeout)
    }
}

async fn wait_for_deadline(deadline: Option<Deadline>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AdmissionMetrics {
    pub admitted: u64,
    pub queued: u64,
    pub rejected: u64,
    pub timed_out: u64,
    pub active: u32,
    pub queue_depth: usize,
    pub wait_micros: u64,
    pub max_wait_micros: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DepthAdmissionMetrics {
    pub streams: AdmissionMetrics,
    pub steps: AdmissionMetrics,
    pub tools: AdmissionMetrics,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Resource {
    Step,
    Stream,
    Tool,
}

#[derive(Default)]
struct Pool {
    metrics: AdmissionMetrics,
    waiting: VecDeque<Arc<Notify>>,
    leaf_waiters: usize,
}

#[derive(Default)]
struct State {
    policy: StreamGovernorPolicy,
    pools: [[Pool; 3]; DEPTH_COUNT],
    session_counts: HashMap<SessionId, (u32, u32)>,
}

impl State {
    fn pool(&mut self, k: (usize, Resource)) -> &mut Pool {
        &mut self.pools[k.0][k.1 as usize]
    }
    fn cap(&self, k: (usize, Resource)) -> u32 {
        let t = self.policy.depths[k.0];
        match k.1 {
            Resource::Step => t.steps,
            Resource::Stream => t.streams,
            Resource::Tool => t.tools,
        }
    }
}

#[derive(Default)]
pub(super) struct StreamGovernor(Mutex<State>, Notify);

impl StreamGovernor {
    pub(super) async fn admit_turn_resource(
        self: &Arc<Self>,
        r: Resource,
        d: u32,
        c: &CancellationToken,
    ) -> Result<Permit, CoreError> {
        self.acquire(r, d, c).await.map_err(map_err)
    }

    async fn acquire(
        self: &Arc<Self>,
        r: Resource,
        d: u32,
        c: &CancellationToken,
    ) -> Result<Permit, ToolError> {
        if c.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let dl = lock(&self.0).policy.deadline(d);
        self.redeem(self.enter(pool_key(r, d)?)?, dl, c).await
    }

    pub(super) async fn redeem_step(
        self: &Arc<Self>,
        res: StepReservation,
        c: &CancellationToken,
    ) -> Result<Permit, CoreError> {
        self.redeem(res.entry, res.deadline, c)
            .await
            .map_err(map_err)
    }

    fn enter(self: &Arc<Self>, key: (usize, Resource)) -> Result<Entry, ToolError> {
        let mut st = lock(&self.0);
        let (cap, qcap) = (st.cap(key), st.policy.queue_capacity as usize);
        let pool = st.pool(key);
        if pool.waiting.is_empty() && pool.metrics.active < cap {
            return Ok(Entry::Granted(self.grant(pool, key, None)));
        }
        if pool.waiting.len() >= qcap {
            return Err(reject(pool, key, "queue full"));
        }
        let signal = Arc::new(Notify::new());
        pool.waiting.push_back(signal.clone());
        pool.metrics.queued += 1;
        Ok(Entry::Queued(Waiter {
            gov: self.clone(),
            key,
            signal,
            started: Instant::now(),
        }))
    }

    async fn redeem(
        self: &Arc<Self>,
        entry: Entry,
        dl: Option<Deadline>,
        c: &CancellationToken,
    ) -> Result<Permit, ToolError> {
        if c.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let Entry::Queued(w) = entry else {
            let Entry::Granted(p) = entry else {
                unreachable!()
            };
            return Ok(p);
        };
        let fut = async {
            loop {
                w.signal.notified().await;
                let mut st = lock(&self.0);
                let cap = st.cap(w.key);
                let pool = st.pool(w.key);
                if pool.metrics.active < cap
                    && pool
                        .waiting
                        .front()
                        .is_some_and(|h| Arc::ptr_eq(h, &w.signal))
                {
                    return self.grant(pool, w.key, None);
                }
            }
        };
        tokio::select! {
            biased;
            () = c.cancelled() => Err(ToolError::Cancelled),
            p = fut => Ok(p),
            () = wait_for_deadline(dl) => {
                let mut st = lock(&self.0);
                let p = st.pool(w.key);
                p.metrics.timed_out += 1;
                Err(reject(p, w.key, "admission timed out"))
            }
        }
    }

    pub(super) fn step_tool_capacity(&self, d: u32, hr: bool) -> usize {
        let st = lock(&self.0);
        let c = st
            .policy
            .session_tools
            .min(st.policy.depths[d as usize].tools);
        (if hr { c.min(HASHLINE_READERS) } else { c }) as usize
    }

    pub(super) fn leaf(
        self: &Arc<Self>,
        tool: &ResolvedTool,
        s: SessionId,
        d: u32,
        take: bool,
    ) -> Result<Option<Permit>, ToolError> {
        if tool.orchestrates() {
            return Ok(None);
        }
        let (key, hr) = (pool_key(Resource::Tool, d)?, tool.is_hashline_reader());
        let mut st = lock(&self.0);
        let (cap, (sc, hc)) = (
            st.cap(key),
            st.session_counts.get(&s).copied().unwrap_or((0, 0)),
        );
        let (sf, hf) = (sc >= st.policy.session_tools, hr && hc >= HASHLINE_READERS);
        let pool = st.pool(key);
        if hf {
            return Err(reject(
                pool,
                key,
                "hashline session reader capacity exhausted",
            ));
        }
        if pool.metrics.active >= cap || sf {
            return Err(reject(pool, key, "leaf execution capacity exhausted"));
        }
        if !take {
            return Ok(None);
        }
        let mut p = self.grant(pool, key, Some(s));
        let c = st.session_counts.entry(s).or_default();
        c.0 += 1;
        if hr {
            c.1 += 1;
            p.hr = true;
        }
        Ok(Some(p))
    }

    pub(super) async fn acquire_leaf(
        self: &Arc<Self>,
        tool: &ResolvedTool,
        s: SessionId,
        d: u32,
        cancel: &CancellationToken,
    ) -> Result<Option<Permit>, ToolError> {
        if tool.orchestrates() {
            return Ok(None);
        }
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let (key, hr) = (pool_key(Resource::Tool, d)?, tool.is_hashline_reader());
        let mut waiting: Option<LeafWaiter> = None;
        let mut deadline = None;
        loop {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let notified = self.1.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut st = lock(&self.0);
                let (cap, qcap, session_tools) = (
                    st.cap(key),
                    st.policy.queue_capacity as usize,
                    st.policy.session_tools,
                );
                let (sc, hc) = st.session_counts.get(&s).copied().unwrap_or((0, 0));
                let pool = st.pool(key);
                if pool.metrics.active < cap && sc < session_tools && (!hr || hc < HASHLINE_READERS)
                {
                    let mut p = self.grant(pool, key, Some(s));
                    let c = st.session_counts.entry(s).or_default();
                    c.0 += 1;
                    if hr {
                        c.1 += 1;
                        p.hr = true;
                    }
                    return Ok(Some(p));
                }
                if waiting.is_none() {
                    if pool.waiting.len() + pool.leaf_waiters >= qcap {
                        return Err(reject(pool, key, "queue full"));
                    }
                    pool.leaf_waiters += 1;
                    pool.metrics.queued += 1;
                    waiting = Some(LeafWaiter {
                        gov: self.clone(),
                        key,
                        started: Instant::now(),
                    });
                    deadline = st.policy.deadline(d);
                }
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(ToolError::Cancelled),
                () = wait_for_deadline(deadline) => {
                    let mut st = lock(&self.0);
                    let p = st.pool(key);
                    p.metrics.timed_out += 1;
                    return Err(reject(p, key, "leaf admission timed out"));
                }
                () = notified => {}
            }
        }
    }

    fn grant(
        self: &Arc<Self>,
        pool: &mut Pool,
        key: (usize, Resource),
        session: Option<SessionId>,
    ) -> Permit {
        pool.metrics.admitted += 1;
        pool.metrics.active += 1;
        Permit {
            gov: self.clone(),
            key,
            session,
            hr: false,
        }
    }
}

struct LeafWaiter {
    gov: Arc<StreamGovernor>,
    key: (usize, Resource),
    started: Instant,
}

impl Drop for LeafWaiter {
    fn drop(&mut self) {
        let mut st = lock(&self.gov.0);
        let pool = st.pool(self.key);
        pool.leaf_waiters = pool.leaf_waiters.saturating_sub(1);
        let us = u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX);
        pool.metrics.wait_micros = pool.metrics.wait_micros.saturating_add(us);
        pool.metrics.max_wait_micros = pool.metrics.max_wait_micros.max(us);
    }
}

fn map_err(e: ToolError) -> CoreError {
    match e {
        ToolError::Cancelled => CoreError::Cancelled,
        o => o.into(),
    }
}

fn pool_key(r: Resource, d: u32) -> Result<(usize, Resource), ToolError> {
    ((d as usize) < DEPTH_COUNT)
        .then_some((d as usize, r))
        .ok_or_else(|| ToolError::Overloaded(format!("unsupported admission depth {d}")))
}

fn reject(pool: &mut Pool, k: (usize, Resource), reason: &str) -> ToolError {
    pool.metrics.rejected += 1;
    ToolError::Overloaded(format!("{:?} at depth {}: {reason}", k.1, k.0))
}

pub(super) struct Permit {
    gov: Arc<StreamGovernor>,
    key: (usize, Resource),
    session: Option<SessionId>,
    hr: bool,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let notify_leaf = {
            let mut st = lock(&self.gov.0);
            let pool = st.pool(self.key);
            pool.metrics.active -= 1;
            if let Some(w) = pool.waiting.front() {
                w.notify_one();
            }
            let notify_leaf = self.key.1 == Resource::Tool && pool.leaf_waiters > 0;
            if let Some(s) = self.session
                && let Some(c) = st.session_counts.get_mut(&s)
            {
                c.0 -= 1;
                if self.hr {
                    c.1 -= 1;
                }
                if c.0 == 0 && c.1 == 0 {
                    st.session_counts.remove(&s);
                }
            }
            notify_leaf
        };
        if notify_leaf {
            self.gov.1.notify_waiters();
        }
    }
}

enum Entry {
    Granted(Permit),
    Queued(Waiter),
}

pub struct StepReservation {
    entry: Entry,
    deadline: Option<Deadline>,
}

impl fmt::Debug for StepReservation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.entry {
            Entry::Granted(_) => "StepReservation::Granted",
            Entry::Queued(_) => "StepReservation::Queued",
        })
    }
}

struct Waiter {
    gov: Arc<StreamGovernor>,
    key: (usize, Resource),
    signal: Arc<Notify>,
    started: Instant,
}

impl Drop for Waiter {
    fn drop(&mut self) {
        let mut st = lock(&self.gov.0);
        let pool = st.pool(self.key);
        let head = pool
            .waiting
            .front()
            .is_some_and(|h| Arc::ptr_eq(h, &self.signal));
        if head {
            pool.waiting.pop_front();
        } else {
            pool.waiting.retain(|s| !Arc::ptr_eq(s, &self.signal));
        }
        let us = u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX);
        pool.metrics.wait_micros = pool.metrics.wait_micros.saturating_add(us);
        pool.metrics.max_wait_micros = pool.metrics.max_wait_micros.max(us);
        if head && let Some(w) = pool.waiting.front() {
            w.notify_one();
        }
    }
}

impl StreamGovernor {
    pub(super) async fn admit_unbound(
        self: &Arc<Self>,
        d: u32,
        c: &CancellationToken,
    ) -> Result<Permit, ToolError> {
        if d == 0 {
            // Unbound calls use the depth-1 stream pool without inheriting descendant waits.
            let gov = self;
            if c.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let dl = lock(&gov.0).policy.deadline(0);
            return gov.redeem(gov.enter((1, Resource::Stream))?, dl, c).await;
        }
        self.acquire(Resource::Stream, d, c).await
    }

    pub(super) fn reserve_step(self: &Arc<Self>, d: u32) -> Result<StepReservation, CoreError> {
        let dl = lock(&self.0).policy.deadline(d);
        Ok(StepReservation {
            entry: self.enter(pool_key(Resource::Step, d)?)?,
            deadline: dl,
        })
    }

    pub(super) fn configure(&self, policy: StreamGovernorPolicy) -> Result<(), CoreError> {
        if policy
            .depths
            .iter()
            .any(|d| d.streams == 0 || d.steps == 0 || d.tools == 0)
            || policy.session_tools == 0
            || policy.wait_timeout.is_zero()
        {
            return Err(CoreError::Invalid(
                "stream, step, tool, per-session tool, and wait timeout limits must be positive"
                    .into(),
            ));
        }
        {
            let mut st = lock(&self.0);
            st.policy = policy;
            for p in st.pools.iter().flatten() {
                if let Some(w) = p.waiting.front() {
                    w.notify_one();
                }
            }
        }
        self.1.notify_waiters();
        Ok(())
    }

    pub(super) fn metrics(&self) -> [DepthAdmissionMetrics; DEPTH_COUNT] {
        lock(&self.0).pools.each_ref().map(|p| {
            let r = |x: Resource| AdmissionMetrics {
                queue_depth: p[x as usize].waiting.len() + p[x as usize].leaf_waiters,
                ..p[x as usize].metrics
            };
            DepthAdmissionMetrics {
                streams: r(Resource::Stream),
                steps: r(Resource::Step),
                tools: r(Resource::Tool),
            }
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::tool::{NamedTool, ToolPermission};
    use hya_builtins::tools::bash_tool;

    #[tokio::test]
    async fn defaults_admit_200_depth_one_streams_and_steps() {
        let gov = Arc::new(StreamGovernor::default());
        let cancel = CancellationToken::new();
        let mut permits = Vec::new();
        for _ in 0..200 {
            for resource in [Resource::Step, Resource::Stream] {
                let mut admission = std::pin::pin!(gov.acquire(resource, 1, &cancel));
                let std::task::Poll::Ready(Ok(permit)) = futures::poll!(&mut admission) else {
                    panic!("{resource:?} did not grant immediately");
                };
                permits.push(permit);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn default_descendants_keep_their_queue_slots_until_admission_or_cancellation() {
        let gov = Arc::new(StreamGovernor::default());
        {
            let mut state = lock(&gov.0);
            state.policy.depths[1] = DepthCapacity {
                streams: 1,
                steps: 1,
                tools: 1,
            };
            state.policy.queue_capacity = 2;
        }
        let cancel = CancellationToken::new();
        for resource in [Resource::Step, Resource::Stream] {
            let active = gov.acquire(resource, 1, &cancel).await.unwrap();
            let next_cancel = CancellationToken::new();
            let mut first = std::pin::pin!(gov.acquire(resource, 1, &cancel));
            let mut second = std::pin::pin!(gov.acquire(resource, 1, &next_cancel));
            assert!(futures::poll!(&mut first).is_pending());
            assert!(futures::poll!(&mut second).is_pending());
            tokio::time::advance(DEFAULT_WAIT_TIMEOUT * 2).await;
            assert!(futures::poll!(&mut first).is_pending());
            assert!(futures::poll!(&mut second).is_pending());
            let mut overflow = std::pin::pin!(gov.acquire(resource, 1, &cancel));
            assert!(matches!(
                futures::poll!(&mut overflow),
                std::task::Poll::Ready(Err(ToolError::Overloaded(reason)))
                    if reason.contains("queue full")
            ));
            drop(active);
            let admitted = first.await.unwrap();
            next_cancel.cancel();
            assert!(matches!(
                futures::poll!(&mut second),
                std::task::Poll::Ready(Err(ToolError::Cancelled))
            ));
            drop(admitted);
            let mut state = lock(&gov.0);
            let pool = state.pool((1, resource));
            assert!(pool.waiting.is_empty());
            assert_eq!(pool.metrics.timed_out, 0);
        }
    }

    #[tokio::test]
    async fn only_coordinators_can_wait_for_children_without_a_leaf_permit() {
        let gov = Arc::new(StreamGovernor::default());
        lock(&gov.0).policy.depths[1].tools = 1;
        let session = SessionId::new();
        let cancel = CancellationToken::new();
        let first = ResolvedTool::new(bash_tool(), ToolPermission::Command);
        let _active = gov.leaf(&first, session, 1, true).unwrap().unwrap();
        for name in ["wait", "workflow", "code-mode__run"] {
            let named = Arc::new(NamedTool::new(name, bash_tool()));
            let ordinary = ResolvedTool::new(named, ToolPermission::Tool);
            assert!(matches!(
                gov.leaf(&ordinary, session, 1, true),
                Err(ToolError::Overloaded(_))
            ));
            let mut queued = std::pin::pin!(gov.acquire_leaf(&ordinary, session, 1, &cancel));
            assert!(futures::poll!(&mut queued).is_pending());
        }
        for coordinator in [
            first.with_nested_execution(),
            ResolvedTool::new(bash_tool(), ToolPermission::Task),
        ] {
            assert!(gov.leaf(&coordinator, session, 1, true).unwrap().is_none());
            let mut nested = std::pin::pin!(gov.acquire_leaf(&coordinator, session, 1, &cancel));
            assert!(matches!(
                futures::poll!(&mut nested),
                std::task::Poll::Ready(Ok(None))
            ));
            let reader = coordinator
                .clone()
                .with_hashline_reader()
                .with_nested_execution();
            assert!(matches!(
                gov.leaf(&reader, session, 1, true),
                Err(ToolError::Overloaded(_))
            ));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn default_descendant_leaf_waits_past_the_interval_and_cancels() {
        let gov = Arc::new(StreamGovernor::default());
        lock(&gov.0).policy.depths[1].tools = 1;
        let tool = ResolvedTool::new(bash_tool(), ToolPermission::Command);
        let cancel = CancellationToken::new();
        let active = gov
            .acquire_leaf(&tool, SessionId::new(), 1, &cancel)
            .await
            .unwrap();
        let next_cancel = CancellationToken::new();
        let mut first = std::pin::pin!(gov.acquire_leaf(&tool, SessionId::new(), 1, &cancel));
        let mut second = std::pin::pin!(gov.acquire_leaf(&tool, SessionId::new(), 1, &next_cancel));
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        tokio::time::advance(DEFAULT_WAIT_TIMEOUT * 2).await;
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());
        drop(active);
        let admitted = first.await.unwrap();
        next_cancel.cancel();
        assert!(matches!(
            futures::poll!(&mut second),
            std::task::Poll::Ready(Err(ToolError::Cancelled))
        ));
        drop(admitted);
        assert_eq!(lock(&gov.0).pool((1, Resource::Tool)).leaf_waiters, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn root_default_and_custom_descendant_timeouts_reject_saturated_admission() {
        let gov = Arc::new(StreamGovernor::default());
        {
            let mut state = lock(&gov.0);
            state.policy.depths[0].steps = 1;
            state.policy.depths[1].steps = 1;
            state.policy.depths[1].tools = 1;
        }
        let cancel = CancellationToken::new();
        let _root = gov.acquire(Resource::Step, 0, &cancel).await.unwrap();
        assert!(matches!(
            gov.acquire(Resource::Step, 0, &cancel).await,
            Err(ToolError::Overloaded(reason)) if reason.contains("timed out")
        ));

        lock(&gov.0).policy.wait_timeout = Duration::from_millis(5);
        let _child = gov.acquire(Resource::Step, 1, &cancel).await.unwrap();
        let reservation = StepReservation {
            entry: gov.enter((1, Resource::Step)).unwrap(),
            deadline: lock(&gov.0).policy.deadline(1),
        };
        assert!(matches!(
            gov.redeem_step(reservation, &cancel).await,
            Err(CoreError::Tool(e)) if matches!(*e, ToolError::Overloaded(_))
        ));
        let tool = ResolvedTool::new(bash_tool(), ToolPermission::Command);
        let _leaf = gov
            .acquire_leaf(&tool, SessionId::new(), 1, &cancel)
            .await
            .unwrap();
        assert!(matches!(
            gov.acquire_leaf(&tool, SessionId::new(), 1, &cancel).await,
            Err(ToolError::Overloaded(reason)) if reason.contains("timed out")
        ));
    }
}
