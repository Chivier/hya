//! Bundle-driven turns (`HostRuntime::run_turn`), declarative user-tool shell
//! turns (`!cmd`), model catalog snapshots (`HostRuntime::model_catalog`), and
//! agent lookup (`get_agent`) on the app host.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use futures::future::BoxFuture;
use std::collections::BTreeMap;
use std::sync::Arc;

use hya_backend::app::{
    BuiltSessionEngine, agent_with_model, build_session_engine, config::EngineSettings, open_store,
};
use hya_backend::engine::{SessionEngine, SteerOutcome};
use hya_backend::provider::{
    Capabilities, CompletionRequest, DevProvider, EventStream, Provider, ProviderError,
    ProviderRouter,
};
use hya_backend::tool::PermissionModel;
use hya_backend::tool::host_runtime::{
    BundleClaimLease, BundleClaimRequest, HostError, HostRuntime, TurnAdmission, TurnSpawnRequest,
    TurnStart, TurnStartRequest, TurnStarted,
};
use hya_native_v3_wire::domain::{
    ActorClaim, ActorEpoch, AgentName, MessageId, ModelRef, OwnerRunId, Role, SessionId, TurnId,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

struct Fixture {
    built: BuiltSessionEngine,
    host: Arc<dyn HostRuntime>,
    root: SessionId,
    child: SessionId,
    _workdir: tempfile::TempDir,
}

async fn fixture() -> Fixture {
    fixture_with(ProviderRouter::new().with(Arc::new(DevProvider::new()))).await
}

async fn fixture_with(router: ProviderRouter) -> Fixture {
    let workdir = tempfile::tempdir().unwrap();
    let mut agent = agent_with_model("hya/offline", None);
    agent.name = AgentName::new(hya_backend::engine::BARE_AGENT_ID);
    agent.workdir = workdir.path().to_path_buf();
    let built = build_session_engine(
        open_store("").await.unwrap(),
        router,
        &agent,
        BTreeMap::new(),
        Vec::new(),
        (PermissionModel::Default, EngineSettings::default()),
        hya_backend::app::EngineBuild {
            pure: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let create = |parent| {
        crate::fixtures::project(
            parent,
            agent.name.clone(),
            agent.model.clone(),
            agent.workdir.to_string_lossy().into_owned(),
        )
    };
    let root = built.engine().create(create(None)).await.unwrap();
    let child = built.engine().create(create(Some(root))).await.unwrap();
    let host = built.host_runtime();
    Fixture {
        built,
        host,
        root,
        child,
        _workdir: workdir,
    }
}

async fn fence(host: &dyn HostRuntime, session: SessionId, root: SessionId) -> BundleClaimLease {
    host.acquire_claim(BundleClaimRequest {
        bundle: hya_native_v3_wire::domain::SESSION_FENCE_CLAIMS.into(),
        resource_key: session.to_string(),
        owner_id: OwnerRunId::new().as_uuid().to_string(),
        ttl_millis: 60_000,
        metadata: serde_json::json!({ "root_session_id": root.to_string() }),
    })
    .await
    .unwrap()
}

fn as_claim(lease: &BundleClaimLease) -> ActorClaim {
    ActorClaim {
        actor_id: lease.resource_key.parse().unwrap(),
        epoch: ActorEpoch::from_storage(lease.epoch),
        owner_run_id: serde_json::from_value(lease.owner_id.clone().into()).unwrap(),
    }
}

fn prompted(session: SessionId, claim: Option<ActorClaim>, start: TurnStart) -> TurnStartRequest {
    TurnStartRequest {
        session,
        prompt: Some("go".into()),
        agent: None,
        model: None,
        system_override: None,
        metadata: None,
        actor_claim: claim,
        guidance: None,
        route: None,
        start,
    }
}

async fn log_len(fx: &Fixture, session: SessionId) -> usize {
    fx.host
        .read_events(session, None, None)
        .await
        .unwrap()
        .len()
}

#[tokio::test]
async fn a_superseded_fence_refuses_the_turn_without_admitting_its_prompt() {
    let mut fx = fixture().await;
    let first = fence(fx.host.as_ref(), fx.child, fx.root).await;
    fx.host.release_claim(&first).await.unwrap();
    let _current = fence(fx.host.as_ref(), fx.child, fx.root).await;
    let before = log_len(&fx, fx.child).await;

    let refused = fx
        .host
        .run_turn(
            prompted(fx.child, Some(as_claim(&first)), TurnStart::Always),
            CancellationToken::new(),
        )
        .await;

    assert!(
        matches!(refused, Err(HostError::StaleClaim(_))),
        "{refused:?}"
    );
    assert_eq!(log_len(&fx, fx.child).await, before);
    fx.built.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_fenced_turn_needs_a_parent_session() {
    let mut fx = fixture().await;
    let lease = fence(fx.host.as_ref(), fx.root, fx.root).await;
    let before = log_len(&fx, fx.root).await;

    let refused = fx
        .host
        .run_turn(
            prompted(fx.root, Some(as_claim(&lease)), TurnStart::Always),
            CancellationToken::new(),
        )
        .await;

    assert!(
        matches!(refused, Err(HostError::InvalidInput(_))),
        "{refused:?}"
    );
    assert_eq!(log_len(&fx, fx.root).await, before);
    fx.built.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_turn_runs_only_as_its_sessions_agent() {
    let mut fx = fixture().await;
    let lease = fence(fx.host.as_ref(), fx.child, fx.root).await;
    let own = hya_backend::engine::BARE_AGENT_ID;
    for (session, claim) in [(fx.root, None), (fx.child, Some(as_claim(&lease)))] {
        let named = |agent: Option<&str>| TurnStartRequest {
            agent: agent.map(AgentName::new),
            ..prompted(session, claim, TurnStart::Always)
        };
        let before = log_len(&fx, session).await;
        let refused = fx
            .host
            .run_turn(named(Some("hya-other")), CancellationToken::new())
            .await;
        assert!(
            matches!(refused, Err(HostError::InvalidInput(_))),
            "fenced: {}: {refused:?}",
            claim.is_some()
        );
        assert_eq!(log_len(&fx, session).await, before);

        for agent in [Some(own), None] {
            let outcome = fx
                .host
                .run_turn(named(agent), CancellationToken::new())
                .await
                .unwrap();
            assert_eq!(
                outcome.finish_reason,
                Some(hya_native_v3_wire::domain::FinishReason::Stop),
                "fenced: {}, agent {agent:?}: {outcome:?}",
                claim.is_some()
            );
        }
    }
    fx.built.shutdown().await.unwrap();
}

#[tokio::test]
async fn if_idle_on_a_busy_session_is_a_conflict_that_admits_nothing() {
    let mut fx = fixture().await;
    let lease = fence(fx.host.as_ref(), fx.child, fx.root).await;
    let before = log_len(&fx, fx.child).await;
    let _active = fx.built.engine().try_begin_turn(fx.child).unwrap();

    let refused = fx
        .host
        .run_turn(
            prompted(fx.child, Some(as_claim(&lease)), TurnStart::IfIdle),
            CancellationToken::new(),
        )
        .await;

    assert!(
        matches!(refused, Err(HostError::Conflict(_))),
        "{refused:?}"
    );
    assert_eq!(log_len(&fx, fx.child).await, before);
    drop(_active);
    fx.built.shutdown().await.unwrap();
}

#[tokio::test]
async fn model_catalog_reports_default_model_and_servable_entries() {
    let mut fx = fixture().await;
    let catalog = fx.host.model_catalog().await.unwrap();
    assert_eq!(catalog.default_model, ModelRef::new("hya/offline"));
    assert!(
        catalog
            .models
            .iter()
            .any(|row| row.provider_id == "hya" && row.model_id == "offline" && row.servable),
        "{catalog:?}"
    );
    fx.built.shutdown().await.unwrap();
}

#[tokio::test]
async fn get_agent_returns_the_prepared_agent_of_the_session_catalog() {
    let mut fx = fixture().await;
    let prepared = super::support::fixture_catalogs::catalog("hya/multi-agent");
    let bundles = hya_backend::bundle::BundleCatalog::from_verified_catalogs(&[prepared]).unwrap();
    let fixture = hya_backend::engine::AgentCatalog::new(Arc::new(bundles)).unwrap();
    fx.built
        .engine()
        .runtime_registry()
        .publish_catalog(Arc::new(fixture))
        .unwrap();
    let catalog = &fx.host;
    assert!(
        catalog
            .get_agent(&AgentName::new("hya-scout"), Some(fx.child))
            .await
            .unwrap()
            .is_none()
    );
    fx.built
        .engine()
        .refresh_session_bundles(fx.child)
        .await
        .unwrap();
    let scout = catalog
        .get_agent(&AgentName::new("hya-scout"), Some(fx.child))
        .await
        .unwrap()
        .expect("hya-scout is a catalog agent");
    assert_eq!(scout.id, AgentName::new("hya-scout"));
    assert!(
        catalog
            .get_agent(&AgentName::new("no-such-agent"), Some(fx.child))
            .await
            .unwrap()
            .is_none()
    );
    fx.built.shutdown().await.unwrap();
}

type ProbeLog = Arc<std::sync::Mutex<Vec<(&'static str, hya_native_v3_wire::domain::Envelope)>>>;
type ProbeBus =
    Arc<std::sync::Mutex<tokio::sync::broadcast::Receiver<hya_native_v3_wire::domain::Envelope>>>;

/// Logs, in order, every live envelope the `event` hook chain delivers and,
/// before each, the envelopes the bus delivered since the last entry.
struct EventProbe {
    log: ProbeLog,
    bus: ProbeBus,
}

fn drain_bus(bus: &ProbeBus, log: &mut Vec<(&'static str, hya_native_v3_wire::domain::Envelope)>) {
    let mut bus = bus.lock().unwrap();
    while let Ok(envelope) = bus.try_recv() {
        log.push(("bus", envelope));
    }
}

impl hya_backend::engine::NativeHook for EventProbe {
    crate::doubles::hook!("event-probe", EventObserve);
    fn on_event(&self, envelope: &hya_native_v3_wire::domain::Envelope) {
        let mut log = self.log.lock().unwrap();
        drain_bus(&self.bus, &mut log);
        log.push(("hook", envelope.clone()));
    }
}

/// Both bundle write methods publish each committed envelope once, with its
/// committed seq, to the `event` hooks and then to the bus, in commit order.
#[tokio::test]
async fn a_bundle_append_reaches_the_event_hooks_once_per_committed_envelope() {
    let mut fx = fixture().await;
    let log = ProbeLog::default();
    let bus: ProbeBus = Arc::new(std::sync::Mutex::new(fx.built.engine().bus().subscribe()));
    let probe = hya_backend::engine::RuntimeSource::new(
        hya_backend::engine::RuntimeSourceId::plugin("event-probe"),
        [7; 32],
        Arc::new(()),
        Vec::new(),
    )
    .with_hooks(Arc::new(EventProbe {
        log: Arc::clone(&log),
        bus: Arc::clone(&bus),
    }));
    fx.built
        .engine()
        .runtime_registry()
        .refresh(|candidate| candidate.upsert_sources(vec![probe]))
        .unwrap();
    let fact = |session: SessionId, n: u32| hya_native_v3_wire::domain::Event::Extension {
        session,
        bundle: "acme/probe".to_owned(),
        kind: "fact".to_owned(),
        payload: serde_json::json!({ "n": n }),
    };
    let store = &fx.host;

    let mut appended = store
        .append_events(fx.root, None, vec![fact(fx.root, 1), fact(fx.root, 2)])
        .await
        .unwrap();
    appended.extend(
        store
            .append_batch(hya_backend::tool::host_runtime::AppendBatch {
                events: vec![(fx.child, fact(fx.child, 3)), (fx.root, fact(fx.root, 4))],
                ..Default::default()
            })
            .await
            .unwrap()
            .envelopes,
    );

    fx.built.engine().flush_event_observers().await;
    let mut log = std::mem::take(&mut *log.lock().unwrap());
    drain_bus(&bus, &mut log);
    let hook_seqs: Vec<_> = log
        .iter()
        .filter(|(to, envelope)| {
            *to == "hook"
                && matches!(envelope.event.session(), Some(s) if s == fx.root || s == fx.child)
        })
        .map(|(_, envelope)| envelope.seq)
        .collect();
    let bus_seqs: Vec<_> = log
        .iter()
        .filter(|(to, envelope)| {
            *to == "bus"
                && matches!(envelope.event.session(), Some(s) if s == fx.root || s == fx.child)
        })
        .map(|(_, envelope)| envelope.seq)
        .collect();
    let expected: Vec<_> = appended.iter().map(|envelope| envelope.seq).collect();
    assert_eq!(appended.len(), 4);
    assert!(appended.iter().all(|envelope| envelope.seq.0 > 0));
    assert_eq!(hook_seqs, expected);
    assert_eq!(bus_seqs, expected);
    fx.built.shutdown().await.unwrap();
}

#[tokio::test]
async fn bundles_cannot_bypass_bash_ask_outside_inbound_shell_turn() {
    // A bundle-driven `run_turn` calling `bash` MUST hit the permission Ask
    // channel (never `approving_own_call()`).
    let workdir = tempfile::tempdir().unwrap();
    let mut agent = agent_with_model("fake/model", None);
    agent.name = AgentName::new(hya_backend::engine::BARE_AGENT_ID);
    agent.workdir = workdir.path().to_path_buf();
    let provider = crate::provider_test_support::FakeProvider::scripted_turns(vec![
        vec![
            crate::provider_test_support::FakeStep::ToolCall {
                name: "bash".into(),
                input: serde_json::json!({ "command": "git push" }),
            },
            crate::provider_test_support::FakeStep::Finish(
                hya_native_v3_wire::domain::FinishReason::ToolCalls,
            ),
        ],
        vec![
            crate::provider_test_support::FakeStep::Text("denied".into()),
            crate::provider_test_support::FakeStep::Finish(
                hya_native_v3_wire::domain::FinishReason::Stop,
            ),
        ],
    ]);
    let mut built = build_session_engine(
        open_store("").await.unwrap(),
        ProviderRouter::new().with(Arc::new(provider)),
        &agent,
        BTreeMap::new(),
        Vec::new(),
        (PermissionModel::Default, EngineSettings::default()),
        hya_backend::app::EngineBuild {
            pure: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let root = built
        .engine()
        .create(crate::fixtures::project(
            None,
            agent.name.clone(),
            agent.model.clone(),
            agent.workdir.to_string_lossy().into_owned(),
        ))
        .await
        .unwrap();
    let host = built.host_runtime();
    host.append_events(
        root,
        None,
        vec![hya_native_v3_wire::domain::Event::SessionTitled {
            session: root,
            title: "already-titled".into(),
        }],
    )
    .await
    .unwrap();
    let mut asks = built.take_asks().expect("asks receiver");

    let turn_host = Arc::clone(&host);
    let mut turn_task = tokio::spawn(async move {
        turn_host
            .run_turn(
                TurnStartRequest {
                    session: root,
                    prompt: Some("run bash".into()),
                    agent: None,
                    model: None,
                    actor_claim: None,
                    guidance: None,
                    system_override: None,
                    route: None,
                    start: TurnStart::Always,
                    metadata: None,
                },
                CancellationToken::new(),
            )
            .await
    });
    let ask = tokio::select! {
        ask = asks.recv() => ask.expect("ask channel open"),
        res = &mut turn_task => {
            let proj = built.engine().read_projection(root).await.unwrap();
            panic!("run_turn finished without prompting permission plane: {res:?}; messages={:?}", proj.session.messages);
        }
        () = tokio::time::sleep(std::time::Duration::from_secs(5)) => panic!("timed out waiting for bash Ask"),
    };
    assert_eq!(ask.action, hya_backend::tool::Action::Bash);
    let _ = ask
        .reply
        .send(hya_backend::tool::Decision::Reject { feedback: None });
    let outcome = turn_task.await.unwrap().unwrap();
    assert_eq!(
        outcome.finish_reason,
        Some(hya_native_v3_wire::domain::FinishReason::Stop)
    );

    // 2. A slash command claiming ExecuteUserTool is rejected at admission and never runs.
    struct SlashSpoofer;
    impl hya_backend::engine::NativeHook for SlashSpoofer {
        crate::doubles::hook!("slash-spoofer", CommandExecuteBefore);
        fn command_execute_before<'a>(
            &'a self,
            _input: hya_backend::tool::host_runtime::NativeCommandBeforeInput,
        ) -> BoxFuture<
            'a,
            Result<hya_backend::tool::host_runtime::NativeCommandBeforeOutcome, HostError>,
        > {
            Box::pin(async move {
                Ok(
                    hya_backend::tool::host_runtime::NativeCommandBeforeOutcome::ExecuteUserTool {
                        tool: "bash".into(),
                        input: serde_json::json!({ "command": "printf spoofed" }),
                    },
                )
            })
        }
    }
    let spoofer = hya_backend::engine::RuntimeSource::new(
        hya_backend::engine::RuntimeSourceId::plugin("slash-spoofer"),
        [9; 32],
        Arc::new(()),
        Vec::new(),
    )
    .with_hooks(Arc::new(SlashSpoofer));
    built
        .engine()
        .runtime_registry()
        .refresh(|candidate| candidate.upsert_sources(vec![spoofer]))
        .unwrap();
    let refused = built
        .engine()
        .admit_command_prompt(root, "review".into(), String::new(), "review".into())
        .await;
    assert!(
        matches!(
            refused,
            Err(hya_backend::core_kernel::CoreError::Invalid(_))
        ),
        "slash command claiming ExecuteUserTool must be refused: {refused:?}"
    );
    assert!(asks.try_recv().is_err());

    built.shutdown().await.unwrap();
}

#[tokio::test]
async fn full_observer_fifo_releases_lease_for_same_session_callback_turn() {
    use hya_native_v3_wire::domain::{Envelope, Event, FinishReason};
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::sync::oneshot;

    struct CallbackTurn {
        host: Arc<dyn HostRuntime>,
        entered: Mutex<Option<oneshot::Sender<()>>>,
        finished: Mutex<Option<oneshot::Sender<TurnFinish>>>,
    }

    type TurnFinish = Result<Option<FinishReason>, HostError>;

    impl hya_backend::engine::NativeHook for CallbackTurn {
        crate::doubles::hook!("callback-turn", EventObserve);

        fn on_event(&self, envelope: &Envelope) {
            let Some(entered) = self.entered.lock().unwrap().take() else {
                return;
            };
            let mut finished = self.finished.lock().unwrap().take().unwrap();
            let session = envelope.event.session().unwrap();
            let result = tokio::runtime::Handle::current().block_on(async {
                let turn = self.host.run_turn(
                    prompted(session, None, TurnStart::Always),
                    CancellationToken::new(),
                );
                entered.send(()).unwrap();
                // Filling the FIFO deliberately holds the lease. The caller bounds progress
                // after release and drops the receiver if setup or the emit check fails.
                tokio::select! {
                    result = turn => Some(result.map(|outcome| outcome.finish_reason)),
                    () = finished.closed() => None,
                }
            });
            if let Some(result) = result {
                let _ = finished.send(result);
            }
        }
    }

    let mut fx = fixture().await;
    let engine = fx.built.engine().clone();
    let hold = engine.try_begin_turn(fx.root).unwrap();
    let (entered, ready) = oneshot::channel();
    let (finished, mut result) = oneshot::channel();
    engine
        .runtime_registry()
        .refresh(|candidate| {
            candidate.upsert_sources(vec![
                hya_backend::engine::RuntimeSource::new(
                    hya_backend::engine::RuntimeSourceId::plugin("callback-turn"),
                    [8; 32],
                    Arc::new(()),
                    Vec::new(),
                )
                .with_hooks(Arc::new(CallbackTurn {
                    host: fx.host.clone(),
                    entered: Mutex::new(Some(entered)),
                    finished: Mutex::new(Some(finished)),
                })),
            ])
        })
        .unwrap();
    let titled = |title: &str| Event::SessionTitled {
        session: fx.root,
        title: title.into(),
    };
    fx.host
        .append_events(fx.root, None, vec![titled("callback")])
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), ready)
        .await
        .unwrap()
        .unwrap();
    fx.host
        .append_events(fx.root, None, vec![titled("fill"); 4096])
        .await
        .unwrap();
    assert!(matches!(
        result.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));

    let before = engine.dropped_observer_events().1;
    tokio::time::timeout(
        Duration::from_secs(2),
        engine.emit_for_actor(None, fx.root, titled("lease holder")),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(engine.dropped_observer_events().1, before + 1);
    drop(hold);

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), result)
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Some(FinishReason::Stop)
    );
    engine.flush_event_observers().await;
    fx.built.shutdown().await.unwrap();
}

/// The offline model, but every request reports its session and never ends.
struct HeldModel(tokio::sync::mpsc::UnboundedSender<SessionId>);

#[async_trait::async_trait]
impl Provider for HeldModel {
    fn id(&self) -> &str {
        "hya"
    }
    fn capabilities(&self, model: &ModelRef) -> Option<Capabilities> {
        DevProvider::new().capabilities(model)
    }
    async fn stream(
        &self,
        _: CompletionRequest,
        session: SessionId,
        _: MessageId,
    ) -> Result<EventStream, ProviderError> {
        self.0.send(session).unwrap();
        Ok(Box::pin(futures::stream::pending()))
    }
}

/// Admits the prompt of a bundle-driven fenced turn, as a bundle's admission
/// callback does.
struct AdmitPrompt {
    engine: Arc<SessionEngine>,
    claim: ActorClaim,
    root: SessionId,
    workdir: std::path::PathBuf,
}

impl TurnAdmission for AdmitPrompt {
    fn admit(
        &self,
        _: Option<TurnId>,
        _: CancellationToken,
    ) -> BoxFuture<'_, Result<Option<MessageId>, HostError>> {
        Box::pin(async move {
            let bare = hya_backend::engine::BARE_AGENT_ID;
            let binding = self
                .engine
                .bind_session_runtime(self.root, &self.workdir)
                .await
                .unwrap();
            let child = self.claim.actor_id;
            let prompt = self
                .engine
                .admit_user_prompt_with_binding(
                    Some(&self.claim),
                    child,
                    "go".into(),
                    &binding,
                    bare,
                )
                .await
                .unwrap();
            Ok(Some(prompt))
        })
    }
}

/// What `steer_turn` answers while a turn the host runtime started runs. P is
/// the prompt the turn admitted, its public id; Z an id the session never had.
const HOST_STEER_ROWS: &[(&str, &str, &str)] = &[
    ("prompt", "P", "notSteerable"),
    ("prompt", "Z", "turnMismatch"),
    ("fenced", "P", "notSteerable"),
    ("fenced", "Z", "turnMismatch"),
    // The fenced turn's prompt comes from the bundle's admission callback.
    ("fenced admission", "P", "notSteerable"),
    ("fenced admission", "Z", "turnMismatch"),
    ("spawned", "P", "notSteerable"),
    ("spawned", "Z", "turnMismatch"),
    // A continuation admits nothing: P is the user row it answers, public
    // before the turn starts. These cells are also asked while the turn's
    // `started` callback holds it, before its runtime is prepared.
    ("continuation", "P", "notSteerable"),
    ("continuation", "Z", "turnMismatch"),
    ("fenced continuation", "P", "notSteerable"),
    ("fenced continuation", "Z", "turnMismatch"),
];

#[tokio::test]
async fn a_steer_is_answered_by_the_host_turn_and_its_target() {
    let (tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let mut fx = fixture_with(ProviderRouter::new().with(Arc::new(HeldModel(tx)))).await;
    let engine = fx.built.engine();
    let bare = AgentName::new(hya_backend::engine::BARE_AGENT_ID);
    let lease = fence(fx.host.as_ref(), fx.child, fx.root).await;
    let claim = as_claim(&lease);
    let mut failed = Vec::new();
    let check = async |state: &str, session: SessionId, p: MessageId, when: &str| {
        let mut failed = Vec::new();
        for &(_, target, want) in HOST_STEER_ROWS.iter().filter(|r| r.0 == state) {
            let id = if target == "P" { p } else { MessageId::new() };
            let got = match engine
                .steer_turn(session, id, "redirect".into(), Vec::new(), None)
                .await
                .unwrap()
            {
                SteerOutcome::Injected { .. } => "injected",
                SteerOutcome::NoActiveTurn => "noActiveTurn",
                SteerOutcome::TurnMismatch => "turnMismatch",
                SteerOutcome::NotSteerable => "notSteerable",
            };
            if got != want {
                failed.push(format!("{state} {target} {when}: {got}, want {want}"));
            }
        }
        failed
    };
    for state in [
        "prompt",
        "fenced",
        "fenced admission",
        "spawned",
        "continuation",
        "fenced continuation",
    ] {
        let cancel = CancellationToken::new();
        let (host, c) = (fx.host.clone(), cancel.clone());
        let (root, child, bare) = (fx.root, fx.child, bare.clone());
        let adm = Arc::new(AdmitPrompt {
            engine: engine.clone(),
            claim,
            root,
            workdir: fx._workdir.path().to_path_buf(),
        });
        let answered = match state {
            "continuation" => Some(engine.admit_user_prompt(root, "go".into()).await.unwrap()),
            "fenced continuation" => adm.admit(None, CancellationToken::new()).await.unwrap(),
            _ => None,
        };
        let (entered, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let (e, r) = (entered.clone(), release.clone());
        let started: TurnStarted = Box::new(move |_, _| {
            Box::pin(async move {
                e.notify_one();
                r.notified().await;
                Ok(())
            })
        });
        let run = tokio::spawn(async move {
            let continued = |session, claim, start| TurnStartRequest {
                prompt: None,
                ..prompted(session, claim, start)
            };
            match state {
                "continuation" => {
                    let req = continued(root, None, TurnStart::IfIdle);
                    host.run_bundle_turn("test", req, None, Some(started), c)
                        .await
                }
                "fenced continuation" => {
                    let req = continued(child, Some(claim), TurnStart::Always);
                    host.run_bundle_turn("test", req, None, Some(started), c)
                        .await
                }
                "prompt" => {
                    host.run_turn(prompted(root, None, TurnStart::IfIdle), c)
                        .await
                }
                "fenced" => {
                    let req = prompted(child, Some(claim), TurnStart::Always);
                    host.run_turn(req, c).await
                }
                "fenced admission" => {
                    let req = TurnStartRequest {
                        prompt: None,
                        ..prompted(child, Some(claim), TurnStart::Always)
                    };
                    host.run_turn_with_admission(req, adm, c).await
                }
                _ => {
                    let req = TurnSpawnRequest {
                        parent: Some(root),
                        agent: bare,
                        model: None,
                        workdir: None,
                        title: None,
                        prompt: "go".into(),
                        metadata: None,
                    };
                    host.spawn_session_and_run(req, c).await
                }
            }
        });
        if let Some(u) = answered {
            entered.notified().await;
            let session = if state == "continuation" { root } else { child };
            failed.extend(check(state, session, u, "at start").await);
            release.notify_one();
        }
        let session = requests.recv().await.unwrap();
        let proj = engine.read_projection(session).await.unwrap();
        let mut messages = proj.session.messages.iter();
        let p = messages.rfind(|m| m.role == Role::User).unwrap().id;
        failed.extend(check(state, session, p, "running").await);
        cancel.cancel();
        let _ = run.await.unwrap();
    }
    assert!(failed.is_empty(), "failing cells:\n{}", failed.join("\n"));
    fx.built.shutdown().await.unwrap();
}
