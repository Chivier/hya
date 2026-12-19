//! Runs started inside an open session, behind a bundle's slash command.
//!
//! A bundle API call must return at once, so the call only admits the run. A
//! worker started with the bundle's service owns the host access and drives the
//! run to its end. One session holds at most one run at a time.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use futures::StreamExt as _;
use futures::stream::FuturesUnordered;
use hya_bus::conversion::{decode_body, json as attach_json};
use hya_bus::dispatch::bundle::bundle_api;
use hya_bus::wire::{self as w, bundle as b};
use hya_bus::{AttachmentData, CallContext, CallError, Packet, ServiceTask, SessionId};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Endpoint id of `POST /start`.
pub const START: &str = "start";
/// Endpoint id of `GET /state`.
pub const STATE: &str = "state";
/// Endpoint id of `POST /stop`.
pub const STOP: &str = "stop";

/// What a bundle runs inside a session.
pub trait SessionRunner: Send + Sync + 'static {
    /// Check a `POST /start` body and name the run in one line.
    ///
    /// # Errors
    /// The message shown to the user when the body cannot start a run.
    fn describe(&self, body: &Value) -> Result<String, String>;

    /// Drive the run to its end and report the outcome in one line.
    fn run<'a>(
        &'a self,
        runtime: &'a CallContext<'a>,
        session: SessionId,
        body: Value,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<String, CallError>> + Send + 'a>>;
}

struct Job {
    session: SessionId,
    body: Value,
    cancel: CancellationToken,
}

enum Run {
    Running {
        summary: String,
        cancel: CancellationToken,
    },
    Finished {
        summary: String,
        outcome: String,
        failed: bool,
    },
}

struct Worker {
    jobs: mpsc::UnboundedSender<Job>,
    task: ServiceTask,
}

/// The session runs of one bundle instance and the API in front of them.
pub struct SessionRuns<R> {
    runner: R,
    runs: Mutex<HashMap<String, Run>>,
    worker: Mutex<Option<Worker>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<R: SessionRunner> SessionRuns<R> {
    /// Runs driven by `runner`. Nothing is admitted until [`Self::start`].
    #[must_use]
    pub fn new(runner: R) -> Self {
        Self {
            runner,
            runs: Mutex::default(),
            worker: Mutex::default(),
        }
    }

    /// The three session-scoped endpoints, described with `noun` (for example `goal`).
    #[must_use]
    pub fn endpoints(noun: &str) -> Vec<b::Endpoint> {
        [
            (START, w::HttpMethod::Post, "/start", "Start"),
            (STATE, w::HttpMethod::Get, "/state", "Read"),
            (STOP, w::HttpMethod::Post, "/stop", "Stop"),
        ]
        .map(|(id, method, path, verb)| b::Endpoint {
            id: id.to_owned(),
            method: method as i32,
            scope: b::ApiScope::Session as i32,
            path: path.to_owned(),
            description: format!("{verb} the {noun} run of one session."),
        })
        .into()
    }

    /// Start the worker. Call from the bundle service's `start`.
    ///
    /// # Errors
    /// The host refused the service task.
    pub fn start(self: &Arc<Self>, runtime: &CallContext<'_>) -> Result<(), CallError> {
        let (jobs, mut receiver) = mpsc::unbounded_channel::<Job>();
        let runs = Arc::clone(self);
        let task = runtime.spawn_service(move |runtime| {
            Box::pin(async move {
                let mut running = FuturesUnordered::new();
                loop {
                    tokio::select! {
                        biased;
                        () = runtime.cancellation().cancelled() => break,
                        Some(()) = running.next() => {}
                        job = receiver.recv() => {
                            let Some(job) = job else { break };
                            running.push(runs.run_job(runtime, job));
                        }
                    }
                }
                receiver.close();
                for run in lock(&runs.runs).values() {
                    if let Run::Running { cancel, .. } = run {
                        cancel.cancel();
                    }
                }
                while running.next().await.is_some() {}
                Ok(())
            })
        })?;
        *lock(&self.worker) = Some(Worker { jobs, task });
        Ok(())
    }

    /// Stop every run and the worker. Call from the bundle service's `stop`.
    pub async fn stop(&self) {
        let worker = lock(&self.worker).take();
        if let Some(Worker { jobs, task }) = worker {
            drop(jobs);
            let _ = task.stop().await;
        }
    }

    async fn run_job(&self, runtime: &CallContext<'_>, job: Job) {
        let key = job.session.to_string();
        let result = self
            .runner
            .run(runtime, job.session, job.body, job.cancel.clone())
            .await;
        let (outcome, failed) = match result {
            Ok(outcome) => (outcome, false),
            Err(_) if job.cancel.is_cancelled() => ("stopped".to_owned(), false),
            Err(error) => (error.message, true),
        };
        let mut runs = lock(&self.runs);
        let summary = match runs.remove(&key) {
            Some(Run::Running { summary, .. } | Run::Finished { summary, .. }) => summary,
            None => String::new(),
        };
        runs.insert(
            key,
            Run::Finished {
                summary,
                outcome,
                failed,
            },
        );
    }

    fn admit(&self, session: SessionId, body: Value) -> (u16, Value) {
        let summary = match self.runner.describe(&body) {
            Ok(summary) => summary,
            Err(message) => return (400, error("invalid_argument", &message)),
        };
        let key = session.to_string();
        let mut runs = lock(&self.runs);
        if let Some(Run::Running { summary, .. }) = runs.get(&key) {
            let message = format!("already running in this session: {summary}");
            return (409, error("failed_precondition", &message));
        }
        let cancel = CancellationToken::new();
        let sent = lock(&self.worker).as_ref().is_some_and(|worker| {
            let job = Job {
                session,
                body,
                cancel: cancel.clone(),
            };
            worker.jobs.send(job).is_ok()
        });
        if !sent {
            return (
                503,
                error("unavailable", "the bundle service is not running"),
            );
        }
        let state = json!({ "status": "running", "summary": summary });
        runs.insert(key, Run::Running { summary, cancel });
        (202, state)
    }

    fn state(&self, session: SessionId) -> Value {
        match lock(&self.runs).get(&session.to_string()) {
            Some(Run::Running { summary, .. }) => {
                json!({ "status": "running", "summary": summary })
            }
            Some(Run::Finished {
                summary,
                outcome,
                failed,
            }) => json!({
                "status": if *failed { "failed" } else { "finished" },
                "summary": summary,
                "outcome": outcome,
            }),
            None => json!({ "status": "idle" }),
        }
    }

    fn cancel(&self, session: SessionId) -> Value {
        let stopping = match lock(&self.runs).get(&session.to_string()) {
            Some(Run::Running { cancel, .. }) => {
                cancel.cancel();
                true
            }
            _ => false,
        };
        json!({ "stopping": stopping })
    }
}

fn error(code: &str, message: &str) -> Value {
    json!({ "error": { "code": code, "message": message } })
}

impl<R: SessionRunner> bundle_api::Handler<CallContext<'_>, AttachmentData> for SessionRuns<R> {
    async fn handle(
        &self,
        _: &CallContext<'_>,
        input: Packet<b::HandleRequest, AttachmentData>,
    ) -> Result<Packet<w::BundleApiResult, AttachmentData>, CallError> {
        let body: Value = decode_body(&input, &input.message.body)?.unwrap_or_default();
        let session = input
            .message
            .session
            .as_deref()
            .ok_or(hya_bus::status::STATUS_INVALID_ARGUMENT)?
            .parse::<SessionId>()
            .map_err(|_| hya_bus::status::STATUS_INVALID_ARGUMENT)?;
        let (status, body) = match input.message.api.as_str() {
            START => self.admit(session, body),
            STATE => (200, self.state(session)),
            STOP => (200, self.cancel(session)),
            _ => (404, error("not_found", "unknown endpoint")),
        };
        let mut reply = Packet::new(w::BundleApiResult {
            status: status.into(),
            ..Default::default()
        });
        reply.message.body = Some(attach_json(&mut reply, &body)?);
        Ok(reply)
    }
}
