//! Host-owned run notices and subprocess registrations.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::tool::deadline::{self, RunDeadline, Stage};
use hya_native_v3_wire::domain::SessionId;
use hya_native_v3_wire::{
    dispatch,
    rpc::{Packet, WireMessage},
    wire,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::ffi;
use super::rpc::{CallOptions, Incoming, Reply, lock, next_call_id, wait_notify};

pub(super) const INTERFACES: [(&str, u32, u32); 2] = [
    (
        "hya.native.v3.host.DeadlineService",
        dispatch::INTERFACE_DEADLINE_SERVICE,
        dispatch::host::deadline_service::REVISION,
    ),
    (
        "hya.native.v3.host.BackgroundJobs",
        dispatch::INTERFACE_BACKGROUND_JOBS,
        dispatch::host::background_jobs::REVISION,
    ),
];

tokio::task_local! {
    pub(super) static RUN: Option<&'static RunDeadline>;
}

pub(super) fn current_run() -> Option<&'static RunDeadline> {
    RUN.try_with(|run| *run)
        .unwrap_or_else(|_| deadline::current())
}

fn nanos(d: Duration) -> u64 {
    d.as_nanos().try_into().unwrap_or(u64::MAX)
}

pub(super) fn monotonic_ns() -> u64 {
    let mut ts = std::mem::MaybeUninit::<libc::timespec>::uninit();
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, ts.as_mut_ptr()) },
        0
    );
    let ts = unsafe { ts.assume_init() };
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64)
}

pub(super) fn apply_run(options: &mut CallOptions, run: Option<&RunDeadline>) {
    if let Some(run) = run
        && options.deadline_mono_ns == 0
        && options.budget_ns == 0
    {
        let elapsed = run.elapsed();
        options.deadline_mono_ns = monotonic_ns()
            .saturating_add(nanos(run.budget().saturating_sub(elapsed)))
            .saturating_sub(nanos(elapsed.saturating_sub(run.budget())))
            .max(1);
        options.budget_ns = nanos(run.budget());
    }
}

#[derive(Clone, Default)]
pub(super) struct Scope {
    pub session: Option<SessionId>,
    pub run: Option<&'static RunDeadline>,
    pub deadline_mono_ns: u64,
    pub stage: Option<Arc<super::rpc::EventStager>>,
    pub tool: Option<Arc<super::exports::ToolScope>>,
    /// Created only when the first bus request borrows this call.
    pub bus_lifetime: Option<CancellationToken>,
}

#[derive(Default)]
pub(super) struct Controls {
    pub(super) drivers: Arc<super::rpc::driver_wait::Waiters>,
    pub scopes: Mutex<HashMap<u64, Scope>>,
    jobs: Mutex<Jobs>,
    shutdown: CancellationToken,
    changed: Notify,
}

#[derive(Default)]
struct Jobs {
    closed: bool,
    active: HashMap<u64, Job>,
}

struct Job {
    exit: CancellationToken,
    stop: CancellationToken,
    done: CancellationToken,
}

impl Controls {
    pub(super) async fn drain_jobs(&self) {
        lock(&self.jobs).closed = true;
        self.shutdown.cancel();
        wait_notify(&self.changed, || {
            lock(&self.jobs).active.is_empty().then_some(())
        })
        .await;
    }

    pub(super) async fn dispatch(self: &Arc<Self>, call: Incoming, message: &[u8]) -> Reply {
        let res = match call.options.interface_id {
            dispatch::INTERFACE_DEADLINE_SERVICE => self.deadline(call, message),
            dispatch::INTERFACE_BACKGROUND_JOBS => self.background(call, message).await,
            _ => unreachable!("only built-in interfaces are routed here"),
        };
        match res {
            Ok(msg) => Reply::new(ffi::STATUS_OK, msg),
            Err(code) => Reply::new(code, vec![]),
        }
    }

    fn deadline(&self, call: Incoming, msg: &[u8]) -> Result<Vec<u8>, ffi::StatusCode> {
        use wire::host::*;
        let enc = call.options.encoding;
        let scope = lock(&self.scopes)
            .get(&call.options.context_token)
            .cloned()
            .ok_or(ffi::STATUS_PERMISSION_DENIED)?;
        let as_wire = |s: Stage| match s {
            Stage::Normal => DeadlineStage::Normal,
            Stage::WrapUp => DeadlineStage::WrapUp,
            Stage::Final => DeadlineStage::Final,
            Stage::Over => DeadlineStage::Over,
        };
        match call.options.method_id {
            dispatch::DEADLINE_SERVICE_GET_WATERMARKS => {
                decode::<wire::Empty>(enc, msg)?;
                let resp = scope
                    .run
                    .map_or_else(GetWatermarksResponse::default, |run| {
                        let at = |w| scope.deadline_mono_ns.saturating_sub(nanos(w));
                        GetWatermarksResponse {
                            stage: as_wire(run.stage()) as i32,
                            wrap_up_mono_ns: at(run.wrap_up_window()),
                            final_mono_ns: at(run.final_window()),
                            over_mono_ns: at(run.grace()),
                        }
                    });
                encode(enc, &resp)
            }
            dispatch::DEADLINE_SERVICE_TAKE_NOTICE => {
                decode::<wire::Empty>(enc, msg)?;
                let stage = scope
                    .run
                    .and_then(|r| scope.session.and_then(|s| r.take_notice(s)))
                    .map_or(DeadlineStage::Unspecified, as_wire);
                encode(
                    enc,
                    &TakeNoticeResponse {
                        stage: stage as i32,
                    },
                )
            }
            dispatch::DEADLINE_SERVICE_MARK_NOTIFIED => {
                let req: MarkNotifiedRequest = decode(enc, msg)?;
                let stage = match req.stage() {
                    DeadlineStage::WrapUp => Stage::WrapUp,
                    DeadlineStage::Final | DeadlineStage::Over => Stage::Final,
                    _ => return Err(ffi::STATUS_INVALID_ARGUMENT),
                };
                if let (Some(run), Some(session)) = (scope.run, scope.session) {
                    run.mark_notified(session, stage);
                }
                encode(enc, &wire::Empty {})
            }
            _ => Err(ffi::STATUS_UNIMPLEMENTED),
        }
    }

    async fn background(
        self: &Arc<Self>,
        call: Incoming,
        msg: &[u8],
    ) -> Result<Vec<u8>, ffi::StatusCode> {
        use wire::host::*;
        let enc = call.options.encoding;
        match call.options.method_id {
            dispatch::BACKGROUND_JOBS_REGISTER => {
                let req: RegisterJobRequest = decode(enc, msg)?;
                if req.program.is_empty() {
                    return Err(ffi::STATUS_INVALID_ARGUMENT);
                }
                let job = next_call_id().ok_or(ffi::STATUS_RESOURCE_EXHAUSTED)?;
                let mut jobs = lock(&self.jobs);
                if jobs.closed {
                    return Err(ffi::STATUS_UNAVAILABLE);
                }
                let (exit, completion) =
                    deadline::register_job(None).map_err(|_| ffi::STATUS_UNAVAILABLE)?;
                let mut child = tokio::process::Command::new(req.program)
                    .args(req.args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .map_err(|e| match e.kind() {
                        std::io::ErrorKind::NotFound => ffi::STATUS_NOT_FOUND,
                        std::io::ErrorKind::PermissionDenied => ffi::STATUS_PERMISSION_DENIED,
                        std::io::ErrorKind::InvalidInput => ffi::STATUS_INVALID_ARGUMENT,
                        _ => ffi::STATUS_INTERNAL,
                    })?;
                let pid = child.id().ok_or(ffi::STATUS_INTERNAL)?;
                let (stop, done) = (CancellationToken::new(), CancellationToken::new());
                jobs.active.insert(
                    job,
                    Job {
                        exit: exit.clone(),
                        stop: stop.clone(),
                        done: done.clone(),
                    },
                );
                drop(jobs);
                let controls = Arc::clone(self);
                tokio::spawn(async move {
                    let stop_req = async {
                        tokio::select! {
                            _ = exit.cancelled() => {},
                            _ = stop.cancelled() => {},
                            _ = controls.shutdown.cancelled() => {},
                        }
                    };
                    let res = tokio::select! {
                        biased;
                        _ = stop_req => child.kill().await,
                        st = child.wait() => st.map(|_| ()),
                    };
                    drop(completion);
                    lock(&controls.jobs).active.remove(&job);
                    done.cancel();
                    controls.changed.notify_waiters();
                    if let Err(error) = res {
                        tracing::error!(job, %error, "reap native background job");
                    }
                });
                encode(enc, &RegisterJobResponse { job, pid })
            }
            dispatch::BACKGROUND_JOBS_WAIT_FOR_CANCELLATION => {
                let req: JobRef = decode(enc, msg)?;
                let (exit, stop, done) = self
                    .job(req.job, |j| {
                        (j.exit.clone(), j.stop.clone(), j.done.clone())
                    })
                    .ok_or(ffi::STATUS_NOT_FOUND)?;
                tokio::select! {
                    _ = exit.cancelled() => {},
                    _ = stop.cancelled() => {},
                    _ = done.cancelled() => {},
                    _ = self.shutdown.cancelled() => {},
                    _ = call.cancelled() => return Err(ffi::STATUS_CANCELLED),
                }
                encode(enc, &wire::Empty {})
            }
            dispatch::BACKGROUND_JOBS_COMPLETE => {
                let req: JobRef = decode(enc, msg)?;
                if let Some(done) = self.job(req.job, |j| j.done.clone()) {
                    tokio::select! {
                        _ = done.cancelled() => {},
                        _ = call.cancelled() => return Err(ffi::STATUS_CANCELLED),
                    }
                }
                encode(enc, &wire::Empty {})
            }
            dispatch::BACKGROUND_JOBS_CANCEL => {
                let req: CancelRequest = decode(enc, msg)?;
                let stop = self.job(req.job, |j| j.stop.clone());
                if let Some(s) = &stop {
                    s.cancel();
                }
                encode(
                    enc,
                    &CancelResponse {
                        signalled: stop.is_some(),
                    },
                )
            }
            _ => Err(ffi::STATUS_UNIMPLEMENTED),
        }
    }
    fn job<T>(&self, id: u64, f: impl FnOnce(&Job) -> T) -> Option<T> {
        lock(&self.jobs).active.get(&id).map(f)
    }
}

fn decode<T: WireMessage>(enc: u32, input: &[u8]) -> Result<T, ffi::StatusCode> {
    Packet::<_, ()>::new(input.to_vec())
        .decode(enc)
        .map(|p| p.message)
        .map_err(|e| e.code)
}

fn encode<T: WireMessage + Clone>(enc: u32, output: &T) -> Result<Vec<u8>, ffi::StatusCode> {
    Packet::<_, ()>::new(output.clone())
        .encode(enc)
        .map(|p| p.message)
        .map_err(|e| e.code)
}
