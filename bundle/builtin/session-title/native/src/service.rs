//! Generation-owned background title jobs.
//!
//! A title job does not take a host busy lease. The host treats leased service
//! work as part of the session's turn: the prompt turn does not end and the
//! next prompt is refused until the lease is released. A title must not hold
//! the user's turn open, so a job only answers the host's push-service
//! `CancelSession` and `WaitSessionIdle` calls. Deletion and cancelled prompts
//! use those calls to stop and drain a job. The job then re-checks the session
//! before it writes the title.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures::{FutureExt, StreamExt, stream::FuturesUnordered};
use hya_bundle_native_v3::session::{append_events, model_prompt, session_metadata};
use hya_bus::conversion::{decode_projection, model_ref};
use hya_bus::dispatch::{
    bundle::service,
    host::{catalog_reader, session_store},
};
use hya_bus::status::{
    STATUS_CANCELLED, STATUS_DEADLINE_EXCEEDED, STATUS_FAILED_PRECONDITION, STATUS_INTERNAL,
    STATUS_INVALID_ARGUMENT, STATUS_NOT_FOUND,
};
use hya_bus::title::is_default_or_fallback_title;
use hya_bus::wire::{self as w, bundle as b, host as h, stream::HookObservation};
use hya_bus::{
    AttachmentData, CallContext, CallError, Envelope, Event, ModelRef, Packet, Role, ServiceTask,
    SessionId, UsagePurpose,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::SessionTitle;
use crate::model_stream::TitleReply;
use crate::title::{clean_title_output, only_user_text};
use hya_bus_transport::model_stream::ModelStream;

/// Agent whose prompt, model, and reasoning make the title call.
const TITLE_AGENT: &str = "hya-title";

/// Upper bound on one title job, measured from its start to the end of the
/// model call. The provider's own timeouts do not bound a slowly trickling
/// stream.
const TITLE_DEADLINE: Duration = Duration::from_secs(30);

/// After the deadline cancels the model call, time allowed for the host's
/// terminal frame (and any usage it carries) before the call is dropped.
const CANCEL_GRACE: Duration = Duration::from_secs(5);

/// Default upper bound per session tracking set so long-lived daemons cannot leak memory.
const DEFAULT_TRACKED_CAP: usize = 4_096;

/// Bounded insertion-ordered set of session IDs (FIFO eviction at capacity).
struct BoundedSessionSet {
    cap: usize,
    set: HashSet<SessionId>,
    order: VecDeque<SessionId>,
}

impl BoundedSessionSet {
    fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            set: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    fn contains(&self, session: &SessionId) -> bool {
        self.set.contains(session)
    }

    fn insert(&mut self, session: SessionId) -> bool {
        if self.set.contains(&session) {
            return false;
        }
        while self.set.len() >= self.cap {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.set.remove(&oldest);
        }
        self.set.insert(session);
        self.order.push_back(session);
        true
    }

    fn remove(&mut self, session: &SessionId) -> bool {
        let removed = self.set.remove(session);
        if removed && self.order.len() > self.cap.saturating_mul(2) {
            let set = &self.set;
            self.order.retain(|id| set.contains(id));
        }
        removed
    }
}

struct PendingTask {
    token: CancellationToken,
}

struct Work {
    /// Sessions queued or in flight.
    pending: HashMap<SessionId, PendingTask>,
    /// Sessions already attempted, titled, or cancelled: bounded so daemons cannot leak.
    settled: BoundedSessionSet,
    /// Child sessions observed from `SessionCreated` or projection reads (skip spawning tasks).
    known_children: BoundedSessionSet,
    /// Sessions suppressed from auto-titling (`Restore` turns and headless `hya exec` runs).
    suppressed: BoundedSessionSet,
}

impl Work {
    fn with_cap(cap: usize) -> Self {
        Self {
            pending: HashMap::new(),
            settled: BoundedSessionSet::new(cap),
            known_children: BoundedSessionSet::new(cap),
            suppressed: BoundedSessionSet::new(cap),
        }
    }
}

impl Default for Work {
    fn default() -> Self {
        Self::with_cap(DEFAULT_TRACKED_CAP)
    }
}

/// Titles an interactive root session from its first prompt, once, in the background.
#[derive(Default)]
pub(crate) struct TitleService {
    /// Owns the conduit reader and its pending title calls.
    started: Mutex<Option<ServiceTask>>,
    work: Mutex<Work>,
    idle: Notify,
    model_stream: Option<ModelStream>,
    #[cfg(test)]
    pub(crate) test_model: Mutex<TestModel>,
}

/// Test-only control of the scripted model call.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct TestModel {
    /// Model calls never finish on their own, like a trickling stream.
    pub stall: bool,
    /// Overrides [`TITLE_DEADLINE`].
    pub deadline: Option<Duration>,
}

impl TitleService {
    fn deadline(&self) -> Duration {
        #[cfg(test)]
        if let Some(deadline) = self
            .test_model
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .deadline
        {
            return deadline;
        }
        TITLE_DEADLINE
    }

    pub(super) fn new(model_stream: Option<ModelStream>) -> Self {
        Self {
            model_stream,
            ..Self::default()
        }
    }

    fn work(&self) -> MutexGuard<'_, Work> {
        self.work.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(crate) fn is_pending(&self, session: SessionId) -> bool {
        self.work().pending.contains_key(&session)
    }

    /// Record a known child session synchronously so later `MessageStarted`
    /// events skip spawning wasted projection-read tasks.
    pub(crate) fn mark_child(&self, session: SessionId) {
        self.work().known_children.insert(session);
    }

    /// Record a session that already has a non-default title so its first turn
    /// skips spawning a projection-read task.
    pub(crate) fn mark_settled(&self, session: SessionId) {
        self.work().settled.insert(session);
    }

    /// Suppress auto-titling for `session` (e.g. `Restore` turns or headless
    /// `hya exec` runs) and cancel any pending call for it.
    pub(crate) fn suppress(&self, session: SessionId) {
        let mut work = self.work();
        work.suppressed.insert(session);
        if let Some(task) = work.pending.get(&session) {
            task.token.cancel();
        }
    }

    /// Evict a deleted/ended session from tracking sets and cancel any
    /// in-flight title call so long-lived daemons do not retain dead IDs.
    pub(crate) fn evict_session(&self, session: SessionId) {
        let mut work = self.work();
        if let Some(task) = work.pending.get(&session) {
            task.token.cancel();
        }
        work.settled.remove(&session);
        work.known_children.remove(&session);
        work.suppressed.remove(&session);
    }

    fn queue(&self, session: SessionId) -> Option<CancellationToken> {
        let mut work = self.work();
        if work.known_children.contains(&session)
            || work.suppressed.contains(&session)
            || !work.settled.insert(session)
        {
            return None;
        }
        let token = CancellationToken::new();
        work.pending.insert(
            session,
            PendingTask {
                token: token.clone(),
            },
        );
        Some(token)
    }

    async fn observe(&self, host: &CallContext<'_>, id: u64) -> Result<(), CallError> {
        let conduit = host.conduit(id)?;
        let mut tasks = FuturesUnordered::new();
        let result = loop {
            let records = tokio::select! {
                biased;
                () = host.cancellation().cancelled() => break Ok(()),
                Some(()) = tasks.next() => continue,
                records = conduit.read(0, 32) => match records {
                    Ok(records) => records,
                    Err(err) => break Err(err),
                },
            };
            for record in records {
                let result = self.observation(host, &record.payload);
                match result {
                    Ok(Some((session, model))) => {
                        if let Some(token) = self.queue(session) {
                            tasks.push(self.title_session(host, session, model, token).map(move |result| {
                                if let Err(err) = result
                                    && err.code != STATUS_CANCELLED
                                {
                                    tracing::warn!(%session, "automatic session title failed: {err}");
                                }
                                self.work().pending.remove(&session);
                                self.idle.notify_waiters();
                            }));
                        }
                    }
                    Ok(None) => {}
                    Err(err) => tracing::warn!("invalid title hook observation: {err}"),
                }
            }
        };
        for task in self.work().pending.values() {
            task.token.cancel();
        }
        while tasks.next().await.is_some() {}
        result
    }

    fn observation(
        &self,
        host: &CallContext<'_>,
        payload: &[u8],
    ) -> Result<Option<(SessionId, ModelRef)>, CallError> {
        let row =
            hya_bus_transport::decode_message::<HookObservation>(payload, host.encoding() as u32)?;
        if row.hook_point_id == "session.end" {
            if let Some(session) = row.session {
                self.evict_session(parse_session(&session)?);
            }
            return Ok(None);
        }
        let Envelope { event, .. } = serde_json::from_slice(&row.payload_json)
            .map_err(|err| hya_bundle_native_v3::error(STATUS_INVALID_ARGUMENT, err.to_string()))?;
        match event {
            Event::SessionCreated {
                session,
                parent: Some(_),
                ..
            } => self.mark_child(session),
            Event::SessionTitled { session, title } if !is_default_or_fallback_title(&title) => {
                self.mark_settled(session)
            }
            Event::MessageStarted {
                session,
                role: Role::Assistant,
                model: Some(model),
                ..
            } => return Ok(Some((session, model))),
            _ => {}
        }
        Ok(None)
    }

    /// Title `session` when it is an interactive root whose transcript holds
    /// exactly one user message and whose title is unset or a default. Runs
    /// without a host busy lease (see the module docs) and gives up after
    /// [`TITLE_DEADLINE`].
    async fn title_session(
        &self,
        host: &CallContext<'_>,
        session: SessionId,
        turn_model: ModelRef,
        token: CancellationToken,
    ) -> Result<(), CallError> {
        let deadline = tokio::time::Instant::now() + self.deadline();
        let token = &token;
        let Some(meta) = session_metadata(host, session).await? else {
            return Ok(());
        };
        if meta.parent.is_some() {
            self.mark_child(session);
            return Ok(());
        }
        if has_chosen_title(meta.title.as_deref()) {
            return Ok(());
        }
        let mut cursor = Vec::new();
        let mut user_text = None;
        loop {
            let reply = host
                .host()
                .call(
                    session_store::READ_PROJECTION,
                    Packet::new(h::ReadProjectionRequest {
                        session: session.to_string(),
                        field_mask: Some(w::FieldMask {
                            paths: vec!["messages.text".into()],
                        }),
                        page: Some(w::Page { cursor, limit: 32 }),
                        ..Default::default()
                    }),
                )
                .await?;
            let view = reply.message.projection.clone().ok_or(STATUS_INTERNAL)?;
            cursor = view.next_cursor.clone();
            let projection = decode_projection(&reply, view, host.encoding())?;
            for message in projection
                .session
                .messages
                .iter()
                .filter(|msg| msg.role == Role::User)
            {
                if user_text.is_some() {
                    return Ok(());
                }
                user_text = only_user_text(std::slice::from_ref(message));
            }
            if cursor.is_empty() {
                break;
            }
        }
        let Some(user_text) = user_text else {
            return Ok(());
        };
        let clients = host.host();
        let options = match clients
            .call(
                catalog_reader::AGENT_CALL_OPTIONS,
                Packet::new(h::AgentCallOptionsRequest {
                    session: session.to_string(),
                    agent: TITLE_AGENT.into(),
                }),
            )
            .await
        {
            Ok(reply) => reply.message,
            Err(err) if err.code == STATUS_NOT_FOUND => return Ok(()),
            Err(err) => return Err(err),
        };
        let target_model = options.model.as_ref().map(model_ref).unwrap_or(turn_model);
        let mut request = model_prompt(
            Some(&target_model),
            options.system,
            user_text,
            128,
            w::UsagePurpose::Title,
        )?;
        request.message.reasoning_effort = options.reasoning;
        let mut reply = TitleReply::default();
        // The deadline cancels only this call; `token` stays the job's
        // cancellation by the host.
        let call_token = token.child_token();
        let result = {
            let call = async {
                match self.model_stream {
                    Some(stream) => {
                        stream
                            .call(host.encoding() as u32, request, &call_token, |frame| {
                                reply.push(frame)
                            })
                            .await
                    }
                    #[cfg(test)]
                    None => {
                        self.test_model_call(host, request, &call_token, &mut reply)
                            .await
                    }
                    #[cfg(not(test))]
                    None => Err(STATUS_FAILED_PRECONDITION.into()),
                }
            };
            within_deadline(deadline, &call_token, token, call).await
        };
        finish_title(host, session, target_model, token, reply, result).await
    }

    #[cfg(test)]
    async fn test_model_call(
        &self,
        host: &CallContext<'_>,
        request: Packet<h::ModelCall, AttachmentData>,
        token: &CancellationToken,
        reply: &mut TitleReply,
    ) -> Result<(), CallError> {
        let stall = self
            .test_model
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stall;
        if stall {
            // A stream that keeps trickling until the call is cancelled.
            token.cancelled().await;
            return Err(STATUS_CANCELLED.into());
        }
        test_model_call(host, request, token, reply).await
    }
}

/// Run a model call until it ends or `deadline` passes. At the deadline,
/// cancel the call through `call_token` and give it [`CANCEL_GRACE`] to report
/// its terminal frame (so partial usage is kept) before dropping it, which
/// also cancels it. A deadline failure is `DEADLINE_EXCEEDED`, unless the job
/// itself was cancelled through `job_token`.
pub(super) async fn within_deadline(
    deadline: tokio::time::Instant,
    call_token: &CancellationToken,
    job_token: &CancellationToken,
    call: impl Future<Output = Result<(), CallError>>,
) -> Result<(), CallError> {
    tokio::pin!(call);
    if let Ok(result) = tokio::time::timeout_at(deadline, &mut call).await {
        return result;
    }
    call_token.cancel();
    let _ = tokio::time::timeout(CANCEL_GRACE, call).await;
    if job_token.is_cancelled() {
        return Err(STATUS_CANCELLED.into());
    }
    Err(hya_bundle_native_v3::error(
        STATUS_DEADLINE_EXCEEDED,
        "title model call passed its deadline",
    ))
}

pub(super) async fn finish_title(
    host: &CallContext<'_>,
    session: SessionId,
    target_model: ModelRef,
    token: &CancellationToken,
    reply: TitleReply,
    result: Result<(), CallError>,
) -> Result<(), CallError> {
    if let Some(tokens) = reply.usage.filter(|usage| !usage.is_zero()) {
        let event = Event::UsageRecorded {
            session,
            message: None,
            step: None,
            model: target_model,
            purpose: UsagePurpose::Title,
            tokens,
            cost: None,
        };
        if let Err(err) = append_events(host, session, &[event]).await {
            tracing::warn!(%session, "title usage record was not appended: {err}");
        }
    }
    result?;
    let Some(title) = clean_title_output(&reply.text) else {
        return Ok(());
    };
    if token.is_cancelled() {
        return Err(STATUS_CANCELLED.into());
    }
    if let Some(meta) = session_metadata(host, session).await?
        && !has_chosen_title(meta.title.as_deref())
        && !token.is_cancelled()
    {
        append_events(host, session, &[Event::SessionTitled { session, title }]).await?;
    }
    Ok(())
}

#[cfg(test)]
async fn test_model_call(
    host: &CallContext<'_>,
    request: Packet<h::ModelCall, AttachmentData>,
    token: &CancellationToken,
    reply: &mut TitleReply,
) -> Result<(), CallError> {
    let clients = host.host();
    let response = tokio::select! {
        biased;
        () = token.cancelled() => return Err(STATUS_CANCELLED.into()),
        response = clients.call(hya_bus::dispatch::host::model_caller::COMPLETE, request) => response?,
    };
    reply.usage = response
        .message
        .usage
        .map(hya_bus::conversion::decode_usage);
    reply.text = match response.message.text_body {
        Some(reference) => std::str::from_utf8(&response.attachment(&reference)?.bytes)
            .map_err(|_| STATUS_INTERNAL)?
            .into(),
        None => response.message.text,
    };
    Ok(())
}

impl service::Handler<CallContext<'_>, AttachmentData> for SessionTitle {
    async fn start(
        &self,
        host: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Result<Packet<w::Empty, AttachmentData>, CallError> {
        let id = *self.observe.get().ok_or(STATUS_FAILED_PRECONDITION)?;
        let service = self.service.clone();
        let task = host
            .spawn_service(move |host| Box::pin(async move { service.observe(host, id).await }))?;
        *self
            .service
            .started
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(task);
        Ok(Packet::default())
    }

    async fn stop(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::StopRequest, AttachmentData>,
    ) -> Result<Packet<w::Empty, AttachmentData>, CallError> {
        let task = self
            .service
            .started
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(task) = task {
            task.stop().await?;
        }
        Ok(Packet::default())
    }

    async fn health(
        &self,
        _: &CallContext<'_>,
        _: Packet<b::ExportRef, AttachmentData>,
    ) -> Result<Packet<b::HealthResponse, AttachmentData>, CallError> {
        let healthy = self
            .service
            .started
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|task| !task.is_finished());
        Ok(Packet::new(b::HealthResponse {
            healthy,
            status: if healthy { "ready" } else { "stopped" }.into(),
            details: None,
        }))
    }

    async fn cancel_session(
        &self,
        _: &CallContext<'_>,
        request: Packet<b::ServiceSession, AttachmentData>,
    ) -> Result<Packet<b::CancelSessionResponse, AttachmentData>, CallError> {
        let session = parse_session(&request.message.session)?;
        let mut work = self.service.work();
        work.settled.insert(session);
        let signalled = if let Some(task) = work.pending.get(&session) {
            task.token.cancel();
            true
        } else {
            false
        };
        Ok(Packet::new(b::CancelSessionResponse { signalled }))
    }

    async fn wait_session_idle(
        &self,
        _: &CallContext<'_>,
        request: Packet<b::ServiceSession, AttachmentData>,
    ) -> Result<Packet<w::Empty, AttachmentData>, CallError> {
        let session = parse_session(&request.message.session)?;
        loop {
            let notified = self.service.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.service.work().pending.contains_key(&session) {
                return Ok(Packet::default());
            }
            notified.await;
        }
    }
}

fn parse_session(session: &str) -> Result<SessionId, CallError> {
    session
        .parse::<SessionId>()
        .map_err(|err| hya_bundle_native_v3::error(STATUS_INVALID_ARGUMENT, err.to_string()))
}

fn has_chosen_title(title: Option<&str>) -> bool {
    title.is_some_and(|title| !is_default_or_fallback_title(title))
}
