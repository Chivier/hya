//! Reverse RPCs over the host-owned runtime, scoped to one bundle generation.
use std::collections::{HashMap, HashSet, VecDeque};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::tool::host_runtime::{self as abi, ports};
use crate::tool::{
    Action, NestedAgentRunRequest, ProjectScope, QuestionAnswer, QuestionInfo, QuestionKind,
    QuestionOption, QuestionPrompt, Resource, SkillCatalogOrigin, ToolError,
};
use futures::future::BoxFuture;
use hya_domain::domain::{
    self as p, ActorClaim, ActorEpoch, MessageId, SESSION_FENCE_CLAIMS, SessionId, TurnId,
};
use hya_native_v3_wire::{
    dispatch::{
        bundle::{admission, commit_observer},
        host::*,
    },
    ffi::*,
    rpc::{CallError, Encoded, FrameBatch, Packet, WireMessage},
    wire::{self as w, bundle, host as h, stream},
};
use prost::Message as _;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::broadcast::{Receiver, error::RecvError};
use tokio_util::sync::CancellationToken;

use super::scope::{Reservation, ToolScope};
use super::{Attachment, CallOptions, HostRpc, Incoming, Reply, Slab};

use hya_native_v3_wire::codec as shared;
pub use shared::cause as wire_finish_cause;
use shared::*;
pub use shared::{PACKET_INLINE_TEXT_BUDGET, model as wire_model_ref};

/// Decode a message using the host attachment table.
pub fn decode_v3_message<M>(pkt: &Request<M>, message: &w::Message) -> Result<p::Message> {
    shared::decode_message(pkt, message)
}

/// Encode one standalone message with a fresh text budget.
pub fn encode_v3_message<M>(pkt: &mut Request<M>, message: &p::Message) -> Result<w::Message> {
    shared::encode_message(pkt, message)
}

/// Encode another message within the same packet's text budget.
pub fn encode_v3_message_with_budget<M>(
    pkt: &mut Request<M>,
    message: &p::Message,
    budget: &mut usize,
) -> Result<w::Message> {
    shared::encode_message_with_budget(pkt, message, budget)
}
pub(super) use shared::{attachment, body};

/// Maximum encoded control message or counted frame, excluding attachments.
pub const HOST_MESSAGE_BYTES: usize = 64 * 1024;
const BATCH_MESSAGE_BYTES: usize = 1024 * 1024;
const PAGE_ITEMS: usize = 32;
const MAX_BATCH_WRITES: usize = 2048;
const FENCE_NAMESPACE: &str = "hya.session.turn_fence";

type Request<T> = Packet<T, Attachment>;
type Result<T> = std::result::Result<T, CallError>;
type Response<T> = Result<Request<T>>;

/// A trusted peer reply containing explicit prepared extension events.
pub type PreparedApiReply = (abi::BundleApiResult, Vec<p::Event>);

/// Host adapter for scope-aware dispatch to a bundle API peer.
pub trait PreparedApi: Send + Sync {
    /// Invoke the endpoint and return any events explicitly offered by the peer.
    fn invoke<'a>(
        &'a self,
        call: abi::BundleApiInvocation,
    ) -> BoxFuture<'a, std::result::Result<PreparedApiReply, abi::HostError>>;
}

pub(super) type EventSource = dyn Fn(Arc<EventInterest>) -> std::result::Result<Receiver<p::Envelope>, abi::HostError>
    + Send
    + Sync;
pub(super) type EventInterest = dyn Fn(&p::Envelope) -> bool + Send + Sync;

/// Decode a native event appended by a bundle in the supplied session scope.
pub fn decode_v3_event<M>(
    packet: &Request<M>,
    session: SessionId,
    value: w::Event,
) -> Result<p::Event> {
    use w::event::Payload as E;
    match value.payload {
        Some(E::AttachedEvent(_)) => {
            return Err(invalid(
                "this event cannot be appended through the host interface",
            ));
        }
        // Kernel-owned session state. Job events have no typed wire form and
        // travel only as AttachedEvent, which is rejected above.
        Some(
            E::SessionPermissionModeSet(_)
            | E::SessionArchived(_)
            | E::SessionUnarchived(_)
            | E::TurnBindingRecorded(_)
            | E::AgentSwitched(_),
        ) => {
            return Err(err(
                STATUS_PERMISSION_DENIED,
                "kernel-owned events cannot be appended by a bundle",
            ));
        }
        _ => {}
    }
    let event = shared::decode_event(packet, session, value)?;
    if let p::Event::SessionMetadataSet { metadata, .. } = &event {
        check_session_metadata(Some(metadata))?;
    }
    Ok(event)
}

fn check_session_metadata(metadata: Option<&Value>) -> Result<()> {
    use p::projection::{INTERACTION_METADATA_KEY, INTERACTION_STARTERS_KEY};
    if metadata.is_some_and(|m| {
        m.get(INTERACTION_STARTERS_KEY).is_some() || m.get(INTERACTION_METADATA_KEY).is_some()
    }) {
        return Err(err(
            STATUS_PERMISSION_DENIED,
            "interaction starter metadata is host-managed",
        ));
    }
    Ok(())
}

// The generation owns its dispatch table. Each generated service is implemented
// on a separate type, so a handler cannot reach unrelated host capabilities.
struct Fences {
    bundle: String,
    claims: Arc<dyn ports::ClaimLease>,
}
struct SessionStore {
    fences: Arc<Fences>,
    sessions: Arc<dyn ports::SessionRead>,
    commits: Arc<dyn ports::SessionCommit>,
    status: Arc<dyn ports::RuntimeStatus>,
    prepared_commit: Arc<std::sync::Mutex<()>>,
}
struct BundleStorage {
    fences: Arc<Fences>,
    state: Arc<dyn ports::BundleState>,
    transient: Arc<dyn ports::TransientState>,
}
struct TurnRunner {
    fences: Arc<Fences>,
    turns: Arc<dyn ports::TurnControl>,
    status: Arc<dyn ports::RuntimeStatus>,
}
struct ModelCaller {
    bundle: String,
    models: Arc<dyn ports::ModelCalls>,
}
struct EventBus {
    bundle: String,
    events: Option<Arc<EventSource>>,
    sessions: Arc<dyn ports::SessionRead>,
    feed: Arc<dyn ports::EventFeed>,
    commits: Arc<dyn ports::SessionCommit>,
}
struct CatalogReader {
    bundle: String,
    catalog: Arc<dyn ports::OfflineCatalogRead>,
    agents: Arc<dyn ports::AgentCatalog>,
    authorization: Arc<dyn ports::Authorization>,
    served: std::sync::Mutex<ServedCatalogs>,
}
// A bundle reads a scope catalog's descriptors, then fetches each bundle by id
// on the same call context and checks the digest. A session's catalog follows
// its pinned bundle generation while `get_bundle` alone reads the current one,
// so answer from the snapshot already served to that context. Only host-minted
// call scopes qualify: token 0 is shared by every unscoped call.
#[derive(Default)]
struct ServedCatalogs(VecDeque<(u64, Arc<[p::bundle::Bundle]>)>);
impl ServedCatalogs {
    const CAPACITY: usize = 64;
    fn record(&mut self, token: u64, bundles: Arc<[p::bundle::Bundle]>) {
        if token == 0 {
            return;
        }
        self.0.retain(|(t, _)| *t != token);
        if self.0.len() == Self::CAPACITY {
            self.0.pop_front();
        }
        self.0.push_back((token, bundles));
    }
    fn find(&self, token: u64, id: &str) -> Option<p::bundle::Bundle> {
        let (_, bundles) = self.0.iter().find(|(t, _)| token != 0 && *t == token)?;
        bundles.iter().find(|b| b.identity().id == id).cloned()
    }
}
struct ExtensionRegistry {
    prepared_commit: Arc<std::sync::Mutex<()>>,
    prepared_api: Option<Arc<dyn PreparedApi>>,
    extensions: Arc<dyn ports::ExtensionDispatch>,
}
struct ToolHost;
struct BusyLeases;
struct ProviderAccounts {
    accounts: Arc<dyn ports::ProviderAccounts>,
}
struct Interactions {
    bundle: String,
    interactions: Arc<dyn ports::Interactions>,
}
// The same generation lock authorizes and serializes grant consumption.
// A retained offer must not keep a host or generation alive.
struct Prepared {
    issuer: std::sync::Weak<std::sync::Mutex<()>>,
    event: p::Event,
}

macro_rules! runtime_interfaces {
    ($m:ident) => {
        $m! {
            SessionStore => session_store, BundleStorage => bundle_storage, TurnRunner => turn_runner,
            ModelCaller => model_caller, EventBus => event_bus, CatalogReader => catalog_reader,
            ExtensionRegistry => extension_registry, ToolHost => tool_host, BusyLeases => busy_leases,
            ProviderAccounts => provider_accounts, Interactions => interactions,
        }
    };
}

macro_rules! services {
    ($($n:ident => $m:ident),+ $(,)?) => {
        struct Services { $($m: $n,)+ }
    };
}
runtime_interfaces!(services);

/// The runtime reverse interfaces offered before a session host is attached.
pub const RUNTIME_HOST_INTERFACES: &[(&str, u32, u32)] = {
    macro_rules! d { ($($n:ident => $m:ident),+ $(,)?) => { &[$((concat!("hya.native.v3.host.", stringify!($n)), $m::ID, $m::REVISION)),+] }; }
    runtime_interfaces!(d)
};

/// Offer the runtime and tool interfaces to a bundle.
pub fn runtime_host_rpc(
    bundle: &str,
    host: Arc<dyn abi::HostRuntime>,
    prepared_api: Option<Arc<dyn PreparedApi>>,
) -> HostRpc {
    runtime_host_rpc_with_events(bundle, host, prepared_api, None)
}

/// Build the runtime dispatcher with pre-buffer event selection.
pub fn runtime_host_rpc_with_events(
    bundle: &str,
    host: Arc<dyn abi::HostRuntime>,
    prepared_api: Option<Arc<dyn PreparedApi>>,
    events: Option<Arc<EventSource>>,
) -> HostRpc {
    runtime_host_rpc_with_ports(
        bundle,
        ports::HostPorts::from_runtime(host),
        prepared_api,
        events,
    )
}

/// Assemble a generation from explicit capabilities and separate peer services.
pub fn runtime_host_rpc_with_ports(
    bundle: &str,
    ports: ports::HostPorts,
    prepared_api: Option<Arc<dyn PreparedApi>>,
    events: Option<Arc<EventSource>>,
) -> HostRpc {
    let fences = Arc::new(Fences {
        bundle: bundle.into(),
        claims: ports.claims,
    });
    let prepared_commit = Arc::new(std::sync::Mutex::new(()));
    let svc = Arc::new(Services {
        session_store: SessionStore {
            fences: Arc::clone(&fences),
            sessions: Arc::clone(&ports.sessions),
            commits: Arc::clone(&ports.commits),
            status: Arc::clone(&ports.status),
            prepared_commit: Arc::clone(&prepared_commit),
        },
        bundle_storage: BundleStorage {
            fences: Arc::clone(&fences),
            state: ports.state,
            transient: ports.transient,
        },
        turn_runner: TurnRunner {
            fences,
            turns: ports.turns,
            status: ports.status,
        },
        model_caller: ModelCaller {
            bundle: bundle.into(),
            models: ports.models,
        },
        event_bus: EventBus {
            bundle: bundle.into(),
            events,
            sessions: ports.sessions,
            feed: ports.feed,
            commits: ports.commits,
        },
        catalog_reader: CatalogReader {
            bundle: bundle.into(),
            catalog: ports.catalog,
            agents: ports.agents,
            authorization: ports.authorization,
            served: Default::default(),
        },
        extension_registry: ExtensionRegistry {
            prepared_commit,
            prepared_api,
            extensions: ports.extensions,
        },
        tool_host: ToolHost,
        busy_leases: BusyLeases,
        provider_accounts: ProviderAccounts {
            accounts: ports.accounts,
        },
        interactions: Interactions {
            bundle: bundle.into(),
            interactions: ports.interactions,
        },
    });
    macro_rules! route {
        ($($n:ident => $m:ident),+ $(,)?) => {
            HostRpc {
                interfaces: RUNTIME_HOST_INTERFACES.to_vec(),
                dispatch: Some(Arc::new(move |call, pkt| {
                    let svc = Arc::clone(&svc);
                    Box::pin(async move {
                        let o = call.options;
                        let max_msg = if (o.interface_id == session_store::ID
                            && o.method_id == session_store::APPEND_BATCH.id.method)
                            || (o.interface_id == extension_registry::ID
                                && o.method_id == extension_registry::INVOKE_BUNDLE_API.id.method)
                        {
                            BATCH_MESSAGE_BYTES
                        } else {
                            HOST_MESSAGE_BYTES
                        };
                        let r = if pkt.message.len() > max_msg {
                            Err(STATUS_RESOURCE_EXHAUSTED.into())
                        } else {
                            match o.interface_id {
                                $($m::ID => $m::dispatch(&svc.$m, &call, call.grant_revision, o.method_id, o.encoding, pkt).await,)+
                                _ => Err(STATUS_UNIMPLEMENTED.into()),
                            }.and_then(|p| bounded_with(p, max_msg))
                        };
                        Reply::from(r)
                    })
                })),
            }
        };
    }
    runtime_interfaces!(route)
}

trait HostRes<T> {
    fn he(self) -> Result<T>;
}
impl<T> HostRes<T> for std::result::Result<T, abi::HostError> {
    fn he(self) -> Result<T> {
        self.map_err(host_error)
    }
}

macro_rules! helpers {
    ($($fn:ident ($($a:ident : $t:ty),*) -> $ret:ty => $body:expr);* $(;)?) => {
        $(fn $fn($($a: $t),*) -> $ret { $body })*
    };
}
helpers! {
    bounded(p: Encoded<Attachment>) -> Result<Encoded<Attachment>> => bounded_with(p, HOST_MESSAGE_BYTES);
    bounded_with(p: Encoded<Attachment>, max: usize) -> Result<Encoded<Attachment>> => if p.message.len() > max { Err(STATUS_RESOURCE_EXHAUSTED.into()) } else { Ok(p) };
    error(code: StatusCode, msg: String) -> CallError => CallError { code, message: msg, detail: vec![] };
    path(b: Vec<u8>) -> PathBuf => std::ffi::OsString::from_vec(b).into();
    path_bytes(p: &Path) -> Vec<u8> => p.as_os_str().as_bytes().to_vec();
    claim_ns(b: &str) -> &str => if b == FENCE_NAMESPACE { SESSION_FENCE_CLAIMS } else { b };
    limit(v: u32) -> usize => if v == 0 { PAGE_ITEMS } else { (v as usize).min(PAGE_ITEMS) };
    check_writes(n: usize) -> Result<()> => if n > MAX_BATCH_WRITES { Err(err(STATUS_RESOURCE_EXHAUSTED, "too many append operations")) } else { Ok(()) };
    next_cursor(key: [u8; 32], next: usize, end: usize) -> Vec<u8> => if next >= end { vec![] } else { [key.as_slice(), &(next as u64).to_be_bytes()].concat() };
    decode_owner(v: &str) -> Result<p::OwnerRunId> => serde_json::from_value(Value::String(v.to_owned())).map_err(|e| invalid(e.to_string()));
    host_error(e: abi::HostError) -> CallError => {
        use abi::HostError::*;
        let c = match e { NotFound(_) => STATUS_NOT_FOUND, Conflict(_) => STATUS_ABORTED, StaleClaim(_) => STATUS_FAILED_PRECONDITION, InvalidInput(_) => STATUS_INVALID_ARGUMENT, PermissionDenied(_) => STATUS_PERMISSION_DENIED, Unavailable(_) => STATUS_UNAVAILABLE, Cancelled => STATUS_CANCELLED, Storage(_) | Internal(_) => STATUS_INTERNAL };
        error(c, e.to_string())
    };
    perm_err(e: crate::tool::PermissionError) -> CallError => match e { crate::tool::PermissionError::Denied { .. } => error(STATUS_PERMISSION_DENIED, e.to_string()), crate::tool::PermissionError::Unavailable => error(STATUS_UNAVAILABLE, e.to_string()) };
    decode_perm_res(r: Option<w::PermissionResource>) -> Result<Resource> => {
        let r = required(r, "permission resource")?;
        let id = || required(r.identifier, "resource identifier");
        Ok(match r.kind.as_str() {
            "tool" => Resource::Tool(id()?), "glob" => Resource::Glob(id()?), "command" => Resource::Command(id()?),
            "agent" => Resource::Agent(id()?), "url" => Resource::Url(id()?), "web_search" => Resource::WebSearch(id()?),
            "skill" => Resource::Skill(id()?), "any" => Resource::Any,
            "path" => Resource::Path(match r.path { Some(b) => String::from_utf8(b).map_err(|e| invalid(e.to_string()))?, None => id()? }),
            _ => return Err(invalid("unknown permission resource kind")),
        })
    };
    select_json(val: Value, mask: Option<&w::FieldMask>) -> Result<Value> => {
        let Some(mask) = mask.filter(|m| !m.paths.is_empty()) else { return Ok(val); };
        let mut out = Value::Object(Default::default());
        let paths: HashSet<_> = mask.paths.iter().map(String::as_str).collect();
        for p in &paths {
            let keys: Vec<_> = p.split('.').collect();
            if keys.iter().any(|k| k.is_empty()) { return Err(invalid("invalid field mask path")); }
            if p.match_indices('.').any(|(b, _)| paths.contains(&p[..b])) { continue; }
            if let Some(f) = keys.iter().try_fold(&val, |n, k| n.get(*k)) {
                let mut t = &mut out;
                for k in keys { t = &mut t[k]; }
                *t = f.clone();
            }
        }
        Ok(out)
    };
}

fn err(code: StatusCode, msg: &str) -> CallError {
    error(code, msg.into())
}
fn ok<T>(msg: T) -> Response<T> {
    Ok(Packet::new(msg))
}
fn ok_with<T: Default>(f: impl FnOnce(&mut Request<T>) -> Result<()>) -> Response<T> {
    let mut r = Packet::default();
    f(&mut r)?;
    Ok(r)
}
fn text<M>(pkt: &mut Request<M>, v: &str) -> Result<(String, Option<w::AttachmentRef>)> {
    if v.len() <= INLINE_TEXT_BYTES {
        return Ok((v.to_owned(), None));
    }
    Ok((
        String::new(),
        Some(pkt.attach(Attachment::Slab(Slab::new(MEDIA_TEXT, v.as_bytes().into())))?),
    ))
}
fn text_att<M>(pkt: &mut Request<M>, v: String) -> Result<w::AttachmentRef> {
    pkt.attach(Attachment::Slab(Slab::new(
        MEDIA_TEXT,
        v.into_bytes().into_boxed_slice(),
    )))
}
fn mask<'a>(
    m: Option<&'a w::FieldMask>,
    allowed: &[&str],
    defaults: &[&'a str],
) -> Result<HashSet<&'a str>> {
    let Some(m) = m.filter(|m| !m.paths.is_empty()) else {
        return Ok(defaults.iter().copied().collect());
    };
    if m.paths.iter().any(|p| !allowed.contains(&p.as_str())) {
        return Err(invalid("unknown field mask path"));
    }
    Ok(m.paths.iter().map(String::as_str).collect())
}
fn cursor(page: Option<&w::Page>, query: &impl Serialize) -> Result<(usize, usize, [u8; 32])> {
    use sha2::{Digest as _, Sha256};
    let key: [u8; 32] = Sha256::digest(
        serde_json::to_vec(query).map_err(|e| error(STATUS_INTERNAL, e.to_string()))?,
    )
    .into();
    let Some(p) = page else {
        return Ok((0, PAGE_ITEMS, key));
    };
    let off = match p.cursor.as_slice() {
        [] => 0,
        [tag @ .., a, b, c, d, e, f, g, h] if tag == key => {
            usize::try_from(u64::from_be_bytes([*a, *b, *c, *d, *e, *f, *g, *h]))
                .map_err(|_| invalid("invalid page cursor"))?
        }
        _ => {
            return Err(invalid(
                "page cursor belongs to a different query or revision",
            ));
        }
    };
    Ok((off, limit(p.limit), key))
}
fn fits_with<M: Serialize>(enc: u32, msg: &M, pb_len: usize, max: usize) -> Result<bool> {
    if enc == ENCODING_PROTOBUF {
        return Ok(pb_len <= max);
    }
    Ok(serde_json::to_vec(msg)
        .map_err(|e| error(STATUS_INTERNAL, e.to_string()))?
        .len()
        <= max)
}
fn fits<M: Serialize>(enc: u32, msg: &M, pb_len: usize) -> Result<bool> {
    fits_with(enc, msg, pb_len, HOST_MESSAGE_BYTES)
}
async fn frame<M: WireMessage>(call: &Incoming, pkt: Request<M>) -> Result<()> {
    let b = FrameBatch {
        items: std::num::NonZeroU64::MIN,
        packet: pkt,
    }
    .encode(call.options.encoding)?;
    call.send_frame(b.items.get(), bounded(b.packet)?)
        .await
        .map_err(Into::into)
}
async fn cancellable<T>(
    call: &Incoming,
    run: impl AsyncFnOnce(CancellationToken) -> std::result::Result<T, abi::HostError>,
) -> Result<T> {
    let cancel = CancellationToken::new();
    let _guard = cancel.clone().drop_guard();
    let fut = run(cancel.clone());
    tokio::pin!(fut);
    tokio::select! {
        res = &mut fut => res.he(),
        _ = call.cancelled() => { cancel.cancel(); let _ = fut.await; Err(STATUS_CANCELLED.into()) }
    }
}

pub fn event_kind(event: &p::Event) -> &'static str {
    macro_rules! ek { ($($v:ident => $s:literal),+ $(,)?) => { match event { $(p::Event::$v { .. } => $s,)+ } }; }
    ek! {
        SessionCreated => "session_created", InitialContextRecorded => "initial_context_recorded",
        InitialContextInvalidated => "initial_context_invalidated", SessionAgentModelOverrideSet => "session_agent_model_override_set",
        SessionPermissionModeSet => "session_permission_mode_set", SessionTitled => "session_titled",
        SessionMetadataSet => "session_metadata_set", SessionInstructionsSet => "session_instructions_set",
        InteractionStarterRecorded => "interaction_starter_recorded", SessionArchived => "session_archived",
        SessionUnarchived => "session_unarchived", SessionEphemeralSet => "session_ephemeral_set",
        SessionRootsSet => "session_roots_set",
        AgentSwitched => "agent_switched", ModelSwitched => "model_switched", CommandExecuted => "command_executed",
        MessageStarted => "message_started", TurnBindingRecorded => "turn_binding_recorded",
        UserPromptContextRecorded => "user_prompt_context_recorded", MessageFinished => "message_finished",
        PartDeleted => "part_deleted", StepStarted => "step_started", StepFinished => "step_finished",
        PermissionBatchDecided => "permission_batch_decided", PermissionGrantIssued => "permission_grant_issued",
        PermissionGrantBudgetChanged => "permission_grant_budget_changed", PermissionGrantRevoked => "permission_grant_revoked",
        TextStart => "text_start", TextDelta => "text_delta", TextReplace => "text_replace", TextEnd => "text_end",
        ReasoningStart => "reasoning_start", ReasoningDelta => "reasoning_delta", ReasoningEnd => "reasoning_end",
        ReasoningReplace => "reasoning_replace", ToolInputStart => "tool_input_start", ToolInputDelta => "tool_input_delta",
        ToolCallRequested => "tool_call_requested", ToolResult => "tool_result", ToolError => "tool_error",
        ToolPartUpdated => "tool_part_updated", ContextCompacted => "context_compacted", SessionForked => "session_forked",
        UsageRecorded => "usage_recorded", TodosUpdated => "todos_updated", FilesChanged => "files_changed",
        FilesObserved => "files_observed", JobStarted => "job_started", JobFinished => "job_finished", JobNotified => "job_notified", SessionReverted => "session_reverted", SessionUnreverted => "session_unreverted",
        Error => "error", Extension => "extension",
    }
}

fn exceeds_inline_limit(res: &w::Envelope, encoding: u32) -> Result<bool> {
    Ok(res.encoded_len() > INLINE_TEXT_BYTES
        || (encoding == ENCODING_PROTOJSON
            && serde_json::to_vec(res)
                .map_err(|e| error(STATUS_INTERNAL, e.to_string()))?
                .len()
                > INLINE_TEXT_BYTES))
}

pub(in crate::tool_loader::v3) fn bounded_envelope<M>(
    pkt: &mut Request<M>,
    item: &p::Envelope,
    encoding: u32,
) -> Result<w::Envelope> {
    let cp = pkt.attachments.len();
    let mut res = encode_envelope(pkt, item)?;
    if exceeds_inline_limit(&res, encoding)? {
        pkt.attachments.truncate(cp);
        res.event = Some(attached_event(pkt, event_kind(&item.event), &item.event)?);
    }
    Ok(res)
}

macro_rules! wire_conv {
    ($($fn:ident<$M:ident>($($a:ident : $t:ty),*) -> $ret:ty => $body:expr);* $(;)?) => {
        $(fn $fn<$M>($($a: $t),*) -> $ret { $body })*
    };
}
wire_conv! {
    decode_claim<M>(req: &Request<M>, c: &h::ClaimRequest) -> Result<abi::BundleClaimRequest> => Ok(abi::BundleClaimRequest {
        bundle: claim_ns(&c.bundle).into(), resource_key: c.resource_key.clone(), owner_id: c.owner_id.clone(), ttl_millis: c.ttl_millis, metadata: body(req, &c.metadata)?,
    });
    decode_lease<M>(req: &Request<M>, l: &h::ClaimLease) -> Result<abi::BundleClaimLease> => Ok(abi::BundleClaimLease {
        bundle: claim_ns(&l.bundle).into(), resource_key: l.resource_key.clone(), owner_id: l.owner_id.clone(), epoch: l.epoch, expires_at_millis: l.expires_at_millis, metadata: body(req, &l.metadata)?,
    });
    encode_lease<M>(out: &mut Request<M>, l: abi::BundleClaimLease) -> Result<h::ClaimLease> => Ok(h::ClaimLease {
        bundle: if l.bundle == SESSION_FENCE_CLAIMS { FENCE_NAMESPACE.into() } else { l.bundle },
        resource_key: l.resource_key, owner_id: l.owner_id, epoch: l.epoch, expires_at_millis: l.expires_at_millis, metadata: Some(json(out, &l.metadata)?),
    });
}

fn own(caller: &str, bundle: &str, op: &str) -> Result<()> {
    if bundle == caller {
        return Ok(());
    }
    Err(host_error(abi::HostError::PermissionDenied(format!(
        "bundle `{}` cannot perform `{op}` in namespace `{bundle}`",
        caller
    ))))
}

impl Fences {
    fn check_claim_ns(&self, bundle: &str, meta: &Value) -> Result<()> {
        let ok = if bundle == SESSION_FENCE_CLAIMS {
            meta.get("holder").and_then(Value::as_str) == Some(&self.bundle)
        } else {
            bundle == self.bundle
        };
        if !ok {
            return Err(error(
                STATUS_PERMISSION_DENIED,
                format!("bundle {} cannot mutate claims in {bundle}", self.bundle),
            ));
        }
        Ok(())
    }
    fn check_claim_req(&self, r: &abi::BundleClaimRequest) -> Result<()> {
        self.check_claim_ns(&r.bundle, &r.metadata)?;
        if r.bundle == SESSION_FENCE_CLAIMS {
            let _: SessionId = parse(&r.resource_key)?;
            let _: p::OwnerRunId = decode_owner(&r.owner_id)?;
        }
        Ok(())
    }
    async fn stored_holder(&self, key: &str) -> Result<abi::BundleClaimLease> {
        let lease = self
            .claims
            .read_claim(SESSION_FENCE_CLAIMS, key)
            .await
            .he()?
            .ok_or_else(|| {
                err(
                    STATUS_FAILED_PRECONDITION,
                    "session fence is no longer active",
                )
            })?;
        self.check_claim_ns(&lease.bundle, &lease.metadata)?;
        Ok(lease)
    }
    async fn check_claim_lease(&self, l: &abi::BundleClaimLease) -> Result<()> {
        self.check_claim_ns(&l.bundle, &l.metadata)?;
        if l.bundle == SESSION_FENCE_CLAIMS {
            self.stored_holder(&l.resource_key).await?;
        }
        Ok(())
    }
    async fn fence(&self, fence: Option<&w::SessionFence>) -> Result<Option<ActorClaim>> {
        let Some(f) = fence else {
            return Ok(None);
        };
        if f.holder_bundle != self.bundle {
            return Err(err(
                STATUS_PERMISSION_DENIED,
                "session fence holder does not match the caller",
            ));
        }
        let actor_id: SessionId = parse(if f.actor.is_empty() {
            &f.session
        } else {
            &f.actor
        })?;
        if !f.session.is_empty() && parse::<SessionId>(&f.session)? != actor_id {
            return Err(invalid("fence session and actor differ"));
        }
        let live = self.stored_holder(&actor_id.to_string()).await?;
        let owner_run_id = decode_owner(&f.owner_run_id)?;
        if live.epoch != f.epoch || live.owner_id != owner_run_id.as_uuid().to_string() {
            return Err(err(STATUS_FAILED_PRECONDITION, "stale session fence"));
        }
        Ok(Some(ActorClaim {
            actor_id,
            epoch: ActorEpoch::from_storage(f.epoch),
            owner_run_id,
        }))
    }
}

macro_rules! rpc_impl {
    (tool { $($m:ident ($c:ident, $scope:ident, $r:ident: $in:ty) -> $out:ty => $body:expr),* $(,)? }) => {
        impl tool_host::Handler<Incoming, Attachment> for ToolHost {
            $(async fn $m(&self, $c: &Incoming, mut $r: Request<$in>) -> Response<$out> {
                let _ = &mut $r;
                let $scope = $c.tool_scope()?;
                let _active = $scope.active()?;
                #[allow(dead_code)]
                fn ok_with(f: impl FnOnce(&mut Request<$out>) -> Result<()>) -> Response<$out> {
                    let mut out = Packet::<$out, _>::default();
                    f(&mut out)?;
                    Ok(out)
                }
                $body
            })*
        }
    };
    ($svc:ident for $handler:ident { $($m:ident ($s:ident, $c:ident, $r:ident: $in:ty) -> $out:ty => $body:expr),* $(,)? }) => {
        impl $svc::Handler<Incoming, Attachment> for $handler {
            $(async fn $m(&$s, $c: &Incoming, mut $r: Request<$in>) -> Response<$out> {
                let _ = &mut $r;
                #[allow(dead_code)]
                fn ok_with(f: impl FnOnce(&mut Request<$out>) -> Result<()>) -> Response<$out> {
                    let mut out = Packet::<$out, _>::default();
                    f(&mut out)?;
                    Ok(out)
                }
                $body
            })*
        }
    };
}

impl busy_leases::Handler<Incoming, Attachment> for BusyLeases {}

mod catalog;
mod events;
mod extensions;
mod models;
mod pending;
mod sessions;
mod state;
mod tools;
mod turns;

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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
