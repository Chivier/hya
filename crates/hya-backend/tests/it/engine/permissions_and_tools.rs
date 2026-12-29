//! Permission modes (builtin + bundle approvers), tool filtering/variants,
//! nested tool calls, structured tool error payloads, and compaction/lifecycle
//! hooks.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use crate::engine::support;
use crate::fixtures::TestTurn as _;
use crate::test_store::TestLog as _;
use futures::future::BoxFuture;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::provider_test_support::{FakeProvider, FakeStep};
use async_trait::async_trait;
use hya_backend::bundle::prepare::prepare_package;
use hya_backend::bundle::{
    AgentRole, BundleCatalog, BundleSource, PreparedAgent, ResourceView, SourceFile,
};
use hya_backend::code_mode::{self, CodeModeConfig, CodeModeTool};
use hya_backend::engine::hooks::NativePermissionApproveInput;
use hya_backend::engine::hooks::{
    NativeCompactionAfterInput, NativeCompactionBeforeInput, NativeCompactionDecision,
    NativeToolAfterInput, NativeToolAfterOutcome, NativeToolResult, ToolVisibilityInput,
    ToolVisibilityOutcome,
};
use hya_backend::engine::{
    AgentCatalog, EventBus, NativeHook, RuntimePermissionMode, RuntimeRegistry, RuntimeSource,
    RuntimeSourceId, SessionEngine,
};
use hya_backend::provider::{
    Capabilities, CompletionRequest, EventStream, Provider, ProviderError, ProviderRouter,
    ReasoningEffort,
};
use hya_backend::store::SessionStore;
use hya_backend::tool::{
    Action, AskRequest, Decision, InteractionPlane, PermissionModel, PermissionPlane,
    PermissionPolicy, Tool, ToolCtx, ToolError, ToolRegistry,
};
use hya_native_v3_wire::domain::permission::PermissionSource;
use hya_native_v3_wire::domain::{
    Event, FinishReason, MessageId, ModelRef, PartProjection, Role, SessionId, ToolPartState,
    ToolSchema,
};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_util::sync::CancellationToken;

// ---------------------------------------------------------------------------
// Permission modes & bundle approvers
// ---------------------------------------------------------------------------

fn bash_turn(command: &str) -> [Vec<FakeStep>; 2] {
    [
        FakeStep::tool_round("bash", json!({ "command": command })),
        FakeStep::text_round("done"),
    ]
}

fn process_plane(model: PermissionModel) -> (PermissionPlane, UnboundedReceiver<AskRequest>) {
    PermissionPlane::new(PermissionPolicy::with_mode(model))
}

async fn mode_engine(
    commands: &[&str],
    model: PermissionModel,
    runtime: Arc<RuntimeRegistry>,
) -> (Arc<SessionEngine>, UnboundedReceiver<AskRequest>) {
    policy_engine(commands, PermissionPolicy::with_mode(model), runtime).await
}

async fn policy_engine(
    commands: &[&str],
    policy: PermissionPolicy,
    runtime: Arc<RuntimeRegistry>,
) -> (Arc<SessionEngine>, UnboundedReceiver<AskRequest>) {
    let turns = commands.iter().flat_map(|c| bash_turn(c)).collect();
    let (permission, asks) = PermissionPlane::new(policy);
    let engine = SessionEngine::new(
        SessionStore::connect_memory().await.unwrap(),
        FakeProvider::scripted_turns(turns).router(),
        runtime,
        permission,
        EventBus::default(),
    );
    (Arc::new(engine), asks)
}

fn spawn_mode_turn(
    engine: &Arc<SessionEngine>,
    session: SessionId,
    dir: &Path,
) -> tokio::task::JoinHandle<FinishReason> {
    let engine = Arc::clone(engine);
    let agent = support::agent_spec("hya-main", "fake", dir);
    tokio::spawn(async move {
        engine.admit_ok(session, "run".into()).await;
        engine.run_turn_ok(session, &agent).await
    })
}

async fn next_ask(asks: &mut UnboundedReceiver<AskRequest>) -> AskRequest {
    tokio::time::timeout(Duration::from_secs(5), asks.recv())
        .await
        .expect("permission ask timeout")
        .expect("permission ask")
}

async fn join_turn(task: tokio::task::JoinHandle<FinishReason>) -> FinishReason {
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("turn timeout")
        .unwrap()
}

struct Approver {
    seen: Arc<Mutex<Vec<NativePermissionApproveInput>>>,
}

impl NativeHook for Approver {
    crate::doubles::hook!("Approver", PermissionApprove);

    fn permission_approve<'a>(
        &'a self,
        input: NativePermissionApproveInput,
    ) -> BoxFuture<'a, Result<Option<Decision>, hya_backend::tool::host_runtime::HostError>> {
        Box::pin(async move {
            let command =
                |c: &str| input.resource == hya_backend::tool::Resource::Command(c.into());
            let decision = if command("printf ok") {
                Some(Decision::AllowOnce)
            } else if command("printf blocked") {
                Some(Decision::Reject {
                    feedback: Some("too risky for this mode".into()),
                })
            } else {
                None
            };
            self.seen.lock().unwrap().push(input);
            Ok(decision)
        })
    }
}

fn approver_runtime(seen: Arc<Mutex<Vec<NativePermissionApproveInput>>>) -> Arc<RuntimeRegistry> {
    let prepared = prepare_package(BundleSource::new(
        "approver",
        vec![SourceFile::new(
            "bundle.yaml",
            "schema_version: 2\nkind: Bundle\nidentity: { id: acme/approver, version: 1.0.0, publisher: acme }\n",
        )],
    ))
    .unwrap();
    let bundles = BundleCatalog::from_verified_catalogs(&[&prepared]).unwrap();
    let catalog = Arc::new(AgentCatalog::new(Arc::new(bundles)).unwrap());
    let registry = Arc::new(RuntimeRegistry::new(support::stand_in_registry(), catalog));
    registry
        .refresh(|c| {
            c.upsert_sources(vec![
                RuntimeSource::new(
                    RuntimeSourceId::bundle("acme/approver"),
                    [9; 32],
                    Arc::new(()),
                    Vec::new(),
                )
                .with_hooks(Arc::new(Approver { seen }))
                .with_permission_modes(vec![RuntimePermissionMode {
                    id: "careful".into(),
                    title: "Careful".into(),
                    description: "Approves printf ok".into(),
                }]),
            ])
        })
        .unwrap();
    registry
}

#[tokio::test]
async fn permissions_bypass_completes_parallel_greps_and_read_after_bash() {
    let dir = support::TestDir::new("bypass-parallel-tools");
    let [bash, done] = bash_turn(
        "mkdir fixture && printf 'alpha needle\\n' > fixture/a.txt && printf 'beta needle\\n' > fixture/b.txt",
    );
    let parallel = vec![
        FakeStep::tool(
            "grep",
            json!({"path": "fixture", "pattern": "alpha needle"}),
        ),
        FakeStep::tool("grep", json!({"path": "fixture", "pattern": "beta needle"})),
        FakeStep::tool("read", json!({"path": "fixture/b.txt"})),
        FakeStep::Finish(FinishReason::ToolCalls),
    ];
    let (permission, mut asks) = process_plane(PermissionModel::Bypass);
    let engine = SessionEngine::new(
        SessionStore::connect_memory().await.unwrap(),
        FakeProvider::scripted_turns(vec![bash, parallel, done]).router(),
        support::builtin_test_runtime(),
        permission,
        EventBus::default(),
    );
    let session = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
    assert_eq!(engine.permission_mode(session).await.unwrap(), "bypass");
    engine.admit_ok(session, "run".into()).await;
    let agent = support::agent_spec("hya-main", "fake", dir.path());
    let finish = tokio::time::timeout(
        Duration::from_secs(5),
        engine.run_turn(session, &agent, CancellationToken::new()),
    )
    .await
    .expect("bash and the parallel grep/grep/read step must finish within 5s")
    .unwrap();
    assert_eq!(finish, FinishReason::Stop);
    assert!(asks.try_recv().is_err(), "bypass must never prompt");

    let events = engine.replay(session).await.unwrap();
    let decision = events
        .iter()
        .position(|e| {
            matches!(&e.event, Event::PermissionBatchDecided { batch, .. }
                if batch.allowed_count == 3 && batch.denied_count == 0 && batch.pending_count == 0)
        })
        .expect("one permission decision must allow all three calls");
    let calls: Vec<_> = events[..decision]
        .iter()
        .filter_map(|e| match &e.event {
            Event::ToolCallRequested { call, name, .. } => Some((*call, name.as_str())),
            _ => None,
        })
        .collect();
    let [
        (bash, "bash"),
        (first, "grep"),
        (second, "grep"),
        (read, "read"),
    ] = calls.as_slice()
    else {
        panic!("expected bash followed by grep/grep/read, got {calls:?}");
    };
    assert!(
        events[..decision]
            .iter()
            .any(|e| matches!(&e.event, Event::ToolResult { call, .. } if call == bash))
    );
    for (expected_call, expected_text) in [
        (first, "alpha needle"),
        (second, "beta needle"),
        (read, "beta needle"),
    ] {
        assert!(events[decision + 1..].iter().any(|e| {
            matches!(&e.event, Event::ToolResult { call, output, .. }
                if call == expected_call && output["output"].as_str().is_some_and(|s| s.contains(expected_text)))
        }), "call {expected_call} must return {expected_text:?} after the permission decision");
    }
}

async fn permission_modes_toggle_danger_default_and_reject_unknown() {
    let dir = support::TestDir::new("perm-modes");
    let rt = || support::builtin_test_runtime();

    // 1. Report the default model; yolo skips asks; switching back to manual asks again.
    let (engine, mut asks) = mode_engine(
        &["printf one", "printf two"],
        PermissionModel::Default,
        rt(),
    )
    .await;
    let session = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
    assert_eq!(engine.permission_mode(session).await.unwrap(), "default");
    engine.set_permission_mode(session, "yolo").await.unwrap();
    assert_eq!(
        engine
            .read_projection(session)
            .await
            .unwrap()
            .session
            .permission_mode
            .as_deref(),
        Some("bypass")
    );
    assert_eq!(
        join_turn(spawn_mode_turn(&engine, session, dir.path())).await,
        FinishReason::Stop
    );
    assert!(asks.try_recv().is_err());

    engine.set_permission_mode(session, "manual").await.unwrap();
    let task = spawn_mode_turn(&engine, session, dir.path());
    let ask = next_ask(&mut asks).await;
    assert_eq!(ask.session, Some(session));
    ask.reply.send(Decision::AllowOnce).unwrap();
    assert_eq!(join_turn(task).await, FinishReason::Stop);

    // 2. Unknown modes & missing session rejected; builtin modes listed.
    for bad in ["", "strict", "acme/approver/careful", "careful"] {
        assert!(matches!(
            engine.set_permission_mode(session, bad).await,
            Err(hya_backend::core_kernel::CoreError::Invalid(_))
        ));
    }
    assert!(
        engine
            .set_permission_mode(SessionId::new(), "yolo")
            .await
            .is_err()
    );
    let ids: Vec<_> = engine
        .permission_modes()
        .await
        .into_iter()
        .map(|m| (m.id, m.source))
        .collect();
    assert_eq!(
        ids,
        [
            ("default".into(), "builtin".into()),
            ("accept_edits".into(), "builtin".into()),
            ("plan".into(), "builtin".into()),
            ("dont_ask".into(), "builtin".into()),
            ("bypass".into(), "builtin".into()),
        ]
    );

    // 3. A bypass process starts sessions in bypass; default still asks.
    let (engine, mut asks) =
        mode_engine(&["printf one", "printf two"], PermissionModel::Bypass, rt()).await;
    let session = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
    assert_eq!(engine.permission_mode(session).await.unwrap(), "bypass");
    assert_eq!(
        join_turn(spawn_mode_turn(&engine, session, dir.path())).await,
        FinishReason::Stop
    );
    assert!(asks.try_recv().is_err());
    engine.set_permission_mode(session, "manual").await.unwrap();
    let task = spawn_mode_turn(&engine, session, dir.path());
    next_ask(&mut asks)
        .await
        .reply
        .send(Decision::AllowOnce)
        .unwrap();
    assert_eq!(join_turn(task).await, FinishReason::Stop);

    // 4. Labels recorded by older releases report their canonical mode.
    for (old, canonical) in [("yolo", "bypass"), ("manual", "default")] {
        engine
            .store()
            .append_ok(
                session,
                &Event::SessionPermissionModeSet {
                    session,
                    mode: old.into(),
                },
            )
            .await;
        assert_eq!(engine.permission_mode(session).await.unwrap(), canonical);
    }
}

#[tokio::test]
async fn undecodable_persisted_grant_does_not_block_permission_checks() {
    use hya_native_v3_wire::domain::PermissionRequestId;
    use hya_native_v3_wire::domain::permission::{
        PermissionGrant, PermissionGrantBinding, PermissionGrantScope,
    };
    let dir = support::TestDir::new("perm-bad-grant");
    let (engine, mut asks) = mode_engine(
        &["printf one"],
        PermissionModel::Default,
        support::builtin_test_runtime(),
    )
    .await;
    let session = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
    engine
        .store()
        .append_ok(
            session,
            &Event::PermissionGrantIssued {
                session,
                grant: PermissionGrant {
                    id: PermissionRequestId::new().to_string(),
                    source: PermissionSource::User,
                    scope: PermissionGrantScope::Session,
                    pattern: "printf *".into(),
                    snapshot_generation: 1,
                    budget: None,
                    binding: Some(PermissionGrantBinding {
                        selector: json!("written by an older bundle"),
                        roots: vec![],
                        project: None,
                    }),
                },
            },
        )
        .await;
    let task = spawn_mode_turn(&engine, session, dir.path());
    next_ask(&mut asks)
        .await
        .reply
        .send(Decision::AllowOnce)
        .unwrap();
    assert_eq!(join_turn(task).await, FinishReason::Stop);
    assert!(
        engine
            .list_session_grants(session)
            .await
            .unwrap()
            .is_empty()
    );
}

async fn permission_modes_subagent_inheritance_and_mid_turn_switch() {
    let dir = support::TestDir::new("perm-inherit");
    let rt = || support::builtin_test_runtime();

    // 1. Subagent mode change writes to root and child inherits it.
    let (engine, mut asks) = mode_engine(&["printf child"], PermissionModel::Default, rt()).await;
    let root = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
    let child = engine
        .create(crate::fixtures::project(
            Some(root),
            "hya-main",
            "fake",
            dir.path().to_string_lossy().into_owned(),
        ))
        .await
        .unwrap();
    engine.set_permission_mode(child, "yolo").await.unwrap();
    assert_eq!(
        engine
            .read_projection(root)
            .await
            .unwrap()
            .session
            .permission_mode
            .as_deref(),
        Some("bypass")
    );
    assert_eq!(
        engine
            .read_projection(child)
            .await
            .unwrap()
            .session
            .permission_mode,
        None
    );
    assert_eq!(engine.permission_mode(child).await.unwrap(), "bypass");
    assert_eq!(
        join_turn(spawn_mode_turn(&engine, child, dir.path())).await,
        FinishReason::Stop
    );
    assert!(asks.try_recv().is_err());

    // 2. Switching mode mid-turn applies to the next tool round immediately.
    let turns = vec![
        FakeStep::tool_round("bash", json!({ "command": "printf first" })),
        FakeStep::tool_round("bash", json!({ "command": "printf second" })),
        FakeStep::text_round("done"),
    ];
    let (permission, mut asks) = process_plane(PermissionModel::Default);
    let engine = Arc::new(SessionEngine::new(
        SessionStore::connect_memory().await.unwrap(),
        FakeProvider::scripted_turns(turns).router(),
        rt(),
        permission,
        EventBus::default(),
    ));
    let session = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
    let task = spawn_mode_turn(&engine, session, dir.path());
    let first = next_ask(&mut asks).await;
    engine.set_permission_mode(session, "yolo").await.unwrap();
    first.reply.send(Decision::AllowOnce).unwrap();
    assert_eq!(join_turn(task).await, FinishReason::Stop);
    assert!(asks.try_recv().is_err());
}

async fn root_mode_switch_revokes_permission_before_two_waiting_turns_dispatch() {
    let dir = support::TestDir::new("permission-snapshot-race");
    let (permission, mut asks) = PermissionPlane::new(PermissionPolicy::default());
    let permission = permission.with_policy(
        hya_backend::tool::PermissionPolicy::compile(
            hya_backend::tool::PermissionRuleSpec::default(),
        )
        .unwrap(),
    );
    let [tool, done] = bash_turn("printf approved");
    let engine = Arc::new(SessionEngine::new(
        SessionStore::connect_memory().await.unwrap(),
        FakeProvider::scripted_turns(vec![tool.clone(), tool, done.clone(), done]).router(),
        support::builtin_test_runtime(),
        permission,
        EventBus::default(),
    ));
    let root = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
    let child = engine
        .create(crate::fixtures::project(
            Some(root),
            "hya-main",
            "fake",
            dir.path().to_string_lossy().into_owned(),
        ))
        .await
        .unwrap();
    let root_turn = spawn_mode_turn(&engine, root, dir.path());
    let root_ask = next_ask(&mut asks).await;
    assert_eq!(root_ask.session, Some(root));
    let child_turn = spawn_mode_turn(&engine, child, dir.path());
    let child_ask = next_ask(&mut asks).await;
    assert_eq!(child_ask.session, Some(child));

    assert_eq!(
        engine.set_permission_mode(child, "dont_ask").await.unwrap(),
        root
    );
    root_ask.reply.send(Decision::AllowOnce).unwrap();
    child_ask.reply.send(Decision::AllowOnce).unwrap();
    assert_eq!(join_turn(root_turn).await, FinishReason::Stop);
    assert_eq!(join_turn(child_turn).await, FinishReason::Stop);
    assert!(asks.try_recv().is_err());
    for session in [root, child] {
        let events = engine.replay(session).await.unwrap();
        assert!(
            events
                .iter()
                .any(|event| matches!(event.event, Event::ToolError { .. }))
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.event, Event::ToolResult { .. }))
        );
    }
}

async fn bundle_mode_approver_decides_defers_and_direct_shell_bypasses() {
    let dir = support::TestDir::new("perm-approver");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (engine, mut asks) = mode_engine(
        &["printf ok", "printf other"],
        PermissionModel::Default,
        approver_runtime(Arc::clone(&seen)),
    )
    .await;
    let root = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
    let child = engine
        .create(crate::fixtures::project(
            Some(root),
            "hya-main",
            "fake",
            dir.path().to_string_lossy().into_owned(),
        ))
        .await
        .unwrap();

    let careful = engine
        .permission_modes()
        .await
        .into_iter()
        .find(|m| m.id == "acme/approver/careful")
        .expect("bundle mode listed");
    assert_eq!(
        (careful.source.as_str(), careful.title.as_str()),
        ("acme/approver", "Careful")
    );

    engine
        .set_permission_mode(root, "acme/approver/careful")
        .await
        .unwrap();
    assert!(matches!(
        engine
            .set_permission_mode(root, "acme/approver/missing")
            .await,
        Err(hya_backend::core_kernel::CoreError::Invalid(_))
    ));

    // Approver allows `printf ok` on child without asking; defers `printf other` to user.
    assert_eq!(
        join_turn(spawn_mode_turn(&engine, child, dir.path())).await,
        FinishReason::Stop
    );
    assert!(asks.try_recv().is_err());
    {
        let s = seen.lock().unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(
            (s[0].session, s[0].root_session, s[0].mode.as_str()),
            (child, root, "careful")
        );
        assert_eq!(s[0].action, Action::Bash);
    }
    let task = spawn_mode_turn(&engine, child, dir.path());
    let ask = next_ask(&mut asks).await;
    assert_eq!(
        ask.resource,
        hya_backend::tool::Resource::Command("printf other".into())
    );
    ask.reply.send(Decision::AllowOnce).unwrap();
    assert_eq!(join_turn(task).await, FinishReason::Stop);
    assert_eq!(seen.lock().unwrap().len(), 2);

    // Direct shell bypasses both asks and the bundle mode approver in every mode.
    let agent = support::agent_spec("hya-main", "fake", dir.path());
    let before = seen.lock().unwrap().len();
    for mode in ["acme/approver/careful", "manual", "yolo"] {
        engine.set_permission_mode(root, mode).await.unwrap();
        let (_, finish) = support::user_bash(
            &engine,
            child,
            &agent,
            "printf other".into(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(finish, FinishReason::Stop);
        assert!(asks.try_recv().is_err());
    }
    assert_eq!(seen.lock().unwrap().len(), before);
}

/// A bundle mode as `default_mode` applies to new sessions. Without its bundle they ask.
#[tokio::test]
async fn sessions_start_in_the_default_bundle_mode() {
    for (default, started) in [
        ("acme/approver/careful", "acme/approver/careful"),
        ("acme/approver/missing", "default"),
        ("acme/absent/mode", "default"),
    ] {
        let dir = support::TestDir::new("perm-default-bundle-mode");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let policy = PermissionPolicy::compile(hya_backend::tool::PermissionRuleSpec {
            default_bundle_mode: Some(default.into()),
            ..Default::default()
        })
        .unwrap();
        let runtime = approver_runtime(Arc::clone(&seen));
        let (engine, mut asks) = policy_engine(&["printf ok"], policy, runtime).await;
        let root = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
        assert_eq!(engine.permission_mode(root).await.unwrap(), started);
        let turn = spawn_mode_turn(&engine, root, dir.path());
        if started == "default" {
            let ask = next_ask(&mut asks).await;
            ask.reply.send(Decision::AllowOnce).unwrap();
        }
        assert_eq!(join_turn(turn).await, FinishReason::Stop);
        assert!(asks.try_recv().is_err(), "{default}");
        assert_eq!(
            seen.lock().unwrap().len(),
            usize::from(started != "default")
        );
    }
}

/// A bundle approver's refusal reaches the agent as the approver's reason. The
/// agent must not read it as something the user said.
#[tokio::test]
async fn bundle_mode_rejection_is_attributed_to_the_approver() {
    let dir = support::TestDir::new("perm-approver-reject");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (engine, mut asks) = mode_engine(
        &["printf blocked"],
        PermissionModel::Default,
        approver_runtime(Arc::clone(&seen)),
    )
    .await;
    let session = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
    engine
        .set_permission_mode(session, "acme/approver/careful")
        .await
        .unwrap();
    join_turn(spawn_mode_turn(&engine, session, dir.path())).await;
    assert!(
        asks.try_recv().is_err(),
        "the approver answered, not the user"
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
    let errors: Vec<String> = engine
        .replay(session)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.event {
            Event::ToolError { message_text, .. } => Some(message_text),
            _ => None,
        })
        .collect();
    let [error] = errors.as_slice() else {
        panic!("expected one refused call, got {errors:?}");
    };
    assert!(
        error.contains("rejected by the session's approver: too risky for this mode"),
        "{error}"
    );
    assert!(!error.contains("user says"), "{error}");
}

/// The source recorded for the calls of a session that ran, in order.
async fn authorization_sources(
    engine: &SessionEngine,
    session: SessionId,
) -> Vec<PermissionSource> {
    let mut announced = BTreeMap::new();
    let mut ran = Vec::new();
    for e in engine.replay(session).await.unwrap() {
        match e.event {
            Event::PermissionBatchDecided { batch, .. } => {
                for a in &batch.attribution {
                    announced.insert(batch.first_call, a.source.unwrap());
                }
            }
            Event::ToolResult {
                call,
                authorization,
                ..
            } => {
                ran.push(authorization.map_or_else(|| announced[&call], |a| a.source));
            }
            _ => {}
        }
    }
    ran
}

/// A bundle mode replaces a `dont_ask` process, and the journal names a person
/// only for the call a person approved.
#[tokio::test]
async fn bundle_mode_replaces_dont_ask_and_audits_who_approved() {
    let dir = support::TestDir::new("perm-approver-audit");
    for model in [PermissionModel::Default, PermissionModel::DontAsk] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (engine, mut asks) = mode_engine(
            &["printf ok", "printf other"],
            model,
            approver_runtime(Arc::clone(&seen)),
        )
        .await;
        let session = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
        engine
            .set_permission_mode(session, "acme/approver/careful")
            .await
            .unwrap();

        join_turn(spawn_mode_turn(&engine, session, dir.path())).await;
        assert!(asks.try_recv().is_err(), "{model:?}");
        let task = spawn_mode_turn(&engine, session, dir.path());
        next_ask(&mut asks)
            .await
            .reply
            .send(Decision::AllowOnce)
            .unwrap();
        join_turn(task).await;

        assert_eq!(seen.lock().unwrap().len(), 2, "{model:?}");
        assert_eq!(
            authorization_sources(&engine, session).await,
            [PermissionSource::Mode, PermissionSource::User],
            "{model:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Tool filtering, nested tools, and structured tool errors
// ---------------------------------------------------------------------------

struct RequestCaptureProvider {
    id: &'static str,
    requests: Arc<Mutex<Vec<CompletionRequest>>>,
}

#[async_trait]
impl Provider for RequestCaptureProvider {
    fn id(&self) -> &str {
        self.id
    }

    fn capabilities(&self, _model: &ModelRef) -> Option<Capabilities> {
        Some(Capabilities {
            streaming_tool_calls: true,
            reasoning_request: true,
            ..Capabilities::default()
        })
    }

    async fn stream(
        &self,
        req: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        self.requests.lock().unwrap().push(req);
        Ok(Box::pin(futures::stream::iter([Ok(
            crate::events::finished(session, message, Role::Assistant, FinishReason::Stop),
        )])))
    }
}

/// Hides the human-answer tools (`ask_user`, `plan_exit`) from a turn no
/// human can answer, as a bundle's `tool.visibility` hook would.
struct HideHumanAnswerToolsWhenAlone;

impl NativeHook for HideHumanAnswerToolsWhenAlone {
    crate::doubles::hook!("test.hide-human-answer-tools", ToolVisibility);

    fn tool_visibility<'a>(
        &'a self,
        input: ToolVisibilityInput,
    ) -> BoxFuture<'a, Result<ToolVisibilityOutcome, hya_backend::tool::host_runtime::HostError>>
    {
        Box::pin(async move {
            Ok(if input.interactive {
                ToolVisibilityOutcome::Preserve
            } else {
                ToolVisibilityOutcome::Hide {
                    tools: vec!["ask_user".to_string(), "plan_exit".to_string()],
                }
            })
        })
    }
}

async fn capture_request(
    provider_id: &'static str,
    model: &str,
    reasoning: Option<ReasoningEffort>,
    interactive: bool,
) -> CompletionRequest {
    let dir = support::TestDir::new("tool-filter");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (interaction, questions) = InteractionPlane::new();
    if !interactive {
        drop(questions);
    }
    let hooks: Vec<Arc<dyn NativeHook>> = vec![Arc::new(HideHumanAnswerToolsWhenAlone)];
    let engine = support::engine_with_provider(
        Arc::new(RequestCaptureProvider {
            id: provider_id,
            requests: Arc::clone(&requests),
        }),
        PermissionPolicy::default(),
    )
    .await
    .with_hook_list(hooks)
    .with_interaction(interaction);
    let session = support::create_root_session(&engine, "build", model, dir.path()).await;
    engine.admit_ok(session, "go".into()).await;
    let mut agent = support::agent_spec("build", model, dir.path());
    agent.reasoning = reasoning;
    engine.run_turn_ok(session, &agent).await;
    requests.lock().unwrap()[0].clone()
}

async fn tool_filtering_base_tools_gpt_patch_websearch_human_and_variants() {
    // 1. The standard registry holds the registry-backed kernel tools as
    //    `hya/bare`; `rewrite` / `todo` remain kernel-exclusive.
    let registry = hya_builtins::tools::standard_registry();
    for tool in hya_builtins::tools::builtin() {
        let name = tool.name();
        if [
            hya_backend::core_kernel::kernel::tools::REWRITE,
            hya_backend::core_kernel::kernel::tools::TODO,
        ]
        .contains(&name)
        {
            assert!(registry.get(name).is_none(), "{name}");
        } else {
            assert_eq!(
                registry.builtin_bundle_origin(name),
                Some("hya/bare"),
                "{name}"
            );
        }
    }

    // 2. `apply_patch` offered to GPT-family models only; `websearch` offered for every provider.
    for (provider_id, model, gpt) in [
        ("recording", "openai/gpt-5.5", true),
        ("recording", "x/y/gpt-6.2-sol#high", true),
        ("compat", "anthropic/claude-opus-5-5", false),
        ("anthropic", "glm-5.3", false),
    ] {
        let req = capture_request(provider_id, model, None, false).await;
        let ids: Vec<_> = req.tools.iter().map(|t| t.name.as_str()).collect();
        assert!(ids.contains(&"edit") && ids.contains(&"write") && ids.contains(&"websearch"));
        assert_eq!(ids.contains(&"apply_patch"), gpt, "{model}");
        assert!(!ids.contains(&"patch"));
    }

    // 3. Human-answer tools offered only with an active question receiver.
    for interactive in [false, true] {
        let req = capture_request("recording", "test", None, interactive).await;
        let names: Vec<_> = req.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names.contains(&"ask_user"), interactive);
        assert_eq!(names.contains(&"plan_exit"), interactive);
        assert!(names.contains(&"read"));
    }

    // 4. Model `#variant` overrides agent reasoning; invalid variant sends None.
    assert_eq!(
        capture_request("recording", "gpt-5#low", Some(ReasoningEffort::High), false)
            .await
            .reasoning,
        Some(ReasoningEffort::Low)
    );
    assert_eq!(
        capture_request(
            "recording",
            "gpt-5#bogus",
            Some(ReasoningEffort::High),
            false
        )
        .await
        .reasoning,
        None
    );
}

struct Nester;
impl Tool for Nester {
    crate::doubles::object_tool!("nester", "calls another tool");
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            if let Some(shell) = input.get("bash") {
                let (edit, bash) = tokio::join!(
                    ctx.nested.call("edit", input["edit"].clone()),
                    ctx.nested.call("bash", shell.clone()),
                );
                assert_eq!(edit.is_ok(), input["expect_success"].as_bool().unwrap());
                return bash;
            }
            let listed: Vec<_> = ctx
                .nested
                .list()
                .into_iter()
                .map(|s| s.name.to_string())
                .collect();
            if let Some(edit) = input.get("parallel_edit") {
                let (first, second) = tokio::join!(
                    ctx.nested.call("mutate", input["input"].clone()),
                    ctx.nested.call("edit", edit.clone()),
                );
                first?;
                return second;
            }
            let outcome = match ctx
                .nested
                .call(
                    input["name"].as_str().unwrap_or_default(),
                    input["input"].clone(),
                )
                .await
            {
                Ok(output) => json!({ "ok": output }),
                Err(error) => {
                    let kind = match &error {
                        ToolError::Permission(_) => "permission",
                        ToolError::Input(_) => "input",
                        ToolError::Other(_) => "other",
                        _ => "unexpected",
                    };
                    json!({ "error": { "kind": kind, "message": error.to_string() } })
                }
            };
            Ok(json!({ "listed": listed, "outcome": outcome }))
        })
    }
}

struct Probe;
impl Tool for Probe {
    crate::doubles::object_tool!("probe", "reports nested plane");
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        _input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move { Ok(json!({ "connected": ctx.nested.is_connected() })) })
    }
}

struct Stater;
impl Tool for Stater {
    crate::doubles::object_tool!("stater", "reads workspace state");
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            ctx.nested
                .call(
                    "write",
                    json!({ "path": input["write"], "content": "nested\n" }),
                )
                .await?;
            let first = ctx.nested.workspace_state().await?;
            let second = ctx.nested.workspace_state().await?;
            std::fs::write(input["outside"].as_str().unwrap(), "outside\n").unwrap();
            let third = ctx.nested.workspace_state().await?;
            Ok(json!([first, second, third]))
        })
    }
}

fn nested_catalog() -> Arc<AgentCatalog> {
    let bundle = crate::fixtures::agent_bundle(
        "hya/nested-test".into(),
        "0.0.0",
        "test-only".into(),
        PreparedAgent {
            prompt: Some("nesting prompt".into()),
            resource_view: ResourceView {
                allow: vec![
                    "harness:tool/nester".into(),
                    "harness:tool/repl-mode__run".into(),
                    "harness:tool/bash".into(),
                    "harness:tool/edit".into(),
                    "harness:tool/probe".into(),
                    "harness:tool/stater".into(),
                    "harness:tool/write".into(),
                    "harness:tool/ask_user".into(),
                    "harness:tool/plan_exit".into(),
                ],
                deny: Vec::new(),
                aliases: BTreeMap::new(),
                namespace: None,
            },
            ..crate::fixtures::prepared_agent("nesting-agent", AgentRole::Main)
        },
    );
    let bundles = BundleCatalog::from_prepared(&[bundle]).unwrap();
    Arc::new(AgentCatalog::new(Arc::new(bundles)).unwrap())
}

fn nested_tools() -> ToolRegistry {
    nested_tools_with_code_mode(CodeModeConfig::default())
}

fn nested_tools_with_code_mode(config: CodeModeConfig) -> ToolRegistry {
    let tools = support::stand_in_registry();
    code_mode::register(&tools, Arc::new(CodeModeTool::new(config))).unwrap();
    tools.register(Arc::new(Nester)).unwrap();
    tools.register(Arc::new(Probe)).unwrap();
    tools.register(Arc::new(Stater)).unwrap();
    tools
}

async fn nested_calls_run_in_callers_view_and_record_against_caller() {
    let workdir = support::TestDir::new("nested-tools");
    let written = workdir.path().join("a.txt");
    let denied = workdir.path().join("denied.txt");
    let nest = |name: &str, input: Value| {
        FakeStep::tool("nester", json!({ "name": name, "input": input }))
    };
    let provider = FakeProvider::scripted_turns(vec![
        vec![
            nest("write", json!({ "path": written, "content": "nested\n" })),
            nest("glob", json!({ "pattern": "*" })),
            nest("nester", json!({})),
            nest("write", json!({ "path": denied, "content": "no\n" })),
            nest("probe", json!({})),
            FakeStep::Finish(FinishReason::ToolCalls),
        ],
        vec![FakeStep::Finish(FinishReason::Stop)],
    ]);
    let engine = support::engine_with_router_and_runtime(
        Arc::new(ProviderRouter::new().with(Arc::new(provider))),
        Arc::new(RuntimeRegistry::new(nested_tools(), nested_catalog())),
        crate::common::policy(
            &["Tool(nester)", "Tool(probe)", "Edit(**)"],
            &[&hya_backend::tool::format_rule_for_grant(
                Action::Edit,
                &denied.to_string_lossy(),
            )],
        ),
    )
    .await
    .with_hook_list(vec![Arc::new(HideHumanAnswerToolsWhenAlone)]);
    let session =
        support::create_root_session(&engine, "nesting-agent", "fake", workdir.path()).await;
    engine.admit_ok(session, "nest".into()).await;
    engine
        .expect_stop(
            session,
            &support::agent_spec("nesting-agent", "fake", workdir.path()),
        )
        .await;

    let events: Vec<_> = engine
        .replay(session)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.event)
        .collect();
    let calls: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::ToolCallRequested { call, name, .. } => Some((*call, name.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(calls.len(), 5);
    let results: BTreeMap<_, _> = events
        .iter()
        .filter_map(|e| match e {
            Event::ToolResult { call, output, .. } => Some((*call, output.clone())),
            _ => None,
        })
        .collect();
    let outcome = |i: usize| results[&calls[i].0]["outcome"].clone();
    let listed: Vec<&str> = results[&calls[0].0]["listed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(listed.contains(&"write") && listed.contains(&"probe"));
    for excluded in ["nester", "glob", "invalid", "ask_user", "plan_exit"] {
        assert!(!listed.contains(&excluded), "{listed:?}");
    }
    assert!(outcome(0).get("ok").is_some());
    assert_eq!(std::fs::read_to_string(&written).unwrap(), "nested\n");
    assert!(events.iter().any(|e| matches!(e, Event::FilesChanged { call, files, .. } if *call == Some(calls[0].0) && files[0].path == written.to_string_lossy())));
    assert_eq!(outcome(1)["error"]["message"], "unknown tool: glob");
    assert_eq!(outcome(2)["error"]["kind"], "input");
    assert_eq!(outcome(3)["error"]["kind"], "permission");
    assert!(!denied.exists());
    assert_eq!(outcome(4)["ok"]["connected"], false);
}

fn nested_workspace_runtime(
    block: Option<(usize, Arc<tokio::sync::Notify>)>,
) -> Arc<RuntimeRegistry> {
    use hya_backend::tool::host_runtime::{DriverReport, DriverRequest, HostError, NativeDriver};
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Driver(Option<(usize, Arc<tokio::sync::Notify>)>, AtomicUsize);
    impl NativeDriver for Driver {
        fn name(&self) -> &str {
            "hya.workspace.v1"
        }
        fn run<'a>(
            &'a self,
            request: DriverRequest,
            cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<DriverReport, HostError>> {
            Box::pin(async move {
                assert_eq!(request.args, json!({"action":"state"}));
                if let Some((call, started)) = &self.0
                    && self.1.fetch_add(1, Ordering::Relaxed) == *call
                {
                    started.notify_one();
                    cancel.cancelled().await;
                    if *call == 1 {
                        return Ok(DriverReport {
                            exit_code: 130,
                            stderr: "cancelled".into(),
                            ..Default::default()
                        });
                    }
                    return Err(HostError::Cancelled);
                }
                Ok(DriverReport {
                    stdout: "remote-head".into(),
                    ..Default::default()
                })
            })
        }
    }
    struct Owner(Vec<Arc<dyn NativeDriver>>);
    impl hya_backend::engine::RuntimeSourceOwner for Owner {
        fn drivers(&self) -> &[Arc<dyn NativeDriver>] {
            &self.0
        }
    }
    let runtime = Arc::new(RuntimeRegistry::new(nested_tools(), nested_catalog()));
    runtime
        .refresh(|r| {
            r.upsert_sources(vec![RuntimeSource::new(
                RuntimeSourceId::bundle("acme/files"),
                [1; 32],
                Arc::new(Owner(vec![Arc::new(Driver(block, AtomicUsize::new(0)))])),
                vec![],
            )])
        })
        .unwrap();
    runtime
}

#[tokio::test]
async fn drain_cancels_a_pending_workspace_checkpoint() {
    let dir = support::TestDir::new("workspace-drain");
    let started = Arc::new(tokio::sync::Notify::new());
    let engine = support::engine_with_router_and_runtime(
        FakeProvider::scripted_turns(vec![]).router(),
        nested_workspace_runtime(Some((0, started.clone()))),
        crate::common::bypass(),
    )
    .await;
    let session = support::create_root_session(&engine, "nesting-agent", "fake", dir.path()).await;
    engine.admit_ok(session, "state".into()).await;
    let agent = support::agent_spec("nesting-agent", "fake", dir.path());
    let turn = engine.run_turn(session, &agent, CancellationToken::new());
    let drain = async {
        started.notified().await;
        engine
            .drain_turns(
                hya_native_v3_wire::domain::FinishCause::Shutdown,
                Duration::from_secs(2),
            )
            .await
    };
    let (turn, report) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(turn, drain) })
            .await
            .unwrap();
    assert_eq!(turn.unwrap(), FinishReason::Cancelled);
    assert_eq!(report.cancelled, [session]);
    assert!(report.stragglers.is_empty());
}

#[tokio::test]
async fn cancel_during_the_final_workspace_checkpoint_finishes_as_cancelled() {
    let dir = support::TestDir::new("workspace-after-cancel");
    let started = Arc::new(tokio::sync::Notify::new());
    let provider = FakeProvider::scripted_turns(vec![vec![FakeStep::Finish(FinishReason::Stop)]]);
    let engine = support::engine_with_router_and_runtime(
        Arc::new(ProviderRouter::new().with(Arc::new(provider))),
        nested_workspace_runtime(Some((1, started.clone()))),
        crate::common::bypass(),
    )
    .await;
    let session = support::create_root_session(&engine, "nesting-agent", "fake", dir.path()).await;
    engine.admit_ok(session, "state".into()).await;
    let agent = support::agent_spec("nesting-agent", "fake", dir.path());
    let turn = engine.run_turn(session, &agent, CancellationToken::new());
    let cancel = async {
        started.notified().await;
        assert!(engine.cancel_user_turn(session));
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(turn, cancel) })
            .await
            .unwrap();
    let projection = engine.store().read_projection(session).await.unwrap();
    assert_eq!(
        projection.session.messages.last().unwrap().finish,
        Some(FinishReason::Cancelled)
    );
    assert_eq!(result.unwrap(), FinishReason::Cancelled);
}

async fn nested_workspace_state_is_sessions_file_revision(with_driver: bool) {
    let workdir = support::TestDir::new("nested-state");
    let written = workdir.path().join("a.txt");
    let outside = workdir.path().join("b.txt");
    let provider = FakeProvider::scripted_turns(vec![
        FakeStep::tool_round("stater", json!({ "write": written, "outside": outside })),
        vec![FakeStep::Finish(FinishReason::Stop)],
    ]);
    let engine = support::engine_with_router_and_runtime(
        Arc::new(ProviderRouter::new().with(Arc::new(provider))),
        if with_driver {
            nested_workspace_runtime(None)
        } else {
            Arc::new(RuntimeRegistry::new(nested_tools(), nested_catalog()))
        },
        crate::common::policy(&["Tool(stater)", "Edit"], &[]),
    )
    .await;
    let session =
        support::create_root_session(&engine, "nesting-agent", "fake", workdir.path()).await;
    engine.admit_ok(session, "state".into()).await;
    engine
        .run_turn_ok(
            session,
            &support::agent_spec("nesting-agent", "fake", workdir.path()),
        )
        .await;

    let events: Vec<_> = engine
        .replay(session)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.event)
        .collect();
    let states = events
        .iter()
        .find_map(|e| match e {
            Event::ToolResult { output, .. } => Some(output.clone()),
            _ => None,
        })
        .unwrap();
    if cfg!(any(target_os = "linux", target_os = "macos")) {
        let [s0, s1, s2] = [0, 1, 2].map(|i| states[i].as_str().unwrap().to_string());
        assert!(s0.starts_with(&format!("{session}:")));
        assert_eq!(s0, s1);
        assert_ne!(s1, s2);
        let external: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::FilesObserved {
                    external: true,
                    files,
                    ..
                } => Some(files),
                _ => None,
            })
            .collect();
        assert_eq!(external.len(), 1);
        assert_eq!(external[0][0].path, outside.to_string_lossy());
    } else if !with_driver {
        assert_eq!(states, json!([null, null, null]));
    }
    if with_driver {
        assert!(states[0].as_str().unwrap().contains("remote-head"));
    }
}

enum EditCase {
    Missing,
    Normalized,
    BackgroundMissing,
    BackgroundNormalized,
    BackgroundAfterEdit,
    BackgroundOverwrite,
    BackgroundIdentical,
    DetachedNormalized,
    DetachedOverwrite,
    Secondary(fn() -> Result<Value, ToolError>),
}

#[tokio::test]
async fn rejected_edit_does_not_claim_parallel_shell_write_for_undo() {
    check_parallel_edit(EditCase::Missing, false).await;
    check_parallel_edit(
        EditCase::Secondary(|| Err(ToolError::Input("invalid edit".into()))),
        false,
    )
    .await;
    check_parallel_edit(
        EditCase::Secondary(|| Err(ToolError::Other("edit unavailable".into()))),
        false,
    )
    .await;
    check_parallel_edit(EditCase::Missing, true).await;
}

#[tokio::test]
async fn successful_noop_edit_does_not_claim_parallel_shell_write() {
    check_parallel_edit(
        EditCase::Secondary(|| Ok(json!({"output":"already current"}))),
        false,
    )
    .await;
}

#[tokio::test]
async fn normalized_edit_finishes_before_shell_and_leaves_its_write_out_of_undo() {
    for nested in [false, true] {
        check_parallel_edit(EditCase::Normalized, nested).await;
    }
}

#[tokio::test]
async fn failed_edit_with_a_normalizer_does_not_claim_a_background_write() {
    check_parallel_edit(EditCase::BackgroundMissing, false).await;
}

#[tokio::test]
async fn normalized_edit_does_not_claim_a_background_write_during_normalization() {
    check_parallel_edit(EditCase::BackgroundNormalized, false).await;
}

#[tokio::test]
async fn earlier_edit_does_not_override_a_skipped_background_write() {
    check_parallel_edit(EditCase::BackgroundAfterEdit, false).await;
}

#[tokio::test]
async fn normalized_overwrite_does_not_claim_a_background_write() {
    check_parallel_edit(EditCase::BackgroundOverwrite, false).await;
}

/// The job's shell has exited, but a process it left behind still writes.
#[tokio::test]
async fn normalized_edit_does_not_claim_a_write_by_a_finished_jobs_leftover() {
    check_parallel_edit(EditCase::DetachedNormalized, false).await;
    check_parallel_edit(EditCase::DetachedOverwrite, false).await;
}

#[tokio::test]
async fn identical_overwrite_does_not_claim_a_background_write() {
    check_parallel_edit(EditCase::BackgroundIdentical, false).await;
}

#[tokio::test]
async fn code_mode_variables_outlive_a_turn_but_not_a_session() {
    let dir = support::TestDir::new("code-mode-repl");
    let script = |s: &str| {
        vec![
            FakeStep::tool_round("repl-mode__run", json!({ "script": s })),
            vec![FakeStep::Finish(FinishReason::Stop)],
        ]
    };
    let provider = FakeProvider::scripted_turns(
        [
            script("const found = (await tools.probe({})) ? 'kept' : 'empty';"),
            script("return `later turn sees ${found}`;"),
            script("return `other session sees ${typeof found}`;"),
        ]
        .concat(),
    );
    let tools = nested_tools_with_code_mode(CodeModeConfig {
        config_dir: dir.path().into(),
        ..Default::default()
    });
    let engine = support::engine_with_router_and_runtime(
        Arc::new(ProviderRouter::new().with(Arc::new(provider))),
        Arc::new(RuntimeRegistry::new(tools, nested_catalog())),
        crate::common::bypass(),
    )
    .await;
    let spec = support::agent_spec("nesting-agent", "fake", dir.path());
    let first = support::create_root_session(&engine, "nesting-agent", "fake", dir.path()).await;
    let second = support::create_root_session(&engine, "nesting-agent", "fake", dir.path()).await;
    for session in [first, first, second] {
        engine.admit_ok(session, "run".into()).await;
        engine.run_turn_ok(session, &spec).await;
    }
    let log = async |session| {
        let events = engine.replay(session).await.unwrap();
        serde_json::to_string(&events).unwrap()
    };
    let (one, two) = (log(first).await, log(second).await);
    assert!(one.contains("later turn sees kept"), "{one}");
    assert!(two.contains("other session sees undefined"), "{two}");
}

#[tokio::test]
async fn code_mode_preserves_partial_edit_without_a_shell() {
    struct PartialEdit;
    impl Tool for PartialEdit {
        fn name(&self) -> &str {
            "edit"
        }
        fn schema(&self) -> ToolSchema {
            YieldingEdit::default().schema()
        }
        fn execute<'a>(
            &'a self,
            ctx: &'a ToolCtx,
            input: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async move {
                let file = ctx.workdir.join(input["path"].as_str().unwrap());
                let _reserved = hya_backend::tool::tool_host::CONTEXT
                    .with(|m| (m.reserve)(&file))
                    .unwrap();
                std::fs::write(file, "partial")?;
                Err(ToolError::Other("could not finish".into()))
            })
        }
    }
    let dir = support::TestDir::new("code-mode-partial");
    let file = dir.path().join("a.txt");
    std::fs::write(&file, "original").unwrap();
    let provider = FakeProvider::scripted_turns(vec![
        FakeStep::tool_round(
            "repl-mode__run",
            json!({"script":"await tools.edit({path:'a.txt'})"}),
        ),
        vec![FakeStep::Finish(FinishReason::Stop)],
    ]);
    let tools = nested_tools_with_code_mode(CodeModeConfig {
        config_dir: dir.path().into(),
        ..Default::default()
    });
    let mut edit = tools.resolve("edit").unwrap();
    edit.tool = Arc::new(PartialEdit);
    tools.remove("edit");
    tools.register_resolved(edit, &[], None).unwrap();
    let engine = support::engine_with_router_and_runtime(
        Arc::new(ProviderRouter::new().with(Arc::new(provider))),
        Arc::new(RuntimeRegistry::new(tools, nested_catalog())),
        crate::common::bypass(),
    )
    .await;
    let session = support::create_root_session(&engine, "nesting-agent", "fake", dir.path()).await;
    engine.admit_ok(session, "run".into()).await;
    engine
        .run_turn_ok(
            session,
            &support::agent_spec("nesting-agent", "fake", dir.path()),
        )
        .await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "partial");
    engine
        .revert_session(session, hya_backend::engine::RevertTarget::LastUserMessage)
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "original");
}

async fn check_parallel_edit(case: EditCase, nested: bool) {
    struct HostEdit {
        outcome: fn() -> Result<Value, ToolError>,
        writer: Arc<dyn Tool>,
    }
    impl Tool for HostEdit {
        fn write_tracking(
            &self,
            _: &hya_backend::tool::effects::ToolCallEffects,
        ) -> hya_backend::tool::effects::WriteTracking {
            hya_backend::tool::effects::WriteTracking::Changed
        }
        fn name(&self) -> &str {
            "edit"
        }
        fn schema(&self) -> ToolSchema {
            YieldingEdit::default().schema()
        }
        fn execute<'a>(
            &'a self,
            ctx: &'a ToolCtx,
            input: Value,
        ) -> BoxFuture<'a, Result<Value, ToolError>> {
            Box::pin(async move {
                let path = ctx.workdir.join(input["path"].as_str().unwrap());
                let _reserved = hya_backend::tool::tool_host::CONTEXT
                    .with(|m| (m.reserve)(&path))
                    .unwrap();
                // Only the secondary target changes, regardless of the result.
                let extend = hya_backend::tool::tool_host::CONTEXT.with(|m| m.extend.clone());
                extend(vec!["secondary.txt".to_owned()], true).await?;
                self.writer
                    .execute(ctx, json!({"path":"secondary.txt","content":"partial"}))
                    .await?;
                (self.outcome)()
            })
        }
    }
    struct WaitForShell {
        root: std::path::PathBuf,
        normalize: bool,
    }
    impl NativeHook for WaitForShell {
        crate::doubles::hook!("test.wait-for-shell", ToolExecuteAfter);
        fn tool_execute_after<'a>(
            &'a self,
            input: NativeToolAfterInput,
        ) -> BoxFuture<'a, Result<NativeToolAfterOutcome, hya_backend::tool::host_runtime::HostError>>
        {
            Box::pin(async move {
                if matches!(input.tool.as_str(), "edit" | "write") {
                    std::fs::write(self.root.join("finished"), "").unwrap();
                    if !self.normalize {
                        tokio::time::timeout(Duration::from_secs(8), async {
                            while !self.root.join("done").exists() {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                        })
                        .await
                        .expect("parallel shell did not write while edit was finishing");
                    }
                }
                Ok(NativeToolAfterOutcome::Continue {
                    result: input.result,
                })
            })
        }
    }

    let dir = support::TestDir::new("failed-edit");
    let file = dir.path().join("a.txt");
    std::fs::write(&file, "original").unwrap();
    let detached = matches!(
        case,
        EditCase::DetachedNormalized | EditCase::DetachedOverwrite
    );
    let normalized_in_job = matches!(
        case,
        EditCase::BackgroundNormalized
            | EditCase::DetachedNormalized
            | EditCase::DetachedOverwrite
            | EditCase::BackgroundOverwrite
            | EditCase::BackgroundAfterEdit
    );
    let normalize = matches!(case, EditCase::Normalized) || normalized_in_job;
    let identical = matches!(case, EditCase::BackgroundIdentical);
    let background = matches!(case, EditCase::BackgroundMissing) || normalized_in_job || identical;
    let earlier_edit = matches!(case, EditCase::BackgroundAfterEdit);
    let prior = if earlier_edit { "first" } else { "original" };
    let old = if normalize { prior } else { "missing" };
    let (name, edit) = if matches!(
        case,
        EditCase::BackgroundOverwrite | EditCase::DetachedOverwrite
    ) || identical
    {
        let content = if identical { "original" } else { "replacement" };
        ("write", json!({"path":"a.txt", "content":content}))
    } else {
        (
            "edit",
            json!({"path":"a.txt", "old":old, "new":"replacement"}),
        )
    };
    let command = if normalize && !background {
        "test -f finished && printf shell > a.txt"
    } else {
        "for i in {1..500}; do if test -f finished; then printf shell > a.txt && touch done; exit; fi; sleep 0.01; done; exit 1"
    };
    let command = if detached {
        format!("( {command} ) > /dev/null 2>&1 & sleep 0")
    } else {
        command.to_owned()
    };
    let bash = json!({"command": command, "background": background});
    let mut steps = if nested {
        vec![FakeStep::tool(
            "nester",
            json!({"edit":edit,"bash":bash,"expect_success":normalize}),
        )]
    } else {
        vec![FakeStep::tool(name, edit), FakeStep::tool("bash", bash)]
    };
    if background {
        steps.swap(0, 1);
    }
    if earlier_edit {
        steps.insert(
            1,
            FakeStep::tool(
                "edit",
                json!({"path":"a.txt","old":"original","new":"first"}),
            ),
        );
    }
    let mut turns = Vec::new();
    if detached {
        // Edit in a later round, once the job's shell is gone.
        let job = steps.remove(0);
        turns.push(vec![job, FakeStep::Finish(FinishReason::ToolCalls)]);
        turns.push(FakeStep::tool_round("bash", json!({"command": "sleep 1"})));
    }
    steps.push(FakeStep::Finish(FinishReason::ToolCalls));
    turns.push(steps);
    turns.push(vec![FakeStep::Finish(FinishReason::Stop)]);
    let provider = FakeProvider::scripted_turns(turns);
    let tools = nested_tools();
    if let EditCase::Secondary(outcome) = case {
        let mut edit = tools.resolve("edit").unwrap();
        edit.tool = Arc::new(HostEdit {
            outcome,
            writer: tools.resolve("write").unwrap().tool,
        });
        tools.remove("edit");
        tools.register_resolved(edit, &[], None).unwrap();
    }
    let engine = support::engine_with_router_and_runtime(
        Arc::new(ProviderRouter::new().with(Arc::new(provider))),
        Arc::new(RuntimeRegistry::new(tools, nested_catalog())),
        crate::common::bypass(),
    )
    .await;
    let engine = if normalized_in_job {
        // Only the final normalization releases the waiting shell.
        engine
    } else {
        engine.with_hook_list(vec![Arc::new(WaitForShell {
            root: dir.path().to_owned(),
            normalize,
        })])
    };
    if normalize || matches!(case, EditCase::BackgroundMissing) {
        use hya_backend::tool::{PostWriteNormalizer, PostWriteOutcome};
        struct RestoreOriginal {
            background: bool,
            prior: &'static str,
        }
        impl PostWriteNormalizer for RestoreOriginal {
            fn normalize<'a>(
                &'a self,
                _: &'a Path,
                file: &'a Path,
            ) -> BoxFuture<'a, PostWriteOutcome> {
                Box::pin(async move {
                    let contents = std::fs::read_to_string(file).unwrap();
                    if contents == "first" {
                        return PostWriteOutcome {
                            modified: false,
                            warnings: vec![],
                        };
                    }
                    assert_eq!(contents, "replacement");
                    std::fs::write(file, self.prior).unwrap();
                    // A normalizer may do more work after its final write.
                    if self.background {
                        let root = file.parent().unwrap();
                        std::fs::write(root.join("finished"), "").unwrap();
                        tokio::time::timeout(Duration::from_secs(6), async {
                            while !root.join("done").exists() {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                        })
                        .await
                        .expect("background write during normalization");
                    } else {
                        tokio::time::sleep(Duration::from_millis(150)).await;
                    }
                    PostWriteOutcome {
                        modified: true,
                        warnings: vec![],
                    }
                })
            }
        }
        engine
            .runtime_registry()
            .refresh(|r| {
                r.upsert_sources(vec![
                    RuntimeSource::new(
                        RuntimeSourceId::bundle("test/normalizer"),
                        [0; 32],
                        Arc::new(()),
                        vec![],
                    )
                    .with_native_integrations(
                        vec![],
                        vec![],
                        vec![(
                            "restore".into(),
                            Arc::new(RestoreOriginal { background, prior }),
                        )],
                        vec![],
                    ),
                ])
            })
            .unwrap();
    }
    let session = support::create_root_session(&engine, "nesting-agent", "fake", dir.path()).await;
    engine.admit_ok(session, "edit and run shell".into()).await;
    engine
        .run_turn_ok(
            session,
            &support::agent_spec("nesting-agent", "fake", dir.path()),
        )
        .await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "shell");
    let secondary = dir.path().join("secondary.txt");
    let wrote_secondary = matches!(case, EditCase::Secondary(_));
    if wrote_secondary {
        assert_eq!(std::fs::read_to_string(&secondary).unwrap(), "partial");
    }
    let undo = engine
        .revert_session(session, hya_backend::engine::RevertTarget::LastUserMessage)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "shell",
        "{:?}",
        undo.files
    );
    assert!(!secondary.exists(), "{:?}", undo.files);
    if normalized_in_job {
        assert_eq!(undo.files.len(), 1);
        assert!(undo.files[0].observed);
        assert!(matches!(&undo.files[0].restored,
            hya_native_v3_wire::domain::FileState::Omitted { reason, .. }
            if reason == "normalized while a background job was running"));
    } else {
        assert_eq!(
            undo.files.len(),
            usize::from(wrote_secondary),
            "{:?}",
            undo.files
        );
    }
}

const FORMATTED_HEADER: &str = "// formatted\n";

struct FormatAfterWrite {
    workdir: std::path::PathBuf,
}

impl NativeHook for FormatAfterWrite {
    crate::doubles::hook!("test.format-after-write", ToolExecuteAfter);

    fn tool_execute_after<'a>(
        &'a self,
        input: NativeToolAfterInput,
    ) -> BoxFuture<'a, Result<NativeToolAfterOutcome, hya_backend::tool::host_runtime::HostError>>
    {
        Box::pin(async move {
            if input.tool == "write" && matches!(input.result, NativeToolResult::Ok { .. }) {
                let path = self.workdir.join(input.input["path"].as_str().unwrap());
                let text = std::fs::read_to_string(&path).unwrap();
                std::fs::write(&path, format!("{FORMATTED_HEADER}{text}")).unwrap();
            }
            Ok(NativeToolAfterOutcome::Continue {
                result: input.result,
            })
        })
    }
}

async fn after_hook_rewrites_are_stamped_as_the_tools_own_change() {
    let dir = support::TestDir::new("after-hook-stamps");
    let provider = FakeProvider::scripted_turns(vec![
        FakeStep::tool_round("write", json!({ "path": "a.txt", "content": "alpha\n" })),
        FakeStep::tool_round("read", json!({ "path": "a.txt" })),
        vec![FakeStep::Finish(FinishReason::Stop)],
    ]);
    let engine = support::engine_with_provider(
        Arc::new(provider),
        crate::common::policy(&["Tool", "Edit", "Read"], &[]),
    )
    .await
    .with_hook_list(vec![Arc::new(FormatAfterWrite {
        workdir: dir.path().to_path_buf(),
    }) as Arc<dyn NativeHook>]);
    let session = support::create_root_session(&engine, "build", "fake", dir.path()).await;
    engine.admit_ok(session, "write then read".into()).await;
    engine
        .expect_stop(session, &support::agent_spec("build", "fake", dir.path()))
        .await;

    let written = std::fs::read_to_string(dir.path().join("a.txt")).unwrap();
    assert!(written.starts_with(FORMATTED_HEADER), "{written:?}");
    let events: Vec<_> = engine
        .replay(session)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.event)
        .collect();
    let external: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, Event::FilesObserved { external: true, .. }))
        .collect();
    assert!(external.is_empty(), "{external:?}");
    // The write's own stamp already holds the hook-rewritten file.
    let write_stamp = events
        .iter()
        .find_map(|e| match e {
            Event::FilesObserved { files, .. } => files.iter().find(|f| f.path.ends_with("/a.txt")),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        write_stamp.size,
        Some(u64::try_from(written.len()).unwrap())
    );
}

async fn tool_errors_record_structured_payload_for_provider_replay() {
    let dir = support::TestDir::new("tool-err-payload");
    let blocked = dir.path().join("blocked.txt");
    tokio::fs::write(&blocked, "secret").await.unwrap();
    let provider = FakeProvider::scripted_turns(vec![
        FakeStep::tool_round("read", json!({ "path": blocked })),
        vec![FakeStep::Finish(FinishReason::Stop)],
    ]);
    let engine =
        support::engine_with_provider(Arc::new(provider), crate::common::policy(&[], &["Read"]))
            .await;
    let session = support::create_root_session(&engine, "build", "fake", dir.path()).await;
    engine.admit_ok(session, "read".into()).await;
    engine
        .expect_stop(session, &support::agent_spec("build", "fake", dir.path()))
        .await;
    let proj = engine.store().read_projection(session).await.unwrap();
    let (msg, val) = proj
        .session
        .messages
        .iter()
        .find(|m| m.role == Role::Assistant)
        .unwrap()
        .parts
        .iter()
        .find_map(|p| match p {
            PartProjection::Tool {
                state: ToolPartState::Error { message, value, .. },
                ..
            } => Some((message, value.as_ref().expect("structured error"))),
            _ => None,
        })
        .expect("tool error");
    assert!(msg.contains("permission denied"));
    assert_eq!(val["error"]["type"], "permission");
    assert!(
        val["error"]["message"]
            .as_str()
            .unwrap()
            .contains("permission denied")
    );
}

// ---------------------------------------------------------------------------
// Compaction & session/agent lifecycle hooks
// ---------------------------------------------------------------------------

#[derive(Default)]
struct CompactionTestHook {
    decisions: Mutex<Vec<NativeCompactionDecision>>,
    calls: Mutex<Vec<String>>,
}

impl CompactionTestHook {
    fn with_decisions(decisions: Vec<NativeCompactionDecision>) -> Arc<Self> {
        Arc::new(Self {
            decisions: Mutex::new(decisions),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl NativeHook for CompactionTestHook {
    crate::doubles::hook!(
        "CompactionTestHook",
        CompactionBefore,
        CompactionAfter,
        SessionStart,
        SessionEnd
    );

    fn compaction_before<'a>(
        &'a self,
        input: NativeCompactionBeforeInput,
    ) -> BoxFuture<'a, Result<NativeCompactionDecision, hya_backend::tool::host_runtime::HostError>>
    {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(format!("compaction.before:{:?}", input.trigger));
            Ok(self
                .decisions
                .lock()
                .unwrap()
                .pop()
                .unwrap_or(NativeCompactionDecision::Proceed))
        })
    }

    fn compaction_after<'a>(
        &'a self,
        input: NativeCompactionAfterInput,
    ) -> BoxFuture<'a, Result<(), hya_backend::tool::host_runtime::HostError>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(format!("compaction.after:{}", input.summary_tokens));
            Ok(())
        })
    }

    fn session_start<'a>(
        &'a self,
        input: hya_backend::engine::hooks::NativeSessionLifecycleInput,
    ) -> BoxFuture<'a, Result<(), hya_backend::tool::host_runtime::HostError>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(format!("session.start:{}", input.session));
            Ok(())
        })
    }

    fn session_end<'a>(
        &'a self,
        input: hya_backend::engine::hooks::NativeSessionLifecycleInput,
    ) -> BoxFuture<'a, Result<(), hya_backend::tool::host_runtime::HostError>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(format!("session.end:{}", input.session));
            Ok(())
        })
    }
}

async fn compacting_engine(hooks: Arc<dyn NativeHook>) -> (Arc<SessionEngine>, SessionStore) {
    let provider = FakeProvider::scripted_turns(vec![
        FakeStep::text_round("detail across the earlier turn ".repeat(7_000)),
        FakeStep::text_round("second"),
    ])
    .with_max_context(40_000);
    let (engine, store) =
        support::engine_and_store_with_provider(Arc::new(provider), PermissionPolicy::default())
            .await;
    (Arc::new(engine.with_hooks(hooks)), store)
}

async fn setup_overflow_session(engine: &SessionEngine, dir: &Path) -> SessionId {
    let session = support::create_root_session(engine, "build", "fake", dir).await;
    let agent = support::agent_spec("build", "fake", dir);
    engine.admit_ok(session, "PROMPT_0".into()).await;
    engine.run_turn_ok(session, &agent).await;
    engine.admit_ok(session, "PROMPT_1".into()).await;
    session
}

async fn compaction_hooks_surround_rewrite_and_ignore_overflow_skip() {
    for (decision, check_calls) in [
        (
            NativeCompactionDecision::Replace {
                instructions: "SUMMARIZE".into(),
            },
            true,
        ),
        (
            NativeCompactionDecision::Skip {
                reason: "skip overflow".into(),
            },
            false,
        ),
    ] {
        let dir = support::TestDir::new("compact-hook");
        let hooks = CompactionTestHook::with_decisions(vec![decision]);
        let (engine, _) = compacting_engine(hooks.clone()).await;
        let session = setup_overflow_session(&engine, dir.path()).await;
        engine
            .run_turn_ok(session, &support::agent_spec("build", "fake", dir.path()))
            .await;
        let rewrites = engine
            .replay(session)
            .await
            .unwrap()
            .iter()
            .filter(|e| {
                matches!(
                    e.event,
                    Event::ContextCompacted {
                        strategy: hya_native_v3_wire::domain::CompactionStrategy::Rewrite,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(rewrites, 1);
        if check_calls {
            let calls: Vec<_> = hooks
                .calls()
                .into_iter()
                .filter(|c| c.starts_with("compaction."))
                .collect();
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0], "compaction.before:Overflow");
            assert!(calls[1].starts_with("compaction.after:"));
        }
    }
}

async fn session_lifecycle_hooks_fire_best_effort() {
    let dir = support::TestDir::new("lifecycle-hooks");
    let hooks = Arc::new(CompactionTestHook::default());
    let engine = Arc::new(
        support::engine_with_provider(
            Arc::new(FakeProvider::scripted(FakeStep::text_round("MEMBERTEXT"))),
            PermissionPolicy::default(),
        )
        .await
        .with_hooks(hooks.clone()),
    );
    let lead = support::create_root_session(&engine, "hya-task", "fake", dir.path()).await;
    assert!(hooks.calls().contains(&format!("session.start:{lead}")));

    engine.archive_session(lead).await.unwrap();
    assert!(hooks.calls().contains(&format!("session.end:{lead}")));
}

async fn compaction_commit_is_atomic_single_transaction() {
    use sqlx::Connection;

    // 1. Failing commit trigger rolls back the marker atomically and fails the turn.
    let dir = support::TestDir::new("compact-atomic");
    let hooks = CompactionTestHook::with_decisions(Vec::new());
    let (engine, store) = compacting_engine(hooks).await;
    let session = setup_overflow_session(&engine, dir.path()).await;
    let mut tx = store.begin_transaction().await.unwrap();
    sqlx::query("CREATE TRIGGER reject_compaction BEFORE INSERT ON event_log WHEN NEW.payload LIKE '%context_compacted%' BEGIN SELECT RAISE(ABORT, 'compaction commit rejected'); END")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let err = engine
        .run_turn(
            session,
            &support::agent_spec("build", "fake", dir.path()),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("compaction commit rejected"));
    let events = engine.replay(session).await.unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.event, Event::ContextCompacted { .. }))
    );
    assert!(!events.iter().any(|e| matches!(&e.event, Event::TextDelta { delta, .. } if delta.contains(hya_backend::provider::COMPACT_CONTEXT_MARKER))));

    // 2. `/summarize` commits marker + ContextCompacted in one writer transaction.
    let dir2 = support::TestDir::new("compact-tx");
    let db = dir2.path().join("events.db");
    let store = SessionStore::connect(db.to_str().unwrap()).await.unwrap();
    let mut observer = sqlx::SqliteConnection::connect(&format!("sqlite://{}", db.display()))
        .await
        .unwrap();
    let (perm, _rx) = PermissionPlane::new(PermissionPolicy::default());
    let engine = SessionEngine::new(
        store,
        FakeProvider::scripted_turns(vec![FakeStep::text_round("answer")]).router(),
        support::builtin_test_runtime(),
        perm,
        EventBus::default(),
    );
    let session = support::create_root_session(&engine, "build", "fake", dir2.path()).await;
    engine.admit_ok(session, "summarize".into()).await;
    engine
        .run_turn_ok(session, &support::agent_spec("build", "fake", dir2.path()))
        .await;
    // Recovery advice stays in the transcript after the assistant has
    // finished. It must never become the id returned by manual compaction.
    let notice = MessageId::new();
    engine
        .store()
        .append_batch_ok(
            session,
            hya_backend::core_kernel::kernel::round::system_message_events(
                session,
                notice,
                "[hya] Tool feedback: check the interface.".into(),
            ),
        )
        .await;
    let before: i64 = sqlx::query_scalar("PRAGMA data_version")
        .fetch_one(&mut observer)
        .await
        .unwrap();
    let marker = engine.summarize_session(session).await.unwrap();
    assert_ne!(marker, notice);
    let after: i64 = sqlx::query_scalar("PRAGMA data_version")
        .fetch_one(&mut observer)
        .await
        .unwrap();
    assert_eq!(after - before, 1);
    assert!(
        engine
            .replay(session)
            .await
            .unwrap()
            .iter()
            .any(|e| matches!(
                e.event,
                Event::ContextCompacted { message, .. } if message == marker
            ))
    );
}

#[cfg(unix)]
#[tokio::test]
async fn approval_does_not_follow_a_retargeted_directory_without_a_watch() {
    let dir = support::TestDir::new("approval-no-watch");
    let outside = support::TestDir::new("approval-outside");
    let output = dir.path().join("output");
    std::fs::create_dir(&output).unwrap();
    let (permission, mut asks) = process_plane(PermissionModel::Default);
    let engine = Arc::new(SessionEngine::new(
        SessionStore::connect_memory().await.unwrap(),
        FakeProvider::scripted_turns(vec![
            FakeStep::tool_round("write", json!({"path":"output/report", "content":"data"})),
            FakeStep::text_round("done"),
        ])
        .router(),
        support::builtin_test_runtime(),
        permission,
        EventBus::default(),
    ));
    let session = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
    let turn = spawn_mode_turn(&engine, session, dir.path());
    let ask = next_ask(&mut asks).await;
    std::fs::remove_dir(&output).unwrap();
    std::os::unix::fs::symlink(outside.path(), &output).unwrap();
    ask.reply.send(Decision::AllowOnce).unwrap();
    let mut external = false;
    tokio::select! {
        result = join_turn(turn) => assert_eq!(result, FinishReason::Stop),
        _ = async {
            while let Some(ask) = asks.recv().await {
                external |= ask.action == Action::ExternalDirectory;
                ask.reply.send(Decision::Reject { feedback: None }).unwrap();
            }
        } => unreachable!(),
    }
    assert!(external);
    assert!(!outside.path().join("report").exists());
}

// Consolidated scenario suites.
#[tokio::test]
async fn permissions_and_tools_suite_1() {
    permission_modes_toggle_danger_default_and_reject_unknown().await;
    permission_modes_subagent_inheritance_and_mid_turn_switch().await;
    root_mode_switch_revokes_permission_before_two_waiting_turns_dispatch().await;
    bundle_mode_approver_decides_defers_and_direct_shell_bypasses().await;
}

#[tokio::test]
async fn permissions_and_tools_suite_2() {
    tool_filtering_base_tools_gpt_patch_websearch_human_and_variants().await;
    nested_calls_run_in_callers_view_and_record_against_caller().await;
    nested_workspace_state_is_sessions_file_revision(false).await;
    nested_workspace_state_is_sessions_file_revision(true).await;
    after_hook_rewrites_are_stamped_as_the_tools_own_change().await;
}

#[tokio::test]
async fn permissions_and_tools_suite_3() {
    tool_errors_record_structured_payload_for_provider_replay().await;
    compaction_hooks_surround_rewrite_and_ignore_overflow_skip().await;
    session_lifecycle_hooks_fire_best_effort().await;
    compaction_commit_is_atomic_single_transaction().await;
}

#[derive(Default)]
struct HoldBarrier {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl Tool for HoldBarrier {
    crate::doubles::object_tool!(
        "hold_barrier",
        "Wait for the test to release the session barrier"
    );

    fn execute<'a>(&'a self, _: &'a ToolCtx, _: Value) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(json!({"output": "released"}))
        })
    }
}

#[tokio::test]
async fn session_control_barrier_does_not_block_other_sessions() {
    use hya_backend::tool::effects::{EffectClass, Exclusivity, ToolCallEffects};
    use hya_backend::tool::{ResolvedTool, ToolPermission};

    let tools = support::stand_in_registry();
    let hold = Arc::new(HoldBarrier::default());
    tools
        .register_resolved(
            ResolvedTool::new(hold.clone(), ToolPermission::Tool).with_effects(Arc::new(|_, _| {
                ToolCallEffects::new(EffectClass::SessionControl, Exclusivity::Exclusive)
            })),
            &[],
            None,
        )
        .unwrap();
    let steps = [
        FakeStep::tool_round("hold_barrier", json!({})),
        vec![
            FakeStep::tool("bash", json!({"command": "printf shell > shell.txt"})),
            FakeStep::tool("write", json!({"path": "write.txt", "content": "written"})),
            FakeStep::tool("read", json!({"path": "write.txt"})),
            FakeStep::Finish(FinishReason::ToolCalls),
        ],
        FakeStep::text_round("other done"),
        FakeStep::text_round("barrier released"),
    ];
    let (permission, _) = PermissionPlane::new(crate::common::bypass());
    let engine = SessionEngine::new(
        SessionStore::connect_memory().await.unwrap(),
        FakeProvider::scripted_turns(steps.into()).router(),
        support::test_runtime(Arc::new(tools)),
        permission,
        EventBus::default(),
    );
    let dir = support::TestDir::new("session-control");
    let agent = support::agent_spec("hya-main", "fake", dir.path());
    let holder = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
    let other = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
    engine.admit_ok(holder, "hold".into()).await;
    engine.admit_user_prompt(other, "run".into()).await.unwrap();

    let (held, other_turn) = tokio::join!(
        engine.run_turn(holder, &agent, CancellationToken::new()),
        async {
            tokio::time::timeout(Duration::from_secs(5), hold.entered.notified())
                .await
                .expect("holder tool entered");
            let finished = tokio::time::timeout(
                Duration::from_secs(5),
                engine.run_turn(other, &agent, CancellationToken::new()),
            )
            .await;
            hold.release.notify_one();
            finished
        }
    );
    assert_eq!(held.unwrap(), FinishReason::Stop);
    assert_eq!(
        other_turn
            .expect("other session finishes before the barrier is released")
            .unwrap(),
        FinishReason::Stop
    );
    let events = engine.replay(other).await.unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.event, Event::ToolResult { .. }))
            .count(),
        3
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("shell.txt")).unwrap(),
        "shell"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("write.txt")).unwrap(),
        "written"
    );
}

struct RetargetAlias;

impl Tool for RetargetAlias {
    crate::doubles::object_tool!("retarget_alias", "Retarget the workspace fixture alias");

    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        _: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async {
            let new_link = ctx.workdir.join("new-link");
            std::os::unix::fs::symlink("first.txt", &new_link)?;
            std::fs::rename(new_link, ctx.workdir.join("alias.txt"))?;
            Ok(json!({"output": "retargeted"}))
        })
    }
}

#[derive(Default)]
struct YieldingEdit {
    read: Option<Arc<tokio::sync::Notify>>,
}

impl Tool for YieldingEdit {
    crate::doubles::object_tool!("edit", "Replace the requested text in the fixture file");

    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        input: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            let file = ctx.workdir.join(input["path"].as_str().unwrap());
            let text = std::fs::read_to_string(&file)?;
            if let Some(read) = &self.read {
                read.notify_one();
                // Keep this write in progress while the other call resumes.
                tokio::time::sleep(Duration::from_millis(300)).await;
            } else {
                tokio::task::yield_now().await;
            }
            std::fs::write(
                file,
                text.replace(
                    input["old"].as_str().unwrap(),
                    input["new"].as_str().unwrap(),
                ),
            )?;
            Ok(json!({"output": "edited"}))
        })
    }
}

#[tokio::test]
async fn queried_write_snapshots_the_link_destination_after_approval() {
    use hya_backend::tool::effects::{
        Candidate, EffectClass, EffectQuery, Exclusivity, ReportedEffects, ToolCallEffects,
    };
    use hya_backend::tool::{NamedTool, ResolvedTool, ToolPermission};

    struct Query;
    impl EffectQuery for Query {
        fn query<'a>(
            &'a self,
            _: &'a Path,
            calls: &'a [Candidate<'a>],
        ) -> BoxFuture<'a, Result<Vec<ReportedEffects>, ToolError>> {
            Box::pin(async move {
                Ok(vec![ReportedEffects {
                    class: EffectClass::WorkspaceWrite,
                    exclusivity: Exclusivity::Concurrent,
                    reads: vec![],
                    writes: vec![calls[0].input["path"].as_str().unwrap().into()],
                }])
            })
        }
    }
    for nested in [false, true] {
        let dir = support::TestDir::new("approved-link");
        let first = dir.path().join("first.txt");
        let second = dir.path().join("second.txt");
        let link = dir.path().join("alias.txt");
        std::fs::write(&first, "old").unwrap();
        std::fs::write(&second, "other old").unwrap();
        std::os::unix::fs::symlink(&first, &link).unwrap();
        let tools = support::stand_in_registry();
        let mut tool = ResolvedTool::new(
            Arc::new(NamedTool::new("mutate", Arc::new(YieldingEdit::default()))),
            ToolPermission::Tool,
        );
        tool.effect_query = Some(Arc::new(Query));
        tools.register_resolved(tool, &[], None).unwrap();
        tools.register(Arc::new(Nester)).unwrap();
        let read = Arc::new(tokio::sync::Notify::new());
        tools.remove("edit");
        tools
            .register_resolved(
                ResolvedTool::new(
                    Arc::new(YieldingEdit {
                        read: Some(read.clone()),
                    }),
                    ToolPermission::Tool,
                )
                .with_effects(Arc::new(|input, wd| {
                    ToolCallEffects::new(EffectClass::WorkspaceWrite, Exclusivity::Concurrent)
                        .with_path(wd, input["path"].as_str(), true, true)
                })),
                &[],
                None,
            )
            .unwrap();
        let parallel = json!({"path":"second.txt","old":"other","new":"edited"});
        let input = json!({"path":"alias.txt","old":"old","new":"new"});
        let mut calls = if nested {
            vec![FakeStep::tool(
                "nester",
                json!({"input":input, "parallel_edit":parallel}),
            )]
        } else {
            vec![
                FakeStep::tool("mutate", input),
                FakeStep::tool("edit", parallel),
            ]
        };
        calls.push(FakeStep::Finish(FinishReason::ToolCalls));
        let provider =
            FakeProvider::scripted_turns(vec![calls, vec![FakeStep::Finish(FinishReason::Stop)]]);
        let (permission, mut asks) = PermissionPlane::new(crate::common::policy(
            &["Tool(nester)", "Tool(edit)", "Edit"],
            &[],
        ));
        let engine = Arc::new(SessionEngine::new(
            SessionStore::connect_memory().await.unwrap(),
            Arc::new(ProviderRouter::new().with(Arc::new(provider))),
            support::test_runtime(Arc::new(tools)),
            permission,
            EventBus::default(),
        ));
        let session = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
        let turn = spawn_mode_turn(&engine, session, dir.path());
        let ask = next_ask(&mut asks).await;
        tokio::time::timeout(Duration::from_secs(5), read.notified())
            .await
            .expect("independent edit starts during approval");
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&second, &link).unwrap();
        ask.reply.send(Decision::AllowOnce).unwrap();
        assert_eq!(join_turn(turn).await, FinishReason::Stop);
        assert_eq!(
            std::fs::read_to_string(&second).unwrap(),
            "edited new",
            "nested={nested}"
        );
        engine
            .revert_session(session, hya_backend::engine::RevertTarget::LastUserMessage)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "old");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "other old");

        // A reported write can arrive at capture already resolved to second.txt.
        std::fs::rename(&second, dir.path().join("moved.txt")).unwrap();
        std::fs::write(&first, "other old").unwrap();
        std::os::unix::fs::symlink(&first, &second).unwrap();
        let redo = engine.unrevert_session(session).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&first).unwrap(),
            "other old",
            "{redo:?}"
        );
        assert!(redo[0].error.is_some());
    }
}

#[tokio::test]
async fn queued_effects_refresh_after_tools_that_can_retarget_paths() {
    use hya_backend::tool::effects::{EffectClass, Exclusivity, ToolCallEffects};
    use hya_backend::tool::{ResolvedTool, ToolPermission};

    let mut stale = Vec::new();
    for (permission, effect) in [
        (ToolPermission::Task, EffectClass::SessionControl),
        (ToolPermission::Tool, EffectClass::Irreversible),
        (ToolPermission::Mcp, EffectClass::NetworkExternal),
    ] {
        let dir = support::TestDir::new("retarget-queued-effects");
        std::fs::write(dir.path().join("first.txt"), "AAA BBB").unwrap();
        std::fs::write(dir.path().join("second.txt"), "AAA BBB").unwrap();
        std::os::unix::fs::symlink("second.txt", dir.path().join("alias.txt")).unwrap();

        let tools = support::stand_in_registry();
        tools.remove("edit");
        tools
            .register_resolved(
                ResolvedTool::new(Arc::new(YieldingEdit::default()), ToolPermission::Tool)
                    .with_effects(Arc::new(|input, wd| {
                        ToolCallEffects::new(EffectClass::WorkspaceWrite, Exclusivity::Concurrent)
                            .with_path(wd, input["path"].as_str(), true, true)
                    })),
                &[],
                None,
            )
            .unwrap();
        tools
            .register_resolved(
                ResolvedTool::new(Arc::new(RetargetAlias), permission).with_effects(Arc::new(
                    move |_, _| ToolCallEffects::new(effect, Exclusivity::Exclusive),
                )),
                &[],
                None,
            )
            .unwrap();
        let script = vec![
            vec![
                FakeStep::tool("retarget_alias", json!({})),
                FakeStep::tool("edit", json!({"path":"first.txt","old":"AAA","new":"aaa"})),
                FakeStep::tool("edit", json!({"path":"alias.txt","old":"BBB","new":"bbb"})),
                FakeStep::Finish(FinishReason::ToolCalls),
            ],
            FakeStep::text_round("done"),
        ];
        let (perm, _) = PermissionPlane::new(crate::common::bypass());
        let engine = Arc::new(SessionEngine::new(
            SessionStore::connect_memory().await.unwrap(),
            FakeProvider::scripted_turns(script).router(),
            support::test_runtime(Arc::new(tools)),
            perm,
            EventBus::default(),
        ));
        let session = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
        assert_eq!(
            join_turn(spawn_mode_turn(&engine, session, dir.path())).await,
            FinishReason::Stop
        );
        let events = engine.replay(session).await.unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e.event, Event::ToolResult { .. }))
                .count(),
            3,
            "{effect:?}"
        );
        let text = std::fs::read_to_string(dir.path().join("first.txt")).unwrap();
        if text != "aaa bbb" {
            stale.push((effect, text));
        }
        assert_eq!(
            std::fs::read_to_string(dir.path().join("second.txt")).unwrap(),
            "AAA BBB"
        );
    }
    assert!(
        stale.is_empty(),
        "stale footprints let aliased edits overlap: {stale:?}"
    );
}
