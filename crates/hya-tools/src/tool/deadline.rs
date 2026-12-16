use std::{
    cell::Cell,
    collections::HashMap,
    marker::PhantomData,
    ops::Deref,
    sync::{
        LazyLock, Mutex, OnceLock, PoisonError,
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
    background: BackgroundJobs,
}
#[derive(Debug, Default)]
struct BackgroundJobs {
    shutdown: CancellationToken,
    state: Mutex<(bool, Vec<oneshot::Receiver<()>>)>,
    draining: tokio::sync::Mutex<Vec<oneshot::Receiver<()>>>,
}
#[derive(Default)]
struct ProcessDeadline {
    deadline: OnceLock<RunDeadline>,
    unbudgeted: BackgroundJobs,
}
pub struct ScopedDeadline {
    deadline: &'static RunDeadline,
    previous: Option<&'static RunDeadline>,
    _thread: PhantomData<*const ()>,
}
pub struct BackgroundJobGuard {
    _completion: oneshot::Sender<()>,
}

static DEADLINE: LazyLock<ProcessDeadline> = LazyLock::new(ProcessDeadline::default);
thread_local! { static OVERRIDE: Cell<Option<&'static RunDeadline>> = const { Cell::new(None) }; }

pub fn install(budget: Duration) {
    assert!(
        DEADLINE
            .deadline
            .set(RunDeadline::new(Instant::now(), budget))
            .is_ok(),
        "run deadline installed twice"
    );
}
pub fn install_scoped(budget: Duration) -> ScopedDeadline {
    install_scoped_with_elapsed(budget, Duration::ZERO)
}
pub fn install_scoped_with_elapsed(budget: Duration, elapsed: Duration) -> ScopedDeadline {
    let deadline: &'static RunDeadline = Box::leak(Box::new(RunDeadline::with_elapsed(
        Instant::now(),
        budget,
        elapsed,
    )));
    ScopedDeadline {
        deadline,
        previous: OVERRIDE.replace(Some(deadline)),
        _thread: PhantomData,
    }
}
pub fn current() -> Option<&'static RunDeadline> {
    OVERRIDE.get().or_else(|| DEADLINE.deadline.get())
}
pub async fn shutdown_background_jobs() {
    if let Some(d) = current() {
        tokio::join!(d.shutdown_background_jobs(), DEADLINE.unbudgeted.shutdown());
    } else {
        DEADLINE.unbudgeted.shutdown().await;
    }
}
pub fn register_job(
    d: Option<&RunDeadline>,
) -> Result<(CancellationToken, BackgroundJobGuard), crate::tool::ToolError> {
    d.map_or(&DEADLINE.unbudgeted, |d| &d.background).register()
}

impl ScopedDeadline {
    getters! { pub fn deadline -> &'static RunDeadline: |s| s.deadline; }
}
impl Deref for ScopedDeadline {
    type Target = RunDeadline;
    fn deref(&self) -> &Self::Target {
        self.deadline
    }
}
impl Drop for ScopedDeadline {
    fn drop(&mut self) {
        OVERRIDE.set(self.previous);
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
            background: BackgroundJobs::default(),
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
