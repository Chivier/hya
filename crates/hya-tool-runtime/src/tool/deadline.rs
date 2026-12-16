use std::{
    cell::RefCell,
    collections::HashMap,
    marker::PhantomData,
    ops::Deref,
    sync::{
        Arc, LazyLock, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use hya_domain::domain::SessionId;
use tokio::{sync::oneshot, time::Instant};
use tokio_util::sync::CancellationToken;

pub const MIN_TOOL_SECS: u64 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Stage {
    Normal,
    WrapUp,
    Final,
    Over,
}

#[derive(Debug)]
pub struct RunDeadline {
    start: Instant,
    budget: Duration,
    clock_offset_ns: AtomicU64,
    notified: Mutex<HashMap<SessionId, (Stage, u64)>>,
    background: Arc<BackgroundJobs>,
}
#[derive(Debug, Default)]
struct BackgroundJobs {
    shutdown: CancellationToken,
    state: Mutex<(bool, Vec<oneshot::Receiver<()>>)>,
    draining: tokio::sync::Mutex<Vec<oneshot::Receiver<()>>>,
}
/// Budget and shutdown group for one run. Even two runs without a time limit
/// must be able to stop their workers independently.
#[derive(Clone)]
pub struct RunContext {
    deadline: Option<Arc<RunDeadline>>,
    jobs: Arc<BackgroundJobs>,
}

impl RunContext {
    #[must_use]
    pub fn new(budget: Option<Duration>) -> Self {
        match budget {
            Some(budget) => Self::from_deadline(Arc::new(RunDeadline::new(Instant::now(), budget))),
            None => Self {
                deadline: None,
                jobs: Arc::default(),
            },
        }
    }

    fn from_deadline(deadline: Arc<RunDeadline>) -> Self {
        Self {
            jobs: Arc::clone(&deadline.background),
            deadline: Some(deadline),
        }
    }

    pub fn deadline(&self) -> Option<&RunDeadline> {
        self.deadline.as_deref()
    }

    /// Set the context on each poll, including after migration to a new worker.
    pub fn scope<F: Future>(self, future: F) -> impl Future<Output = F::Output> {
        ACTIVE.scope(self, future)
    }

    pub async fn shutdown_background_jobs(&self) {
        self.jobs.shutdown().await;
    }
}

pub struct BackgroundJobGuard {
    _completion: oneshot::Sender<()>,
}

// Process exit still drains jobs started outside any explicit run.
static PROCESS: LazyLock<RunContext> = LazyLock::new(|| RunContext::new(None));
tokio::task_local! { static ACTIVE: RunContext; }
thread_local! {
    static OVERRIDES: RefCell<Vec<Arc<RunDeadline>>> = const { RefCell::new(Vec::new()) };
}

#[must_use]
pub fn context() -> RunContext {
    ACTIVE.try_with(Clone::clone).unwrap_or_else(|_| {
        OVERRIDES
            .with(|stack| stack.borrow().last().cloned())
            .map_or_else(|| PROCESS.clone(), RunContext::from_deadline)
    })
}

/// Capture before spawning, since Tokio tasks do not inherit task locals.
pub fn inherit<F: Future>(future: F) -> impl Future<Output = F::Output> {
    context().scope(future)
}

pub fn current() -> Option<Arc<RunDeadline>> {
    ACTIVE
        .try_with(|run| run.deadline.clone())
        .unwrap_or_else(|_| OVERRIDES.with(|stack| stack.borrow().last().cloned()))
}

pub async fn shutdown_background_jobs() {
    context().shutdown_background_jobs().await;
}

pub fn register_job(
    d: Option<&RunDeadline>,
) -> Result<(CancellationToken, BackgroundJobGuard), crate::tool::ToolError> {
    match d {
        Some(deadline) => deadline.background.register(),
        None => context().jobs.register(),
    }
}

/// Thread-bound override for synchronous callers and current-thread test runtimes.
/// Async hosts should use RunContext::scope instead.
#[must_use]
pub struct ScopedDeadline {
    deadline: Arc<RunDeadline>,
    _thread: PhantomData<*const ()>,
}
pub fn install_scoped(budget: Duration) -> ScopedDeadline {
    install_scoped_with_elapsed(budget, Duration::ZERO)
}
pub fn install_scoped_with_elapsed(budget: Duration, elapsed: Duration) -> ScopedDeadline {
    let deadline = Arc::new(RunDeadline::with_elapsed(Instant::now(), budget, elapsed));
    OVERRIDES.with(|stack| stack.borrow_mut().push(deadline.clone()));
    ScopedDeadline {
        deadline,
        _thread: PhantomData,
    }
}
impl ScopedDeadline {
    pub fn deadline(&self) -> &RunDeadline {
        &self.deadline
    }
}
impl Deref for ScopedDeadline {
    type Target = RunDeadline;
    fn deref(&self) -> &Self::Target {
        &self.deadline
    }
}
impl Drop for ScopedDeadline {
    fn drop(&mut self) {
        OVERRIDES.with(|stack| {
            stack
                .borrow_mut()
                .retain(|d| !Arc::ptr_eq(d, &self.deadline))
        });
    }
}

impl Drop for BackgroundJobs {
    fn drop(&mut self) {
        // Cancellation can interrupt the host before it reaches the async drain.
        self.shutdown.cancel();
    }
}

impl BackgroundJobs {
    fn register(&self) -> Result<(CancellationToken, BackgroundJobGuard), crate::tool::ToolError> {
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if st.0 {
            return Err(crate::tool::ToolError::Cancelled);
        }
        let (tx, rx) = oneshot::channel();
        st.1.retain_mut(|j| matches!(j.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
        st.1.push(rx);
        Ok((
            self.shutdown.clone(),
            BackgroundJobGuard { _completion: tx },
        ))
    }
    async fn shutdown(&self) {
        let mut batch = self.draining.lock().await;
        {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.0 = true;
            self.shutdown.cancel();
            batch.append(&mut st.1);
        }
        while let Some(job) = batch.last_mut() {
            let _ = job.await;
            batch.pop();
        }
    }
}

fn clamp_secs(v: f64, lo: f64, hi: f64) -> Duration {
    Duration::from_secs_f64(v.clamp(lo, hi))
}

impl RunDeadline {
    pub fn new(start: Instant, budget: Duration) -> Self {
        Self {
            start,
            budget,
            clock_offset_ns: AtomicU64::new(0),
            notified: Mutex::new(HashMap::new()),
            background: Arc::default(),
        }
    }
    pub fn with_elapsed(start: Instant, budget: Duration, elapsed: Duration) -> Self {
        let d = Self::new(start, budget);
        d.advance_clock(elapsed);
        d
    }
    pub fn advance_clock(&self, delta: Duration) {
        let nanos = u64::try_from(delta.as_nanos()).unwrap_or(u64::MAX);
        let mut cur = self.clock_offset_ns.load(Ordering::Relaxed);
        while let Err(next) = self.clock_offset_ns.compare_exchange_weak(
            cur,
            cur.saturating_add(nanos),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            cur = next;
        }
    }
    pub async fn shutdown_background_jobs(&self) {
        self.background.shutdown().await;
    }
    getters! {
        pub fn budget -> Duration: |s| s.budget;
        pub fn elapsed -> Duration: |s| s.start.elapsed().saturating_add(Duration::from_nanos(s.clock_offset_ns.load(Ordering::Relaxed)));
        pub fn remaining -> Duration: |s| s.budget.saturating_sub(s.elapsed());
        pub fn wrap_up_window -> Duration: |s| { let b = s.budget.as_secs_f64(); clamp_secs(0.35 * b, 300.0, 3600.0).min(Duration::from_secs_f64(0.5 * b)) };
        pub fn final_window -> Duration: |s| clamp_secs(0.12 * s.budget.as_secs_f64(), 90.0, 600.0);
        pub fn grace -> Duration: |s| clamp_secs(0.05 * s.budget.as_secs_f64(), 30.0, 120.0);
        pub fn reasoning_grace -> Duration: |s| clamp_secs(0.03 * s.budget.as_secs_f64(), 15.0, 30.0).min(s.remaining().saturating_sub(s.grace()) / 2);
    }
    pub fn stage(&self) -> Stage {
        let r = self.remaining();
        if r <= self.grace() {
            Stage::Over
        } else if r <= self.final_window() {
            Stage::Final
        } else if r <= self.wrap_up_window() {
            Stage::WrapUp
        } else {
            Stage::Normal
        }
    }
    pub fn cap(&self, req: Option<Duration>) -> (Duration, bool) {
        let rem = self.remaining();
        let lim = rem
            .saturating_sub(self.grace().min(rem / 2))
            .max(Duration::from_secs(MIN_TOOL_SECS));
        match req {
            Some(r) if r <= lim => (r, false),
            _ => (lim, true),
        }
    }
    pub fn next_checkpoint(&self, s: SessionId) -> Option<(Duration, Stage)> {
        let told = self
            .notified
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&s)
            .map_or(Stage::Normal, |t| t.0);
        if told >= Stage::Final {
            return None;
        }
        let now = self.stage().min(Stage::Final);
        if now > told {
            return Some((Duration::ZERO, now));
        }
        let (win, st) = if told == Stage::Normal && self.wrap_up_window() > self.final_window() {
            (self.wrap_up_window(), Stage::WrapUp)
        } else {
            (self.final_window(), Stage::Final)
        };
        Some((
            self.budget
                .saturating_sub(win)
                .saturating_sub(self.elapsed()),
            st,
        ))
    }
    fn with_told<R>(&self, s: SessionId, f: impl FnOnce(&mut (Stage, u64), u64) -> R) -> R {
        let th = u64::try_from(self.elapsed().as_millis() * 10 / self.budget.as_millis().max(1))
            .unwrap_or(u64::MAX);
        f(
            self.notified
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(s)
                .or_insert((Stage::Normal, 0)),
            th,
        )
    }
    pub fn take_notice(&self, s: SessionId) -> Option<Stage> {
        let st = match self.stage() {
            Stage::Normal => return None,
            Stage::WrapUp => Stage::WrapUp,
            Stage::Final | Stage::Over => Stage::Final,
        };
        self.with_told(s, |t, th| {
            (t.0 < st).then(|| {
                *t = (st, th);
                st
            })
        })
    }
    pub fn mark_notified(&self, s: SessionId, st: Stage) {
        self.with_told(s, |t, th| *t = (t.0.max(st), th));
    }
    pub fn take_clock(&self, s: SessionId) -> Option<String> {
        self.with_told(s, |t, th| {
            (t.1 < th).then(|| {
                t.1 = th;
                self.clock_line()
            })
        })
    }
    pub fn clock_line(&self) -> String {
        format!(
            "HEADLESS RUN — clock: {}s of {}s used, {}s left.",
            self.elapsed().as_secs(),
            self.budget.as_secs(),
            self.remaining().as_secs()
        )
    }
    pub fn opening(&self) -> String {
        format!(
            "HEADLESS RUN — time budget: {}s wall clock for this whole run; at the limit the \
             process is killed and only files on disk count. Put a working deliverable in place \
             early. Watch for deadline notices as the run goes.",
            self.budget.as_secs()
        )
    }
    pub fn notice(&self, stage: Stage, tool: Option<&str>) -> String {
        let (e, b, l) = (
            self.elapsed().as_secs(),
            self.budget.as_secs(),
            self.remaining().as_secs(),
        );
        match (stage, tool) {
            (Stage::Normal | Stage::WrapUp, None) => format!(
                "HEADLESS RUN — TIME: {e}s of {b}s used, {l}s left. At the limit the run is \
                 killed and only files on disk count. Stop exploring and polishing: make sure \
                 every requested deliverable exists at its requested path and passes the \
                 request's own checks, then finish. Start only commands that finish well within \
                 the time left."
            ),
            (Stage::Final | Stage::Over, None) => format!(
                "HEADLESS RUN — FINAL {l}s: {e}s of {b}s used. Write any missing deliverable now \
                 from the work you have, commit if the request asks for a commit, then end your \
                 turn. If a delivered file already passes your checks, do not edit it in place — \
                 test any change on a copy first and replace the file only if the copy still \
                 passes. If a delivered file is unverified, verify it now and fix it directly \
                 only if it fails. Start only commands that finish well within the time left."
            ),
            (Stage::Normal | Stage::WrapUp, Some(t)) => format!(
                "HEADLESS RUN — TIME: {e}s of {b}s used, {l}s left in the whole run; at the limit \
                 every agent is stopped. Finish the piece in hand and call `{t}` with what you \
                 have."
            ),
            (Stage::Final | Stage::Over, Some(t)) => {
                format!("HEADLESS RUN — FINAL {l}s: call `{t}` now with what you have.")
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn interleaved_runs_inherit_their_own_clocks_and_shutdown_only_their_jobs() {
        let budgeted = RunContext::new(Some(Duration::from_secs(60)));
        let unlimited = RunContext::new(None);
        let other = RunContext::new(Some(Duration::from_secs(180)));
        let (tx, rx) = oneshot::channel();
        let worker = tokio::spawn(budgeted.clone().scope(async move {
            let deadline = current().unwrap();
            let (stop, guard) = register_job(Some(&deadline)).unwrap();
            let (implicit, implicit_guard) = register_job(None).unwrap();
            let child = tokio::spawn(inherit(async move {
                tokio::task::yield_now().await;
                assert!(Arc::ptr_eq(&deadline, &current().unwrap()));
                assert_eq!(deadline.budget(), Duration::from_secs(60));
                tx.send(()).unwrap();
                tokio::join!(stop.cancelled(), implicit.cancelled());
                drop((guard, implicit_guard));
            }));
            child.await.unwrap();
            assert!(register_job(None).is_err());
        }));
        rx.await.unwrap();
        other
            .clone()
            .scope(async {
                let (live, registration) = register_job(None).unwrap();
                unlimited
                    .clone()
                    .scope(async {
                        assert!(current().is_none());
                        let (unlimited_job, token) = register_job(None).unwrap();
                        budgeted.shutdown_background_jobs().await;
                        assert!(!unlimited_job.is_cancelled());
                        assert!(!live.is_cancelled());
                        drop(token);
                        shutdown_background_jobs().await;
                        assert!(unlimited_job.is_cancelled());
                        assert!(register_job(None).is_err());
                    })
                    .await;
                assert_eq!(current().unwrap().budget(), Duration::from_secs(180));
                assert!(!live.is_cancelled());
                drop(registration);
                shutdown_background_jobs().await;
                assert!(live.is_cancelled());
            })
            .await;
        worker.await.unwrap();
        assert!(current().is_none());
        assert!(register_job(None).is_ok());
    }

    #[tokio::test]
    async fn cancelled_run_releases_captured_deadline() {
        let run = RunContext::new(Some(Duration::from_secs(5)));
        let clock = Arc::downgrade(run.deadline.as_ref().unwrap());
        let (tx, rx) = oneshot::channel();
        let handle = tokio::spawn(run.scope(async move {
            tx.send(()).unwrap();
            std::future::pending::<()>().await;
        }));
        rx.await.unwrap();
        assert!(clock.upgrade().is_some());
        handle.abort();
        assert!(handle.await.unwrap_err().is_cancelled());
        assert!(clock.upgrade().is_none());
    }

    #[tokio::test]
    async fn losing_the_last_run_handle_cancels_only_its_supervised_jobs() {
        let sibling = RunContext::new(None);
        let (other, _other_guard) = sibling
            .clone()
            .scope(async { register_job(None).unwrap() })
            .await;
        for budget in [None, Some(Duration::from_secs(90))] {
            let run = RunContext::new(budget);
            let (stop, _guard) = run
                .clone()
                .scope(async { register_job(None).unwrap() })
                .await;
            assert!(!stop.is_cancelled());
            drop(run);
            assert!(stop.is_cancelled());
            assert!(!other.is_cancelled());
        }
    }

    #[test]
    fn removing_overrides_out_of_order_never_leaks_or_restores_a_dropped_clock() {
        let outer = install_scoped(Duration::from_secs(60));
        let first = Arc::downgrade(&current().unwrap());
        let inner = install_scoped(Duration::from_secs(90));
        drop(outer);
        assert!(first.upgrade().is_none());
        assert_eq!(current().unwrap().budget(), Duration::from_secs(90));
        drop(inner);
        assert!(current().is_none());
    }
}
