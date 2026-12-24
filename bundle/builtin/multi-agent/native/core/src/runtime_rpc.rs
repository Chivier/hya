//! ABI v3 reverse RPCs for supervisor work owned by the service executor.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::FutureExt;
use futures::stream::{FuturesUnordered, StreamExt};
use hya_bus::conversion::{decode_body, decode_projection, encode_event, json, model_ref};
use hya_bus::dispatch::host::{bundle_storage, session_store};
use hya_bus::status::*;
use hya_bus::wire::{self as w, host as h};
use hya_bus::{ActorClaim, Envelope, EventSeq, OwnerRunId, Projection, SessionId};
use hya_bus::{AttachmentData, CallContext, CallError, Method, Packet, ServiceTask, WireMessage};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::runtime_types::*;

type JobFuture<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
type Job = Box<dyn for<'a> FnOnce(&'a CallContext<'a>) -> JobFuture<'a> + Send>;

const RPC_SHARDS: usize = 16;
const RPC_SHARD_QUEUE_CAP: usize = 64;
const RPC_SHARD_MAX_INFLIGHT: usize = 64;
const RPC_SHARD_DRAIN_QUOTA: usize = 8;
const EVENT_BUS_CAPACITY: usize = 16_384;

/// Drive one bounded, fair RPC shard worker.
///
/// - Enforces a hard `max_inflight` cap on `FuturesUnordered` (disabling
///   receives while saturated so callers experience backpressure via the
///   bounded `mpsc::Receiver`).
/// - Caps per-iteration receives to `drain_quota` so bursts never starve
///   in-flight completions or caller cancellations.
/// - Strictly alternates priority between accepting new work and polling
///   in-flight futures when both are ready, while always prioritizing host
///   cancellation first.
async fn run_shard_loop<T, Fut>(
    cancel: &CancellationToken,
    mut jobs: mpsc::Receiver<T>,
    max_inflight: usize,
    drain_quota: usize,
    mut start: impl FnMut(T) -> Fut,
) where
    Fut: Future<Output = ()> + Unpin,
{
    let max_inflight = max_inflight.max(1);
    let drain_quota = drain_quota.max(1);
    let mut running = FuturesUnordered::<Fut>::new();
    let mut jobs_closed = false;
    let mut accept_next = true;

    let push_batch = |first: Option<T>,
                      jobs: &mut mpsc::Receiver<T>,
                      running: &mut FuturesUnordered<Fut>,
                      jobs_closed: &mut bool,
                      start: &mut dyn FnMut(T) -> Fut| {
        let Some(job) = first else {
            *jobs_closed = true;
            return;
        };
        running.push(start(job));
        let mut taken = 1;
        while taken < drain_quota && running.len() < max_inflight {
            match jobs.try_recv() {
                Ok(next) => {
                    running.push(start(next));
                    taken += 1;
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    *jobs_closed = true;
                    break;
                }
            }
        }
    };

    let drain_ready_completions = |running: &mut FuturesUnordered<Fut>| {
        let mut completed = 1;
        while completed < drain_quota && !cancel.is_cancelled() && !running.is_empty() {
            match running.next().now_or_never() {
                Some(Some(())) => completed += 1,
                Some(None) | None => break,
            }
        }
    };

    loop {
        if cancel.is_cancelled() {
            break;
        }
        let can_accept = !jobs_closed && running.len() < max_inflight;
        if !can_accept && running.is_empty() {
            break;
        }
        if can_accept && !running.is_empty() {
            if accept_next {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    first = jobs.recv() => {
                        push_batch(first, &mut jobs, &mut running, &mut jobs_closed, &mut start);
                        accept_next = false;
                    }
                    _ = running.next() => {
                        drain_ready_completions(&mut running);
                        accept_next = true;
                    }
                }
            } else {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    _ = running.next() => {
                        drain_ready_completions(&mut running);
                        accept_next = true;
                    }
                    first = jobs.recv() => {
                        push_batch(first, &mut jobs, &mut running, &mut jobs_closed, &mut start);
                        accept_next = false;
                    }
                }
            }
        } else if can_accept {
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                first = jobs.recv() => {
                    push_batch(first, &mut jobs, &mut running, &mut jobs_closed, &mut start);
                    accept_next = false;
                }
            }
        } else {
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                _ = running.next() => {
                    drain_ready_completions(&mut running);
                    accept_next = true;
                }
            }
        }
    }
}

pub(crate) struct ServiceTasks(Vec<ServiceTask>);

impl ServiceTasks {
    pub(crate) fn is_finished(&self) -> bool {
        self.0.iter().any(ServiceTask::is_finished)
    }

    pub(crate) async fn stop(self) -> Result<(), CallError> {
        let results = futures::future::join_all(self.0.into_iter().map(ServiceTask::stop)).await;
        for result in results {
            result?;
        }
        Ok(())
    }
}

pub(crate) struct Runtime {
    work: Vec<mpsc::Sender<Job>>,
    next_shard: AtomicUsize,
    encoding: w::Encoding,
    admissions: Admissions,
    events: broadcast::Sender<Envelope>,
}

impl Runtime {
    pub(crate) async fn start(
        context: &CallContext<'_>,
        end: u64,
        hooks: Arc<crate::MultiAgentHooks>,
    ) -> Result<(Arc<Self>, ServiceTasks), CallError> {
        let event_conduit = subscribe_events(context).await?;
        let (events, _) = broadcast::channel(EVENT_BUS_CAPACITY);
        let event_sender = events.clone();
        let mut tasks = Vec::with_capacity(RPC_SHARDS + 2);

        let event_hooks = hooks.clone();
        tasks.push(context.spawn_service(move |host| {
            Box::pin(async move {
                let mut id = event_conduit;
                loop {
                    let result = tokio::select! {
                        biased;
                        () = host.cancellation().cancelled() => return Ok(()),
                        result = pump_events(host, id, &event_sender, &event_hooks) => result,
                    };
                    match result {
                        Err(err) if matches!(err.code, STATUS_CLOSED | STATUS_DATA_LOSS) => {}
                        Err(err) => {
                            tracing::error!(%err, "supervisor event conduit stopped");
                            return Ok(());
                        }
                        Ok(()) => return Ok(()),
                    }
                    let resumed = tokio::select! {
                        biased;
                        () = host.cancellation().cancelled() => return Ok(()),
                        resumed = subscribe_events(host) => resumed,
                    };
                    match resumed {
                        Ok(conduit) => {
                            id = conduit;
                            event_hooks.event_gap();
                        }
                        Err(err) => {
                            tracing::error!(%err, "supervisor event conduit could not resume");
                            return Ok(());
                        }
                    }
                }
            })
        })?);

        tasks.push(context.spawn_service(move |host| {
            Box::pin(async move {
                tokio::select! {
                    biased;
                    () = host.cancellation().cancelled() => {}
                    result = pump_session_end(host, end, hooks) => {
                        if let Err(err) = result {
                            tracing::error!(%err, "session-end conduit stopped");
                        }
                    }
                }
                Ok(())
            })
        })?);

        let mut work = Vec::with_capacity(RPC_SHARDS);
        for _ in 0..RPC_SHARDS {
            let (tx, jobs) = mpsc::channel::<Job>(RPC_SHARD_QUEUE_CAP);
            work.push(tx);
            tasks.push(context.spawn_service(move |host| {
                Box::pin(async move {
                    run_shard_loop(
                        host.cancellation(),
                        jobs,
                        RPC_SHARD_MAX_INFLIGHT,
                        RPC_SHARD_DRAIN_QUOTA,
                        |job| job(host),
                    )
                    .await;
                    Ok(())
                })
            })?);
        }

        Ok((
            Arc::new(Self {
                work,
                next_shard: AtomicUsize::new(0),
                encoding: context.encoding(),
                admissions: Arc::default(),
                events,
            }),
            ServiceTasks(tasks),
        ))
    }

    pub(crate) async fn call<I: WireMessage + 'static, O: WireMessage + 'static>(
        &self,
        method: Method<I, O>,
        packet: Packet<I, AttachmentData>,
    ) -> Result<Packet<O, AttachmentData>, HostError> {
        self.with_host(move |host| Box::pin(async move { host.host().call(method, packet).await }))
            .await
    }

    async fn with_host<T, F>(&self, run: F) -> Result<T, HostError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(
                &'a CallContext<'a>,
            )
                -> Pin<Box<dyn Future<Output = Result<T, CallError>> + Send + 'a>>
            + Send
            + 'static,
    {
        let (mut reply, answer) = oneshot::channel::<Result<T, CallError>>();
        let job: Job = Box::new(move |host| {
            Box::pin(async move {
                if reply.is_closed() {
                    return;
                }
                let result = tokio::select! {
                    biased;
                    () = reply.closed() => return,
                    result = run(host) => result,
                };
                let _ = reply.send(result);
            })
        });
        let start = self.next_shard.fetch_add(1, Ordering::Relaxed) % self.work.len();
        let mut pending = Some(job);
        for offset in 0..self.work.len() {
            let Some(next) = pending.take() else {
                break;
            };
            let idx = (start + offset) % self.work.len();
            match self.work[idx].try_send(next) {
                Ok(()) => break,
                Err(mpsc::error::TrySendError::Full(returned)) => {
                    pending = Some(returned);
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    return Err(HostError::Cancelled);
                }
            }
        }
        if let Some(job) = pending {
            self.work[start]
                .send(job)
                .await
                .map_err(|_| HostError::Cancelled)?;
        }
        answer
            .await
            .map_err(|_| HostError::Cancelled)?
            .map_err(HostError::from)
    }
}

impl From<CallError> for HostError {
    fn from(err: CallError) -> Self {
        let message = |prefix| {
            err.message
                .strip_prefix(prefix)
                .unwrap_or(&err.message)
                .to_owned()
        };
        match err.code {
            STATUS_NOT_FOUND => Self::NotFound(message("not found: ")),
            STATUS_ABORTED => Self::Conflict(message("conflict: ")),
            STATUS_FAILED_PRECONDITION
                if err.message.starts_with("stale claim: ")
                    || err.message == "stale session fence" =>
            {
                Self::StaleClaim(message("stale claim: "))
            }
            STATUS_INVALID_ARGUMENT => Self::InvalidInput(message("invalid input: ")),
            STATUS_PERMISSION_DENIED => Self::PermissionDenied(message("permission denied: ")),
            STATUS_CANCELLED => Self::Cancelled,
            STATUS_UNAVAILABLE | STATUS_RESOURCE_EXHAUSTED => {
                Self::Unavailable(message("unavailable: "))
            }
            STATUS_INTERNAL if err.message.starts_with("storage error: ") => {
                Self::Storage(message("storage error: "))
            }
            STATUS_INTERNAL => Self::Internal(message("internal host error: ")),
            _ => Self::Internal(err.to_string()),
        }
    }
}

pub(crate) fn parse<T>(value: &str) -> Result<T, HostError>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    value
        .parse()
        .map_err(|err| HostError::InvalidInput(format!("invalid identifier {value}: {err}")))
}

fn fence(claim: ActorClaim) -> w::SessionFence {
    w::SessionFence {
        session: claim.actor_id.to_string(),
        holder_bundle: crate::model::BUNDLE_ID.into(),
        actor: claim.actor_id.to_string(),
        epoch: claim.epoch.get(),
        owner_run_id: claim.owner_run_id.as_uuid().to_string(),
        expires_at_millis: None,
    }
}

fn session_ref(session: SessionId) -> Packet<w::SessionRef, AttachmentData> {
    Packet::new(w::SessionRef {
        session: session.to_string(),
    })
}

fn required<T>(value: Option<T>, field: &str) -> Result<T, HostError> {
    value.ok_or_else(|| HostError::Internal(format!("missing {field} in host response")))
}

fn encode_claim<M>(
    packet: &mut Packet<M, AttachmentData>,
    value: BundleClaimRequest,
) -> Result<h::ClaimRequest, HostError> {
    Ok(h::ClaimRequest {
        bundle: value.bundle,
        resource_key: value.resource_key,
        owner_id: value.owner_id,
        ttl_millis: value.ttl_millis,
        metadata: Some(json(packet, &value.metadata)?),
    })
}

fn encode_lease<M>(
    packet: &mut Packet<M, AttachmentData>,
    value: &BundleClaimLease,
) -> Result<h::ClaimLease, HostError> {
    Ok(h::ClaimLease {
        bundle: value.bundle.clone(),
        resource_key: value.resource_key.clone(),
        owner_id: value.owner_id.clone(),
        epoch: value.epoch,
        expires_at_millis: value.expires_at_millis,
        metadata: Some(json(packet, &value.metadata)?),
    })
}

fn decode_lease<M>(
    packet: &Packet<M, AttachmentData>,
    value: &h::ClaimLease,
) -> Result<BundleClaimLease, HostError> {
    Ok(BundleClaimLease {
        bundle: value.bundle.clone(),
        resource_key: value.resource_key.clone(),
        owner_id: value.owner_id.clone(),
        epoch: value.epoch,
        expires_at_millis: value.expires_at_millis,
        metadata: decode_body(packet, &value.metadata)?.unwrap_or(Value::Null),
    })
}

#[async_trait]
impl HostSessionStore for Runtime {
    async fn session_exists(&self, session: SessionId) -> Result<bool, HostError> {
        Ok(self
            .call(session_store::SESSION_EXISTS, session_ref(session))
            .await?
            .message
            .exists)
    }

    async fn read_projection(&self, session: SessionId) -> Result<Arc<Projection>, HostError> {
        let mut request = h::ReadProjectionRequest {
            session: session.to_string(),
            field_mask: Some(w::FieldMask {
                paths: ["session", "extensions", "messages"]
                    .map(str::to_owned)
                    .into(),
            }),
            ..Default::default()
        };
        let mut state: Option<Projection> = None;
        loop {
            let mut reply = self
                .call(session_store::READ_PROJECTION, Packet::new(request.clone()))
                .await?;
            let view = required(reply.message.projection.take(), "projection")?;
            let next = view.next_cursor.clone();
            let mut page = decode_projection(&reply, view, self.encoding)?;
            match &mut state {
                Some(result) => result.session.messages.append(&mut page.session.messages),
                None => state = Some(page),
            }
            if next.is_empty() {
                return state
                    .map(Arc::new)
                    .ok_or_else(|| HostError::Internal("missing projection page".into()));
            }
            request.page = Some(w::Page {
                cursor: next,
                limit: 0,
            });
        }
    }

    async fn read_session_header(&self, session: SessionId) -> Result<Arc<Projection>, HostError> {
        let mut reply = self
            .call(
                session_store::READ_PROJECTION,
                Packet::new(h::ReadProjectionRequest {
                    session: session.to_string(),
                    field_mask: Some(w::FieldMask {
                        paths: ["session", "last_seq"].map(str::to_owned).into(),
                    }),
                    ..Default::default()
                }),
            )
            .await?;
        let view = required(reply.message.projection.take(), "projection")?;
        Ok(Arc::new(decode_projection(&reply, view, self.encoding)?))
    }

    async fn read_extension_state(
        &self,
        session: SessionId,
        bundle: &str,
    ) -> Result<Option<Value>, HostError> {
        self.read_extension_state_with_seq(session, bundle)
            .await
            .map(|(value, _)| value)
    }

    async fn read_extension_state_with_seq(
        &self,
        session: SessionId,
        bundle: &str,
    ) -> Result<(Option<Value>, EventSeq), HostError> {
        let reply = self
            .call(
                session_store::READ_EXTENSION_STATE,
                Packet::new(h::ReadExtensionStateRequest {
                    session: session.to_string(),
                    bundle: bundle.into(),
                    field_mask: None,
                }),
            )
            .await?;
        let seq = EventSeq(reply.message.revision);
        Ok((decode_body(&reply, &reply.message.value)?, seq))
    }

    async fn session_metadata(
        &self,
        session: SessionId,
    ) -> Result<Option<SessionSummaryMeta>, HostError> {
        let reply = self
            .call(session_store::SESSION_METADATA, session_ref(session))
            .await?;
        reply
            .message
            .metadata
            .as_ref()
            .map(|row| {
                Ok(SessionSummaryMeta {
                    session: parse(&row.session)?,
                    parent: row.parent.as_deref().map(parse).transpose()?,
                    agent: row.agent.clone().map(Into::into),
                    model: row.model.as_ref().map(model_ref),
                    workdir: row
                        .workdir
                        .as_ref()
                        .map(|raw| String::from_utf8_lossy(raw).into_owned()),
                    title: row.title.clone(),
                    project: row.project.as_deref().map(parse).transpose()?,
                    archived: row.archived,
                    metadata: decode_body(&reply, &row.metadata)?.unwrap_or(Value::Null),
                    event_count: row.event_count,
                })
            })
            .transpose()
    }

    async fn runtime_owner_id(&self) -> Result<Option<OwnerRunId>, HostError> {
        let reply = self
            .call(session_store::RUNTIME_OWNER_ID, Packet::default())
            .await?;
        reply
            .message
            .owner_run_id
            .map(|raw| {
                serde_json::from_value(Value::String(raw))
                    .map_err(|err| HostError::Storage(err.to_string()))
            })
            .transpose()
    }

    async fn append_batch(&self, batch: AppendBatch) -> Result<AppendedBatch, HostError> {
        let mut packet = Packet::new(h::AppendBatchRequest {
            fence: batch.fence.map(fence),
            expect: batch
                .expect
                .into_iter()
                .map(|(session, seq)| h::ExpectedSequence {
                    session: session.to_string(),
                    seq: seq.0,
                })
                .collect(),
            ..Default::default()
        });
        let mut grants = batch.prepared;
        for (session, event) in batch.events {
            let capability = grants
                .iter()
                .position(|(target, offered, _)| *target == session && *offered == event)
                .map(|index| grants.remove(index).2);
            let event = encode_event(&mut packet, &event)?;
            packet.message.events.push(h::EventWrite {
                session: session.to_string(),
                event: Some(event),
                capability,
            });
        }
        if !grants.is_empty() {
            return Err(HostError::Internal(
                "prepared event missing from batch".into(),
            ));
        }
        for claim in batch.acquire {
            let claim = encode_claim(&mut packet, claim)?;
            packet.message.acquire.push(claim);
        }
        for lease in &batch.release {
            let lease = encode_lease(&mut packet, lease)?;
            packet.message.release.push(lease);
        }
        let mut reply = self.call(session_store::APPEND_BATCH, packet).await?;
        let envelopes = std::mem::take(&mut reply.message.envelopes)
            .into_iter()
            .map(|row| hya_bus::conversion::decode_envelope(&reply, row).map_err(HostError::from))
            .collect::<Result<Vec<Envelope>, _>>()?;
        let acquired = reply
            .message
            .acquired
            .iter()
            .map(|row| decode_lease(&reply, row))
            .collect::<Result<_, _>>()?;
        Ok(AppendedBatch {
            envelopes,
            acquired,
        })
    }
}

fn state_key(bundle: &str, scope: &str, key: &str) -> h::StateKey {
    h::StateKey {
        bundle: bundle.into(),
        scope: scope.into(),
        key: key.into(),
    }
}

fn decode_state<M>(
    reply: &Packet<M, AttachmentData>,
    row: &h::StateEntry,
) -> Result<BundleStateEntry, HostError> {
    let key = required(row.key.as_ref(), "state key")?;
    Ok(BundleStateEntry {
        bundle: key.bundle.clone(),
        scope: key.scope.clone(),
        key: key.key.clone(),
        value: decode_body(reply, &row.value)?.unwrap_or(Value::Null),
        version: row.version,
        updated_at_millis: row.updated_at_millis,
    })
}

fn transient_key(bundle: &str, session: SessionId, key: &str) -> h::TransientStateKey {
    h::TransientStateKey {
        bundle: bundle.into(),
        session: session.to_string(),
        key: key.into(),
    }
}

#[async_trait]
impl HostBundleStorage for Runtime {
    async fn get_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
    ) -> Result<Option<Value>, HostError> {
        let reply = self
            .call(
                bundle_storage::GET_TRANSIENT_STATE,
                Packet::new(transient_key(bundle, session, key)),
            )
            .await?;
        Ok(decode_body(&reply, &reply.message.value)?)
    }

    async fn set_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
        value: Option<Value>,
    ) -> Result<(), HostError> {
        let mut request = Packet::new(h::SetTransientStateRequest {
            key: Some(transient_key(bundle, session, key)),
            value: None,
        });
        request.message.value = value.map(|value| json(&mut request, &value)).transpose()?;
        self.call(bundle_storage::SET_TRANSIENT_STATE, request)
            .await?;
        Ok(())
    }

    async fn get_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
    ) -> Result<Option<BundleStateEntry>, HostError> {
        let reply = self
            .call(
                bundle_storage::GET_STATE,
                Packet::new(state_key(bundle, scope, key)),
            )
            .await?;
        reply
            .message
            .entry
            .as_ref()
            .map(|row| decode_state(&reply, row))
            .transpose()
    }

    async fn put_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
        value: Value,
        expected_version: Option<u64>,
    ) -> Result<BundleStateEntry, HostError> {
        let mut request = Packet::new(h::PutStateRequest {
            key: Some(state_key(bundle, scope, key)),
            value: None,
            expected_version,
        });
        request.message.value = Some(json(&mut request, &value)?);
        let reply = self.call(bundle_storage::PUT_STATE, request).await?;
        decode_state(
            &reply,
            required(reply.message.entry.as_ref(), "state entry")?,
        )
    }

    async fn acquire_claim(
        &self,
        claim: BundleClaimRequest,
    ) -> Result<BundleClaimLease, HostError> {
        let mut request = Packet::default();
        request.message = encode_claim(&mut request, claim)?;
        let reply = self.call(bundle_storage::ACQUIRE_CLAIM, request).await?;
        decode_lease(&reply, &reply.message)
    }

    async fn renew_claim(
        &self,
        lease: &BundleClaimLease,
        ttl_millis: u64,
    ) -> Result<BundleClaimLease, HostError> {
        let mut request = Packet::new(h::RenewClaimRequest {
            lease: None,
            ttl_millis,
        });
        request.message.lease = Some(encode_lease(&mut request, lease)?);
        let reply = self.call(bundle_storage::RENEW_CLAIM, request).await?;
        decode_lease(&reply, &reply.message)
    }

    async fn release_claim(&self, lease: &BundleClaimLease) -> Result<(), HostError> {
        let mut request = Packet::default();
        request.message = encode_lease(&mut request, lease)?;
        self.call(bundle_storage::RELEASE_CLAIM, request).await?;
        Ok(())
    }

    async fn read_claim(
        &self,
        bundle: &str,
        resource_key: &str,
    ) -> Result<Option<BundleClaimLease>, HostError> {
        let reply = self
            .call(
                bundle_storage::READ_CLAIM,
                Packet::new(h::ReadClaimRequest {
                    bundle: bundle.into(),
                    resource_key: resource_key.into(),
                }),
            )
            .await?;
        reply
            .message
            .lease
            .as_ref()
            .map(|row| decode_lease(&reply, row))
            .transpose()
    }

    async fn list_claims(&self, bundle: &str) -> Result<Vec<BundleClaimLease>, HostError> {
        let mut page = w::Page {
            cursor: Vec::new(),
            limit: 128,
        };
        let mut result = Vec::new();
        loop {
            let reply = self
                .call(
                    bundle_storage::LIST_CLAIMS,
                    Packet::new(h::ListClaimsRequest {
                        bundle: bundle.into(),
                        page: Some(page.clone()),
                    }),
                )
                .await?;
            for row in &reply.message.leases {
                result.push(decode_lease(&reply, row)?);
            }
            page.cursor = reply.message.next_cursor;
            if page.cursor.is_empty() {
                return Ok(result);
            }
        }
    }
}

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use hya_bus::conversion::{
    decode_agent, decode_cause, decode_finish, decode_usage, encode_message, model,
};
use hya_bus::dispatch::host::{catalog_reader, event_bus, model_caller, turn_runner};
use hya_bus::{ActorEpoch, AgentName, MessageId, ModelRef, bus};
use hya_bus_transport::decode_message;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

pub(crate) const ADMISSION_HANDLE: u64 = 10;

type Admissions = Arc<Mutex<HashMap<SessionId, (Option<ActorClaim>, Arc<dyn TurnAdmission>)>>>;

pub(crate) fn actor_claim(value: &w::SessionFence) -> Result<ActorClaim, HostError> {
    Ok(ActorClaim {
        actor_id: parse(&value.session)?,
        epoch: ActorEpoch::from_storage(value.epoch),
        owner_run_id: serde_json::from_value(Value::String(value.owner_run_id.clone()))
            .map_err(|err| HostError::InvalidInput(err.to_string()))?,
    })
}

impl Runtime {
    pub(crate) async fn admit(
        &self,
        session: SessionId,
        claim: Option<&w::SessionFence>,
    ) -> Result<Option<MessageId>, HostError> {
        let claim = claim.map(actor_claim).transpose()?;
        let callback = crate::supervisor::lock(&self.admissions)
            .get(&session)
            .filter(|(expected, _)| claim == *expected)
            .map(|(_, cb)| cb.clone())
            .ok_or_else(|| {
                HostError::StaleClaim("no pending turn admission for this fence".into())
            })?;
        callback.admit().await
    }
}

struct AdmissionGuard<'a> {
    pending: &'a Admissions,
    session: SessionId,
}

impl Drop for AdmissionGuard<'_> {
    fn drop(&mut self) {
        crate::supervisor::lock(self.pending).remove(&self.session);
    }
}

fn route_outcome(value: &h::RouteOutcome) -> Result<TurnRouteOutcome, HostError> {
    use TurnRouteFailureClass as D;
    use h::RouteFailureClass as F;
    Ok(TurnRouteOutcome {
        step: value.step,
        candidate_index: value.candidate_index,
        model: model_ref(required(value.model.as_ref(), "route outcome model")?),
        reasoning: value.reasoning.clone(),
        failure_class: match value.failure_class() {
            F::None => D::None,
            F::Transport => D::Transport,
            F::RateLimited => D::RateLimited,
            F::Server => D::Server,
            F::UnknownModel => D::UnknownModel,
            F::Auth => D::Auth,
            F::Incompatible => D::Incompatible,
            F::Http => D::Http,
            F::Decode => D::Decode,
            F::Internal => D::Internal,
            F::Aborted => D::Aborted,
            F::Cancelled => D::Cancelled,
            F::Unspecified => {
                return Err(HostError::Internal(
                    "missing model route failure class".into(),
                ));
            }
        },
    })
}

fn text<M>(
    reply: &Packet<M, AttachmentData>,
    body: Option<&w::AttachmentRef>,
    inline: &str,
) -> Result<String, HostError> {
    match body {
        Some(reference) => String::from_utf8(reply.attachment(reference)?.bytes.clone())
            .map_err(|err| HostError::Internal(err.to_string())),
        None => Ok(inline.to_owned()),
    }
}

#[async_trait]
impl HostTurnRunner for Runtime {
    async fn run_turn_with_admission(
        &self,
        request: TurnStartRequest,
        admission: Arc<dyn TurnAdmission>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        let claim = request.actor_claim;
        let session = request.session;
        {
            let mut pending = crate::supervisor::lock(&self.admissions);
            let std::collections::hash_map::Entry::Vacant(entry) = pending.entry(session) else {
                return Err(HostError::Conflict(
                    "a turn admission is already pending".into(),
                ));
            };
            entry.insert((claim, admission));
        }
        let _guard = AdmissionGuard {
            pending: &self.admissions,
            session,
        };
        let start = match request.start {
            TurnStart::Always => h::TurnStart::Always,
            TurnStart::IfIdle => h::TurnStart::IfIdle,
        };
        let mut packet = Packet::new(h::RunTurnWithAdmissionRequest {
            admission_handle: ADMISSION_HANDLE,
            turn: None,
        });
        let metadata = request
            .metadata
            .map(|value| json(&mut packet, &value))
            .transpose()?;
        packet.message.turn = Some(h::TurnStartInput {
            session: request.session.to_string(),
            prompt: request.prompt,
            agent: request.agent.map(|name| name.to_string()),
            model: request.model.as_ref().map(model),
            system_override: request.system_override,
            metadata,
            actor_claim: claim.map(fence),
            guidance: request.guidance,
            route: request.route.map(|route| h::ResolvedModelRoute {
                candidates: route
                    .candidates
                    .into_iter()
                    .map(|candidate| h::ModelRouteEntry {
                        model: Some(model(&candidate.model)),
                        reasoning: Some(candidate.reasoning),
                    })
                    .collect(),
                selected_index: route.selected_index as u64,
            }),
            start: start as i32,
        });
        let reply = tokio::select! {
            biased;
            result = self.call(turn_runner::RUN_TURN_WITH_ADMISSION, packet) => result?,
            () = cancel.cancelled() => return Err(HostError::Cancelled),
        };
        let value = &reply.message;
        Ok(TurnOutcome {
            session: parse(&value.session)?,
            message_id: value.message_id.as_deref().map(parse).transpose()?,
            finish_reason: (value.finish_reason != 0)
                .then(|| decode_finish(value.finish_reason))
                .transpose()?,
            output_text: text(&reply, value.output_body.as_ref(), &value.output_text)?,
            error: value.error.clone(),
            route_outcomes: value
                .route_outcomes
                .iter()
                .map(route_outcome)
                .collect::<Result<_, _>>()?,
        })
    }

    async fn stop_fenced_sidecar(&self, claim: ActorClaim) -> Result<(), HostError> {
        self.call(turn_runner::STOP_FENCED_SIDECAR, Packet::new(fence(claim)))
            .await?;
        Ok(())
    }

    async fn cancel_turn(
        &self,
        session: SessionId,
        reason: Option<String>,
    ) -> Result<bool, HostError> {
        let reply = self
            .call(
                turn_runner::CANCEL_TURN,
                Packet::new(h::CancelTurnRequest {
                    session: session.to_string(),
                    reason,
                    turn_id: None,
                }),
            )
            .await?;
        Ok(reply.message.signalled)
    }

    async fn turn_status(&self, session: SessionId) -> Result<TurnStatus, HostError> {
        let status = self
            .call(turn_runner::TURN_STATUS, session_ref(session))
            .await?
            .message;
        Ok(match status.state() {
            h::TurnState::Idle => TurnStatus::Idle,
            h::TurnState::Running => TurnStatus::Running,
            h::TurnState::Completed => TurnStatus::Completed,
            h::TurnState::Cancelled => TurnStatus::Cancelled,
            h::TurnState::Failed => TurnStatus::Failed(status.diagnostic.unwrap_or_default()),
            h::TurnState::Unspecified => {
                return Err(HostError::Internal("missing turn status".into()));
            }
        })
    }

    async fn user_text(&self, session: SessionId, input: String) -> Result<String, HostError> {
        let reply = self
            .call(
                turn_runner::USER_TEXT,
                Packet::new(h::UserTextRequest {
                    session: session.to_string(),
                    text: input,
                }),
            )
            .await?;
        text(
            &reply,
            reply.message.text_body.as_ref(),
            &reply.message.text,
        )
    }

    async fn drain_cause(&self) -> Result<Option<hya_bus::FinishCause>, HostError> {
        let reply = self
            .call(turn_runner::DRAIN_CAUSE, Packet::default())
            .await?;
        Ok(reply.message.cause.map(decode_cause).transpose()?)
    }
}

#[async_trait]
impl HostModelCaller for Runtime {
    async fn complete(
        &self,
        input: ModelCallRequest,
        cancel: CancellationToken,
    ) -> Result<ModelCallResponse, HostError> {
        let mut packet = Packet::new(h::ModelCall {
            model: input.model.as_ref().map(model),
            system: input.system,
            temperature: input.temperature,
            max_tokens: input.max_tokens,
            reasoning_effort: input.reasoning_effort,
            purpose: input.purpose.map_or(0, hya_bus::conversion::purpose),
            ..Default::default()
        });
        for message in &input.messages {
            let message = encode_message(&mut packet, message)?;
            packet.message.messages.push(message);
        }
        packet.message.json_schema = input
            .json_schema
            .as_ref()
            .map(|schema| json(&mut packet, schema))
            .transpose()?;
        let reply = tokio::select! {
            result = self.call(model_caller::COMPLETE, packet) => result?,
            () = cancel.cancelled() => return Err(HostError::Cancelled),
        };
        let value = &reply.message;
        Ok(ModelCallResponse {
            model: model_ref(required(value.model.as_ref(), "completion model")?),
            text: text(&reply, value.text_body.as_ref(), &value.text)?,
            reasoning: value.reasoning.clone(),
            tool_calls: Vec::new(), // Handoff prompts never submit tool schemas.
            finish_reason: decode_finish(value.finish_reason)?,
            usage: value.usage.map(decode_usage),
        })
    }

    async fn model_catalog(&self) -> Result<ModelCatalogSnapshot, HostError> {
        let mut catalog = ModelCatalogSnapshot {
            default_model: ModelRef::new(""),
            providers: Vec::new(),
            models: Vec::new(),
            categories: BTreeMap::new(),
        };
        let mut page = w::Page {
            cursor: Vec::new(),
            limit: 128,
        };
        loop {
            let reply = self
                .call(
                    model_caller::MODEL_CATALOG,
                    Packet::new(h::ModelCatalogRequest {
                        page: Some(page.clone()),
                        field_mask: None,
                    }),
                )
                .await?
                .message;
            if let Some(default) = &reply.default_model {
                catalog.default_model = model_ref(default);
            }
            catalog.providers.extend(reply.providers);
            for entry in reply.models {
                let model = required(entry.model, "catalog model")?;
                catalog.models.push(ModelCatalogEntry {
                    provider_id: model.provider,
                    model_id: model.model,
                    servable: entry.servable,
                    reasoning_variants: entry.reasoning_variants,
                });
            }
            for category in reply.categories {
                catalog
                    .categories
                    .entry(category.category)
                    .or_default()
                    .extend(category.candidates.iter().map(model_ref));
            }
            page.cursor = reply.next_cursor;
            if page.cursor.is_empty() {
                return Ok(catalog);
            }
        }
    }
}

#[async_trait]
impl HostCatalogReader for Runtime {
    async fn get_agent(
        &self,
        name: &AgentName,
        session: Option<SessionId>,
    ) -> Result<Option<hya_bus::bundle::PreparedAgent>, HostError> {
        let reply = self
            .call(
                catalog_reader::GET_AGENT,
                Packet::new(h::GetAgentRequest {
                    name: name.to_string(),
                    session: session.map(|id| id.to_string()),
                    field_mask: None,
                }),
            )
            .await?;
        Ok(reply.message.agent.map(decode_agent).transpose()?)
    }

    async fn bundle_config(&self, bundle: &str) -> Result<Value, HostError> {
        let reply = self
            .call(
                catalog_reader::BUNDLE_CONFIG,
                Packet::new(h::BundleConfigRequest {
                    bundle: bundle.into(),
                    field_mask: None,
                }),
            )
            .await?;
        Ok(decode_body(&reply, &reply.message.config)?.unwrap_or(Value::Null))
    }

    async fn agent_call_options(
        &self,
        session: SessionId,
        agent: &AgentName,
    ) -> Result<Option<AgentCallOptions>, HostError> {
        let result = self
            .call(
                catalog_reader::AGENT_CALL_OPTIONS,
                Packet::new(h::AgentCallOptionsRequest {
                    session: session.to_string(),
                    agent: agent.to_string(),
                }),
            )
            .await;
        let reply = match result {
            Ok(packet) => packet.message,
            Err(HostError::NotFound(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(Some(AgentCallOptions {
            system: reply.system,
            model: reply.model.as_ref().map(model_ref),
            reasoning: reply.reasoning,
        }))
    }

    async fn authorize_agent_run(
        &self,
        session: SessionId,
        caller: &AgentName,
        agent: &AgentName,
    ) -> Result<(), HostError> {
        self.call(
            catalog_reader::AUTHORIZE_AGENT_RUN,
            Packet::new(h::AuthorizeAgentRunRequest {
                session: session.to_string(),
                caller: caller.to_string(),
                agent: agent.to_string(),
            }),
        )
        .await?;
        Ok(())
    }
}

pub(crate) fn http_method(method: hya_bus::bundle::ApiMethod) -> i32 {
    use hya_bus::bundle::ApiMethod as M;
    let method = match method {
        M::Get => w::HttpMethod::Get,
        M::Post => w::HttpMethod::Post,
        M::Put => w::HttpMethod::Put,
        M::Patch => w::HttpMethod::Patch,
        M::Delete => w::HttpMethod::Delete,
    };
    method as i32
}

fn logical_api_point(target: &str) -> String {
    if target.starts_with("hya.api/") {
        target.to_owned()
    } else {
        let service = target.rsplit_once('/').map_or(target, |(_, name)| name);
        format!("hya.api/{service}")
    }
}

fn logical_hook_point(point: &str) -> String {
    if point.starts_with("hya.hook/") {
        point.to_owned()
    } else {
        format!("hya.hook/{point}")
    }
}

fn http_method_name(method: hya_bus::bundle::ApiMethod) -> &'static str {
    use hya_bus::bundle::ApiMethod as M;
    match method {
        M::Get => "GET",
        M::Post => "POST",
        M::Put => "PUT",
        M::Patch => "PATCH",
        M::Delete => "DELETE",
    }
}

#[derive(serde::Deserialize)]
struct BusApiPayload {
    status: u16,
    #[serde(default)]
    body: Value,
}

#[derive(serde::Deserialize)]
struct BusHookPayload {
    #[serde(default)]
    output: Option<Value>,
}

#[async_trait]
impl HostExtensionRegistry for Runtime {
    async fn has_bundle(&self, bundle: &str) -> Result<bool, HostError> {
        let point = logical_api_point(bundle);
        self.with_host(move |host| {
            Box::pin(async move {
                match bus::discover_point(host, &point, None).await {
                    Ok(discovery) => Ok(!discovery.matches().is_empty()),
                    Err(err) if err.code == STATUS_NOT_FOUND => Ok(false),
                    Err(err) => Err(err),
                }
            })
        })
        .await
    }

    async fn invoke_bundle_api(
        &self,
        request: BundleApiInvocation,
    ) -> Result<BundleApiResult, HostError> {
        let point = logical_api_point(&request.bundle);
        let payload = serde_json::to_vec(&serde_json::json!({
            "method": http_method_name(request.method),
            "path": request.path,
            "session": request.session.map(|id| id.to_string()),
            "query": request.query,
            "body": request.body,
        }))
        .map_err(|err| HostError::Internal(err.to_string()))?;
        let reply = self
            .with_host(move |host| {
                Box::pin(async move { bus::invoke_point(host, &point, payload).await })
            })
            .await?;
        let parsed: BusApiPayload = serde_json::from_slice(&reply.payload)
            .map_err(|err| HostError::Internal(err.to_string()))?;
        let mut prepared = Vec::with_capacity(reply.prepared_events.len());
        for grant in reply.prepared_events {
            let session = parse(&grant.session)?;
            prepared.push((session, grant.event, grant.capability));
        }
        Ok(BundleApiResult {
            status: parsed.status,
            body: parsed.body,
            prepared,
        })
    }

    async fn has_hook(&self, _session: Option<SessionId>, point: &str) -> Result<bool, HostError> {
        let mount_point = logical_hook_point(point);
        self.with_host(move |host| {
            Box::pin(async move {
                match bus::discover_point(host, &mount_point, None).await {
                    Ok(discovery) => Ok(!discovery.matches().is_empty()),
                    Err(err) if err.code == STATUS_NOT_FOUND => Ok(false),
                    Err(err) => Err(err),
                }
            })
        })
        .await
    }

    async fn invoke_hook(
        &self,
        session: Option<SessionId>,
        point: &str,
        input: Value,
    ) -> Result<Option<Value>, HostError> {
        let mount_point = logical_hook_point(point);
        let payload = serde_json::to_vec(&serde_json::json!({
            "session": session.map(|id| id.to_string()),
            "input": input,
        }))
        .map_err(|err| HostError::Internal(err.to_string()))?;
        let reply = self
            .with_host(move |host| {
                Box::pin(async move {
                    match bus::invoke_point(host, &mount_point, payload).await {
                        Ok(reply) => Ok(Some(reply)),
                        Err(err) if err.code == STATUS_NOT_FOUND => Ok(None),
                        Err(err) => Err(err),
                    }
                })
            })
            .await?;
        let Some(reply) = reply else {
            return Ok(None);
        };
        if reply.payload.is_empty() {
            return Ok(None);
        }
        let parsed: BusHookPayload = serde_json::from_slice(&reply.payload)
            .map_err(|err| HostError::Internal(err.to_string()))?;
        Ok(parsed.output)
    }
}

#[async_trait]
impl HostEventBus for Runtime {
    async fn subscribe(&self) -> Result<broadcast::Receiver<Envelope>, HostError> {
        Ok(self.events.subscribe())
    }

    async fn publish_extension(
        &self,
        session: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
    ) -> Result<(), HostError> {
        let mut packet = Packet::new(h::PublishExtensionRequest {
            session: session.to_string(),
            bundle: bundle.into(),
            kind: kind.into(),
            payload: None,
        });
        packet.message.payload = Some(json(&mut packet, &payload)?);
        self.call(event_bus::PUBLISH_EXTENSION, packet).await?;
        Ok(())
    }
}

impl HostRuntime for Runtime {
    fn session_store(&self) -> &dyn HostSessionStore {
        self
    }
    fn bundle_storage(&self) -> &dyn HostBundleStorage {
        self
    }
    fn turn_runner(&self) -> &dyn HostTurnRunner {
        self
    }
    fn model_caller(&self) -> &dyn HostModelCaller {
        self
    }
    fn event_bus(&self) -> &dyn HostEventBus {
        self
    }
    fn catalog_reader(&self) -> &dyn HostCatalogReader {
        self
    }
    fn extension_registry(&self) -> &dyn HostExtensionRegistry {
        self
    }
}

async fn subscribe_events(host: &CallContext<'_>) -> Result<u64, CallError> {
    Ok(host
        .host()
        .call(
            event_bus::SUBSCRIBE,
            Packet::new(h::SubscribeRequest {
                filter: Some(w::stream::EventFilter {
                    event_kinds: ["extension", "message_finished", "error"]
                        .map(str::to_owned)
                        .into(),
                    ..Default::default()
                }),
                delivery_class: w::DeliveryClass::LosslessOrdered as i32,
                ..Default::default()
            }),
        )
        .await?
        .message
        .conduit
        .ok_or(STATUS_INTERNAL)?
        .id)
}

async fn pump_events(
    host: &CallContext<'_>,
    id: u64,
    events: &broadcast::Sender<Envelope>,
    hooks: &crate::MultiAgentHooks,
) -> Result<(), CallError> {
    use hya_bus::conversion::decode_envelope;
    let conduit = host.conduit(id)?;
    let result = async {
        loop {
            let records = conduit.read(0, 64).await?;
            for record in records {
                let record: w::stream::ObserverRecord =
                    decode_message(&record.payload, host.encoding() as u32)?;
                let event = record
                    .event
                    .and_then(|event| event.envelope)
                    .ok_or(STATUS_DATA_LOSS)?;
                let packet = Packet {
                    message: w::Empty {},
                    attachments: record
                        .attachments
                        .into_iter()
                        .map(|item| AttachmentData {
                            media: item.media,
                            bytes: item.data,
                        })
                        .collect(),
                };
                let event = decode_envelope(&packet, event)?;
                hooks.on_event(&event);
                let _ = events.send(event);
            }
        }
    }
    .await;
    let _ = conduit.close();
    result
}

async fn pump_session_end(
    host: &CallContext<'_>,
    id: u64,
    hooks: Arc<crate::MultiAgentHooks>,
) -> Result<(), CallError> {
    let conduit = host.conduit(id)?;
    loop {
        for record in conduit.read(0, 32).await? {
            let observation: w::stream::HookObservation =
                decode_message(&record.payload, host.encoding() as u32)?;
            if let Some(session) = observation.session {
                let session = parse(&session).map_err(|err| {
                    hya_bundle_native_v3::error(STATUS_INVALID_ARGUMENT, err.to_string())
                })?;
                hooks.session_end(NativeSessionLifecycleInput { session });
            }
        }
    }
}

#[cfg(test)]
mod shard_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;
    use tokio::sync::Notify;

    #[tokio::test]
    async fn shard_loop_enforces_inflight_and_queue_bounds() {
        let cancel = CancellationToken::new();
        let (tx, rx) = mpsc::channel::<Pin<Box<dyn Future<Output = ()> + Send>>>(4);
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Notify::new());

        let worker = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                run_shard_loop(&cancel, rx, 4, 2, |fut| fut).await;
            }
        });

        let make_job = || {
            let active = Arc::clone(&active);
            let peak = Arc::clone(&peak);
            let completed = Arc::clone(&completed);
            let release = Arc::clone(&release);
            let fut: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(async move {
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                release.notified().await;
                active.fetch_sub(1, Ordering::SeqCst);
                completed.fetch_add(1, Ordering::SeqCst);
            });
            fut
        };

        // First 4 jobs fill max_inflight.
        for _ in 0..4 {
            tx.send(make_job()).await.unwrap();
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while active.load(Ordering::SeqCst) < 4 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        // Next 4 jobs fill the bounded channel queue (cap = 4).
        for _ in 0..4 {
            tx.try_send(make_job()).unwrap();
        }
        tokio::task::yield_now().await;
        assert_eq!(peak.load(Ordering::SeqCst), 4, "in-flight cap exceeded");

        // 9th job MUST hit backpressure (Full) while 4 are in-flight and 4 are queued.
        assert!(
            matches!(
                tx.try_send(make_job()),
                Err(mpsc::error::TrySendError::Full(_))
            ),
            "expected bounded queue backpressure"
        );

        // Release both waves and drop sender so worker drains all 8 and exits cleanly.
        release.notify_waiters();
        tokio::time::timeout(Duration::from_secs(2), async {
            while completed.load(Ordering::SeqCst) < 4 {
                tokio::task::yield_now().await;
            }
            while active.load(Ordering::SeqCst) < 4 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            peak.load(Ordering::SeqCst),
            4,
            "in-flight cap exceeded on second wave"
        );
        release.notify_waiters();
        drop(tx);

        tokio::time::timeout(Duration::from_secs(2), worker)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.load(Ordering::SeqCst), 8);
    }

    #[tokio::test]
    async fn shard_loop_polls_completions_and_cancellations_fairly_under_sustained_enqueue() {
        let cancel = CancellationToken::new();
        let (tx, rx) = mpsc::channel::<Pin<Box<dyn Future<Output = ()> + Send>>>(16);
        let worker = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                run_shard_loop(&cancel, rx, 16, 4, |fut| fut).await;
            }
        });

        let stop_flood = Arc::new(AtomicBool::new(false));
        let flooded = Arc::new(AtomicUsize::new(0));
        let producer = tokio::spawn({
            let tx = tx.clone();
            let stop_flood = Arc::clone(&stop_flood);
            let flooded = Arc::clone(&flooded);
            async move {
                while !stop_flood.load(Ordering::Acquire) {
                    let fut: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(async {
                        tokio::task::yield_now().await;
                    });
                    if tx.send(fut).await.is_err() {
                        break;
                    }
                    flooded.fetch_add(1, Ordering::Relaxed);
                }
            }
        });

        // Wait until the producer is actively flooding the shard.
        tokio::time::timeout(Duration::from_secs(2), async {
            while flooded.load(Ordering::Relaxed) < 16 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        // 1. Submit 8 ready-to-complete RPCs while flood is ongoing; all must complete promptly.
        let mut replies = Vec::new();
        for i in 0..8_usize {
            let (reply_tx, reply_rx) = oneshot::channel::<usize>();
            let fut: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(async move {
                tokio::task::yield_now().await;
                let _ = reply_tx.send(i);
            });
            tx.send(fut).await.unwrap();
            replies.push((i, reply_rx));
        }

        // 2. Submit 4 cancellable RPCs whose callers immediately drop their receivers;
        //    all must observe `reply.closed()` and exit promptly under flood.
        let cancelled_observed = Arc::new(AtomicUsize::new(0));
        for _ in 0..4 {
            let (mut reply_tx, reply_rx) = oneshot::channel::<()>();
            let cancelled_observed = Arc::clone(&cancelled_observed);
            let fut: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(async move {
                tokio::select! {
                    biased;
                    () = reply_tx.closed() => {
                        cancelled_observed.fetch_add(1, Ordering::SeqCst);
                    }
                    () = std::future::pending::<()>() => {}
                }
            });
            tx.send(fut).await.unwrap();
            drop(reply_rx);
        }

        for (expected, rx) in replies {
            let got = tokio::time::timeout(Duration::from_secs(2), rx)
                .await
                .expect("in-flight completion starved under sustained enqueue")
                .unwrap();
            assert_eq!(got, expected);
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while cancelled_observed.load(Ordering::SeqCst) < 4 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("caller cancellation starved under sustained enqueue");

        // 3. Host cancellation must exit the shard worker promptly even while the flood runs.
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), worker)
            .await
            .expect("host cancellation starved under sustained enqueue")
            .unwrap();

        stop_flood.store(true, Ordering::Release);
        drop(tx);
        let _ = producer.await;
    }
}
