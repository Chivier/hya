//! In-memory host for supervisor tests: event logs folded with the bundle
//! reducer, fenced batch appends, claims, transient state, and scripted turns.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::runtime_types::{
    AppendBatch, AppendedBatch, BundleApiInvocation, BundleApiResult, BundleClaimLease,
    BundleClaimRequest, BundleStateEntry, HostBundleStorage, HostCatalogReader, HostError,
    HostEventBus, HostExtensionRegistry, HostModelCaller, HostRuntime, HostSessionStore,
    HostTurnRunner, ModelCallRequest, ModelCallResponse, SESSION_FENCE_CLAIMS, SessionListFilter,
    SessionSummaryMeta, TurnOutcome, TurnStartRequest, TurnStatus,
};
use async_trait::async_trait;
use hya_bus::bundle::PreparedAgent;
use hya_bus::{
    ActorClaim, AgentName, Envelope, Event, EventSeq, FinishReason, MessageId, ModelRef,
    OwnerRunId, PartId, Projection, Role, SessionId, SessionKind,
};
use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast, watch};
use tokio_util::sync::CancellationToken;

use crate::fold::TeamReducer;
use crate::model::{BUNDLE_ID, CHANNELS_BUNDLE_ID};

/// What one scripted turn answers.
#[derive(Clone, Debug)]
pub struct Script {
    pub text: String,
    pub finish: FinishReason,
}

impl Script {
    pub fn answer(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            finish: FinishReason::Stop,
        }
    }
}

pub(crate) fn fold_log(host: &hya_bus::test_host::TestHost, session: SessionId) -> Projection {
    use hya_bus::reducer::Reducer;

    let mut projection = host.projection(session);
    let reducer = TeamReducer;
    let empty = Arc::new(reducer.init(1, session, None).unwrap());
    let state = reducer
        .apply(1, empty.clone(), &host.events(session))
        .unwrap()
        .state;
    if let Some(state) = state {
        projection
            .extensions
            .insert(BUNDLE_ID.to_owned(), reducer.read(&state, None).unwrap());
    }
    projection
}

pub(crate) fn allow_task(host: &hya_bus::test_host::TestHost) {
    use hya_bus::{
        Packet,
        dispatch::host::tool_host,
        wire::{self as w, host as h},
    };
    for _ in 0..16 {
        host.script(
            tool_host::APPLY_EFFECTS,
            Ok(Packet::new(h::ApplyEffectsResponse {
                completions: vec![h::EffectCompletion {
                    effect_id: 1,
                    outcome: Some(h::effect_completion::Outcome::Permission(
                        w::PermissionOutcome {
                            decision: w::PermissionDecision::AllowOnce as i32,
                            feedback: None,
                            expires_after: None,
                        },
                    )),
                }],
            })),
        )
        .unwrap();
    }
}

pub(crate) fn tool_context<'a>(
    host: &'a hya_bus::CallContext<'a>,
    session: Option<SessionId>,
) -> crate::tool_context::ToolCtx<'a> {
    crate::tool_context::ToolCtx {
        host,
        session,
        roster: Vec::new(),
        call: hya_bus::ToolCallId::new(),
        actor_claim: None,
        guidance: None,
        cancel: host.cancellation().clone(),
    }
}

type TransientKey = (String, SessionId, String);

pub struct FakeHost {
    pub(crate) sdk: hya_bus::test_host::TestHost,
    owner: Mutex<OwnerRunId>,
    bus: broadcast::Sender<Envelope>,
    seq: AtomicU64,
    pub(crate) logs: Mutex<HashMap<SessionId, Vec<Envelope>>>,
    claims: Mutex<HashMap<(String, String), BundleClaimLease>>,
    /// Last epoch of each released claim: like the store, a re-acquire
    /// continues from it.
    released_epochs: Mutex<HashMap<(String, String), u64>>,
    transient: Mutex<HashMap<TransientKey, watch::Sender<Option<Value>>>>,
    /// Every transient state write, in order.
    pub transient_writes: Mutex<Vec<(TransientKey, Option<Value>)>>,
    scripts: Mutex<HashMap<SessionId, VecDeque<Script>>>,
    script_ready: Notify,
    pub hold_turns: AtomicBool,
    /// Held turns ignore cancellation (a turn that never returns).
    pub ignore_cancel: AtomicBool,
    pub running: Mutex<HashSet<SessionId>>,
    pub turns: Mutex<Vec<TurnStartRequest>>,
    pub cancels: Mutex<Vec<SessionId>>,
    pub api_calls: Mutex<Vec<BundleApiInvocation>>,
    pub hook_calls: Mutex<Vec<(String, Value)>>,
    pub staged: Mutex<Vec<(SessionId, Value)>>,
    pub channels: AtomicBool,
    pub denied: Mutex<HashSet<String>>,
    /// The host's drain cause ([`HostTurnRunner::drain_cause`]).
    pub drain: Mutex<Option<hya_bus::FinishCause>>,
    /// Sessions whose wake text passed [`HostTurnRunner::user_text`], which
    /// appends ` [hooked]`.
    pub hooked: Mutex<Vec<SessionId>>,
    /// Agents whose manifest asks for a model-written handoff; the others
    /// are `deterministic`.
    pub model_handoff: Mutex<HashSet<String>>,
    /// Requests of [`HostModelCaller::complete`], which answers `HANDOFF`.
    pub completes: Mutex<Vec<ModelCallRequest>>,
    /// Claim acquisitions wait while set; each waiting one counts in
    /// `held_claims` until `claims_released` is notified.
    pub hold_claims: AtomicBool,
    pub held_claims: AtomicU64,
    pub claims_released: Notify,
}

impl FakeHost {
    /// Park a claim acquisition while `hold_claims` is set.
    async fn wait_for_claims(&self) {
        while self.hold_claims.load(Ordering::SeqCst) {
            let released = self.claims_released.notified();
            self.held_claims.fetch_add(1, Ordering::SeqCst);
            released.await;
        }
    }

    pub fn new() -> Arc<Self> {
        Self::with_bus_capacity(1024)
    }

    pub fn with_bus_capacity(capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            sdk: hya_bus::test_host::TestHost::new(BUNDLE_ID),
            owner: Mutex::new(OwnerRunId::new()),
            bus: broadcast::channel(capacity).0,
            seq: AtomicU64::new(0),
            logs: Mutex::new(HashMap::new()),
            claims: Mutex::new(HashMap::new()),
            released_epochs: Mutex::new(HashMap::new()),
            transient: Mutex::new(HashMap::new()),
            transient_writes: Mutex::new(Vec::new()),
            scripts: Mutex::new(HashMap::new()),
            script_ready: Notify::new(),
            hold_turns: AtomicBool::new(false),
            ignore_cancel: AtomicBool::new(false),
            running: Mutex::new(HashSet::new()),
            turns: Mutex::new(Vec::new()),
            cancels: Mutex::new(Vec::new()),
            api_calls: Mutex::new(Vec::new()),
            hook_calls: Mutex::new(Vec::new()),
            staged: Mutex::new(Vec::new()),
            channels: AtomicBool::new(false),
            denied: Mutex::new(HashSet::new()),
            drain: Mutex::new(None),
            hooked: Mutex::new(Vec::new()),
            model_handoff: Mutex::new(HashSet::new()),
            completes: Mutex::new(Vec::new()),
            hold_claims: AtomicBool::new(false),
            held_claims: AtomicU64::new(0),
            claims_released: Notify::new(),
        })
    }

    pub fn push(&self, session: SessionId, event: Event) -> Envelope {
        let envelope = Envelope {
            seq: EventSeq(self.seq.fetch_add(1, Ordering::SeqCst) + 1),
            ts_millis: hya_bus::now_millis(),
            event,
        };
        {
            let mut logs = self.logs.lock().unwrap();
            let log = logs.entry(session).or_default();
            log.push(envelope.clone());
            self.sdk.seed(session, log.clone());
        }
        let _ = self.bus.send(envelope.clone());
        envelope
    }

    /// A root session (`agent`, `/tmp`).
    pub fn root(&self, agent: &str) -> SessionId {
        let session = SessionId::new();
        self.push(
            session,
            Event::SessionCreated {
                session,
                parent: None,
                agent: AgentName::new(agent),
                model: ModelRef::new("fake/model"),
                workdir: "/tmp".into(),
                project: None,
                kind: SessionKind::Project,
            },
        );
        session
    }

    pub fn fold(&self, session: SessionId) -> Projection {
        fold_log(&self.sdk, session)
    }

    pub(crate) fn publish(&self, envelope: Envelope) {
        let _ = self.bus.send(envelope);
    }

    /// A new process: a new runtime owner, no running turns.
    pub fn restart(&self) {
        *self.owner.lock().unwrap() = OwnerRunId::new();
        self.running.lock().unwrap().clear();
    }

    pub fn script(&self, session: SessionId, script: Script) {
        self.scripts
            .lock()
            .unwrap()
            .entry(session)
            .or_default()
            .push_back(script);
        self.script_ready.notify_waiters();
    }

    pub fn claim_of(&self, actor: SessionId) -> Option<BundleClaimLease> {
        self.claims
            .lock()
            .unwrap()
            .get(&(SESSION_FENCE_CLAIMS.to_owned(), actor.to_string()))
            .cloned()
    }

    /// The values written to `key` of `bundle` on `session`, in order.
    pub fn transient_history(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
    ) -> Vec<Option<Value>> {
        self.transient_writes
            .lock()
            .unwrap()
            .iter()
            .filter(|((b, s, k), _)| b == bundle && *s == session && k == key)
            .map(|(_, value)| value.clone())
            .collect()
    }

    pub fn transient(&self, bundle: &str, session: SessionId, key: &str) -> Option<Value> {
        self.transient
            .lock()
            .unwrap()
            .get(&(bundle.to_owned(), session, key.to_owned()))
            .and_then(|sender| sender.borrow().clone())
    }

    fn check_fence(&self, claim: &ActorClaim) -> Result<(), HostError> {
        let claims = self.claims.lock().unwrap();
        let valid = claims
            .get(&(SESSION_FENCE_CLAIMS.to_owned(), claim.actor_id.to_string()))
            .is_some_and(|lease| {
                lease.epoch == claim.epoch.get()
                    && lease.owner_id == claim.owner_run_id.as_uuid().to_string()
            });
        if valid {
            Ok(())
        } else {
            Err(HostError::StaleClaim("fenced actor claim rejected".into()))
        }
    }

    fn last_seq(&self, session: SessionId) -> EventSeq {
        self.logs
            .lock()
            .unwrap()
            .get(&session)
            .and_then(|log| log.last())
            .map_or(EventSeq(0), |envelope| envelope.seq)
    }

    fn answer(&self, session: SessionId, script: &Script) -> MessageId {
        let message = MessageId::new();
        let part = PartId::new();
        for event in [
            Event::MessageStarted {
                session,
                message,
                role: Role::Assistant,
                agent: None,
                model: None,
            },
            Event::TextStart {
                session,
                message,
                part,
            },
            Event::TextDelta {
                session,
                message,
                part,
                delta: script.text.clone(),
            },
            Event::TextEnd {
                session,
                message,
                part,
            },
            Event::MessageFinished {
                session,
                message,
                role: Role::Assistant,
                finish: script.finish,
                tokens: None,
                cause: None,
            },
        ] {
            self.push(session, event);
        }
        message
    }

    /// Wait until `pred` holds, polling the in-memory state.
    pub async fn until(&self, what: &str, pred: impl Fn() -> bool) {
        for _ in 0..400 {
            if pred() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for {what}");
    }
}

fn prepared(name: &AgentName, model_handoff: bool) -> PreparedAgent {
    serde_json::from_value(json!({
        "id": name,
        "description": null,
        "role": "subagent",
        "color": null,
        "prompt": null,
        "prompt_source": null,
        "prompt_digest": null,
        "model_policy": {},
        "workdir": null,
        "resource_view": {},
        "can_spawn": [],
        "handoff": if model_handoff { "model" } else { "deterministic" },
        "hook_refs": [],
    }))
    .unwrap()
}

#[async_trait]
impl HostSessionStore for FakeHost {
    async fn session_exists(&self, session: SessionId) -> Result<bool, HostError> {
        Ok(self.logs.lock().unwrap().contains_key(&session))
    }

    async fn read_events(
        &self,
        session: SessionId,
        _after: Option<EventSeq>,
        _limit: Option<usize>,
    ) -> Result<Vec<Envelope>, HostError> {
        Ok(self
            .logs
            .lock()
            .unwrap()
            .get(&session)
            .cloned()
            .unwrap_or_default())
    }

    async fn append_events(
        &self,
        session: SessionId,
        claim: Option<ActorClaim>,
        events: Vec<Event>,
    ) -> Result<Vec<Envelope>, HostError> {
        if let Some(claim) = &claim {
            self.check_fence(claim)?;
        }
        Ok(events
            .into_iter()
            .map(|event| self.push(session, event))
            .collect())
    }

    async fn append_extension_event(
        &self,
        session: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
        claim: Option<ActorClaim>,
    ) -> Result<Envelope, HostError> {
        let event = Event::Extension {
            session,
            bundle: bundle.to_owned(),
            kind: kind.to_owned(),
            payload,
        };
        Ok(self
            .append_events(session, claim, vec![event])
            .await?
            .remove(0))
    }

    async fn read_projection(&self, session: SessionId) -> Result<Arc<Projection>, HostError> {
        Ok(Arc::new(self.fold(session)))
    }

    async fn read_extension_state(
        &self,
        session: SessionId,
        bundle: &str,
    ) -> Result<Option<Value>, HostError> {
        Ok(self.fold(session).extensions.get(bundle).cloned())
    }

    async fn session_metadata(
        &self,
        session: SessionId,
    ) -> Result<Option<SessionSummaryMeta>, HostError> {
        let projection = self.fold(session);
        if projection.last_seq == 0 {
            return Ok(None);
        }
        Ok(Some(SessionSummaryMeta {
            session,
            parent: projection.session.parent,
            agent: projection.session.agent.clone(),
            model: projection.session.model.clone(),
            workdir: projection.session.workdir.clone(),
            title: projection.session.title.clone(),
            project: None,
            archived: projection.session.archived.is_some(),
            metadata: Value::Null,
            event_count: projection.last_seq,
        }))
    }

    async fn list_sessions(
        &self,
        _filter: SessionListFilter,
    ) -> Result<Vec<SessionSummaryMeta>, HostError> {
        Ok(Vec::new())
    }

    async fn runtime_owner_id(&self) -> Result<Option<OwnerRunId>, HostError> {
        Ok(Some(*self.owner.lock().unwrap()))
    }

    async fn stage_extension_event(
        &self,
        during: SessionId,
        target: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
        on_commit: Option<Box<dyn FnOnce() + Send>>,
    ) -> Result<(), HostError> {
        self.staged.lock().unwrap().push((during, payload.clone()));
        self.push(
            target,
            Event::Extension {
                session: target,
                bundle: bundle.to_owned(),
                kind: kind.to_owned(),
                payload,
            },
        );
        if let Some(on_commit) = on_commit {
            on_commit();
        }
        Ok(())
    }

    async fn append_batch(&self, batch: AppendBatch) -> Result<AppendedBatch, HostError> {
        if !batch.acquire.is_empty() {
            self.wait_for_claims().await;
        }
        if let Some(claim) = &batch.fence {
            self.check_fence(claim)?;
        }
        for (session, seq) in batch.expect {
            if self.last_seq(session) != seq {
                return Err(HostError::Conflict(format!("{session} moved")));
            }
        }
        let mut acquired = Vec::with_capacity(batch.acquire.len());
        for request in batch.acquire {
            acquired.push(HostBundleStorage::acquire_claim(self, request).await?);
        }
        let envelopes = batch
            .events
            .into_iter()
            .map(|(session, event)| self.push(session, event))
            .collect();
        for lease in &batch.release {
            HostBundleStorage::release_claim(self, lease).await?;
        }
        Ok(AppendedBatch {
            envelopes,
            acquired,
        })
    }
}

#[async_trait]
impl HostBundleStorage for FakeHost {
    async fn get_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
    ) -> Result<Option<Value>, HostError> {
        Ok(self.transient(bundle, session, key))
    }

    async fn set_transient_state(
        &self,
        bundle: &str,
        session: SessionId,
        key: &str,
        value: Option<Value>,
    ) -> Result<(), HostError> {
        self.transient_writes
            .lock()
            .unwrap()
            .push(((bundle.to_owned(), session, key.to_owned()), value.clone()));
        self.transient
            .lock()
            .unwrap()
            .entry((bundle.to_owned(), session, key.to_owned()))
            .or_insert_with(|| watch::channel(None).0)
            .send_replace(value);
        Ok(())
    }

    async fn get_state(
        &self,
        _bundle: &str,
        _scope: &str,
        _key: &str,
    ) -> Result<Option<BundleStateEntry>, HostError> {
        Ok(None)
    }

    async fn put_state(
        &self,
        _bundle: &str,
        _scope: &str,
        _key: &str,
        _value: Value,
        _expected: Option<u64>,
    ) -> Result<BundleStateEntry, HostError> {
        Err(HostError::Unavailable("unused".into()))
    }

    async fn acquire_claim(
        &self,
        request: BundleClaimRequest,
    ) -> Result<BundleClaimLease, HostError> {
        self.wait_for_claims().await;
        let mut claims = self.claims.lock().unwrap();
        let key = (request.bundle.clone(), request.resource_key.clone());
        let epoch = claims
            .get(&key)
            .map(|old| old.epoch)
            .or_else(|| self.released_epochs.lock().unwrap().get(&key).copied())
            .map_or(1, |old| old + 1);
        let lease = BundleClaimLease {
            bundle: request.bundle,
            resource_key: request.resource_key,
            owner_id: request.owner_id,
            epoch,
            expires_at_millis: i64::MAX,
            metadata: request.metadata,
        };
        claims.insert(key, lease.clone());
        Ok(lease)
    }

    async fn renew_claim(
        &self,
        lease: &BundleClaimLease,
        _ttl: u64,
    ) -> Result<BundleClaimLease, HostError> {
        Ok(lease.clone())
    }

    async fn release_claim(&self, lease: &BundleClaimLease) -> Result<(), HostError> {
        let mut claims = self.claims.lock().unwrap();
        let key = (lease.bundle.clone(), lease.resource_key.clone());
        if claims.get(&key).is_some_and(|current| {
            current.epoch == lease.epoch && current.owner_id == lease.owner_id
        }) {
            claims.remove(&key);
            self.released_epochs
                .lock()
                .unwrap()
                .insert(key, lease.epoch);
            Ok(())
        } else {
            Err(HostError::StaleClaim("claim superseded".into()))
        }
    }

    async fn read_claim(
        &self,
        bundle: &str,
        key: &str,
    ) -> Result<Option<BundleClaimLease>, HostError> {
        Ok(self
            .claims
            .lock()
            .unwrap()
            .get(&(bundle.to_owned(), key.to_owned()))
            .cloned())
    }

    async fn list_claims(&self, bundle: &str) -> Result<Vec<BundleClaimLease>, HostError> {
        Ok(self
            .claims
            .lock()
            .unwrap()
            .values()
            .filter(|lease| lease.bundle == bundle)
            .cloned()
            .collect())
    }
}

#[async_trait]
impl HostTurnRunner for FakeHost {
    async fn drain_cause(&self) -> Result<Option<hya_bus::FinishCause>, HostError> {
        Ok(*self.drain.lock().unwrap())
    }

    async fn user_text(&self, session: SessionId, text: String) -> Result<String, HostError> {
        self.hooked.lock().unwrap().push(session);
        Ok(format!("{text} [hooked]"))
    }

    async fn run_turn(
        &self,
        request: TurnStartRequest,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        let session = request.session;
        if let Some(claim) = &request.actor_claim {
            self.check_fence(claim)?;
        }
        if !self.running.lock().unwrap().insert(session) {
            return Err(HostError::Conflict("busy".into()));
        }
        self.turns.lock().unwrap().push(request);
        let script = loop {
            let ready = self.script_ready.notified();
            let next = self
                .scripts
                .lock()
                .unwrap()
                .get_mut(&session)
                .and_then(VecDeque::pop_front);
            match next {
                Some(script) => break script,
                None if !self.hold_turns.load(Ordering::SeqCst) => break Script::answer("ok"),
                None if self.ignore_cancel.load(Ordering::SeqCst) => ready.await,
                None => {
                    tokio::select! {
                        () = cancel.cancelled() => break Script { text: String::new(), finish: FinishReason::Cancelled },
                        () = ready => {}
                    }
                }
            }
        };
        let message = self.answer(session, &script);
        self.running.lock().unwrap().remove(&session);
        Ok(TurnOutcome {
            session,
            message_id: Some(message),
            finish_reason: Some(script.finish),
            output_text: script.text,
            error: None,
            route_outcomes: Vec::new(),
        })
    }

    async fn cancel_turn(
        &self,
        session: SessionId,
        _reason: Option<String>,
    ) -> Result<bool, HostError> {
        self.cancels.lock().unwrap().push(session);
        Ok(false)
    }

    async fn turn_status(&self, session: SessionId) -> Result<TurnStatus, HostError> {
        Ok(if self.running.lock().unwrap().contains(&session) {
            TurnStatus::Running
        } else {
            TurnStatus::Idle
        })
    }
}

#[async_trait]
impl HostModelCaller for FakeHost {
    async fn complete(
        &self,
        request: ModelCallRequest,
        _cancel: CancellationToken,
    ) -> Result<ModelCallResponse, HostError> {
        let model = request
            .model
            .clone()
            .unwrap_or_else(|| ModelRef::new("fake/model"));
        self.completes.lock().unwrap().push(request);
        Ok(ModelCallResponse {
            model,
            text: "HANDOFF".into(),
            reasoning: None,
            tool_calls: Vec::new(),
            finish_reason: hya_bus::FinishReason::Stop,
            usage: Some(hya_bus::TokenUsage {
                input: 30,
                output: 7,
                ..hya_bus::TokenUsage::default()
            }),
        })
    }

    async fn model_catalog(&self) -> Result<crate::runtime_types::ModelCatalogSnapshot, HostError> {
        Ok(crate::runtime_types::ModelCatalogSnapshot {
            default_model: ModelRef::new("fake/model"),
            providers: vec!["fake".into()],
            models: vec![crate::runtime_types::ModelCatalogEntry {
                provider_id: "fake".into(),
                model_id: "model".into(),
                servable: true,
                reasoning_variants: vec!["low".into(), "high".into()],
            }],
            categories: std::collections::BTreeMap::new(),
        })
    }
}

#[async_trait]
impl HostEventBus for FakeHost {
    async fn subscribe(&self) -> Result<broadcast::Receiver<Envelope>, HostError> {
        Ok(self.bus.subscribe())
    }

    async fn publish_extension(
        &self,
        _session: SessionId,
        _bundle: &str,
        _kind: &str,
        _payload: Value,
    ) -> Result<(), HostError> {
        Err(HostError::Unavailable("unused".into()))
    }
}

#[async_trait]
impl HostCatalogReader for FakeHost {
    async fn get_agent(
        &self,
        name: &AgentName,
        _session: Option<SessionId>,
    ) -> Result<Option<PreparedAgent>, HostError> {
        let model_handoff = self.model_handoff.lock().unwrap().contains(name.as_str());
        Ok((name.as_str() != "missing").then(|| prepared(name, model_handoff)))
    }

    async fn bundle_config(&self, _bundle: &str) -> Result<Value, HostError> {
        Ok(Value::Null)
    }

    async fn authorize_agent_run(
        &self,
        _session: SessionId,
        _caller: &AgentName,
        agent: &AgentName,
    ) -> Result<(), HostError> {
        if agent.as_str() == "missing" {
            Err(HostError::PermissionDenied(format!(
                "UNKNOWN_AGENT_ID: `{agent}`"
            )))
        } else if self.denied.lock().unwrap().contains(agent.as_str()) {
            Err(HostError::PermissionDenied("not allowed".into()))
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl HostExtensionRegistry for FakeHost {
    async fn has_bundle(&self, bundle: &str) -> Result<bool, HostError> {
        Ok(bundle == CHANNELS_BUNDLE_ID && self.channels.load(Ordering::SeqCst))
    }

    async fn invoke_bundle_api(
        &self,
        call: BundleApiInvocation,
    ) -> Result<BundleApiResult, HostError> {
        // `/send/prepare` decides nothing here, on the root's current log.
        let body = if call.path == crate::contract::SEND_PREPARE_PATH {
            let mut root = call.session.unwrap();
            while let Some(parent) = self.fold(root).session.parent {
                root = parent;
            }
            let replies = vec![json!({}); call.body["mails"].as_array().map_or(0, Vec::len)];
            json!({
                "events": [],
                "expect": [[root, self.fold(root).last_seq]],
                "replies": replies,
            })
        } else {
            json!({})
        };
        self.api_calls.lock().unwrap().push(call);
        Ok(BundleApiResult {
            status: 200,
            body,
            prepared: Vec::new(),
        })
    }

    async fn invoke_hook(
        &self,
        _session: Option<SessionId>,
        point: &str,
        input: Value,
    ) -> Result<Option<Value>, HostError> {
        self.hook_calls
            .lock()
            .unwrap()
            .push((point.to_owned(), input));
        Ok(None)
    }
}

impl HostRuntime for FakeHost {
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
