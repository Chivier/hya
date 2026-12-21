#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use crate::runtime_types::{
    BundleApiInvocation, BundleApiResult, BundleClaimLease, BundleClaimRequest, BundleStateEntry,
    HostBundleStorage, HostCatalogReader, HostError, HostEventBus, HostExtensionRegistry,
    HostModelCaller, HostRuntime, HostSessionStore, HostTurnRunner, ModelCallRequest,
    ModelCallResponse, SessionListFilter, SessionSummaryMeta, TurnOutcome, TurnStartRequest,
    TurnStatus,
};
use crate::testkit::{allow_task, tool_context};
use crate::tool_context::{AgentDef, Tool};
use async_trait::async_trait;
use hya_bus::bundle::PreparedAgent;
use hya_bus::test_host::TestHost;
use hya_bus::{
    ActorClaim, AgentName, Envelope, Event, EventSeq, FinishReason, MessageId, ModelRef,
    OwnerRunId, PartId, Projection, Role, SessionId, SessionKind, now_millis,
};
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::model::{
    AgentArchived, AgentRegistered, ArchiveReason, BUNDLE_ID as BUNDLE_MULTI_AGENT, Fact,
    HandoffCommitted, SubagentMode,
};
use crate::{
    ArchiveTool, ArchivedAgentRow, HandleNamer, HandleRng, ListAgentsTool, MAX_SUBAGENT_DEPTH,
    SearchAgentTool, TaskTool, TeamCheckpoint, TerminalHandoffOptions, acquire_actor_claim,
    build_handoff_messages, generate_terminal_handoff, list_active_actor_claims,
    load_team_checkpoint, mint_leaf, operator_names, read_actor_claim, recover_stale_actor_claims,
    release_actor_claim, renew_actor_claim, save_team_checkpoint,
};

struct MockHost {
    owner: OwnerRunId,
    bus: broadcast::Sender<Envelope>,
    events: Mutex<HashMap<SessionId, Vec<Envelope>>>,
    state: Mutex<HashMap<(String, String, String), BundleStateEntry>>,
    claims: Mutex<HashMap<(String, String), BundleClaimLease>>,
    model_reply: Mutex<Option<Result<String, HostError>>>,
    bundle_cfg: Mutex<Value>,
}

impl MockHost {
    fn new() -> Self {
        let (bus, _) = broadcast::channel(64);
        Self {
            owner: OwnerRunId::new(),
            bus,
            events: Mutex::new(HashMap::new()),
            state: Mutex::new(HashMap::new()),
            claims: Mutex::new(HashMap::new()),
            model_reply: Mutex::new(None),
            bundle_cfg: Mutex::new(Value::Null),
        }
    }

    fn seed_session(&self, session: SessionId, parent: Option<SessionId>, agent: &str) {
        self.push_event(
            session,
            Event::SessionCreated {
                session,
                parent,
                agent: AgentName::new(agent),
                model: ModelRef::new("fake/model"),
                workdir: "/tmp".to_string(),
                project: None,
                kind: SessionKind::Project,
            },
        );
    }

    fn push_event(&self, session: SessionId, event: Event) -> Envelope {
        let mut map = self.events.lock().unwrap();
        let log = map.entry(session).or_default();
        let seq = EventSeq((log.len() as u64) + 1);
        let env = Envelope {
            seq,
            ts_millis: now_millis(),
            event,
        };
        log.push(env.clone());
        let _ = self.bus.send(env.clone());
        env
    }

    fn fold_projection(&self, session: SessionId) -> Projection {
        let envelopes = self
            .events
            .lock()
            .unwrap()
            .get(&session)
            .cloned()
            .unwrap_or_default();
        let host = TestHost::new(BUNDLE_MULTI_AGENT);
        host.seed(session, envelopes);
        crate::testkit::fold_log(&host, session)
    }
}

#[async_trait]
impl HostSessionStore for MockHost {
    async fn session_exists(&self, session: SessionId) -> Result<bool, HostError> {
        Ok(self.events.lock().unwrap().contains_key(&session))
    }

    async fn read_events(
        &self,
        session: SessionId,
        after_seq: Option<EventSeq>,
        limit: Option<usize>,
    ) -> Result<Vec<Envelope>, HostError> {
        let mut list = self
            .events
            .lock()
            .unwrap()
            .get(&session)
            .cloned()
            .unwrap_or_default();
        if let Some(after) = after_seq {
            list.retain(|e| e.seq > after);
        }
        if let Some(max) = limit {
            list.truncate(max);
        }
        Ok(list)
    }

    async fn append_events(
        &self,
        session: SessionId,
        claim: Option<ActorClaim>,
        events: Vec<Event>,
    ) -> Result<Vec<Envelope>, HostError> {
        if let Some(claim) = claim {
            let claims = self.claims.lock().unwrap();
            let active = claims.get(&(
                crate::runtime_types::SESSION_FENCE_CLAIMS.to_string(),
                claim.actor_id.to_string(),
            ));
            let valid = active.is_some_and(|lease| {
                lease.epoch == claim.epoch.get()
                    && lease.owner_id == claim.owner_run_id.as_uuid().to_string()
            });
            if !valid {
                return Err(HostError::StaleClaim("fenced actor claim rejected".into()));
            }
        }
        let mut out = Vec::with_capacity(events.len());
        for event in events {
            out.push(self.push_event(session, event));
        }
        Ok(out)
    }

    async fn append_extension_event(
        &self,
        session: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
        claim: Option<ActorClaim>,
    ) -> Result<Envelope, HostError> {
        let mut res = self
            .append_events(
                session,
                claim,
                vec![Event::Extension {
                    session,
                    bundle: bundle.to_string(),
                    kind: kind.to_string(),
                    payload,
                }],
            )
            .await?;
        Ok(res.pop().unwrap())
    }

    async fn read_projection(&self, session: SessionId) -> Result<Arc<Projection>, HostError> {
        Ok(Arc::new(self.fold_projection(session)))
    }

    async fn read_extension_state(
        &self,
        session: SessionId,
        bundle: &str,
    ) -> Result<Option<Value>, HostError> {
        Ok(self
            .fold_projection(session)
            .extensions
            .get(bundle)
            .cloned())
    }

    async fn session_metadata(
        &self,
        session: SessionId,
    ) -> Result<Option<SessionSummaryMeta>, HostError> {
        let proj = self.fold_projection(session);
        if proj.last_seq == 0 {
            return Ok(None);
        }
        Ok(Some(SessionSummaryMeta {
            session,
            parent: proj.session.parent,
            agent: proj.session.agent.clone(),
            model: proj.session.model.clone(),
            workdir: proj.session.workdir.clone(),
            title: proj.session.title.clone(),
            project: None,
            archived: proj.session.archived.is_some(),
            metadata: Value::Null,
            event_count: proj.last_seq,
        }))
    }

    async fn list_sessions(
        &self,
        _filter: SessionListFilter,
    ) -> Result<Vec<SessionSummaryMeta>, HostError> {
        Ok(Vec::new())
    }

    async fn runtime_owner_id(&self) -> Result<Option<OwnerRunId>, HostError> {
        Ok(Some(self.owner))
    }
}

#[async_trait]
impl HostBundleStorage for MockHost {
    async fn get_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
    ) -> Result<Option<BundleStateEntry>, HostError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .get(&(bundle.to_string(), scope.to_string(), key.to_string()))
            .cloned())
    }

    async fn put_state(
        &self,
        bundle: &str,
        scope: &str,
        key: &str,
        value: Value,
        _expected_version: Option<u64>,
    ) -> Result<BundleStateEntry, HostError> {
        let entry = BundleStateEntry {
            bundle: bundle.to_string(),
            scope: scope.to_string(),
            key: key.to_string(),
            value,
            version: 1,
            updated_at_millis: now_millis(),
        };
        self.state.lock().unwrap().insert(
            (bundle.to_string(), scope.to_string(), key.to_string()),
            entry.clone(),
        );
        Ok(entry)
    }

    async fn acquire_claim(
        &self,
        request: BundleClaimRequest,
    ) -> Result<BundleClaimLease, HostError> {
        let mut map = self.claims.lock().unwrap();
        let key = (request.bundle.clone(), request.resource_key.clone());
        let next_epoch = map.get(&key).map_or(1, |old| old.epoch + 1);
        let lease = BundleClaimLease {
            bundle: request.bundle,
            resource_key: request.resource_key,
            owner_id: request.owner_id,
            epoch: next_epoch,
            expires_at_millis: if request.ttl_millis == 0 {
                i64::MAX
            } else {
                now_millis().saturating_add(request.ttl_millis as i64)
            },
            metadata: request.metadata,
        };
        map.insert(key, lease.clone());
        Ok(lease)
    }

    async fn renew_claim(
        &self,
        lease: &BundleClaimLease,
        ttl_millis: u64,
    ) -> Result<BundleClaimLease, HostError> {
        let mut map = self.claims.lock().unwrap();
        let key = (lease.bundle.clone(), lease.resource_key.clone());
        let current = map
            .get_mut(&key)
            .ok_or_else(|| HostError::StaleClaim("claim missing".into()))?;
        if current.epoch != lease.epoch || current.owner_id != lease.owner_id {
            return Err(HostError::StaleClaim("claim superseded".into()));
        }
        current.expires_at_millis = if ttl_millis == 0 {
            i64::MAX
        } else {
            now_millis().saturating_add(ttl_millis as i64)
        };
        Ok(current.clone())
    }

    async fn release_claim(&self, lease: &BundleClaimLease) -> Result<(), HostError> {
        let mut map = self.claims.lock().unwrap();
        let key = (lease.bundle.clone(), lease.resource_key.clone());
        let matches = map
            .get(&key)
            .is_some_and(|cur| cur.epoch == lease.epoch && cur.owner_id == lease.owner_id);
        if !matches {
            return Err(HostError::StaleClaim("claim superseded".into()));
        }
        map.remove(&key);
        Ok(())
    }

    async fn read_claim(
        &self,
        bundle: &str,
        resource_key: &str,
    ) -> Result<Option<BundleClaimLease>, HostError> {
        Ok(self
            .claims
            .lock()
            .unwrap()
            .get(&(bundle.to_string(), resource_key.to_string()))
            .cloned())
    }

    async fn list_claims(&self, bundle: &str) -> Result<Vec<BundleClaimLease>, HostError> {
        Ok(self
            .claims
            .lock()
            .unwrap()
            .values()
            .filter(|c| c.bundle == bundle)
            .cloned()
            .collect())
    }
}

#[async_trait]
impl HostTurnRunner for MockHost {
    async fn run_turn(
        &self,
        request: TurnStartRequest,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, HostError> {
        Ok(TurnOutcome {
            session: request.session,
            message_id: None,
            finish_reason: Some(FinishReason::Stop),
            output_text: String::new(),
            error: None,
            route_outcomes: Vec::new(),
        })
    }

    async fn cancel_turn(
        &self,
        _session: SessionId,
        _reason: Option<String>,
    ) -> Result<bool, HostError> {
        Ok(false)
    }

    async fn turn_status(&self, _session: SessionId) -> Result<TurnStatus, HostError> {
        Ok(TurnStatus::Idle)
    }
}

#[async_trait]
impl HostModelCaller for MockHost {
    async fn complete(
        &self,
        _request: ModelCallRequest,
        _cancel: CancellationToken,
    ) -> Result<ModelCallResponse, HostError> {
        match self.model_reply.lock().unwrap().clone() {
            Some(Ok(text)) => Ok(ModelCallResponse {
                model: ModelRef::new("fake/model"),
                text,
                reasoning: None,
                tool_calls: Vec::new(),
                finish_reason: FinishReason::Stop,
                usage: None,
            }),
            Some(Err(err)) => Err(err),
            None => Err(HostError::Unavailable("no mock model reply".into())),
        }
    }
}

#[async_trait]
impl HostEventBus for MockHost {
    async fn subscribe(&self) -> Result<broadcast::Receiver<Envelope>, HostError> {
        Ok(self.bus.subscribe())
    }

    async fn publish_extension(
        &self,
        session: SessionId,
        bundle: &str,
        kind: &str,
        payload: Value,
    ) -> Result<(), HostError> {
        let _ = self
            .append_extension_event(session, bundle, kind, payload, None)
            .await?;
        Ok(())
    }
}

#[async_trait]
impl HostCatalogReader for MockHost {
    async fn get_agent(
        &self,
        _name: &AgentName,
        _session: Option<SessionId>,
    ) -> Result<Option<PreparedAgent>, HostError> {
        Ok(None)
    }
    async fn bundle_config(&self, _bundle_id: &str) -> Result<Value, HostError> {
        Ok(self.bundle_cfg.lock().unwrap().clone())
    }
}

#[async_trait]
impl HostExtensionRegistry for MockHost {
    async fn has_bundle(&self, _bundle_id: &str) -> Result<bool, HostError> {
        Ok(true)
    }
    async fn invoke_bundle_api(
        &self,
        _call: BundleApiInvocation,
    ) -> Result<BundleApiResult, HostError> {
        Err(HostError::Unavailable("unused".into()))
    }
}

impl HostRuntime for MockHost {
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

#[tokio::test]
async fn host_stream_policy_counts_root_and_subagents_and_keeps_fixed_depth() {
    let host = TestHost::new(BUNDLE_MULTI_AGENT);
    crate::governor::configure_streams(&host.context())
        .await
        .unwrap();
    let policy = host.governor().unwrap();
    let [root_cap, child_cap, grand_cap] = crate::governor::stream_tier_capacities();
    assert_eq!(MAX_SUBAGENT_DEPTH, 2);
    assert_eq!(policy.total_capacity, root_cap + child_cap + grand_cap);
    assert_eq!(policy.tiers[0].reserved, root_cap);
    assert_eq!(
        policy.tiers[1..]
            .iter()
            .map(|row| row.reserved)
            .sum::<u32>(),
        child_cap + grand_cap
    );
}

#[test]
fn handle_namer_mints_unique_leaves_and_releases_reservations() {
    struct Fixed(usize);
    impl HandleRng for Fixed {
        fn pick(&mut self, bound: usize) -> usize {
            self.0.min(bound - 1)
        }
    }

    let names = operator_names();
    let taken: BTreeSet<String> = [format!("scout-{}", names[0])].into_iter().collect();
    let leaf = mint_leaf("scout", &taken, &mut Fixed(0));
    assert_eq!(leaf, format!("scout-{}-{}", names[0], names[1]));

    let namer = Arc::new(HandleNamer::new(Box::new(Fixed(2))));
    let root = SessionId::new();
    let empty = BTreeSet::new();
    {
        let r1 = namer.reserve(root, "hya-task", &empty);
        let r2 = namer.reserve(root, "hya-task", &empty);
        assert_ne!(r1.leaf, r2.leaf);
        assert_eq!(namer.reserved_count(root), 2);
    }
    assert_eq!(namer.reserved_count(root), 0);
}

#[tokio::test]
async fn actor_claims_fencing_recovery_and_checkpoints_persist_via_host_storage() {
    let host = Arc::new(MockHost::new());
    let root = SessionId::new();
    let actor = SessionId::new();
    let owner1 = OwnerRunId::new();
    let owner2 = OwnerRunId::new();

    let lease1 = acquire_actor_claim(host.as_ref(), root, actor, owner1, 5_000)
        .await
        .unwrap();
    assert_eq!(lease1.claim.epoch.get(), 1);
    let renewed = renew_actor_claim(host.as_ref(), &lease1, 10_000)
        .await
        .unwrap();
    assert_eq!(renewed.claim.epoch.get(), 1);

    // Recovering under a new OwnerRunId bumps the epoch and fences the old owner.
    let recovered = recover_stale_actor_claims(host.as_ref(), owner2)
        .await
        .unwrap();
    assert_eq!(recovered.len(), 1);
    let (lease2, prev_epoch) = &recovered[0];
    assert_eq!(prev_epoch.get(), 1);
    assert_eq!(lease2.claim.epoch.get(), 2);
    assert_eq!(lease2.claim.owner_run_id, owner2);

    // Old lease renewal/release and fenced writes are rejected with StaleClaim.
    assert!(matches!(
        renew_actor_claim(host.as_ref(), &lease1, 5_000).await,
        Err(HostError::StaleClaim(_))
    ));
    assert!(matches!(
        release_actor_claim(host.as_ref(), &lease1).await,
        Err(HostError::StaleClaim(_))
    ));

    let active = list_active_actor_claims(host.as_ref(), Some(root))
        .await
        .unwrap();
    assert_eq!(active.len(), 1);
    assert!(
        read_actor_claim(host.as_ref(), actor)
            .await
            .unwrap()
            .is_some()
    );

    release_actor_claim(host.as_ref(), lease2).await.unwrap();
    assert!(
        read_actor_claim(host.as_ref(), actor)
            .await
            .unwrap()
            .is_none()
    );

    // Team checkpoints round-trip via bundle_state.
    let cp = TeamCheckpoint {
        root,
        owner_run_id: owner2.as_uuid().to_string(),
        resident_turns: 7,
        team_messages: 12,
    };
    save_team_checkpoint(host.as_ref(), &cp).await.unwrap();
    assert_eq!(
        load_team_checkpoint(host.as_ref(), root).await.unwrap(),
        Some(cp)
    );
}

#[tokio::test]
async fn terminal_handoff_supports_model_and_deterministic_degraded_fallback() {
    let host = Arc::new(MockHost::new());
    let session = SessionId::new();
    host.seed_session(session, None, "hya-task");
    let msg_id = MessageId::new();
    host.push_event(
        session,
        Event::MessageStarted {
            session,
            message: msg_id,
            role: Role::User,
            agent: None,
            model: None,
        },
    );
    let part_id = PartId::new();
    host.push_event(
        session,
        Event::TextStart {
            session,
            message: msg_id,
            part: part_id,
        },
    );
    host.push_event(
        session,
        Event::TextDelta {
            session,
            message: msg_id,
            part: part_id,
            delta: "Implement feature X".into(),
        },
    );

    let req_msgs = build_handoff_messages(&[], Some("PRIOR_SUMMARY"));
    assert_eq!(req_msgs.len(), 1);

    // Without a model reply, falls back deterministically with degraded=true.
    let degraded = generate_terminal_handoff(
        host.as_ref(),
        session,
        TerminalHandoffOptions::default(),
        CancellationToken::new(),
    )
    .await;
    assert!(degraded.degraded);
    assert_eq!(degraded.generation, 1);
    assert!(degraded.doc.contains("Implement feature X"));

    // With a model reply, returns non-degraded handoff.
    *host.model_reply.lock().unwrap() =
        Some(Ok("1. Goal - Feature X\n2. Current state - Done".into()));
    let model = generate_terminal_handoff(
        host.as_ref(),
        session,
        TerminalHandoffOptions::default(),
        CancellationToken::new(),
    )
    .await;
    assert!(!model.degraded);
    assert!(model.doc.contains("Feature X"));
}

#[tokio::test]
async fn native_tools_validate_schemas_and_execute() {
    let supervisor = crate::Supervisor::new();
    let list = ListAgentsTool;
    let task = TaskTool::new(Arc::clone(&supervisor));
    let search = SearchAgentTool::new(Arc::clone(&supervisor));
    let archive = ArchiveTool::new(supervisor);
    assert_eq!(list.name(), "list_agents");
    assert_eq!(task.name(), "task");
    assert_eq!(search.name(), "search_agent");
    assert_eq!(archive.name(), "archive");

    let host = TestHost::new(BUNDLE_MULTI_AGENT);
    let call = host.context();
    let mut ctx = tool_context(&call, Some(SessionId::new()));
    ctx.roster = vec![AgentDef {
        name: "hya-scout".into(),
        description: Some("Read-only scout".into()),
        mode: "subagent".into(),
        ..Default::default()
    }];

    let listed = list.execute(&ctx, json!({})).await.unwrap();
    assert_eq!(listed["metadata"]["count"], json!(1));
    assert!(listed["output"].as_str().unwrap().contains("hya-scout"));

    // Removed `name` field is rejected cleanly.
    let bad_task = task
        .execute(
            &ctx,
            json!({ "name": "legacy", "description": "x", "prompt": "y" }),
        )
        .await
        .unwrap_err();
    assert!(bad_task.to_string().contains("`name` was removed"));
}

#[tokio::test]
async fn search_archived_lists_own_archived_direct_children_by_query() {
    let host = Arc::new(MockHost::new());
    let root = SessionId::new();
    let worker = SessionId::new();
    let scout = SessionId::new();
    let lead = SessionId::new();
    let grandchild = SessionId::new();
    let stray = SessionId::new();
    host.seed_session(root, None, "hya-main");
    for (session, parent, agent) in [
        (worker, root, "hya-task"),
        (scout, root, "hya-scout"),
        (lead, root, "hya-task"),
        (grandchild, lead, "hya-task"),
        (stray, root, "hya-task"),
    ] {
        host.seed_session(session, Some(parent), agent);
    }
    for (agent_session, handle, parent, agent) in [
        (worker, "hya-task-amiya", "main", "hya-task"),
        (scout, "hya-scout-kaltsit", "main", "hya-scout"),
        (lead, "hya-task-lead", "main", "hya-task"),
        (grandchild, "hya-task-w", "main/hya-task-lead", "hya-task"),
    ] {
        host.push_event(
            root,
            Fact::AgentRegistered(AgentRegistered {
                agent_session,
                handle: handle.into(),
                parent: Some(parent.into()),
                agent_type: AgentName::new(agent),
                mode: SubagentMode::Resident,
            })
            .into_event(root),
        );
    }
    for (child, handle) in [
        (worker, "main/hya-task-amiya"),
        (scout, "main/hya-scout-kaltsit"),
        (grandchild, "main/hya-task-lead/hya-task-w"),
    ] {
        host.push_event(
            root,
            Fact::AgentArchived(AgentArchived {
                handle: handle.into(),
                child,
                reason: ArchiveReason::Reported,
            })
            .into_event(root),
        );
    }
    host.push_event(
        worker,
        Fact::HandoffCommitted(HandoffCommitted {
            handle: "main/hya-task-amiya".into(),
            generation: 1,
            doc: "1. Goal\nFix the quartz parser\n2. Current state\nhalf done\n3. Pending tasks\nwire tests\n"
                .into(),
            degraded: false,
        })
        .into_event(worker),
    );

    let worker_row = ArchivedAgentRow {
        handle: "main/hya-task-amiya".into(),
        agent_type: "hya-task".into(),
        session: worker.to_string(),
        goal: "Goal Fix the quartz parser".into(),
        pending: "Pending tasks wire tests".into(),
        degraded: false,
    };
    let scout_row = ArchivedAgentRow {
        handle: "main/hya-scout-kaltsit".into(),
        agent_type: "hya-scout".into(),
        session: scout.to_string(),
        goal: "(no handoff)".into(),
        pending: String::new(),
        degraded: true,
    };

    // The root (unregistered, so `main`) sees only its own archived children,
    // sorted by handle; the live lead and the grandchild are excluded.
    let all = crate::service::search_archived(&*host, root, "  ")
        .await
        .unwrap();
    assert_eq!(all, vec![scout_row.clone(), worker_row.clone()]);
    // The query matches goal/pending digests and the agent type, case-insensitively.
    assert_eq!(
        crate::service::search_archived(&*host, root, "QUARTZ")
            .await
            .unwrap(),
        vec![worker_row.clone()]
    );
    assert_eq!(
        crate::service::search_archived(&*host, root, "wire")
            .await
            .unwrap(),
        vec![worker_row]
    );
    assert_eq!(
        crate::service::search_archived(&*host, root, "scout")
            .await
            .unwrap(),
        vec![scout_row]
    );
    assert!(
        crate::service::search_archived(&*host, root, "nothing")
            .await
            .unwrap()
            .is_empty()
    );
    // A live member sees its own archived children only.
    let lead_rows = crate::service::search_archived(&*host, lead, "")
        .await
        .unwrap();
    assert_eq!(
        lead_rows
            .iter()
            .map(|row| row.handle.as_str())
            .collect::<Vec<_>>(),
        ["main/hya-task-lead/hya-task-w"]
    );
    // A session with no team handle is rejected.
    assert!(matches!(
        crate::service::search_archived(&*host, stray, "").await,
        Err(HostError::InvalidInput(_))
    ));
}

/// A session fence another bundle took is not a member: recovery leaves it
/// alone and capacity does not count it.
#[tokio::test]
async fn recovery_and_capacity_ignore_fences_another_bundle_holds() {
    let host = Arc::new(MockHost::new());
    let root = SessionId::new();
    let foreign = host
        .bundle_storage()
        .acquire_claim(crate::runtime_types::BundleClaimRequest {
            bundle: crate::runtime_types::SESSION_FENCE_CLAIMS.to_string(),
            resource_key: SessionId::new().to_string(),
            owner_id: OwnerRunId::new().as_uuid().to_string(),
            ttl_millis: 0,
            metadata: json!({ "root_session_id": root.to_string(), "holder": "acme/other" }),
        })
        .await
        .unwrap();
    let member = acquire_actor_claim(host.as_ref(), root, SessionId::new(), OwnerRunId::new(), 0)
        .await
        .unwrap();
    assert_eq!(member.lease.metadata["holder"], json!(BUNDLE_MULTI_AGENT));
    assert_eq!(
        crate::claims::live_member_claim_count(host.as_ref(), root)
            .await
            .unwrap(),
        1
    );
    let recovered = recover_stale_actor_claims(host.as_ref(), OwnerRunId::new())
        .await
        .unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].0.claim.actor_id, member.claim.actor_id);
    let still = host
        .bundle_storage()
        .read_claim(
            crate::runtime_types::SESSION_FENCE_CLAIMS,
            &foreign.resource_key,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(still.owner_id, foreign.owner_id);
    assert_eq!(still.epoch, foreign.epoch);
}

/// Gap 13 (rows 177-178): spawn and lifecycle tools require a session, fail
/// fast when disconnected/unstarted, classify gate rejections as
/// `ToolError::Input`, and reject overload before creating any sessions or
/// durable events.
#[tokio::test]
async fn spawn_and_lifecycle_tools_session_requirement_overload_and_input_classification() {
    use crate::governor::SubagentLimits;
    use crate::lifecycle::{ArchiveTool, ReportTool, WaitTool};
    use crate::spawn::TaskTool;
    use crate::supervisor::Supervisor;
    use crate::testkit::FakeHost;
    use hya_bus::ToolError;

    let sdk = TestHost::new(BUNDLE_MULTI_AGENT);
    allow_task(&sdk);
    let call = sdk.context();
    let make_ctx = |session| {
        let mut context = tool_context(&call, session);
        context.roster = vec![AgentDef {
            name: "hya-task".into(),
            description: Some("Task worker".into()),
            mode: "subagent".into(),
            ..Default::default()
        }];
        context
    };

    // 1. Unstarted (disconnected) supervisor fails fast on all lifecycle and spawn tools.
    let unstarted = Supervisor::new();
    let session = SessionId::new();
    let ctx_with_session = make_ctx(Some(session));
    let ctx_no_session = make_ctx(None);

    for err in [
        ReportTool::new(Arc::clone(&unstarted))
            .execute(&ctx_no_session, json!({"result": "x"}))
            .await
            .unwrap_err(),
        ArchiveTool::new(Arc::clone(&unstarted))
            .execute(&ctx_no_session, json!({"target": "main/a-1"}))
            .await
            .unwrap_err(),
        WaitTool::new(Arc::clone(&unstarted))
            .execute(&ctx_no_session, json!({}))
            .await
            .unwrap_err(),
        TaskTool::new(Arc::clone(&unstarted))
            .execute(
                &ctx_no_session,
                json!({"description": "d", "prompt": "p", "subagent_type": "hya-task"}),
            )
            .await
            .unwrap_err(),
        ReportTool::new(Arc::clone(&unstarted))
            .execute(&ctx_with_session, json!({"result": "x"}))
            .await
            .unwrap_err(),
        TaskTool::new(Arc::clone(&unstarted))
            .execute(
                &ctx_with_session,
                json!({"description": "d", "prompt": "p", "subagent_type": "hya-task"}),
            )
            .await
            .unwrap_err(),
    ] {
        assert!(
            matches!(err, ToolError::Other(_)),
            "missing session / unstarted supervisor must fail fast as unavailable (ToolError::Other), got {err:?}"
        );
    }

    // 2. Started supervisor with capacity 1: overload refuses BEFORE side effects,
    // and report gate rejections surface as `ToolError::Input`.
    let host = FakeHost::new();
    let root = host.root("build");
    let supervisor = Supervisor::new();
    supervisor
        .start(
            Arc::clone(&host) as Arc<dyn HostRuntime>,
            SubagentLimits {
                per_run_budget: 1,
                ..SubagentLimits::default()
            },
            1024,
        )
        .await
        .unwrap();

    // Overload: requesting 2 tasks when per_run_budget == 1 writes zero events and creates zero sessions.
    let root_events_before = host
        .session_store()
        .read_events(root, None, None)
        .await
        .unwrap()
        .len();
    let sessions_before = host.logs.lock().unwrap().len();
    let overload = TaskTool::new(Arc::clone(&supervisor))
        .execute(
            &make_ctx(Some(root)),
            json!({
                "tasks": [
                    {"description": "a", "prompt": "work a", "subagent_type": "hya-task"},
                    {"description": "b", "prompt": "work b", "subagent_type": "hya-task"},
                ]
            }),
        )
        .await
        .unwrap_err();
    assert!(
        overload.to_string().contains("capacity") || overload.to_string().contains("budget"),
        "expected capacity/overload error, got {overload:?}"
    );
    assert_eq!(
        host.session_store()
            .read_events(root, None, None)
            .await
            .unwrap()
            .len(),
        root_events_before
    );
    assert_eq!(host.logs.lock().unwrap().len(), sessions_before);

    // An effort the child's model does not list is lowered, and the caller is told.
    let lowered = TaskTool::new(Arc::clone(&supervisor))
        .execute(
            &make_ctx(Some(root)),
            json!({"description": "a", "prompt": "work", "subagent_type": "hya-task", "effort": "medium"}),
        )
        .await
        .unwrap();
    let output = lowered["output"].as_str().unwrap();
    assert!(output.contains("fake/model#low"), "{output}");
    assert!(
        output.contains("`fake/model` does not support `medium` effort; using `low`"),
        "{output}"
    );

    // Report gate rejection on lead classifies as `ToolError::Input` (not internal error).
    let lead_report = ReportTool::new(Arc::clone(&supervisor))
        .execute(
            &make_ctx(Some(root)),
            json!({"result": "main cannot report"}),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(lead_report, ToolError::Input(_)),
        "gate rejection must classify as ToolError::Input, got {lead_report:?}"
    );

    // Archive of unknown target also classifies as `ToolError::Input`.
    let bad_archive = ArchiveTool::new(Arc::clone(&supervisor))
        .execute(
            &make_ctx(Some(root)),
            json!({"target": "main/does-not-exist"}),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(bad_archive, ToolError::Input(_)),
        "unknown archive target must classify as ToolError::Input, got {bad_archive:?}"
    );

    supervisor.stop(hya_bus::FinishCause::Shutdown).await;
}
