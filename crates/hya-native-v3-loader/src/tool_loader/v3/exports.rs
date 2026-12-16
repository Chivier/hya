//! Native bundle tool and stateful reducer adapters.

use hya_native_v3_wire::domain::tool_error::{FailureKind, ToolFailure};
use std::collections::HashMap;
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use crate::bundle::{Bundle, PreparedNativeCapability};
use crate::store::{ReducerBatch, ReducerState, StateHandle, StatefulReducer, StoreError};
use crate::tool::{Notices, Tool, ToolCtx, ToolError, ToolRegistry, ToolResultPolicy};
use futures::{FutureExt as _, StreamExt as _, future::BoxFuture, stream::FuturesUnordered};
use hya_native_v3_wire::domain::{ActorClaim, Envelope, SessionId, ToolSchema};
use hya_native_v3_wire::{
    dispatch::bundle::{reducer, tool},
    ffi::*,
    rpc::{CallError, Encoded, Method, Packet, WireMessage},
    wire::{
        self as w, bundle as b, handshake::DescribeResponse, handshake::registration::Descriptor,
    },
};
use serde_json::{Value, value::RawValue};
use tokio::sync::{Mutex, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::task_tracker::TaskTrackerToken;

use super::conduit::{Conduit, ConduitItem};
use super::control::{self, Controls, Scope};
use super::generation::executor;
use super::host_services::{HOST_MESSAGE_BYTES, attachment, body, bounded_envelope};
use super::rpc::{call_opts, lock, next_call_id};
use super::{Attachment, CallOptions, EventStager, LazyV3Loader, LoadedV3, Slab, V3Client};

const MAX_CALLS: usize = 128;
const COMPLETION_BYTES: u64 = 16 * 1024 * 1024;
const TERMINAL: u32 = b::ToolCompletionRecord::Terminal as u32;

struct LazyTarget<T> {
    loader: Option<Arc<dyn LazyV3Loader>>,
    /// Set only after a successful load, so a failed load is retried on the next use.
    cell: OnceLock<T>,
}

impl<T> LazyTarget<T> {
    fn eager(val: T) -> Self {
        let cell = OnceLock::new();
        let _ = cell.set(val);
        Self { loader: None, cell }
    }
    fn lazy(loader: Arc<dyn LazyV3Loader>) -> Self {
        Self {
            loader: Some(loader),
            cell: OnceLock::new(),
        }
    }
    fn resolve_sync(&self, build: impl FnOnce(&LoadedV3) -> T) -> Result<&T, String> {
        if let Some(v) = self.cell.get() {
            return Ok(v);
        }
        let Some(loader) = &self.loader else {
            unreachable!("eager target is pre-populated");
        };
        let loaded = loader.load_v3()?;
        Ok(self.cell.get_or_init(|| build(&loaded)))
    }
}

impl LoadedV3 {
    /// Bind this generation's reducer descriptor to the store interface.
    pub fn stateful_reducer(&self) -> Result<Option<Arc<dyn StatefulReducer>>, StoreError> {
        self.stateful_reducer_with_digest(None)
    }

    /// Bind this generation's reducer descriptor with a bundle digest so
    /// upgrades keeping the same `schema_version` never reuse stale snapshots.
    pub fn stateful_reducer_with_digest(
        &self,
        digest: Option<String>,
    ) -> Result<Option<Arc<dyn StatefulReducer>>, StoreError> {
        make_reducer(&self.description, digest, |h| {
            LazyTarget::eager(ReducerCalls::new(self, h))
        })
    }
}

/// Bind a reducer descriptor lazily from a cached [`DescribeResponse`].
pub fn stateful_reducer_lazy(
    description: &DescribeResponse,
    loader: Arc<dyn LazyV3Loader>,
) -> Result<Option<Arc<dyn StatefulReducer>>, StoreError> {
    stateful_reducer_lazy_with_digest(description, loader, None)
}

/// Bind a reducer descriptor lazily with an optional implementation digest.
pub fn stateful_reducer_lazy_with_digest(
    description: &DescribeResponse,
    loader: Arc<dyn LazyV3Loader>,
    digest: Option<String>,
) -> Result<Option<Arc<dyn StatefulReducer>>, StoreError> {
    make_reducer(description, digest, |_| LazyTarget::lazy(loader))
}

fn make_reducer(
    desc: &DescribeResponse,
    digest: Option<String>,
    target: impl FnOnce(u64) -> LazyTarget<Arc<ReducerCalls>>,
) -> Result<Option<Arc<dyn StatefulReducer>>, StoreError> {
    let mut it = desc
        .registrations
        .iter()
        .filter_map(|e| match &e.descriptor {
            Some(Descriptor::Reducer(d)) => Some((e.handle, d)),
            _ => None,
        });
    let Some((handle, d)) = it.next() else {
        return Ok(None);
    };
    let b = &desc.bundle_id;
    if it.next().is_some()
        || d.owner_bundle != *b
        || d.schema_version == 0
        || d.observed_bundles.iter().any(String::is_empty)
    {
        return Err(StoreError::Reducer(format!(
            "{b}: invalid reducer registration"
        )));
    }
    Ok(Some(Arc::new(NativeReducer {
        descriptor: d.clone(),
        digest,
        handle,
        target: target(handle),
    })))
}

struct NativeReducer {
    descriptor: b::ReducerRegistration,
    digest: Option<String>,
    handle: u64,
    target: LazyTarget<Arc<ReducerCalls>>,
}

struct ReducerCalls {
    client: V3Client,
    bundle: String,
    handle: u64,
    encoding: u32,
    releases: StdMutex<Releases>,
}

#[derive(Default)]
struct Releases {
    pending: Vec<u64>,
    draining: bool,
}

impl Releases {
    fn enqueue(&mut self, handles: &[StateHandle]) -> bool {
        self.pending.extend(handles.iter().map(|h| h.0));
        if self.draining || self.pending.is_empty() {
            return false;
        }
        self.draining = true;
        true
    }

    fn take_pending(&mut self) -> Option<Vec<u64>> {
        if self.pending.is_empty() {
            self.draining = false;
            return None;
        }
        Some(std::mem::take(&mut self.pending))
    }
}

impl ReducerCalls {
    fn new(loaded: &LoadedV3, handle: u64) -> Arc<Self> {
        Arc::new(Self {
            client: loaded.client(),
            bundle: loaded.description.bundle_id.clone(),
            handle,
            encoding: loaded.encoding as u32,
            releases: StdMutex::default(),
        })
    }
    fn err(&self, e: impl std::fmt::Display) -> StoreError {
        StoreError::Reducer(format!("{}: {e}", self.bundle))
    }
    async fn call<I: WireMessage, O: WireMessage>(
        &self,
        m: Method<I, O>,
        req: Packet<I, Attachment>,
    ) -> Result<Packet<O, Attachment>, StoreError> {
        self.client
            .call(m, call_opts(0, 0, self.encoding), req)
            .await
            .map_err(|e| self.err(e))
    }
    fn state(&self, st: Option<b::StateHandle>, wm: u64) -> Result<ReducerState, StoreError> {
        let s = st.ok_or_else(|| self.err("missing state generation"))?;
        if s.id == 0 || s.watermark != wm {
            return Err(self.err(format!("invalid state generation at watermark {wm}")));
        }
        Ok(ReducerState {
            handle: StateHandle(s.id),
            retained_bytes: s.retained_bytes.try_into().map_err(|e| self.err(e))?,
        })
    }
    async fn init_async(
        &self,
        session: SessionId,
        seq: u64,
        snap: Option<&[u8]>,
    ) -> Result<ReducerState, StoreError> {
        let mut pkt = Packet::new(b::InitRequest {
            handle: self.handle,
            session: session.to_string(),
            watermark: seq,
            snapshot: None,
        });
        if let Some(s) = snap {
            pkt.message.snapshot = Some(
                pkt.attach(Attachment::Bytes {
                    media: MEDIA_JSON,
                    data: s.to_vec(),
                })
                .map_err(|e| self.err(e))?,
            );
        }
        let rep = self.call(reducer::INIT, pkt).await?;
        self.state(rep.message.state, seq)
    }
    async fn snapshot_async(&self, handle: StateHandle) -> Result<Arc<RawValue>, StoreError> {
        let req = Packet::new(b::ReducerReadRequest {
            handle: self.handle,
            state_id: handle.0,
            field_mask: None,
        });
        let rep = self.call(reducer::READ, req).await?;
        let r = rep
            .message
            .view
            .as_ref()
            .ok_or_else(|| self.err("missing reducer view"))?;
        let (media, bytes) = attachment(&rep, r).map_err(|e| self.err(e))?;
        if media != MEDIA_JSON {
            return Err(self.err("reducer view must be JSON"));
        }
        Ok(Arc::from(serde_json::from_slice::<Box<RawValue>>(bytes)?))
    }
}

impl NativeReducer {
    fn calls(&self) -> Result<&Arc<ReducerCalls>, StoreError> {
        self.target
            .resolve_sync(|l| ReducerCalls::new(l, self.handle))
            .map_err(|e| StoreError::Reducer(format!("{}: {e}", self.descriptor.owner_bundle)))
    }
    async fn calls_async(&self) -> Result<Arc<ReducerCalls>, StoreError> {
        if let Some(c) = self.target.cell.get() {
            return Ok(Arc::clone(c));
        }
        let Some(loader) = self.target.loader.clone() else {
            unreachable!("eager target is pre-populated");
        };
        let handle = self.handle;
        let loaded = tokio::task::spawn_blocking(move || loader.load_v3())
            .await
            .map_err(|e| StoreError::Reducer(format!("{}: {e}", self.descriptor.owner_bundle)))?
            .map_err(|e| StoreError::Reducer(format!("{}: {e}", self.descriptor.owner_bundle)))?;
        Ok(Arc::clone(
            self.target
                .cell
                .get_or_init(|| ReducerCalls::new(&loaded, handle)),
        ))
    }
    async fn run_apply_batch(
        &self,
        c: &ReducerCalls,
        base: StateHandle,
        events: &[&Envelope],
    ) -> Result<ReducerBatch, StoreError> {
        let through_seq = events[events.len() - 1].seq.0;
        let mut pkt = Packet::new(b::ApplyRequest {
            handle: c.handle,
            state_id: base.0,
            events: Vec::with_capacity(events.len()),
            through_seq,
        });
        for ev in events {
            let env = bounded_envelope(&mut pkt, ev, c.encoding).map_err(|e| c.err(e))?;
            pkt.message.events.push(env);
        }
        let rep = c.call(reducer::APPLY, pkt).await?.message;
        let state = c.state(rep.state, through_seq)?;
        let ov: Result<Vec<_>, _> = rep
            .tool_output_overrides
            .into_iter()
            .map(|r| Ok((r.part_id.parse().map_err(|e| c.err(e))?, r.output)))
            .collect();
        match ov {
            Ok(tool_output_overrides) => Ok(ReducerBatch {
                state,
                dirty: rep.dirty,
                tool_output_overrides,
            }),
            Err(e) => {
                if state.handle != base {
                    self.release_states(&[state.handle]);
                }
                Err(e)
            }
        }
    }
}

impl StatefulReducer for NativeReducer {
    fn bundle_id(&self) -> &str {
        &self.descriptor.owner_bundle
    }
    fn schema_version(&self) -> u32 {
        self.descriptor.schema_version
    }
    fn digest(&self) -> Option<&str> {
        self.digest.as_deref()
    }
    fn observed_bundles(&self) -> &[String] {
        &self.descriptor.observed_bundles
    }
    fn create_initial(&self, s: SessionId) -> Result<ReducerState, StoreError> {
        futures::executor::block_on(self.calls()?.init_async(s, 0, None))
    }
    fn create_initial_async<'a>(
        &'a self,
        session: SessionId,
    ) -> BoxFuture<'a, Result<ReducerState, StoreError>> {
        Box::pin(async move { self.calls_async().await?.init_async(session, 0, None).await })
    }
    fn restore_snapshot(
        &self,
        s: SessionId,
        seq: u64,
        j: &[u8],
    ) -> Result<ReducerState, StoreError> {
        futures::executor::block_on(self.calls()?.init_async(s, seq, Some(j)))
    }
    fn restore_snapshot_async<'a>(
        &'a self,
        session: SessionId,
        seq: u64,
        json: &'a [u8],
    ) -> BoxFuture<'a, Result<ReducerState, StoreError>> {
        Box::pin(async move {
            self.calls_async()
                .await?
                .init_async(session, seq, Some(json))
                .await
        })
    }
    fn apply_batch(
        &self,
        base: StateHandle,
        events: &[&Envelope],
    ) -> Result<ReducerBatch, StoreError> {
        let c = self.calls()?;
        futures::executor::block_on(self.run_apply_batch(c, base, events))
    }
    fn apply_batch_async<'a>(
        &'a self,
        base: StateHandle,
        events: &'a [&'a Envelope],
    ) -> BoxFuture<'a, Result<ReducerBatch, StoreError>> {
        Box::pin(async move {
            let c = self.calls_async().await?;
            self.run_apply_batch(&c, base, events).await
        })
    }
    fn snapshot(&self, handle: StateHandle) -> Result<Arc<RawValue>, StoreError> {
        futures::executor::block_on(self.calls()?.snapshot_async(handle))
    }
    fn snapshot_async<'a>(
        &'a self,
        handle: StateHandle,
    ) -> BoxFuture<'a, Result<Arc<RawValue>, StoreError>> {
        Box::pin(async move { self.calls_async().await?.snapshot_async(handle).await })
    }
    fn release_states(&self, handles: &[StateHandle]) {
        let Some(c) = self.target.cell.get() else {
            return;
        };
        let Ok(rt) = executor() else {
            return;
        };
        if !lock(&c.releases).enqueue(handles) {
            return;
        }
        let c = Arc::clone(c);
        rt.spawn(async move {
            loop {
                let Some(ids) = lock(&c.releases).take_pending() else {
                    break;
                };
                for chunk in ids.chunks(1024) {
                    let req = b::ReleaseRequest {
                        handle: c.handle,
                        state_id: 0,
                        state_ids: chunk.to_vec(),
                    };
                    if let Err(error) = c.call(reducer::RELEASE, Packet::new(req)).await {
                        tracing::debug!(%error, "native reducer state release failed");
                    }
                }
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Native Tools & Batch Conduit Transport
// ---------------------------------------------------------------------------

pub(super) struct ToolScope {
    pub ctx: ToolCtx,
    pub name: String,
    pub metadata: b::ToolCallContext,
    pub expired: CancellationToken,
    pub reserve: Option<Arc<crate::tool::tool_host::Reserve>>,
    pub extend: Option<Arc<crate::tool::tool_host::Extend>>,
    pub effects: Mutex<Reservations>,
    pub reverse_calls: tokio_util::task::TaskTracker,
    pub permit: StdMutex<Option<tokio::sync::OwnedSemaphorePermit>>,
}

#[derive(Default)]
pub(super) struct Reservations {
    pub next: u64,
    pub held: HashMap<u64, Reservation>,
}

pub(super) struct Reservation {
    pub paths: Vec<std::path::PathBuf>,
    pub guards: Vec<Arc<dyn Send + Sync>>,
}

impl ToolScope {
    async fn drain_effects(&self) {
        self.reverse_calls.close();
        self.reverse_calls.wait().await;
        self.effects.lock().await.held.clear();
    }
}

struct NativeTool {
    handle: u64,
    schema: ToolSchema,
    target: LazyTarget<(V3Client, u32)>,
    bundle: String,
    policy: ToolResultPolicy,
    notices: Notices,
    ends_turn: bool,
    conduit: bool,
    permits: Option<Arc<tokio::sync::Semaphore>>,
}

impl NativeTool {
    async fn client(&self) -> Result<(V3Client, u32), ToolError> {
        if let Some(target) = self.target.cell.get() {
            return Ok(target.clone());
        }
        let Some(loader) = self.target.loader.clone() else {
            unreachable!("eager target is set")
        };
        let loaded = tokio::task::spawn_blocking(move || loader.load_v3())
            .await
            .map_err(|e| ToolError::Other(e.to_string()))?
            .map_err(ToolError::Other)?;
        Ok(self
            .target
            .cell
            .get_or_init(|| (loaded.client(), loaded.encoding as u32))
            .clone())
    }
}

/// Encode the existing actor claim for a call scoped to this bundle.
pub fn wire_actor_claim(claim: ActorClaim, bundle: &str) -> w::SessionFence {
    let actor = claim.actor_id.to_string();
    w::SessionFence {
        session: actor.clone(),
        holder_bundle: bundle.into(),
        actor,
        epoch: claim.epoch.get(),
        owner_run_id: claim.owner_run_id.as_uuid().to_string(),
        expires_at_millis: None,
    }
}

/// Native tool exports validated and retained by a loaded source generation.
pub struct NativeTools {
    bundle: String,
    declared: Vec<crate::tool_loader::tool_descriptors::DeclaredTool>,
    tools: Vec<Arc<NativeTool>>,
    exports: crate::tool::ToolRegistrySnapshot,
}

impl NativeTools {
    /// The tools and invocation metadata exported by this instance.
    #[must_use]
    pub fn exports(&self) -> &crate::tool::ToolRegistrySnapshot {
        &self.exports
    }
    /// Apply this generation's exports to a candidate Harness registry.
    pub fn register(&self, reg: &ToolRegistry) -> Result<(), String> {
        let slots = self.tools.first().and_then(|t| t.permits.clone());
        let queries = self
            .tools
            .iter()
            .filter(|t| t.conduit)
            .map(|t| {
                (
                    t.name().to_owned(),
                    t.clone() as Arc<dyn crate::tool::effects::EffectQuery>,
                )
            })
            .collect();
        let dyn_tools = self
            .tools
            .iter()
            .cloned()
            .map(|t| t as Arc<dyn Tool>)
            .collect();
        crate::tool_loader::tool_descriptors::register_native_tools(
            reg,
            &self.bundle,
            self.declared.clone(),
            dyn_tools,
            queries,
            slots,
        )
    }
}

/// Prepare all declared tool exports from a negotiated native bundle.
pub fn prepare_v3_tools(bundle: &Bundle, loaded: &LoadedV3) -> Result<NativeTools, String> {
    prepare_tools(bundle, &loaded.description, || {
        LazyTarget::eager((loaded.client(), loaded.encoding as u32))
    })
}

/// Prepare all declared tool exports lazily from a cached [`DescribeResponse`].
pub fn prepare_v3_tools_lazy(
    bundle: &Bundle,
    desc: &DescribeResponse,
    loader: Arc<dyn LazyV3Loader>,
) -> Result<NativeTools, String> {
    prepare_tools(bundle, desc, || LazyTarget::lazy(Arc::clone(&loader)))
}

fn prepare_tools(
    bundle: &Bundle,
    desc: &DescribeResponse,
    mk: impl Fn() -> LazyTarget<(V3Client, u32)>,
) -> Result<NativeTools, String> {
    let id = &bundle.identity().id;
    let permits = desc
        .registrations
        .iter()
        .filter_map(|e| match &e.descriptor {
            Some(Descriptor::Tool(t)) if t.bundle_parallelism != 0 => Some(t.bundle_parallelism),
            _ => None,
        })
        .min()
        .map(|n| Arc::new(tokio::sync::Semaphore::new(n as usize)));
    let has_cap = bundle
        .runtime()
        .is_some_and(|r| r.capabilities.contains(&PreparedNativeCapability::Tools));
    let mut list = Vec::new();
    for reg in &desc.registrations {
        let Some(Descriptor::Tool(t)) = &reg.descriptor else {
            continue;
        };
        if !has_cap {
            return Err(format!(
                "{id}: v3 tool registration requires the tools capability"
            ));
        }
        let s = t
            .schema
            .as_ref()
            .ok_or_else(|| format!("{id}: missing v3 tool schema"))?;
        let res = bundle
            .tools()
            .iter()
            .find(|r| r.local_id == s.name)
            .ok_or_else(|| format!("{id}: undeclared tool {}", s.name))?;
        let d = crate::tool_loader::tool_descriptors::descriptor_value(res)?;
        let policy = match b::ToolResultPolicy::try_from(t.result_policy) {
            Ok(b::ToolResultPolicy::Unspecified | b::ToolResultPolicy::Default) => {
                ToolResultPolicy::Default
            }
            Ok(b::ToolResultPolicy::SelfBudgeted) => ToolResultPolicy::SelfBudgeted,
            Ok(b::ToolResultPolicy::Coding) => ToolResultPolicy::Coding,
            Ok(b::ToolResultPolicy::CodingWithDiff) => ToolResultPolicy::CodingWithDiff,
            Err(_) => return Err(format!("{id}: invalid policy for {}", s.name)),
        };
        let notices = notices_policy(t.notices)
            .map_err(|_| format!("{id}: invalid notices for {}", s.name))?
            .unwrap_or(Notices::Allowed);
        let input_schema = d
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({"type": "object"}));
        let schema = ToolSchema {
            name: s.name.clone().into(),
            description: s.description.clone(),
            input_schema,
            output_schema: None,
        };
        list.push(Arc::new(NativeTool {
            handle: reg.handle,
            schema,
            policy,
            notices,
            ends_turn: t.ends_turn,
            conduit: t.conduit_completions,
            permits: permits.clone(),
            target: mk(),
            bundle: id.clone(),
        }));
    }
    let reg = ToolRegistry::default();
    let mut nt = NativeTools {
        bundle: id.clone(),
        declared: crate::tool_loader::tool_descriptors::declared_tools(bundle)?,
        tools: list,
        exports: reg.snapshot(),
    };
    nt.register(&reg)?;
    nt.exports = reg.snapshot();
    Ok(nt)
}

fn notices_policy(v: i32) -> Result<Option<Notices>, CallError> {
    Ok(
        match w::NoticesPolicy::try_from(v).map_err(|_| STATUS_INVALID_ARGUMENT)? {
            w::NoticesPolicy::Unspecified => None,
            w::NoticesPolicy::Allowed => Some(Notices::Allowed),
            w::NoticesPolicy::NotInResult => Some(Notices::NotInResult),
            w::NoticesPolicy::NotInRound => Some(Notices::NotInRound),
        },
    )
}

fn apply_notices(v: i32, min: Notices, cell: Option<&OnceLock<Notices>>) -> Result<(), CallError> {
    if let Some(p) = notices_policy(v)?
        && let Some(cell) = cell
    {
        let merged = match (p, min) {
            (Notices::NotInRound, _) | (_, Notices::NotInRound) => Notices::NotInRound,
            (Notices::NotInResult, _) | (_, Notices::NotInResult) => Notices::NotInResult,
            _ => Notices::Allowed,
        };
        let _ = cell.set(merged);
    }
    Ok(())
}

fn raw_args(m: &Metrics, raw: Option<&str>, input: &Value) -> Result<Attachment, ToolError> {
    let data = match raw {
        Some(r) => r.as_bytes().to_vec(),
        None => {
            m.argument_encodes.fetch_add(1, Relaxed);
            serde_json::to_vec(input).map_err(|e| ToolError::Input(e.to_string()))?
        }
    };
    Ok(Attachment::Bytes {
        media: MEDIA_JSON,
        data,
    })
}

fn call_err(e: CallError) -> ToolError {
    match e.code {
        STATUS_CANCELLED => ToolError::Cancelled,
        STATUS_INVALID_ARGUMENT => ToolError::Input(e.message),
        STATUS_RESOURCE_EXHAUSTED => ToolError::Overloaded(e.to_string()),
        STATUS_DEADLINE_EXCEEDED => {
            ToolFailure::new(FailureKind::Timeout, "TOOL_TIMEOUT", e.message).into()
        }
        STATUS_PERMISSION_DENIED | STATUS_UNAUTHENTICATED => {
            ToolFailure::new(FailureKind::Permission, "PERMISSION_DENIED", e.message)
                .retryable(false)
                .into()
        }
        STATUS_FAILED_PRECONDITION | STATUS_ALREADY_EXISTS => {
            ToolFailure::new(FailureKind::Conflict, "PRECONDITION_FAILED", e.message).into()
        }
        _ => ToolFailure::new(FailureKind::Execution, "NATIVE_TOOL_ERROR", e.to_string()).into(),
    }
}

fn tool_opts(encoding: u32) -> CallOptions {
    call_opts(tool::ID, 0, encoding)
}

impl crate::tool::effects::EffectQuery for NativeTool {
    fn query<'a>(
        &'a self,
        wd: &'a std::path::Path,
        cands: &'a [crate::tool::effects::Candidate<'a>],
    ) -> BoxFuture<'a, Result<Vec<crate::tool::effects::ReportedEffects>, ToolError>> {
        Box::pin(async move {
            use crate::tool::effects::{EffectClass as EC, Exclusivity as EX, ReportedEffects};
            let (client, enc) = self.client().await?;
            let mut out = Vec::with_capacity(cands.len());
            for chunk in cands.chunks(MAX_CALLS) {
                let mut pkt = Packet::new(b::EffectsRequest {
                    handle: self.handle,
                    workdir: wd.as_os_str().as_bytes().to_vec(),
                    arguments: Vec::with_capacity(chunk.len()),
                });
                for c in chunk {
                    let r = pkt
                        .attach(raw_args(&client.outbound.tool_metrics, c.raw, c.input)?)
                        .map_err(call_err)?;
                    pkt.message.arguments.push(r);
                }
                client.outbound.tool_metrics.effects.fetch_add(1, Relaxed);
                let resp = client
                    .call(tool::EFFECTS, tool_opts(enc), pkt)
                    .await
                    .map_err(call_err)?;
                if resp.message.footprints.len() != chunk.len() {
                    return Err(ToolError::Other(
                        "v3 effects reply does not match candidate count".into(),
                    ));
                }
                for fp in resp.message.footprints {
                    let class = match fp.effect_class() {
                        b::EffectClass::ReadOnly => EC::ReadOnly,
                        b::EffectClass::WorkspaceWrite => EC::WorkspaceWrite,
                        b::EffectClass::ProcessExec => EC::ProcessExec,
                        b::EffectClass::NetworkExternal => EC::NetworkExternal,
                        b::EffectClass::SessionControl => EC::SessionControl,
                        b::EffectClass::Irreversible => EC::Irreversible,
                        b::EffectClass::Unspecified => {
                            return Err(call_err(STATUS_INVALID_ARGUMENT.into()));
                        }
                    };
                    let exclusivity = if fp.exclusive {
                        EX::Exclusive
                    } else {
                        EX::Concurrent
                    };
                    out.push(ReportedEffects {
                        class,
                        exclusivity,
                        reads: fp.read_set,
                        writes: fp.write_set,
                    });
                }
            }
            Ok(out)
        })
    }
}

impl Tool for NativeTool {
    fn name(&self) -> &str {
        self.schema.name.as_str()
    }
    fn schema(&self) -> ToolSchema {
        self.schema.clone()
    }
    fn result_policy(&self) -> ToolResultPolicy {
        self.policy
    }
    fn ends_turn(&self) -> bool {
        self.ends_turn
    }
    fn notices(&self, _: &Value) -> Notices {
        self.notices
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            let (client, enc) = self.client().await?;
            let token = next_call_id().ok_or_else(|| call_err(STATUS_RESOURCE_EXHAUSTED.into()))?;
            let (message, depth, reserve, tasks, stage, raw, notices, extend, host_slot) =
                crate::tool::tool_host::CONTEXT
                    .try_with(|m| {
                        let st = m.stager.clone().map(|s| {
                            Arc::new(move |ev, r| {
                                s(ev, r).map_err(crate::tool::host_runtime::HostError::InvalidInput)
                            }) as Arc<EventStager>
                        });
                        (
                            Some(m.message.to_string()),
                            m.depth,
                            Some(m.reserve.clone()),
                            Some(m.tasks.clone()),
                            st,
                            m.raw_input.clone(),
                            Some(m.notices.clone()),
                            self.conduit.then(|| m.extend.clone()),
                            Some(lock(&m.bundle_slot).take()),
                        )
                    })
                    .unwrap_or_default();
            let roster = ctx
                .agents
                .iter()
                .flat_map(|r| r.iter())
                .map(|a| b::RosterEntry {
                    name: a.name.clone(),
                    description: a.description.clone(),
                    category: a.category.clone(),
                    mode: a.mode.clone(),
                    effort: a.effort.clone(),
                    effort_source: a.effort_source.clone(),
                })
                .collect();
            let metadata = b::ToolCallContext {
                session: ctx.session.map(|id| id.to_string()).unwrap_or_default(),
                parent_session: ctx.parent_session.map(|p| p.to_string()),
                roster,
                workspace_roots: ctx
                    .roots
                    .iter()
                    .map(|p| p.as_os_str().as_bytes().to_vec())
                    .collect(),
                workdir: ctx.workdir.as_os_str().as_bytes().to_vec(),
                fence: ctx
                    .operation
                    .actor_claim()
                    .map(|c| wire_actor_claim(c, &self.bundle)),
                message_id: message,
                workspace_revision: None,
                depth,
                guidance: ctx.guidance.as_deref().map(str::to_owned),
            };
            let mut opts = CallOptions {
                method_id: tool::SUBMIT_BATCH.id.method,
                context_token: token,
                ..tool_opts(enc)
            };
            control::apply_run(&mut opts, control::current_run());
            let op = ctx.operation.operation_id().to_string();
            let mut item = b::ToolBatchItem {
                operation_id: op.clone(),
                context_token: token,
                staging_token: if stage.is_some() { token } else { 0 },
                deadline_mono_ns: opts.deadline_mono_ns,
                budget_ns: opts.budget_ns,
                call: Some(w::ToolInvocation {
                    call_id: ctx.operation.source_tool_call_id().to_string(),
                    tool: self.name().into(),
                    arguments: None,
                }),
                context: Some(metadata.clone()),
            };
            let permit = match host_slot {
                Some(s) => s,
                None => {
                    crate::tool::tool_host::acquire_bundle_slot(self.permits.as_ref(), &ctx.cancel)
                        .await?
                }
            };
            let scope = Arc::new(ToolScope {
                ctx: ctx.clone(),
                name: self.name().into(),
                metadata,
                reserve,
                extend,
                expired: CancellationToken::new(),
                effects: Mutex::default(),
                reverse_calls: Default::default(),
                permit: StdMutex::new(permit),
            });
            let context = Scope {
                session: ctx.session,
                run: control::current_run(),
                deadline_mono_ns: opts.deadline_mono_ns,
                stage,
                tool: Some(scope.clone()),
                bus_lifetime: Some(scope.expired.clone()),
            };
            let att = raw_args(&client.outbound.tool_metrics, raw.as_deref(), &input)?;
            if self.conduit {
                let (send, recv) = oneshot::channel();
                let source = item
                    .call
                    .as_ref()
                    .map(|c| c.call_id.clone())
                    .unwrap_or_default();
                let pending = Pending {
                    client: client.clone(),
                    handle: self.handle,
                    encoding: enc,
                    item,
                    attachment: att,
                    context,
                    active: Active {
                        source,
                        scope,
                        notices,
                        static_notices: self.notices,
                        send,
                        _task: tasks.as_ref().map(tokio_util::task::TaskTracker::token),
                    },
                };
                if let Ok(q) = crate::tool::tool_host::BATCH.try_with(Arc::clone) {
                    q.push(self as *const Self as usize, pending, dispatch_batch);
                } else {
                    dispatch_batch(vec![pending]);
                }
                return recv
                    .await
                    .map_err(|_| call_err(STATUS_UNAVAILABLE.into()))?;
            }
            let mut pkt = Packet::new(b::SubmitBatchRequest {
                handle: self.handle,
                ..Default::default()
            });
            let Some(inv) = item.call.as_mut() else {
                unreachable!("submitted items carry their tool invocation")
            };
            inv.arguments = Some(pkt.attach(att).map_err(call_err)?);
            pkt.message.calls.push(item);
            let payload = pkt.encode(enc).map_err(call_err)?;
            if payload.message.len() > HOST_MESSAGE_BYTES {
                return Err(call_err(STATUS_RESOURCE_EXHAUSTED.into()));
            }
            let call = client
                .outbound
                .invoke_scoped(token, opts, payload, None, Some(context), false)
                .map_err(|c| call_err(c.into()))?;
            let cancel = ctx.cancel.clone();
            let wait = async move {
                let r = call.wait_cancellable(&cancel).await;
                scope.drain_effects().await;
                r
            };
            let reply: Result<Encoded<Attachment>, CallError> = match tasks {
                Some(t) => t
                    .spawn(wait)
                    .await
                    .map_err(|e| ToolError::Other(e.to_string()))?,
                None => wait.await,
            }
            .into();
            let reply = reply.map_err(call_err)?;
            if reply.message.len() > HOST_MESSAGE_BYTES {
                return Err(call_err(STATUS_RESOURCE_EXHAUSTED.into()));
            }
            let mut reply = reply
                .decode::<b::SubmitBatchResponse>(enc)
                .map_err(call_err)?;
            let [comp] = reply.message.completions.as_mut_slice() else {
                return Err(ToolError::Other("expected one v3 tool completion".into()));
            };
            if comp.operation_id != op {
                return Err(ToolError::Other(
                    "v3 tool completion names a different operation".into(),
                ));
            }
            let outcome = match comp.result.take() {
                Some(r) => {
                    apply_notices(r.notices, self.notices, notices.as_deref()).map_err(call_err)?;
                    r.outcome
                }
                None => None,
            };
            match outcome {
                Some(w::tool_result::Outcome::Output(r)) => {
                    body(&reply, &Some(r)).map_err(call_err)
                }
                Some(w::tool_result::Outcome::Error(e)) => Err(call_err(CallError {
                    code: e.code,
                    message: e.message,
                    detail: vec![],
                })),
                None => Err(ToolError::Other("missing v3 tool outcome".into())),
            }
        })
    }
}

struct Pending {
    client: V3Client,
    handle: u64,
    encoding: u32,
    item: b::ToolBatchItem,
    attachment: Attachment,
    context: Scope,
    active: Active,
}

struct Active {
    source: String,
    scope: Arc<ToolScope>,
    notices: Option<Arc<OnceLock<Notices>>>,
    static_notices: Notices,
    send: oneshot::Sender<Result<Value, ToolError>>,
    _task: Option<TaskTrackerToken>,
}

impl Active {
    async fn complete(self, res: Result<Value, ToolError>) {
        self.scope.expired.cancel();
        self.scope.drain_effects().await;
        let _ = self.send.send(res);
    }
}

struct ScopedCalls {
    controls: Arc<Controls>,
    calls: HashMap<u64, Active>,
}
impl Drop for ScopedCalls {
    fn drop(&mut self) {
        let mut scopes = lock(&self.controls.scopes);
        for (&tok, call) in &self.calls {
            call.scope.expired.cancel();
            scopes.remove(&tok);
        }
    }
}

fn dispatch_batch(calls: Vec<Pending>) {
    let mut it = calls.into_iter();
    loop {
        let batch: Vec<_> = it.by_ref().take(MAX_CALLS).collect();
        if batch.is_empty() {
            break;
        }
        tokio::spawn(async move {
            let (client, handle, opts) = (
                batch[0].client.clone(),
                batch[0].handle,
                tool_opts(batch[0].encoding),
            );
            let mut sc = ScopedCalls {
                controls: client.outbound.controls.clone(),
                calls: HashMap::new(),
            };
            if let Err(err) = transport(&client, opts, handle, batch, &mut sc).await {
                for (tok, call) in std::mem::take(&mut sc.calls) {
                    lock(&sc.controls.scopes).remove(&tok);
                    let e = if call.scope.ctx.cancel.is_cancelled() {
                        ToolError::Cancelled
                    } else {
                        ToolError::Other(err.to_string())
                    };
                    call.complete(Err(e)).await;
                }
            }
        });
    }
}

#[derive(Default)]
pub(in crate::tool_loader::v3) struct CompletionHub {
    active: StdMutex<Option<Arc<SharedCompletionConduit>>>,
}

struct SharedCompletionConduit {
    id: u64,
    waiters: StdMutex<HashMap<u64, oneshot::Sender<Result<ConduitItem, StatusCode>>>>,
    closed: std::sync::atomic::AtomicBool,
}

struct WaiterGuard {
    conduit: Arc<SharedCompletionConduit>,
    tokens: Vec<u64>,
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        if !self.tokens.is_empty() {
            let mut waiters = lock(&self.conduit.waiters);
            for tok in &self.tokens {
                waiters.remove(tok);
            }
        }
    }
}

impl CompletionHub {
    fn acquire(&self, client: &V3Client) -> Result<Arc<SharedCompletionConduit>, CallError> {
        let mut slot = lock(&self.active);
        if let Some(existing) = slot.as_ref()
            && !existing.closed.load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(Arc::clone(existing));
        }
        let cfg = ConduitConfig {
            struct_size: size_of::<ConduitConfig>() as u32,
            direction: BUNDLE_TO_HOST,
            delivery_class: DELIVERY_LOSSLESS_ORDERED,
            record_kind: TERMINAL,
            session_byte_cap: COMPLETION_BYTES * 2,
            global_byte_cap: COMPLETION_BYTES * 4,
            session_record_cap: MAX_CALLS * 8,
            global_record_cap: MAX_CALLS * 16,
        };
        let conduit: Conduit = client.take_conduit(
            client
                .outbound
                .conduits
                .open(cfg, &client.outbound.runtime)?,
        )?;
        let shared = Arc::new(SharedCompletionConduit {
            id: conduit.id,
            waiters: StdMutex::default(),
            closed: std::sync::atomic::AtomicBool::new(false),
        });
        *slot = Some(Arc::clone(&shared));
        drop(slot);
        let outbound = Arc::clone(&client.outbound);
        let pump_shared = Arc::clone(&shared);
        client.outbound.runtime.spawn(async move {
            let err_code = loop {
                if let Err(code) = conduit.wait_readable(0).await {
                    break code;
                }
                let recs = match conduit.drain_batch(0, MAX_CALLS) {
                    Ok(r) => r,
                    Err(code) => break code,
                };
                if !recs.is_empty() {
                    outbound.tool_metrics.drains.fetch_add(1, Relaxed);
                }
                let mut invalid = false;
                for rec in recs {
                    if rec.header.kind != TERMINAL || rec.header.session_id != 1 {
                        invalid = true;
                        break;
                    }
                    // A late terminal for a call whose waiter already left is dropped.
                    let waiter = lock(&pump_shared.waiters).remove(&rec.header.stream_id);
                    if let Some(tx) = waiter {
                        let _ = tx.send(Ok(rec));
                    }
                }
                if invalid {
                    break STATUS_INVALID_ARGUMENT;
                }
            };
            pump_shared
                .closed
                .store(true, std::sync::atomic::Ordering::Release);
            {
                let mut active = lock(&outbound.tool_completions.active);
                if active
                    .as_ref()
                    .is_some_and(|cur| Arc::ptr_eq(cur, &pump_shared))
                {
                    *active = None;
                }
            }
            for (_, tx) in std::mem::take(&mut *lock(&pump_shared.waiters)) {
                let _ = tx.send(Err(err_code));
            }
            drop(conduit);
        });
        Ok(shared)
    }
}

async fn transport(
    client: &V3Client,
    opts: CallOptions,
    handle: u64,
    pending: Vec<Pending>,
    calls: &mut ScopedCalls,
) -> Result<(), CallError> {
    let mut pkt = Packet::new(b::SubmitBatchRequest {
        handle,
        calls: Vec::with_capacity(pending.len()),
        completion_conduit: 0,
    });
    let mut cancelled = FuturesUnordered::new();
    let mut batch_tokens = Vec::with_capacity(pending.len());
    {
        let mut scopes = lock(&calls.controls.scopes);
        for mut p in pending {
            if p.active.scope.ctx.cancel.is_cancelled() {
                let _ = p.active.send.send(Err(ToolError::Cancelled));
                continue;
            }
            let Some(inv) = p.item.call.as_mut() else {
                unreachable!("batched items carry their tool invocation")
            };
            inv.arguments = Some(pkt.attach(p.attachment)?);
            let token = p.item.context_token;
            let (cancel, expired) = (
                p.active.scope.ctx.cancel.clone(),
                p.active.scope.expired.clone(),
            );
            cancelled.push(async move {
                tokio::select! { biased; () = expired.cancelled() => None, () = cancel.cancelled() => Some(token) }
            });
            pkt.message.calls.push(p.item);
            scopes.insert(token, p.context);
            calls.calls.insert(token, p.active);
            batch_tokens.push(token);
        }
    }
    if calls.calls.is_empty() {
        return Ok(());
    }
    let mut completions = FuturesUnordered::new();
    let shared = loop {
        let shared = client.outbound.tool_completions.acquire(client)?;
        let mut waiters = lock(&shared.waiters);
        if shared.closed.load(std::sync::atomic::Ordering::Acquire) {
            continue;
        }
        for &tok in &batch_tokens {
            let (tx, rx) = oneshot::channel();
            waiters.insert(tok, tx);
            completions.push(async move {
                let res = rx
                    .await
                    .unwrap_or(Err(STATUS_CLOSED))
                    .map_err(CallError::from);
                (tok, res)
            });
        }
        drop(waiters);
        break shared;
    };
    let _waiter_guard = WaiterGuard {
        conduit: Arc::clone(&shared),
        tokens: batch_tokens,
    };
    pkt.message.completion_conduit = shared.id;
    let _: Packet<b::SubmitBatchResponse, _> = client.call(tool::SUBMIT_BATCH, opts, pkt).await?;
    client.outbound.tool_metrics.submits.fetch_add(1, Relaxed);
    let (mut cancel_reqs, mut cleanup) = (FuturesUnordered::new(), FuturesUnordered::new());
    let res: Result<(), CallError> = async {
        while !calls.calls.is_empty() {
            tokio::select! {
                biased;
                Some((tok, rec_res)) = completions.next() => {
                    let rec = rec_res?;
                    let call = calls.calls.remove(&tok).ok_or(STATUS_INVALID_ARGUMENT)?;
                    call.scope.expired.cancel();
                    lock(&calls.controls.scopes).remove(&tok);
                    cleanup.push(async move { let r = batch_output(&call, rec).await; call.complete(r).await; });
                }
                Some(tok) = cancelled.next() => {
                    let mut toks = vec![tok];
                    while let Some(Some(t)) = cancelled.next().now_or_never() { toks.push(t); }
                    let items: Vec<_> = toks.into_iter().flatten().filter_map(|t| {
                        let c = calls.calls.get(&t)?;
                        c.scope.expired.cancel();
                        Some(b::CancelledCall { call_id: c.source.clone(), context_token: t })
                    }).collect();
                    if !items.is_empty() {
                        let req = Packet::new(b::CancelBatchRequest { handle, completion_conduit: shared.id, calls: items });
                        cancel_reqs.push(client.call(tool::CANCEL_BATCH, opts, req));
                    }
                }
                Some(r) = cancel_reqs.next() => { r?; client.outbound.tool_metrics.cancels.fetch_add(1, Relaxed); }
                Some(()) = cleanup.next() => {}
            }
        }
        while let Some(r) = cancel_reqs.next().await { r?; client.outbound.tool_metrics.cancels.fetch_add(1, Relaxed); }
        Ok(())
    }.await;
    while cleanup.next().await.is_some() {}
    res
}

async fn batch_output(call: &Active, rec: ConduitItem) -> Result<Value, ToolError> {
    let payload = rec.payload.as_ref().map_or(&[][..], Slab::bytes);
    if rec.header.flags != STATUS_OK {
        return Err(call_err(CallError {
            code: rec.header.flags,
            message: String::from_utf8_lossy(payload).into_owned(),
            detail: vec![],
        }));
    }
    let pol =
        i32::try_from(rec.header.seq).map_err(|_| call_err(STATUS_INVALID_ARGUMENT.into()))?;
    apply_notices(pol, call.static_notices, call.notices.as_deref()).map_err(call_err)?;
    match rec.header.conflation_key {
        m if m == u64::from(MEDIA_JSON) => serde_json::from_slice(payload)
            .map_err(|e| ToolError::Other(format!("invalid tool output JSON: {e}"))),
        m if m == u64::from(MEDIA_OPAQUE) => {
            let (store, name) = (
                call.scope.ctx.artifacts.store(&call.scope.ctx.workdir),
                call.scope.name.clone(),
            );
            let slab = rec
                .payload
                .ok_or_else(|| call_err(STATUS_INVALID_ARGUMENT.into()))?;
            let meta = tokio::task::spawn_blocking(move || {
                store.store(&name, "application/octet-stream", slab.bytes())
            })
            .await
            .map_err(|e| ToolError::Other(e.to_string()))?
            .map_err(|e| ToolError::Other(e.to_string()))?;
            Ok(serde_json::json!({"uri": meta.handle()}))
        }
        _ => Err(call_err(STATUS_INVALID_ARGUMENT.into())),
    }
}

macro_rules! metrics_fields {
    ($($(#[$doc:meta])* $f:ident),+ $(,)?) => {
        /// Counters for the native tool transport in one generation.
        #[derive(Debug, Default, PartialEq, Eq)]
        pub struct ToolBatchMetrics { $( $(#[$doc])* pub $f: u64, )+ }
        #[derive(Default)]
        pub(in crate::tool_loader::v3) struct Metrics { $( pub $f: AtomicU64, )+ }
        impl Metrics {
            pub(crate) fn snapshot(&self) -> ToolBatchMetrics {
                ToolBatchMetrics { $( $f: self.$f.load(Relaxed), )+ }
            }
        }
    };
}

metrics_fields!(
    /// Effects requests sent.
    effects,
    /// Batch submissions acknowledged.
    submits,
    /// Nonempty host completion drains.
    drains,
    /// CancelBatch requests acknowledged.
    cancels,
    /// Argument attachments encoded from a host JSON value.
    argument_encodes,
);

#[cfg(test)]
mod tests {
    use super::{Releases, StateHandle};

    #[test]
    fn releases_arriving_during_a_call_stay_with_the_active_drain() {
        let mut release = Releases::default();
        assert!(release.enqueue(&[StateHandle(1)]));
        assert_eq!(release.take_pending(), Some(vec![1]));
        assert!(!release.enqueue(&[StateHandle(2)]));
        assert!(!release.enqueue(&[StateHandle(3)]));
        assert_eq!(release.take_pending(), Some(vec![2, 3]));
        assert_eq!(release.take_pending(), None);
        assert!(release.enqueue(&[StateHandle(4)]));
        assert_eq!(release.take_pending(), Some(vec![4]));
    }
}
