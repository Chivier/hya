use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::sync::{Arc, Mutex};

use crate::engine::hooks::*;
use crate::tool::host_runtime::{HostError, NativeTurnAdmitInput, NativeTurnAdmitOutcome};
use crate::tool::{Action, AskOutcome, Decision, PermissionToolCall, Resource, glob_match};
use crate::tool_loader::{
    Attachment, EventStager, Slab, v3_event_kind, wire_finish_cause, wire_model_ref,
};
use futures::future::BoxFuture;
use hya_domain::domain::{Envelope, Event, FinishReason, ModelRef, SessionId};
use hya_native_v3_wire::{
    dispatch::bundle::hook,
    ffi,
    rpc::{CallError, Packet},
    wire::{self as w, bundle as b},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::{AppHostRuntime, PeerSource, lock};
use crate::app::native_rpc::{Peer, attach_json_val, box_async, decode_json_as};

/// A service-bound observer cannot replay events sent before its conduit exists.
/// Load it during preparation so the normal eager START precedes publication.
pub(super) fn needs_eager_start(
    desc: &w::handshake::DescribeResponse,
    services: &[Arc<super::Service>],
) -> bool {
    use w::handshake::registration::Descriptor;

    desc.registrations.iter().any(|registration| {
        let Some(Descriptor::Hook(hook)) = &registration.descriptor else {
            return false;
        };
        hook.health_service_handle
            .is_some_and(|id| services.iter().any(|s| s.handle == id))
            && hook
                .interests
                .iter()
                .any(|row| row.mode == b::HookMode::Observe as i32)
    })
}

type Input = b::intercept_request::Input;
type Outcome = b::intercept_response::Outcome;
type Result<T> = std::result::Result<T, HostError>;

pub(super) mod observe {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};

    use crate::tool_loader::{Conduit, Slab};
    use hya_domain::domain::SessionId;
    use hya_native_v3_wire::{ffi::*, rpc::Packet, wire::stream::HookObservation};
    use serde::Serialize;

    use crate::app::lock_unpoison as lock;
    use crate::app::native_rpc::LazyLoaded;

    struct Resolved {
        conduit: Conduit,
        encoding: u32,
        max_bytes: usize,
    }
    enum Target {
        Eager(Resolved),
        Lazy {
            loaded: Arc<LazyLoaded>,
            name: String,
            /// Set only once the conduit is taken; `gate` makes that happen once.
            resolved: OnceLock<Resolved>,
            gate: Mutex<()>,
            /// Set while a background load of the library runs.
            loading: Arc<AtomicBool>,
        },
    }

    pub(in crate::app::native_v3) struct ObservationSink {
        target: Target,
        dropped: AtomicU64,
        key: AtomicU64,
    }

    impl ObservationSink {
        pub(in crate::app::native_v3) fn new(conduit: Conduit, encoding: u32) -> Self {
            let max_bytes =
                conduit.config().session_byte_cap as usize - size_of::<ConduitRecordHeader>();
            Self {
                target: Target::Eager(Resolved {
                    conduit,
                    encoding,
                    max_bytes,
                }),
                key: AtomicU64::new(1),
                dropped: AtomicU64::new(0),
            }
        }

        pub(in crate::app::native_v3) fn lazy(loaded: Arc<LazyLoaded>, name: String) -> Self {
            Self {
                target: Target::Lazy {
                    loaded,
                    name,
                    resolved: OnceLock::new(),
                    gate: Mutex::new(()),
                    loading: Arc::default(),
                },
                key: AtomicU64::new(1),
                dropped: AtomicU64::new(0),
            }
        }

        /// `None` while a lazy library is not loaded: observations are sent from async event
        /// paths, so the load runs in the background instead of inline.
        fn resolve(&self) -> std::result::Result<Option<&Resolved>, String> {
            let (loaded, name, cell, gate, loading) = match &self.target {
                Target::Eager(r) => return Ok(Some(r)),
                Target::Lazy {
                    loaded,
                    name,
                    resolved,
                    gate,
                    loading,
                } => (loaded, name, resolved, gate, loading),
            };
            if let Some(r) = cell.get() {
                return Ok(Some(r));
            }
            let Some(raw) = loaded.get_if_loaded() else {
                if !loading.swap(true, Ordering::AcqRel) {
                    let (loaded, loading) = (Arc::clone(loaded), Arc::clone(loading));
                    tokio::spawn(crate::tool::deadline::inherit(async move {
                        if let Err(error) = loaded.get_or_load_async().await {
                            tracing::warn!(%error, "cannot load native library for hook observations");
                        }
                        loading.store(false, Ordering::Release);
                    }));
                }
                return Ok(None);
            };
            let _gate = lock(gate);
            if let Some(r) = cell.get() {
                return Ok(Some(r));
            }
            let id = raw
                .conduits
                .iter()
                .find(|g| g.name == *name)
                .and_then(|g| g.conduit.as_ref())
                .ok_or_else(|| format!("missing observe conduit {name:?}"))?
                .id;
            let conduit = raw
                .client()
                .take_conduit(id)
                .map_err(|c| format!("take observe conduit {name:?}: status {c}"))?;
            let max_bytes =
                conduit.config().session_byte_cap as usize - size_of::<ConduitRecordHeader>();
            Ok(Some(cell.get_or_init(|| Resolved {
                conduit,
                encoding: raw.encoding as u32,
                max_bytes,
            })))
        }

        pub(super) fn next_key(&self) -> u64 {
            self.key.fetch_add(1, Ordering::Relaxed)
        }

        pub(in crate::app::native_v3) fn send(
            &self,
            key: u64,
            handle: u64,
            point: &str,
            session: Option<SessionId>,
            value: &impl Serialize,
        ) {
            let r = match self.resolve() {
                Ok(Some(r)) => r,
                Ok(None) => {
                    self.dropped.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                Err(error) => {
                    tracing::warn!(%error, point, "cannot load observe conduit for hook observation");
                    return;
                }
            };
            let obs = serde_json::to_vec(value)
                .map_err(|e| e.to_string())
                .and_then(|payload_json| {
                    let o = HookObservation {
                        handle,
                        hook_point_id: point.into(),
                        session: session.map(|s| s.to_string()),
                        payload_json,
                    };
                    Packet::<_, ()>::new(o)
                        .encode(r.encoding)
                        .map(|p| p.message)
                        .map_err(|e| e.to_string())
                });
            match obs {
                Ok(data) if data.len() <= r.max_bytes => {
                    let media = if r.encoding == ENCODING_PROTOJSON {
                        MEDIA_JSON
                    } else {
                        MEDIA_OPAQUE
                    };
                    let status = r.conduit.push_observation(
                        session,
                        key,
                        Slab::new(media, data.into_boxed_slice()),
                    );
                    if status != STATUS_OK {
                        let total = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                        if total.is_power_of_two() {
                            tracing::warn!(%status, total, point, "hook observation dropped");
                        }
                    }
                }
                Ok(_) => tracing::warn!(point, "hook observation exceeds the conduit record limit"),
                Err(error) => tracing::warn!(%error, point, "cannot encode hook observation"),
            }
        }
    }
}

use observe::ObservationSink;

impl PeerSource<'_> {
    fn sink(self, name: &str) -> Result<Arc<ObservationSink>> {
        match self {
            Self::Eager(l) => {
                let id = l
                    .conduits
                    .iter()
                    .find(|g| g.name == name)
                    .and_then(|g| g.conduit.as_ref())
                    .ok_or_else(|| bad(format!("missing observe conduit {name:?}")))?
                    .id;
                Ok(Arc::new(ObservationSink::new(
                    l.client()
                        .take_conduit(id)
                        .map_err(|c| hook_err(c.into()))?,
                    l.encoding as u32,
                )))
            }
            Self::Lazy(l) => {
                if !l.description.conduits.iter().any(|c| c.name == name) {
                    return Err(bad(format!("missing observe conduit {name:?}")));
                }
                Ok(Arc::new(ObservationSink::lazy(
                    Arc::clone(l),
                    name.to_owned(),
                )))
            }
        }
    }
    pub(crate) fn hook_entries(
        self,
        bundle: &crate::bundle::Bundle,
        host: &Arc<AppHostRuntime>,
        req_appr: bool,
    ) -> std::result::Result<Vec<HookEntry>, crate::core_kernel::CoreError> {
        let id = &bundle.identity().id;
        let inv = |e: HostError| {
            crate::core_kernel::CoreError::Invalid(format!("bundle `{id}` native hooks: {e}"))
        };
        let (mut out, mut has_appr, mut sinks) = (Vec::new(), false, HashMap::new());
        for reg in &self.desc().registrations {
            let Some(w::handshake::registration::Descriptor::Hook(desc)) = &reg.descriptor else {
                continue;
            };
            if !bundle.runtime().is_some_and(|r| {
                r.capabilities
                    .contains(&crate::bundle::PreparedNativeCapability::Hooks)
            }) {
                return Err(inv(bad("registration requires the hooks capability")));
            }
            let hook =
                Arc::new(Hook::new(id, self, reg.handle, desc, host, &mut sinks).map_err(inv)?);
            has_appr |= hook
                .rows("permission.approve")
                .iter()
                .any(|r| r.sink.is_none());
            let mut tool_hooks = Vec::new();
            for (pt, rows) in &hook.interests {
                let Some(pt @ (HookPoint::ToolExecuteBefore | HookPoint::ToolExecuteAfter)) =
                    HookPoint::from_name(pt)
                else {
                    continue;
                };
                for i in rows {
                    let mode = if i.sink.is_some() {
                        HookMode::Observe
                    } else {
                        HookMode::Intercept
                    };
                    let mut row = HostToolHook::new(
                        pt,
                        i.tool_matcher.clone(),
                        mode,
                        Arc::new(ToolHook {
                            hook: hook.clone(),
                            interest: i.clone(),
                        }),
                    );
                    if i.sink.is_none() {
                        row = if pt == HookPoint::ToolExecuteBefore {
                            row.caching_grants()
                        } else {
                            row.ordered_completion()
                        };
                    }
                    tool_hooks.push(row);
                }
            }
            out.push(
                HookEntry::new(hook.clone())
                    .with_tool_hooks(tool_hooks.into())
                    .with_chat_params_hook(hook.clone())
                    .with_scoped_hook(hook),
            );
        }
        if req_appr && !has_appr {
            return Err(inv(bad(
                "permission modes require a permission.approve interceptor",
            )));
        }
        Ok(out)
    }
}

#[derive(Clone)]
struct Interest {
    sink: Option<Arc<ObservationSink>>,
    key: u64,
    agents: Vec<String>,
    event_kinds: Vec<String>,
    tool_matcher: HookMatcher,
    history: ChatParamsScope,
    fields: Vec<String>,
}

impl Interest {
    fn matches(&self, agent: Option<&str>, kind: Option<&str>) -> bool {
        (self.agents.is_empty()
            || agent.is_some_and(|a| self.agents.iter().any(|p| glob_match(p, a))))
            && (self.event_kinds.is_empty()
                || kind.is_some_and(|k| self.event_kinds.iter().any(|p| glob_match(p, k))))
    }
    fn observe(&self, handle: u64, point: &str, session: Option<SessionId>, val: &impl Serialize) {
        if let Some(sink) = &self.sink {
            sink.send(self.key, handle, point, session, val);
        }
    }
}

#[derive(Default)]
struct Decisions {
    turn: Option<u64>,
    turn_replies: HashMap<Vec<u8>, b::InterceptResponse>,
    session_replies: HashMap<Vec<u8>, b::InterceptResponse>,
}

struct Hook {
    id: String,
    bundle: String,
    handle: u64,
    peer: Peer,
    host: Arc<AppHostRuntime>,
    points: Vec<HookPoint>,
    declared: Vec<String>,
    interests: HashMap<String, Vec<Interest>>,
    permission_identity: Option<[u8; 32]>,
    decisions: Mutex<HashMap<SessionId, Arc<Mutex<Decisions>>>>,
}

const CHAT_FIELDS: &[&str] = &[
    "model",
    "system",
    "temperature",
    "top_p",
    "max_output_tokens",
    "reasoning_effort",
    "extra",
    "messages",
    "tools",
];

impl Hook {
    fn new(
        bundle: &str,
        src: PeerSource<'_>,
        handle: u64,
        desc: &b::HookRegistration,
        host: &Arc<AppHostRuntime>,
        sinks: &mut HashMap<String, Arc<ObservationSink>>,
    ) -> Result<Self> {
        let permission_identity = desc
            .permission_identity
            .as_deref()
            .map(|b| {
                b.try_into()
                    .map_err(|_| bad("permission_identity must contain 32 bytes"))
            })
            .transpose()?;
        let mut hook = Self {
            id: format!("{bundle}/hook/{handle}"),
            bundle: bundle.to_owned(),
            handle,
            peer: src.peer(),
            host: host.clone(),
            points: Vec::new(),
            declared: Vec::new(),
            interests: HashMap::new(),
            permission_identity,
            decisions: Mutex::default(),
        };
        let is_custom = |pt: &str| {
            pt.split_once(':')
                .is_some_and(|(o, l)| o == bundle && !l.is_empty())
        };
        let mut seen_decl = HashSet::new();
        for pt in desc
            .declared_points
            .iter()
            .chain(&src.desc().declared_points)
        {
            if !is_custom(pt) {
                return Err(bad(format!("invalid custom point {pt:?}")));
            }
            if seen_decl.insert(pt.as_str()) && desc.declared_points.contains(pt) {
                hook.declared.push(pt.clone());
            }
        }
        for row in &desc.interests {
            let pt = resolve_point(row)?;
            let builtin = HookPoint::from_name(pt);
            let custom = is_custom(pt);
            let obs_only = matches!(
                pt,
                "event"
                    | "session.start"
                    | "session.end"
                    | "session.idle"
                    | "session.error"
                    | "compaction.after"
                    | "provider.attempt"
                    | "interaction.requested"
                    | "interaction.resolved"
            );
            if builtin.is_none() && !obs_only && !custom {
                return Err(bad(format!("unknown hook point {pt:?}")));
            }
            if custom && !hook.declared.iter().any(|n| n == pt) {
                hook.declared.push(pt.to_owned());
            }
            let sink = match row.mode() {
                b::HookMode::Observe => Some(match sinks.get(&row.observe_conduit) {
                    Some(s) => s.clone(),
                    None => {
                        let s = src.sink(&row.observe_conduit)?;
                        sinks.insert(row.observe_conduit.clone(), s.clone());
                        s
                    }
                }),
                b::HookMode::Intercept if !obs_only && row.observe_conduit.is_empty() => None,
                _ => return Err(bad(format!("invalid mode for {pt}"))),
            };
            let tool_pt = matches!(
                builtin,
                Some(HookPoint::ToolExecuteBefore | HookPoint::ToolExecuteAfter)
            );
            let bad_match = (!tool_pt && (!row.tools.is_empty() || !row.tool_matcher.is_empty()))
                || (!row.event_kinds.is_empty()
                    && !matches!(pt, "event" | "session.idle" | "session.error"))
                || (!row.agents.is_empty()
                    && !matches!(
                        pt,
                        "tool.visibility"
                            | "turn.admit"
                            | "chat.params"
                            | "model.fallback"
                            | "permission.ask"
                            | "permission.approve"
                            | "provider.select_account"
                            | "provider.attempt"
                            | "interaction.requested"
                            | "interaction.resolved"
                    ))
                || (!row.tools.is_empty() && !row.tool_matcher.is_empty());
            if bad_match {
                return Err(bad(format!("unsupported matcher for {pt}")));
            }
            let pat = if row.tools.is_empty() {
                row.tool_matcher.clone()
            } else {
                row.tools.join("|")
            };
            let tool_matcher = if pat.is_empty() {
                HookMatcher::default()
            } else {
                HookMatcher::parse(&pat, pt == "tool.execute.after").map_err(bad)?
            };
            let fields = row
                .chat_fields
                .as_ref()
                .map_or_else(Vec::new, |m| m.paths.clone());
            if fields.iter().any(|f| !CHAT_FIELDS.contains(&f.as_str()))
                || ((row.chat_history != 0 || row.chat_fields.is_some()) && pt != "chat.params")
            {
                return Err(bad(format!("invalid chat field projection for {pt}")));
            }
            // Still accepted so older bundles register; the value is never projected or patched.
            if fields.iter().any(|f| f == "top_p") {
                tracing::warn!(hook_id = hook.id, "chat.params field top_p is unsupported");
            }
            let history = match b::ChatHistory::try_from(row.chat_history) {
                Ok(b::ChatHistory::ParamsOnly) => ChatParamsScope::ParamsOnly,
                Ok(b::ChatHistory::LastMessage) => ChatParamsScope::LastMessage,
                Ok(b::ChatHistory::FullHistory) => ChatParamsScope::FullHistory,
                Err(_) => return Err(bad("invalid chat history scope")),
            };
            let key = sink.as_ref().map_or(0, |s| s.next_key());
            let rows = hook.interests.entry(pt.to_owned()).or_default();
            if sink.is_none() && !tool_pt && rows.iter().any(|r| r.sink.is_none()) {
                return Err(bad(format!(
                    "only one interceptor per registration for {pt}"
                )));
            }
            rows.push(Interest {
                sink,
                key,
                agents: row.agents.clone(),
                event_kinds: row.event_kinds.clone(),
                tool_matcher,
                history,
                fields,
            });
            if let Some(hp) = builtin.or_else(|| {
                matches!(pt, "session.idle" | "session.error").then_some(HookPoint::EventObserve)
            }) && !hook.points.contains(&hp)
            {
                hook.points.push(hp);
            }
        }
        if hook.points.iter().any(|p| {
            matches!(
                p,
                HookPoint::PermissionAsk | HookPoint::PermissionApprove | HookPoint::ToolVisibility
            )
        }) && !hook.points.contains(&HookPoint::SessionEnd)
        {
            hook.points.push(HookPoint::SessionEnd);
        }
        Ok(hook)
    }

    fn rows(&self, point: &str) -> &[Interest] {
        self.interests.get(point).map_or(&[], Vec::as_slice)
    }

    fn intercept(
        &self,
        point: HookPoint,
        session: Option<SessionId>,
    ) -> Packet<b::InterceptRequest, Attachment> {
        let wp = wire_point(point);
        Packet::new(b::InterceptRequest {
            handle: self.handle,
            session: session.map(|s| s.to_string()),
            point: wp as i32,
            hook_point_id: if wp == b::HookPoint::Unspecified {
                point.name().into()
            } else {
                String::new()
            },
            input: None,
        })
    }

    async fn call(
        &self,
        point: HookPoint,
        session: Option<SessionId>,
        input: Input,
    ) -> Result<Option<Outcome>> {
        let mut pkt = self.intercept(point, session);
        pkt.message.input = Some(input);
        Ok(self
            .peer
            .call_staged(hook::INTERCEPT, session, pkt, None, hook_err)
            .await?
            .message
            .outcome)
    }

    fn selected<T: Serialize>(
        &self,
        point: HookPoint,
        session: Option<SessionId>,
        agent: Option<&str>,
        val: &T,
    ) -> bool {
        let mut intercept = false;
        for row in self
            .rows(point.name())
            .iter()
            .filter(|r| r.matches(agent, None))
        {
            if row.sink.is_some() {
                row.observe(self.handle, point.name(), session, val);
            } else {
                intercept = true;
            }
        }
        intercept
    }

    async fn decision(
        &self,
        point: HookPoint,
        session: Option<SessionId>,
        pkt: Packet<b::InterceptRequest, Attachment>,
    ) -> Result<Option<Outcome>> {
        let Some(session) = session else {
            return Ok(self
                .peer
                .call_staged(hook::INTERCEPT, None, pkt, None, hook_err)
                .await?
                .message
                .outcome);
        };
        let engine = self.host.engine()?;
        let Some(key) = decision_key(&pkt)? else {
            return Ok(self
                .peer
                .call_staged(hook::INTERCEPT, Some(session), pkt, None, hook_err)
                .await?
                .message
                .outcome);
        };
        let cache = {
            let mut m = lock(&self.decisions);
            if m.len() == 1024 && !m.contains_key(&session) {
                m.clear();
            }
            m.entry(session).or_default().clone()
        };
        let turn = {
            let mut d = lock(&cache);
            let turn = engine.active_turn_identity(session);
            if d.turn != turn {
                d.turn = turn;
                d.turn_replies.clear();
            }
            if let Some(r) = d
                .turn_replies
                .get(&key)
                .or_else(|| d.session_replies.get(&key))
            {
                return Ok(r.outcome.clone());
            }
            turn
        };
        let res = self
            .peer
            .call_staged(hook::INTERCEPT, Some(session), pkt, None, hook_err)
            .await?
            .message;
        validate_decision(point, res.outcome.as_ref())?;
        let mut d = lock(&cache);
        let replies = match b::DecisionScope::try_from(res.decision_scope) {
            Ok(b::DecisionScope::Session) => Some(&mut d.session_replies),
            Ok(b::DecisionScope::Turn)
                if turn.is_some()
                    && d.turn == turn
                    && engine.active_turn_identity(session) == turn =>
            {
                Some(&mut d.turn_replies)
            }
            Ok(_) => None,
            Err(_) => return Err(bad("invalid decision_scope")),
        };
        if let Some(map) = replies {
            if map.len() == 256 && !map.contains_key(&key) {
                map.clear();
            }
            map.insert(key, res.clone());
        }
        Ok(res.outcome)
    }
}

/// Replies are reused per tool input, not per call; a truncated input is never reused.
fn decision_key(pkt: &Packet<b::InterceptRequest, Attachment>) -> Result<Option<Vec<u8>>> {
    let mut msg = pkt.message.clone();
    let perm = match msg.input.as_mut() {
        Some(Input::PermissionAsk(p)) => Some(p),
        Some(Input::PermissionApprove(a)) => a.permission.as_mut(),
        _ => None,
    };
    if let Some(p) = perm {
        if p.tool_input_truncated {
            return Ok(None);
        }
        if let Some(c) = p.call.as_mut() {
            c.call_id.clear();
        }
    }
    let mut key = serde_json::to_vec(&msg).map_err(|e| bad(e.to_string()))?;
    for a in &pkt.attachments {
        let bytes = match a {
            Attachment::Bytes { data, .. } => &data[..],
            Attachment::Slab(s) => s.bytes(),
        };
        key.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
        key.extend_from_slice(bytes);
    }
    Ok(Some(key))
}

fn bad(m: impl Into<String>) -> HostError {
    HostError::InvalidInput(m.into())
}
// A missing resource is not transient load. Keep NOT_FOUND distinct so it
// never surfaces as an `overloaded` turn failure.
fn hook_err(e: CallError) -> HostError {
    match e.code {
        ffi::STATUS_CANCELLED => HostError::Cancelled,
        ffi::STATUS_PERMISSION_DENIED => HostError::PermissionDenied(e.to_string()),
        ffi::STATUS_INVALID_ARGUMENT => bad(e.to_string()),
        ffi::STATUS_NOT_FOUND => HostError::NotFound(e.to_string()),
        _ => HostError::Unavailable(e.to_string()),
    }
}
fn attach<M>(pkt: &mut Packet<M, Attachment>, val: &impl Serialize) -> Result<w::AttachmentRef> {
    attach_json_val(pkt, val, hook_err)
}
fn body<M, T: DeserializeOwned>(pkt: &Packet<M, Attachment>, r: &w::AttachmentRef) -> Result<T> {
    decode_json_as(pkt, r, hook_err)
}

fn wire_point(point: HookPoint) -> b::HookPoint {
    match point {
        HookPoint::ToolExecuteBefore => b::HookPoint::ToolExecuteBefore,
        HookPoint::ToolExecuteAfter => b::HookPoint::ToolExecuteAfter,
        HookPoint::ToolVisibility => b::HookPoint::ToolVisibility,
        HookPoint::CompactionBefore => b::HookPoint::CompactionBefore,
        HookPoint::CompactionAfter => b::HookPoint::CompactionAfter,
        HookPoint::SessionStart => b::HookPoint::SessionStart,
        HookPoint::SessionEnd => b::HookPoint::SessionEnd,
        HookPoint::CommandExecuteBefore => b::HookPoint::CommandExecuteBefore,
        HookPoint::MessageUserBefore => b::HookPoint::MessageUserBefore,
        HookPoint::TurnAdmit => b::HookPoint::TurnAdmit,
        HookPoint::TextComplete => b::HookPoint::TextComplete,
        HookPoint::ChatParams => b::HookPoint::ChatParams,
        HookPoint::ModelFallback => b::HookPoint::ModelFallback,
        HookPoint::PermissionAsk => b::HookPoint::PermissionAsk,
        HookPoint::PermissionApprove => b::HookPoint::PermissionApprove,
        HookPoint::EventObserve => b::HookPoint::EventObserve,
        HookPoint::TurnStop => b::HookPoint::TurnStop,
        HookPoint::SessionClose => b::HookPoint::SessionClose,
        HookPoint::HeadlessRun => b::HookPoint::HeadlessRun,
        HookPoint::SessionRestore => b::HookPoint::SessionRestore,
        HookPoint::RuntimeRestored => b::HookPoint::RuntimeRestored,
        HookPoint::ProviderSelectAccount | HookPoint::ProviderAttempt => b::HookPoint::Unspecified,
    }
}

fn resolve_point(row: &b::HookInterest) -> Result<&str> {
    let pt = (row.point != 0)
        .then(|| {
            HookPoint::ALL
                .into_iter()
                .find(|&p| wire_point(p) as i32 == row.point)
        })
        .flatten();
    match (row.hook_point_id.as_str(), pt, row.point) {
        ("", Some(p), _) => Ok(p.name()),
        (id, _, 0) if !id.is_empty() => Ok(id),
        (id, Some(p), _) if id == p.name() => Ok(id),
        _ => Err(bad("missing or inconsistent hook_point_id")),
    }
}

fn from_wire_model(m: w::ModelRef) -> ModelRef {
    if m.provider.is_empty() {
        m.model.into()
    } else {
        format!("{}/{}", m.provider, m.model).into()
    }
}

fn perm_input(action: &Action, res: &Resource) -> b::PermissionAskInput {
    let kind = match res {
        Resource::Tool(_) => "tool",
        Resource::Path(_) => "path",
        Resource::Glob(_) => "glob",
        Resource::Command(_) => "command",
        Resource::Agent(_) => "agent",
        Resource::Url(_) => "url",
        Resource::WebSearch(_) => "web_search",
        Resource::Skill(_) => "skill",
        Resource::Any => "any",
    };
    b::PermissionAskInput {
        action: Some(w::PermissionAction {
            name: action.as_str().into(),
        }),
        resource: Some(w::PermissionResource {
            kind: kind.into(),
            identifier: (!matches!(res, Resource::Path(_) | Resource::Any)).then(|| res.pattern()),
            path: match res {
                Resource::Path(p) => Some(p.as_bytes().to_vec()),
                _ => None,
            },
        }),
        call: None,
        tool_input_truncated: false,
    }
}

const MAX_PERMISSION_TOOL_INPUT_BYTES: usize = 64 * 1024;

fn attach_tool_call(
    pkt: &mut Packet<b::InterceptRequest, Attachment>,
    perm: &mut b::PermissionAskInput,
    call: Option<&PermissionToolCall>,
) -> Result<()> {
    let Some(c) = call else { return Ok(()) };
    let json = serde_json::to_vec(&c.input).map_err(|e| bad(e.to_string()))?;
    perm.tool_input_truncated = json.len() > MAX_PERMISSION_TOOL_INPUT_BYTES;
    let arguments = if perm.tool_input_truncated {
        None
    } else {
        let slab = Slab::new(ffi::MEDIA_JSON, json.into_boxed_slice());
        Some(pkt.attach(Attachment::Slab(slab)).map_err(hook_err)?)
    };
    perm.call = Some(w::ToolInvocation {
        call_id: c.call_id.to_string(),
        tool: c.tool.clone(),
        arguments,
    });
    Ok(())
}

fn perm_decision(v: &w::PermissionOutcome) -> Result<Option<Decision>> {
    match w::PermissionDecision::try_from(v.decision) {
        Ok(w::PermissionDecision::Unspecified) => Ok(None),
        Ok(w::PermissionDecision::AllowOnce) => Ok(Some(Decision::AllowOnce)),
        Ok(w::PermissionDecision::AllowAlways) => Ok(Some(Decision::AllowAlways)),
        Ok(w::PermissionDecision::Reject) => Ok(Some(Decision::Reject {
            feedback: v.feedback.clone(),
        })),
        Err(_) => Err(bad("invalid permission decision")),
    }
}

fn vis_decision(v: b::VisibilityOutcome) -> Result<ToolVisibilityOutcome> {
    match b::VisibilityDecision::try_from(v.decision) {
        Ok(b::VisibilityDecision::Preserve) => Ok(ToolVisibilityOutcome::Preserve),
        Ok(b::VisibilityDecision::Hide) => Ok(ToolVisibilityOutcome::Hide { tools: v.tools }),
        Ok(b::VisibilityDecision::AllowOnly) => {
            Ok(ToolVisibilityOutcome::AllowOnly { tools: v.tools })
        }
        _ => Err(bad("invalid visibility decision")),
    }
}

fn validate_decision(pt: HookPoint, out: Option<&Outcome>) -> Result<()> {
    match (pt, out) {
        (_, None) => Ok(()),
        (HookPoint::PermissionAsk, Some(Outcome::PermissionAsk(v)))
        | (HookPoint::PermissionApprove, Some(Outcome::PermissionApprove(v))) => {
            perm_decision(v).map(|_| ())
        }
        (HookPoint::ToolVisibility, Some(Outcome::Visibility(v))) => {
            vis_decision(v.clone()).map(|_| ())
        }
        _ => Err(bad("unexpected intercept outcome")),
    }
}

macro_rules! hook_fn {
    ($self:ident; $($name:ident ( $($arg:ident : $ty:ty),* ) -> $ret:ty { $($body:tt)* })*) => {
        $(fn $name<'a>(&'a $self, $($arg: $ty),*) -> BoxFuture<'a, Result<$ret>> { Box::pin(async move { $($body)* }) })*
    };
}
macro_rules! hook_simple {
    ($self:ident; $(
        $name:ident ($i:ident : $in_ty:ty) -> $ret:ty
        | $pt:ident, $sess:expr, $obs:expr, $req:expr, $default:expr, $pat:pat => $map:expr, $err:literal;
    )*) => {
        $(fn $name<'a>(&'a $self, $i: $in_ty) -> BoxFuture<'a, Result<$ret>> {
            Box::pin(async move {
                if !$self.selected(HookPoint::$pt, $sess, None, $obs) { return Ok($default); }
                match $self.call(HookPoint::$pt, $sess, $req).await? {
                    Some($pat) => Ok($map),
                    None => Ok($default),
                    _ => Err(bad($err)),
                }
            })
        })*
    };
}
macro_rules! hook_empty {
    ($self:ident; $($name:ident ($($arg:ident : $ty:ty),*) | $pt:ident, $sess:expr, $var:ident;)*) => {
        $(fn $name<'a>(&'a $self, $($arg: $ty),*) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move {
                if $self.selected(HookPoint::$pt, $sess, None, &json!({}))
                    && $self.call(HookPoint::$pt, $sess, Input::$var(w::Empty {})).await?.is_some()
                {
                    return Err(bad("expected an empty hook outcome"));
                }
                Ok(())
            })
        })*
    };
}

impl NativeHook for Hook {
    fn id(&self) -> &str {
        &self.id
    }
    fn hook_points(&self) -> &[HookPoint] {
        &self.points
    }
    fn declared_points(&self) -> &[String] {
        &self.declared
    }
    fn permission_identity(&self) -> Option<[u8; 32]> {
        self.permission_identity
    }

    hook_fn! { self;
        permission_ask(session: Option<SessionId>, action: Action, resource: &'a Resource) -> Option<Decision> {
            self.permission_ask_with_expiry(session, None, None, action, resource).await.map(|out| out.0)
        }
        permission_ask_with_expiry(session: Option<SessionId>, agent: Option<&'a str>, call: Option<&'a PermissionToolCall>, action: Action, resource: &'a Resource) -> AskOutcome {
            let mut input = perm_input(&action, resource);
            if !self.selected(HookPoint::PermissionAsk, session, agent, &input) { return Ok((None, None)); }
            let mut pkt = self.intercept(HookPoint::PermissionAsk, session);
            attach_tool_call(&mut pkt, &mut input, call)?;
            pkt.message.input = Some(Input::PermissionAsk(input));
            match self.decision(HookPoint::PermissionAsk, session, pkt).await? {
                Some(Outcome::PermissionAsk(v)) => {
                    let decision = perm_decision(&v)?;
                    let expiry = v.expires_after.filter(|d| *d != 0 && decision.is_none()).map(std::time::Duration::from_millis);
                    Ok((decision, expiry))
                }
                None => Ok((None, None)),
                _ => Err(bad("unexpected permission.ask outcome")),
            }
        }
        permission_approve(i: NativePermissionApproveInput) -> Option<Decision> {
            let mut val = b::PermissionApproveInput {
                root_session: i.root_session.to_string(), agent: i.agent.as_ref().map(ToString::to_string),
                mode: i.mode, permission: Some(perm_input(&i.action, &i.resource)),
            };
            if !self.selected(HookPoint::PermissionApprove, Some(i.session), val.agent.as_deref(), &val) { return Ok(None); }
            let mut pkt = self.intercept(HookPoint::PermissionApprove, Some(i.session));
            if let Some(perm) = val.permission.as_mut() {
                attach_tool_call(&mut pkt, perm, i.tool_call.as_deref())?;
            }
            pkt.message.input = Some(Input::PermissionApprove(val));
            match self.decision(HookPoint::PermissionApprove, Some(i.session), pkt).await? {
                Some(Outcome::PermissionApprove(v)) => perm_decision(&v),
                None => Ok(None),
                _ => Err(bad("unexpected permission.approve outcome")),
            }
        }
        tool_visibility(i: ToolVisibilityInput) -> ToolVisibilityOutcome {
            let val = b::ToolVisibilityInput {
                agent: i.agent.as_ref().map(ToString::to_string), candidate_tools: i.candidate_tools,
                interactive: i.interactive, depth: i.depth,
            };
            if !self.selected(HookPoint::ToolVisibility, Some(i.session), val.agent.as_deref(), &val) { return Ok(ToolVisibilityOutcome::Preserve); }
            let mut pkt = self.intercept(HookPoint::ToolVisibility, Some(i.session));
            pkt.message.input = Some(Input::Visibility(val));
            match self.decision(HookPoint::ToolVisibility, Some(i.session), pkt).await? {
                Some(Outcome::Visibility(v)) => vis_decision(v),
                None => Ok(ToolVisibilityOutcome::Preserve),
                _ => Err(bad("unexpected tool.visibility outcome")),
            }
        }
        turn_admit(i: NativeTurnAdmitInput) -> NativeTurnAdmitOutcome {
            use NativeTurnAdmitOutcome as A;
            use b::turn_admit_outcome::Decision::*;
            let val = b::TurnAdmitInput {
                root_session: i.root.to_string(), agent: i.agent.as_ref().map(ToString::to_string),
                actor_claim: i.actor_claim.map(|c| w::SessionFence {
                    session: c.actor_id.to_string(), epoch: c.epoch.get(), owner_run_id: c.owner_run_id.as_uuid().to_string(), ..Default::default()
                }),
            };
            if !self.selected(HookPoint::TurnAdmit, Some(i.session), val.agent.as_deref(), &val) { return Ok(A::Admit); }
            match self.call(HookPoint::TurnAdmit, Some(i.session), Input::TurnAdmit(val)).await? {
                Some(Outcome::TurnAdmit(v)) => match v.decision {
                    Some(Admit(_)) => Ok(A::Admit),
                    Some(RefuseReason(reason)) => Ok(A::Refuse { reason }),
                    Some(SteerText(message)) => Ok(A::Steer { message }),
                    Some(ReadinessHandle(h)) if h != 0 => {
                        let req = Packet::new(b::AwaitReadinessRequest { handle: self.handle, readiness_handle: h });
                        self.peer.call_staged(hook::AWAIT_READINESS, Some(i.session), req, None, hook_err).await?;
                        Ok(A::Admit)
                    }
                    _ => Err(bad("turn.admit requires an explicit decision")),
                },
                _ => Err(bad("turn.admit requires an explicit decision")),
            }
        }
        command_execute_before(i: NativeCommandBeforeInput) -> NativeCommandBeforeOutcome {
            use NativeCommandBeforeOutcome as C;
            use b::command_outcome::Decision::*;
            if !self.selected(HookPoint::CommandExecuteBefore, Some(i.session), None, &i) { return Ok(C::Continue { text: i.text }); }
            let mut pkt = self.intercept(HookPoint::CommandExecuteBefore, Some(i.session));
            pkt.message.input = Some(Input::Command(b::CommandInput { command: i.command, arguments: i.arguments, text: i.text.clone() }));
            let res = self.peer.call_staged(hook::INTERCEPT, Some(i.session), pkt, None, hook_err).await?;
            match res.message.outcome.as_ref() {
                Some(Outcome::Command(v)) => match &v.decision {
                    Some(RewrittenText(t)) => Ok(C::Continue { text: t.clone() }),
                    Some(ExecuteUserTool(c)) => {
                        let args = c.arguments.as_ref().ok_or_else(|| bad("missing command tool arguments"))?;
                        Ok(C::ExecuteUserTool { tool: c.tool.clone(), input: body(&res, args)? })
                    }
                    None => Err(bad("missing command decision")),
                },
                None => Ok(C::Continue { text: i.text }),
                _ => Err(bad("unexpected command.execute.before outcome")),
            }
        }
        model_fallback(i: NativeModelFallbackInput) -> Option<ModelRef> {
            let val = b::ModelFallbackInput {
                root_session: i.root_session.to_string(), agent: i.agent.as_ref().map(ToString::to_string),
                message_id: i.message.to_string(), model: Some(wire_model_ref(&i.model)), error_class: i.error_class,
                error_message: i.error_message, attempt: i.attempt, tried: i.tried.iter().map(wire_model_ref).collect(),
            };
            if !self.selected(HookPoint::ModelFallback, Some(i.session), val.agent.as_deref(), &val) { return Ok(None); }
            match self.call(HookPoint::ModelFallback, Some(i.session), Input::ModelFallback(val)).await? {
                Some(Outcome::ModelFallback(m)) => Ok(Some(from_wire_model(m))), None => Ok(None), _ => Err(bad("unexpected model.fallback outcome")),
            }
        }
        provider_select_account(i: NativeProviderAccountSelectInput) -> Option<NativeProviderAccountSelectOutcome> {
            let val = b::ProviderAccountSelectInput {
                root_session: i.root_session.to_string(),
                agent: i.agent.as_ref().map(ToString::to_string),
                provider: i.provider,
                model: i.model,
                attempt: i.attempt,
                candidates: i.candidates.into_iter().map(|c| b::AccountCandidate {
                    account_id: c.account_id,
                    label: c.label,
                    auth_kind: c.auth_kind,
                    email: c.email,
                    base_url_host: c.base_url_host,
                    active: c.active,
                    signed_in: c.signed_in,
                    expired: c.expired,
                }).collect(),
                tried_accounts: i.tried_accounts,
                last_error: i.last_error.map(|e| b::ProviderAttemptError {
                    error_class: e.error_class,
                    http_status: e.http_status,
                    retry_after_secs: e.retry_after_secs,
                    message: e.message,
                    attempt_id: e.attempt_id,
                }),
            };
            if !self.selected(HookPoint::ProviderSelectAccount, Some(i.session), val.agent.as_deref(), &val) { return Ok(None); }
            match self.call(HookPoint::ProviderSelectAccount, Some(i.session), Input::ProviderAccountSelect(val)).await? {
                Some(Outcome::ProviderAccountSelect(o)) => Ok(Some(NativeProviderAccountSelectOutcome {
                    select_account: o.select_account,
                    skip_same_account_retry: o.skip_same_account_retry,
                    pool_exhausted: o.pool_exhausted,
                })),
                None => Ok(None),
                _ => Err(bad("unexpected provider.select_account outcome")),
            }
        }
        provider_attempt(i: NativeProviderAttemptObservation) -> () {
            let obs = b::ProviderAttemptObservation {
                root_session: i.root_session.to_string(),
                agent: i.agent.as_ref().map(ToString::to_string),
                provider: i.provider,
                model: i.model,
                account_id: i.account_id,
                outcome: i.outcome,
                http_status: i.http_status,
                retry_after_secs: i.retry_after_secs,
                latency_ms: i.latency_ms,
                input_tokens: i.input_tokens,
                output_tokens: i.output_tokens,
                error_class: i.error_class,
                attempt_id: i.attempt_id,
            };
            self.selected(HookPoint::ProviderAttempt, Some(i.session), obs.agent.as_deref(), &obs);
            Ok(())
        }
        compaction_before(i: NativeCompactionBeforeInput) -> NativeCompactionDecision {
            use b::compaction_outcome::Decision::*;
            if !self.selected(HookPoint::CompactionBefore, Some(i.session), None, &i) { return Ok(NativeCompactionDecision::Proceed); }
            let trigger = match i.trigger { NativeCompactionTrigger::Overflow => "overflow", NativeCompactionTrigger::Proactive => "proactive" }.into();
            let val = b::CompactionInput { trigger, messages_token_estimate: i.messages_token_estimate as u64 };
            match self.call(HookPoint::CompactionBefore, Some(i.session), Input::CompactionBefore(val)).await? {
                Some(Outcome::CompactionBefore(o)) => match o.decision {
                    Some(ReplacementInstructions(instructions)) => Ok(NativeCompactionDecision::Replace { instructions }),
                    Some(SkipReason(reason)) => Ok(NativeCompactionDecision::Skip { reason }),
                    None => Ok(NativeCompactionDecision::Proceed),
                },
                None => Ok(NativeCompactionDecision::Proceed),
                _ => Err(bad("unexpected compaction.before outcome")),
            }
        }
        compaction_after(i: NativeCompactionAfterInput) -> () { self.selected(HookPoint::CompactionAfter, Some(i.session), None, &i); Ok(()) }
        session_start(i: NativeSessionLifecycleInput) -> () { self.selected(HookPoint::SessionStart, Some(i.session), None, &json!({"session": i.session})); Ok(()) }
        session_end(i: NativeSessionLifecycleInput) -> () {
            lock(&self.decisions).remove(&i.session);
            self.selected(HookPoint::SessionEnd, Some(i.session), None, &json!({"session": i.session}));
            Ok(())
        }
        headless_run(i: NativeHeadlessRunInput) -> Option<String> {
            if !self.selected(HookPoint::HeadlessRun, Some(i.session), None, &i) { return Ok(None); }
            let (phase, finish) = match i.phase {
                HeadlessRunPhase::Start => (b::HeadlessPhase::Start, w::FinishReason::Unspecified),
                HeadlessRunPhase::End => (b::HeadlessPhase::End, w::FinishReason::Unspecified),
                HeadlessRunPhase::TurnEnded { finish } => (b::HeadlessPhase::TurnEnded, match finish {
                    FinishReason::Stop => w::FinishReason::Stop, FinishReason::Length => w::FinishReason::Length,
                    FinishReason::ToolCalls => w::FinishReason::ToolCalls, FinishReason::Cancelled => w::FinishReason::Cancelled,
                    FinishReason::Error => w::FinishReason::Error, FinishReason::Refusal => w::FinishReason::Refusal,
                }),
            };
            let val = Input::Headless(b::HeadlessInput { phase: phase as i32, finish_reason: finish as i32 });
            match self.call(HookPoint::HeadlessRun, Some(i.session), val).await? {
                Some(Outcome::PendingLine(t)) => Ok(Some(t)), None => Ok(None), _ => Err(bad("unexpected run.headless outcome")),
            }
        }
    }
    hook_simple! { self;
        message_user_before(i: NativeMessageUserBeforeInput) -> String
            | MessageUserBefore, Some(i.session), &i, Input::UserText(i.text.clone()), i.text, Outcome::UserText(t) => t, "unexpected message.user.before outcome";
        text_complete(i: NativeTextCompleteInput) -> String
            | TextComplete, Some(i.session), &i, Input::TextComplete(b::TextCompleteInput { message_id: i.message.to_string(), part_id: i.part.to_string(), text: i.text.clone() }), i.text, Outcome::TextComplete(t) => t, "unexpected experimental.text.complete outcome";
        turn_stop(i: NativeTurnStopInput) -> bool
            | TurnStop, Some(i.session), &json!({"cause": i.cause}), Input::TurnStop(wire_finish_cause(i.cause)), false, Outcome::HeldWork(h) => h, "unexpected turn.stop outcome";
        session_restore(i: NativeSessionRestoreInput) -> Option<String>
            | SessionRestore, Some(i.session), &json!({}), Input::SessionRestore(w::Empty {}), None, Outcome::RestoreText(t) => Some(t), "unexpected session.restore outcome";
    }
    hook_empty! { self;
        session_close(i: NativeSessionCloseInput) | SessionClose, Some(i.session), SessionClose;
        runtime_restored() | RuntimeRestored, None, RuntimeRestored;
    }
}

impl ScopedHook for Hook {
    fn observe_interaction<'a>(
        &'a self,
        session: SessionId,
        point: &'a str,
        payload: &'a Value,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let rows = self.rows(point);
            if rows.is_empty() {
                return;
            }
            let Some(agent) = self.host.interaction_scope(&self.bundle, session).await else {
                return;
            };
            for row in rows
                .iter()
                .filter(|r| r.matches(agent.as_ref().map(|a| a.as_str()), None))
            {
                row.observe(self.handle, point, Some(session), payload);
            }
        })
    }
    fn observes(&self, admits: &dyn Fn(&str) -> bool) -> bool {
        ["event", "session.idle", "session.error"]
            .into_iter()
            .any(|p| admits(p) && !self.rows(p).is_empty())
    }
    fn observe(&self, env: &Envelope, admits: &dyn Fn(&str) -> bool) {
        let (session, kind) = (env.event.session(), v3_event_kind(&env.event));
        let lc = match &env.event {
            Event::Error {
                session: Some(_), ..
            } => Some("session.error"),
            Event::MessageFinished {
                role: hya_domain::domain::Role::Assistant,
                ..
            } => Some("session.idle"),
            _ => None,
        };
        for pt in std::iter::once("event").chain(lc).filter(|p| admits(p)) {
            for r in self.rows(pt).iter().filter(|r| r.matches(None, Some(kind))) {
                r.observe(self.handle, pt, session, env);
            }
        }
    }
    box_async! { self;
        invoke_declared(session: Option<SessionId>, point: &'a str, input: Value) -> Result<Option<Value>> {
            let rows = self.rows(point);
            for r in rows { r.observe(self.handle, point, session, &input); }
            if !rows.is_empty() && rows.iter().all(|r| r.sink.is_some()) { return Ok(None); }
            let mut pkt = Packet::new(b::InvokeDeclaredRequest { handle: self.handle, session: session.map(|s| s.to_string()), declared: None });
            pkt.message.declared = Some(b::DeclaredHookInput { point: point.into(), input: Some(attach(&mut pkt, &input)?) });
            let res = self.peer.call_staged(hook::INVOKE_DECLARED, session, pkt, None, hook_err).await?;
            res.message.output.as_ref().map(|v| body(&res, v)).transpose()
        }
    }
}

impl ChatParamsHook for Hook {
    fn patch_chat_params<'a, 'b>(
        &'a self,
        ctx: &'a ChatParamsContext,
        state: &'a mut ChatParamsState<'b>,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            for row in self
                .rows("chat.params")
                .iter()
                .filter(|r| r.matches(ctx.agent.as_ref().map(|a| a.as_str()), None))
            {
                let res: Result<()> = async {
                    let params = state.project(row.history, &row.fields);
                    if row.sink.is_some() {
                        row.observe(self.handle, "chat.params", Some(ctx.session), &json!({"root_session": ctx.root_session, "agent": ctx.agent, "message": ctx.message, "params": params}));
                        return Ok(());
                    }
                    let mut pkt = self.intercept(HookPoint::ChatParams, Some(ctx.session));
                    pkt.message.input = Some(Input::ChatParams(b::ChatParamsInput {
                        root_session: ctx.root_session.to_string(), agent: ctx.agent.as_ref().map(ToString::to_string),
                        message_id: ctx.message.to_string(), params: Some(attach(&mut pkt, &params)?),
                    }));
                    let res = self.peer.call_staged(hook::INTERCEPT, Some(ctx.session), pkt, None, hook_err).await?;
                    match res.message.outcome.as_ref() {
                        Some(Outcome::ChatParams(p)) => {
                            let patch: Value = body(&res, p)?;
                            let ok = patch.as_object().is_some_and(|o| o.keys().all(|k| {
                                CHAT_FIELDS.contains(&k.as_str())
                                    && (row.fields.is_empty() || row.fields.contains(k))
                                    && match k.as_str() { "messages" => row.history != ChatParamsScope::ParamsOnly, "tools" => row.history == ChatParamsScope::FullHistory, _ => true }
                            }));
                            if !ok { return Err(bad("chat.params patch includes an unprojected field")); }
                            state.apply_patch(row.history, patch)
                        }
                        None => Ok(()),
                        _ => Err(bad("unexpected chat.params outcome")),
                    }
                }.await;
                if let Err(error) = res {
                    tracing::warn!(hook_id = self.id, %error, "native chat.params hook failed");
                }
            }
        })
    }
}

struct ToolHook {
    hook: Arc<Hook>,
    interest: Interest,
}

impl HostHook for ToolHook {
    fn id(&self) -> &str {
        self.hook.id()
    }
    fn enqueue_before(&self, i: &NativeToolBeforeInput) -> bool {
        self.interest
            .observe(self.hook.handle, "tool.execute.before", Some(i.session), i);
        true
    }
    fn enqueue_after(&self, i: &NativeToolAfterInput) -> bool {
        self.interest
            .observe(self.hook.handle, "tool.execute.after", Some(i.session), i);
        true
    }

    box_async! { self;
        before(i: Arc<NativeToolBeforeInput>) -> Result<BeforeHookOutcome> {
            use b::tool_before_outcome::Decision::*;
            let mut pkt = self.hook.intercept(HookPoint::ToolExecuteBefore, Some(i.session));
            let args = Some(attach(&mut pkt, &i.input)?);
            pkt.message.input = Some(Input::ToolBefore(b::ToolBeforeInput {
                message_id: i.message.to_string(),
                call: Some(w::ToolInvocation { call_id: i.call.to_string(), tool: i.tool.clone(), arguments: args }),
            }));
            let res = self.hook.peer.call_staged(hook::INTERCEPT, Some(i.session), pkt, None, hook_err).await?;
            match res.message.outcome.as_ref() {
                Some(Outcome::ToolBefore(o)) => Ok(match &o.decision {
                    Some(Arguments(a)) => BeforeHookOutcome::Rewrite(body(&res, a)?),
                    Some(Veto(r)) => BeforeHookOutcome::Veto(r.clone()),
                    Some(Grant(g)) => BeforeHookOutcome::Grant { directory: g.directory.clone().map(OsString::from_vec).map(Into::into) },
                    None => BeforeHookOutcome::Continue,
                }),
                None => Ok(BeforeHookOutcome::Continue),
                _ => Err(bad("unexpected tool.execute.before outcome")),
            }
        }
        after(i: Arc<NativeToolAfterInput>) -> Result<Option<NativeToolResult>> {
            use w::tool_result::Outcome as TO;
            let mut pkt = self.hook.intercept(HookPoint::ToolExecuteAfter, Some(i.session));
            let args = Some(attach(&mut pkt, &i.input)?);
            let (to, time_millis) = match &i.result {
                NativeToolResult::Ok { output, time_ms } => (TO::Output(attach(&mut pkt, output)?), Some(*time_ms)),
                NativeToolResult::Err { message } => (TO::Error(w::OperationError { code: ffi::STATUS_UNKNOWN, message: message.clone(), detail: None }), None),
            };
            pkt.message.input = Some(Input::ToolAfter(b::ToolAfterInput {
                message_id: i.message.to_string(),
                call: Some(w::ToolInvocation { call_id: i.call.to_string(), tool: i.tool.clone(), arguments: args }),
                result: Some(w::ToolResult { outcome: Some(to), time_millis, notices: 0 }),
                notices: i.notices, staging_token: 0,
            }));
            let stager = self.hook.host.engine()?.capture_event_stager(i.session);
            let staged = Arc::new(Mutex::new(Vec::new()));
            let stage = stager.as_ref().map(|_| {
                let s = staged.clone();
                let collect: Arc<EventStager> = Arc::new(move |ev, rcpt| { lock(&s).push((ev, rcpt)); Ok(()) });
                let set: fn(&mut b::InterceptRequest, u64) = |req, tok| { if let Some(Input::ToolAfter(t)) = &mut req.input { t.staging_token = tok; } };
                (collect, set)
            });
            let res = self.hook.peer.call_staged(hook::INTERCEPT, Some(i.session), pkt, stage, hook_err).await?;
            let out = match res.message.outcome.as_ref() {
                Some(Outcome::ToolAfter(r)) => Some(match r.outcome.as_ref() {
                    Some(TO::Output(a)) => NativeToolResult::Ok { output: body(&res, a)?, time_ms: r.time_millis.unwrap_or_default() },
                    Some(TO::Error(e)) if e.code != ffi::STATUS_OK => NativeToolResult::Err { message: e.message.clone() },
                    _ => return Err(bad("invalid tool result outcome")),
                }),
                None => None,
                _ => return Err(bad("unexpected tool.execute.after outcome")),
            };
            if let Some(stager) = stager {
                let offers = std::mem::take(&mut *lock(&staged));
                for (ev, rcpt) in offers { stager(ev, rcpt)?; }
            }
            Ok(out)
        }
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;

    #[test]
    fn hook_not_found_is_not_reported_as_unavailable() {
        let e = hook_err(CallError {
            code: ffi::STATUS_NOT_FOUND,
            message: "prepared bundle hya/agent-channels is unavailable in this scope".into(),
            detail: Vec::new(),
        });
        assert!(
            matches!(&e, HostError::NotFound(m) if m.contains("agent-channels")),
            "{e:?}"
        );
        let tool = crate::tool::ToolError::from(e);
        assert!(
            !matches!(tool, crate::tool::ToolError::Overloaded(_)),
            "{tool:?}"
        );
        assert!(matches!(
            hook_err(ffi::STATUS_UNAVAILABLE.into()),
            HostError::Unavailable(_)
        ));
    }
}
