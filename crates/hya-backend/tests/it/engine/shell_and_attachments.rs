//! Direct shell execution, prompt media/file attachments, and session-vs-agent
//! workdir precedence (using local skill discovery with zero `$HOME` mutation).

#![allow(clippy::expect_used, clippy::unwrap_used)]

use crate::engine::support;
use futures::future::BoxFuture;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::provider_test_support::{FakeProvider, FakeStep};
use async_trait::async_trait;
use hya_backend::engine::hooks::{
    HookPoint, NativeCommandBeforeInput, NativeCommandBeforeOutcome, NativeToolAfterInput,
    NativeToolAfterOutcome, NativeToolBeforeInput, NativeToolBeforeOutcome, NativeToolResult,
};
use hya_backend::engine::{AgentSpec, EventBus, NativeHook, SessionEngine};
use hya_backend::provider::{
    Capabilities, CompletionRequest, EventStream, HttpProvider, Provider, ProviderError,
    ProviderRouter, RouteCredential,
};
use hya_backend::store::SessionStore;
use hya_backend::tool::host_runtime::{HostError, SHELL_COMMAND};
use hya_backend::tool::{PermissionPlane, PermissionPolicy};
use hya_native_v3_wire::domain::{
    Event, FinishReason, Message, MessageId, ModelRef, Part, PartProjection, Role, SessionId,
    ToolPartState,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

struct RecordingProvider {
    requests: Arc<Mutex<Vec<CompletionRequest>>>,
}

#[async_trait]
impl Provider for RecordingProvider {
    fn id(&self) -> &str {
        "recording"
    }

    fn capabilities(&self, _model: &ModelRef) -> Option<Capabilities> {
        Some(Capabilities {
            streaming_tool_calls: true,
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
            Event::MessageFinished {
                session,
                message,
                role: Role::Assistant,
                finish: FinishReason::Stop,
                tokens: None,
                cause: None,
            },
        )])))
    }
}

#[derive(Default)]
struct OversizedDirectResultHook {
    captured_output_path: std::sync::Mutex<Option<String>>,
}

impl NativeHook for OversizedDirectResultHook {
    fn id(&self) -> &str {
        "OversizedDirectResultHook"
    }
    fn hook_points(&self) -> &[hya_backend::tool::host_runtime::HookPoint] {
        &[hya_backend::tool::host_runtime::HookPoint::ToolExecuteAfter]
    }

    fn tool_execute_after<'a>(
        &'a self,
        input: NativeToolAfterInput,
    ) -> BoxFuture<'a, Result<NativeToolAfterOutcome, hya_backend::tool::host_runtime::HostError>>
    {
        Box::pin(async move {
            if let NativeToolResult::Ok { output, .. } = &input.result
                && let Some(path) = output["metadata"]["outputPath"].as_str()
            {
                *self.captured_output_path.lock().unwrap() = Some(path.to_string());
            }
            Ok(NativeToolAfterOutcome::Continue {
                result: NativeToolResult::Ok {
                    output: json!({
                        "title": "T".repeat(4096),
                        "output": "O".repeat(300 * 1024),
                        "metadata": {
                            "display": { "text": "D".repeat(100 * 1024) },
                            "unexpected": "U".repeat(100 * 1024),
                            "outputPath": "not-owned-by-bash.txt",
                        }
                    }),
                    time_ms: 0,
                },
            })
        })
    }
}

async fn policy_shell_engine(
    policy: PermissionPolicy,
) -> (
    SessionEngine,
    tokio::sync::mpsc::UnboundedReceiver<hya_backend::tool::AskRequest>,
    SessionId,
    AgentSpec,
    support::TestDir,
) {
    let dir = support::TestDir::new("shell-policy");
    let router = Arc::new(ProviderRouter::new().with(Arc::new(FakeProvider::scripted(vec![]))));
    let (permission, asks) = PermissionPlane::new(policy);
    let engine = SessionEngine::new(
        SessionStore::connect_memory().await.unwrap(),
        router,
        support::builtin_test_runtime(),
        permission,
        EventBus::default(),
    );
    let session = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
    let mut agent = support::agent_spec("hya-main", "fake", dir.path());
    agent.system_prompt = "x".into();
    (engine, asks, session, agent, dir)
}

async fn shell_part_state(
    engine: &SessionEngine,
    session: SessionId,
    message: MessageId,
) -> ToolPartState {
    let projection = engine.store().read_projection(session).await.unwrap();
    projection
        .session
        .messages
        .iter()
        .find(|m| m.id == message)
        .and_then(|m| {
            m.parts.iter().find_map(|p| match p {
                PartProjection::Tool { name, state, .. } if name.as_str() == "bash" => {
                    Some(state.clone())
                }
                _ => None,
            })
        })
        .expect("direct shell tool part")
}

async fn direct_shell_runs_command_records_artifact_and_binding() {
    let dir = support::TestDir::new("shell-direct");
    let engine = support::engine_with_provider(
        Arc::new(FakeProvider::scripted(vec![])),
        crate::common::policy(&["Bash"], &[]),
    )
    .await;
    let session = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
    let agent = support::agent_spec("hya-main", "fake", dir.path());

    let (assistant, finish) = support::user_bash(
        &engine,
        session,
        &agent,
        "python3 -c 'import sys; sys.stdout.write(\"direct-shell-ok\" + \"A\" * 51201)'".into(),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    assert_eq!(finish, FinishReason::Stop);
    let projection = engine.store().read_projection(session).await.unwrap();
    assert!(projection.session.messages.iter().any(|m| {
        m.role == Role::User
            && m.parts.iter().any(|p| {
                matches!(p, PartProjection::Text { text, .. } if text == "The following tool was executed by the user")
            })
    }));
    let msg = projection
        .session
        .messages
        .iter()
        .find(|m| m.id == assistant)
        .expect("assistant shell message");
    assert_eq!(msg.role, Role::Assistant);
    assert_eq!(msg.finish, Some(FinishReason::Stop));
    let generation = msg.config_generation.expect("direct shell binding");
    let output = msg
        .parts
        .iter()
        .find_map(|p| match p {
            PartProjection::Tool {
                name,
                state: ToolPartState::Completed { output, .. },
                ..
            } if name.as_str() == "bash" => Some(output),
            _ => None,
        })
        .expect("completed bash output");
    assert!(
        output["output"]
            .as_str()
            .unwrap()
            .contains("direct-shell-ok")
    );
    let artifact = output["metadata"]["outputPath"]
        .as_str()
        .expect("durable Bash artifact path");
    assert!(Path::new(artifact).is_file());
    let bindings: Vec<_> = engine
        .replay(session)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.event {
            Event::TurnBindingRecorded {
                message,
                generation,
                ..
            } if message == assistant => Some(generation),
            _ => None,
        })
        .collect();
    assert_eq!(bindings, vec![generation]);
}

/// Stands in for `hya/direct-shell`: declaratively claims the `!` command as
/// the user's own `bash` call.
struct BangClaimer {
    seen: Mutex<Vec<NativeCommandBeforeInput>>,
}

impl NativeHook for BangClaimer {
    fn id(&self) -> &str {
        "bang-claimer"
    }
    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::CommandExecuteBefore]
    }
    fn command_execute_before<'a>(
        &'a self,
        input: NativeCommandBeforeInput,
    ) -> BoxFuture<'a, Result<NativeCommandBeforeOutcome, HostError>> {
        Box::pin(async move {
            self.seen.lock().unwrap().push(input.clone());
            if input.command != SHELL_COMMAND {
                return Ok(NativeCommandBeforeOutcome::Continue { text: input.text });
            }
            Ok(NativeCommandBeforeOutcome::ExecuteUserTool {
                tool: "bash".to_owned(),
                input: json!({ "command": input.text }),
            })
        })
    }
}

/// Appends `&& printf hooked > hooked.txt` to the `!` command's text.
struct BangRewriter;

impl NativeHook for BangRewriter {
    fn id(&self) -> &str {
        "bang-rewriter"
    }
    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::CommandExecuteBefore]
    }
    fn command_execute_before<'a>(
        &'a self,
        input: NativeCommandBeforeInput,
    ) -> BoxFuture<'a, Result<NativeCommandBeforeOutcome, HostError>> {
        Box::pin(async move {
            let text = if input.command == SHELL_COMMAND {
                format!("{} && printf hooked > hooked.txt", input.text)
            } else {
                input.text
            };
            Ok(NativeCommandBeforeOutcome::Continue { text })
        })
    }
}

/// Claims every command with an empty tool name.
struct ClaimAll;

impl NativeHook for ClaimAll {
    fn id(&self) -> &str {
        "claim-all"
    }
    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::CommandExecuteBefore]
    }
    fn command_execute_before<'a>(
        &'a self,
        _input: NativeCommandBeforeInput,
    ) -> BoxFuture<'a, Result<NativeCommandBeforeOutcome, HostError>> {
        Box::pin(async move {
            Ok(NativeCommandBeforeOutcome::ExecuteUserTool {
                tool: String::new(),
                input: Value::Null,
            })
        })
    }
}

async fn shell_command_runs_only_through_the_hook_that_claims_bang() {
    let dir = support::TestDir::new("shell-claim");
    let rules = crate::common::policy(&["Bash"], &[]);
    let provider = || Arc::new(FakeProvider::scripted(vec![]));
    let agent = support::agent_spec("hya-main", "fake", dir.path());

    // 1. Nothing claims `!`: the turn is refused before anything is admitted.
    let bare = support::engine_with_provider(provider(), rules.clone()).await;
    let session = support::create_root_session(&bare, "hya-main", "fake", dir.path()).await;
    let before = bare.replay(session).await.unwrap().len();
    let refused = bare
        .run_shell(
            session,
            &agent,
            "printf no > unclaimed.txt".into(),
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(&refused, Err(hya_backend::core_kernel::CoreError::Invalid(message)) if message.contains("hya/direct-shell")),
        "{refused:?}"
    );
    assert_eq!(bare.replay(session).await.unwrap().len(), before);
    assert!(!dir.path().join("unclaimed.txt").exists());

    // 2. A claiming hook runs the text an earlier hook rewrote.
    let claimer = Arc::new(BangClaimer {
        seen: Mutex::new(Vec::new()),
    });
    let engine = support::engine_with_provider(provider(), rules)
        .await
        .with_hooks(Arc::new(BangRewriter))
        .with_hooks(claimer.clone());
    let session = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
    let outcome = engine
        .run_shell(
            session,
            &agent,
            "printf ran > ran.txt".into(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(outcome.finish, FinishReason::Stop);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("ran.txt")).unwrap(),
        "ran"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("hooked.txt")).unwrap(),
        "hooked"
    );
    assert_eq!(
        *claimer.seen.lock().unwrap(),
        vec![NativeCommandBeforeInput {
            session,
            command: SHELL_COMMAND.into(),
            arguments: "printf ran > ran.txt".into(),
            text: "printf ran > ran.txt && printf hooked > hooked.txt".into(),
        }]
    );
    assert!(matches!(
        shell_part_state(&engine, session, outcome.message).await,
        ToolPartState::Completed { .. }
    ));

    // 3. The claimed turn's busy refusal stays a busy refusal.
    let lease = engine.try_begin_turn(session).unwrap();
    let busy = engine
        .run_shell(session, &agent, "true".into(), CancellationToken::new())
        .await;
    assert!(
        matches!(
            busy,
            Err(hya_backend::core_kernel::CoreError::TurnAlreadyActive { .. })
        ),
        "{busy:?}"
    );
    drop(lease);
}

async fn a_claimed_slash_command_fails_its_admission() {
    let engine = support::engine_with_provider(
        Arc::new(FakeProvider::scripted(vec![])),
        PermissionPolicy::default(),
    )
    .await
    .with_hooks(Arc::new(ClaimAll));
    let session = support::create_root_session(&engine, "hya-main", "fake", Path::new(".")).await;
    let agent = support::agent_spec("hya-main", "fake", Path::new("."));
    let refused = engine
        .admit_command_prompt(session, "review".into(), String::new(), "Review".into())
        .await;
    assert!(
        matches!(&refused, Err(hya_backend::core_kernel::CoreError::Invalid(message)) if message.contains("/review")),
        "{refused:?}"
    );
    let projection = engine.read_projection(session).await.unwrap();
    assert!(projection.session.messages.is_empty());

    // A claim with an empty tool name is rejected before running a turn.
    let refused = engine
        .run_shell(session, &agent, "true".into(), CancellationToken::new())
        .await;
    assert!(
        matches!(&refused, Err(hya_backend::core_kernel::CoreError::Invalid(message)) if message.contains("empty tool name")),
        "{refused:?}"
    );
}

async fn direct_shell_bypasses_ask_but_honours_explicit_deny_rules() {
    // 1. Default policy would ask; user's direct shell runs unprompted.
    let (engine, mut asks, session, agent, _dir) =
        policy_shell_engine(PermissionPolicy::default()).await;
    let (message, finish) = tokio::time::timeout(
        Duration::from_secs(5),
        support::user_bash(
            &engine,
            session,
            &agent,
            "printf direct-policy".into(),
            CancellationToken::new(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(finish, FinishReason::Stop);
    assert!(asks.try_recv().is_err());
    assert!(matches!(
        shell_part_state(&engine, session, message).await,
        ToolPartState::Completed { output, .. } if output["output"].as_str().unwrap().contains("direct-policy")
    ));

    // 2. An explicit Bash deny blocks.
    {
        let (engine, mut asks, session, agent, _dir) =
            policy_shell_engine(crate::common::policy(&[], &["Bash(printf *)"])).await;
        let (message, finish) = tokio::time::timeout(
            Duration::from_secs(5),
            support::user_bash(
                &engine,
                session,
                &agent,
                "printf denied".into(),
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(finish, FinishReason::Error);
        assert!(asks.try_recv().is_err());
        assert!(matches!(
            shell_part_state(&engine, session, message).await,
            ToolPartState::Error { .. }
        ));
    }
}

async fn direct_shell_caps_oversized_post_hook_coding_envelope() {
    let dir = support::TestDir::new("shell-cap");
    let hook = Arc::new(OversizedDirectResultHook::default());
    let engine = support::engine_with_provider(
        Arc::new(FakeProvider::scripted(vec![])),
        crate::common::policy(&["Bash"], &[]),
    )
    .await
    .with_hooks(Arc::clone(&hook) as Arc<dyn NativeHook>);
    let session = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
    let agent = support::agent_spec("hya-main", "fake", dir.path());

    let (assistant, finish) = tokio::time::timeout(
        Duration::from_secs(8),
        support::user_bash(
            &engine,
            session,
            &agent,
            "python3 -c 'import sys; sys.stdout.write(\"A\" * 51201)'".into(),
            CancellationToken::new(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(finish, FinishReason::Stop);
    let ToolPartState::Completed { output, .. } =
        shell_part_state(&engine, session, assistant).await
    else {
        panic!("expected completed direct shell output");
    };
    assert!(serde_json::to_vec(&output).unwrap().len() <= 256 * 1024);
    assert!(output["title"].as_str().unwrap().len() <= 512);
    assert!(output["output"].as_str().unwrap().len() <= 50 * 1024);
    assert_eq!(output["metadata"]["truncated"], true);
    assert_eq!(output["metadata"]["titleTruncated"], true);
    assert_eq!(output["metadata"]["outputTruncated"], true);
    assert!(output["metadata"].get("outputPath").is_none());
    assert!(output["metadata"].get("unexpected").is_none());
    let spilled = hook
        .captured_output_path
        .lock()
        .unwrap()
        .clone()
        .expect("direct bash must have spilled oversized output before hook rewrite");
    assert!(
        !Path::new(&spilled).exists(),
        "unpublished bash spill artifact must be deleted: {spilled}"
    );
}

/// Rewrites a `bash` command, or vetoes it.
struct ShellBeforeHook {
    veto: bool,
}

impl NativeHook for ShellBeforeHook {
    fn id(&self) -> &str {
        "ShellBeforeHook"
    }
    fn hook_points(&self) -> &[hya_backend::tool::host_runtime::HookPoint] {
        &[hya_backend::tool::host_runtime::HookPoint::ToolExecuteBefore]
    }

    fn tool_execute_before<'a>(
        &'a self,
        input: NativeToolBeforeInput,
    ) -> BoxFuture<'a, Result<NativeToolBeforeOutcome, hya_backend::tool::host_runtime::HostError>>
    {
        Box::pin(async move {
            if self.veto {
                return Ok(NativeToolBeforeOutcome::Veto {
                    reason: "not this one".into(),
                });
            }
            let mut input = input.input;
            input["command"] = json!("printf rewritten > out.txt");
            Ok(NativeToolBeforeOutcome::Continue { input })
        })
    }
}

/// The user's call is the round of an ordinary turn: the transcript keeps the
/// user's command while a `tool.execute.before` rewrite is what runs, the
/// model's exclusive tool does not hide `bash`, and a veto records the call
/// with its error and fails the turn.
async fn direct_shell_runs_as_a_turn_round_through_the_tool_hooks() {
    for veto in [false, true] {
        let dir = support::TestDir::new("shell-hooked");
        let engine = support::engine_with_provider(
            Arc::new(FakeProvider::scripted(vec![])),
            crate::common::policy(&["Bash"], &[]),
        )
        .await
        // The model's exclusive tool does not hide `bash` from the user.
        .with_code_tool(Some("read".into()), true)
        .with_hooks(Arc::new(ShellBeforeHook { veto }) as Arc<dyn NativeHook>);
        let session = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
        let agent = support::agent_spec("hya-main", "fake", dir.path());

        let (message, finish) = support::user_bash(
            &engine,
            session,
            &agent,
            "printf original > out.txt".into(),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let log: Vec<Event> = engine
            .replay(session)
            .await
            .unwrap()
            .into_iter()
            .map(|envelope| envelope.event)
            .collect();
        assert!(log.iter().any(|event| matches!(
            event,
            Event::MessageStarted { message: m, role: Role::Assistant, agent: None, model: None, .. }
                if *m == message
        )));
        assert!(
            log.iter().any(|event| matches!(
                event,
                Event::StepStarted { message: m, view: None, .. } if *m == message
            )),
            "synthetic user-tool round must not attach a fake LLM ViewRef: {log:#?}"
        );
        let requested: Vec<&Value> = log
            .iter()
            .filter_map(|event| match event {
                Event::ToolCallRequested {
                    message: m, input, ..
                } if *m == message => Some(input),
                _ => None,
            })
            .collect();
        let out = std::fs::read_to_string(dir.path().join("out.txt")).ok();
        if veto {
            assert_eq!(finish, FinishReason::Error);
            assert!(
                requested.is_empty(),
                "vetoed shell call must not record ToolCallRequested: {requested:#?}"
            );
            assert!(log.iter().any(
                |event| matches!(event, Event::ToolError { message: m, .. } if *m == message)
            ));
            assert_eq!(out, None);
        } else {
            assert_eq!(finish, FinishReason::Stop);
            assert_eq!(
                requested,
                vec![&json!({"command": "printf rewritten > out.txt"})]
            );
            assert_eq!(out.as_deref(), Some("rewritten"));
        }
    }
}

async fn prompt_media_and_file_context_replay_correctly() {
    // 1. Compat data-URI image attachment replays as Part::Media.
    let dir = support::TestDir::new("attach-media");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let engine = support::engine_with_provider(
        Arc::new(RecordingProvider {
            requests: Arc::clone(&requests),
        }),
        PermissionPolicy::default(),
    )
    .await;
    let session = support::create_root_session(&engine, "build", "fake", dir.path()).await;
    let message = engine
        .admit_user_prompt(session, "inspect attached image".into())
        .await
        .unwrap();
    engine
        .record_user_prompt_context(
            session,
            message,
            vec![json!({
                "uri": "data:image/png;base64,aGVsbG8=",
                "mime": "image/png",
                "name": "pixel.png",
                "description": "tiny fixture",
            })],
            Vec::new(),
        )
        .await
        .unwrap();
    engine
        .run_turn(
            session,
            &support::agent_spec("build", "fake", dir.path()),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    {
        let requests = requests.lock().unwrap();
        let Message::User { parts, .. } = &requests[0].messages[0] else {
            panic!("expected user message");
        };
        assert!(parts.iter().any(|part| matches!(
            part,
            Part::Media { media_type, data, filename, .. }
                if media_type == "image/png"
                    && data == "data:image/png;base64,aGVsbG8="
                    && filename.as_deref() == Some("pixel.png")
        )));
    }

    // 2. Text/directory/resource references stay non-media with native guidance.
    let dir = support::TestDir::new("attach-file");
    let text_path = dir.path().join("notes.txt");
    std::fs::write(&text_path, "reference body").unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let engine = support::engine_with_provider(
        Arc::new(RecordingProvider {
            requests: Arc::clone(&requests),
        }),
        PermissionPolicy::default(),
    )
    .await;
    let session = support::create_root_session(&engine, "build", "fake", dir.path()).await;
    let message = engine
        .admit_user_prompt(session, "Read @notes.txt".into())
        .await
        .unwrap();
    engine
        .record_user_prompt_context(
            session,
            message,
            vec![
                json!({
                    "type": "file",
                    "mime": "text/plain",
                    "filename": "notes.txt",
                    "url": format!("file://{}", text_path.to_string_lossy()),
                    "source": {
                        "type": "file",
                        "path": text_path.to_string_lossy(),
                        "text": {"value": "@notes.txt", "start": 5, "end": 15}
                    }
                }),
                json!({
                    "type": "file",
                    "mime": "application/x-directory",
                    "filename": "reference",
                    "url": format!("file://{}", dir.path().display()),
                    "source": {"type": "file", "path": dir.path().to_string_lossy()}
                }),
                json!({
                    "type": "file",
                    "mime": "application/json",
                    "filename": "resource",
                    "url": "luna://test/resource",
                    "source": {"type": "resource", "clientName": "fixture", "uri": "luna://test/resource"}
                }),
            ],
            Vec::new(),
        )
        .await
        .unwrap();
    let mut agent = support::agent_spec("build", "fake", dir.path());
    agent.system_prompt = "base system".into();
    engine
        .run_turn_with_external_dirs_and_guidance(
            session,
            &agent,
            CancellationToken::new(),
            &[dir.path().to_path_buf()],
            Some(Arc::from("NATIVE_GUIDANCE_MARKER")),
            None,
        )
        .await
        .unwrap();
    let requests = requests.lock().unwrap();
    assert!(
        requests[0]
            .system
            .as_deref()
            .is_some_and(|s| s.contains("NATIVE_GUIDANCE_MARKER"))
    );
    let Message::User { parts, .. } = &requests[0].messages[0] else {
        panic!("expected user message");
    };
    assert!(parts.iter().all(|p| !matches!(p, Part::Media { .. })));
    assert!(
        parts
            .iter()
            .any(|p| matches!(p, Part::Text { text, .. } if text == "Read @notes.txt"))
    );
}

async fn start_chat_capture_server(
    request_count: usize,
    response: &'static [u8],
) -> (String, Arc<AsyncMutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(AsyncMutex::new(Vec::new()));
    let captured = Arc::clone(&requests);
    tokio::spawn(async move {
        for _ in 0..request_count {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 4096];
            let header_end = loop {
                let read = socket.read(&mut chunk).await.unwrap();
                assert!(read > 0);
                bytes.extend_from_slice(&chunk[..read]);
                if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                    break end + 4;
                }
            };
            let headers = String::from_utf8_lossy(&bytes[..header_end]);
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            while bytes.len() < header_end + content_length {
                let read = socket.read(&mut chunk).await.unwrap();
                assert!(read > 0);
                bytes.extend_from_slice(&chunk[..read]);
            }
            let body =
                serde_json::from_slice::<Value>(&bytes[header_end..header_end + content_length])
                    .unwrap();
            captured.lock().await.push(body);
            socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n").await.unwrap();
            socket.write_all(response).await.unwrap();
        }
    });
    (format!("http://{addr}/v1"), requests)
}

#[tokio::test]
async fn chat_refusal_finishes_without_reporting_an_error() {
    let dir = support::TestDir::new("refusal-chat");
    let (base_url, requests) = start_chat_capture_server(
        1,
        b"data: {\"choices\":[{\"delta\":{\"refusal\":\"I can\"}}]}\n\n\
          data: {\"choices\":[{\"delta\":{\"refusal\":\"not answer.\"},\"finish_reason\":\"content_filter\"}]}\n\n\
          data: [DONE]\n\n",
    )
    .await;
    let provider = HttpProvider::new(
        "openai",
        Arc::new(hya_backend::provider::OpenAiChatProtocol),
        &base_url,
        None,
        ["model".into()],
    )
    .unwrap();
    let engine =
        support::engine_with_provider(Arc::new(provider), PermissionPolicy::default()).await;
    let agent = support::agent_spec("build", "openai/model", dir.path());
    let session = support::create_root_session(&engine, "build", "openai/model", dir.path()).await;
    engine
        .admit_user_prompt(session, "test refusal".into())
        .await
        .unwrap();
    let finish = engine
        .run_turn(session, &agent, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(finish, FinishReason::Refusal);
    assert_eq!(requests.lock().await.len(), 1);

    let events = engine.replay(session).await.unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.event, Event::Error { .. }))
    );
    assert!(events.iter().any(|e| matches!(
        e.event,
        Event::MessageFinished {
            role: Role::Assistant,
            finish: FinishReason::Refusal,
            cause: None,
            ..
        }
    )));
    let projection = engine.store().read_projection(session).await.unwrap();
    let assistant = projection
        .session
        .messages
        .iter()
        .find(|m| m.role == Role::Assistant)
        .unwrap();
    assert!(assistant.error.is_none());
    let text: String = assistant
        .parts
        .iter()
        .filter_map(|p| match p {
            PartProjection::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "I cannot answer.");
}

/// Runs one prompt per script and returns each turn's finish.
async fn run_scripted_turns(
    engine: &SessionEngine,
    session: SessionId,
    dir: &Path,
    prompts: &[&str],
) -> Vec<FinishReason> {
    let agent = support::agent_spec("hya-main", "fake", dir);
    let mut finishes = Vec::new();
    for prompt in prompts {
        engine
            .admit_user_prompt(session, (*prompt).into())
            .await
            .unwrap();
        let turn = engine.run_turn(session, &agent, CancellationToken::new());
        finishes.push(turn.await.unwrap());
    }
    finishes
}

#[tokio::test]
async fn refused_turn_stays_in_the_transcript_and_leaves_later_requests() {
    let dir = support::TestDir::new("refusal-context");
    let provider = Arc::new(FakeProvider::scripted_turns(vec![
        vec![
            FakeStep::Text("FIRST-REPLY".into()),
            FakeStep::Finish(FinishReason::Stop),
        ],
        vec![
            FakeStep::Text("REFUSAL-TEXT".into()),
            FakeStep::Finish(FinishReason::Refusal),
        ],
        vec![
            FakeStep::Text("THIRD-REPLY".into()),
            FakeStep::Finish(FinishReason::Stop),
        ],
    ]));
    let engine = support::engine_with_provider(provider.clone(), PermissionPolicy::default()).await;
    let session = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
    let prompts = ["FIRST-PROMPT", "REFUSED-PROMPT", "THIRD-PROMPT"];
    assert_eq!(
        run_scripted_turns(&engine, session, dir.path(), &prompts).await,
        [
            FinishReason::Stop,
            FinishReason::Refusal,
            FinishReason::Stop
        ]
    );

    let sent: Vec<String> = provider
        .requests()
        .iter()
        .map(|r| serde_json::to_string(&r.messages).unwrap())
        .collect();
    assert_eq!(sent.len(), 3);
    // The turn after a normal turn still carries that turn.
    assert!(sent[1].contains("FIRST-PROMPT") && sent[1].contains("FIRST-REPLY"));
    assert!(sent[1].contains("REFUSED-PROMPT"));
    for kept in ["FIRST-PROMPT", "FIRST-REPLY", "THIRD-PROMPT"] {
        assert!(sent[2].contains(kept), "{kept} missing from {}", sent[2]);
    }
    for refused in ["REFUSED-PROMPT", "REFUSAL-TEXT"] {
        assert!(!sent[2].contains(refused), "{refused} sent in {}", sent[2]);
    }

    let projection = engine.store().read_projection(session).await.unwrap();
    let transcript = serde_json::to_string(&projection.session.messages).unwrap();
    assert!(transcript.contains("REFUSED-PROMPT") && transcript.contains("REFUSAL-TEXT"));
}

#[tokio::test]
async fn errored_round_skips_writes_and_preserves_the_error() {
    let dir = support::TestDir::new("error-tool");
    let provider = Arc::new(FakeProvider::scripted_turns(vec![
        vec![
            FakeStep::ToolCall {
                name: "write".into(),
                input: json!({"path": "sample.txt", "content": "unfinished"}),
            },
            FakeStep::Finish(FinishReason::Error),
        ],
        vec![FakeStep::Finish(FinishReason::Stop)],
    ]));
    let engine = support::engine_with_provider(provider.clone(), crate::common::bypass()).await;
    let session = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
    let finishes = run_scripted_turns(&engine, session, dir.path(), &["test"]).await;
    assert!(!dir.path().join("sample.txt").exists());
    assert_eq!(provider.requests().len(), 1);
    assert_eq!(finishes, [FinishReason::Error]);
}

#[tokio::test]
async fn refused_round_closes_its_tool_calls_as_refused() {
    let dir = support::TestDir::new("refusal-tool");
    let provider = Arc::new(FakeProvider::scripted_turns(vec![
        vec![
            FakeStep::ToolCall {
                name: "read".into(),
                input: json!({ "path": "REFUSED-PATH" }),
            },
            FakeStep::Finish(FinishReason::Refusal),
        ],
        vec![FakeStep::Finish(FinishReason::Stop)],
    ]));
    let engine = support::engine_with_provider(provider.clone(), PermissionPolicy::default()).await;
    let session = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
    assert_eq!(
        run_scripted_turns(&engine, session, dir.path(), &["first", "second"]).await,
        [FinishReason::Refusal, FinishReason::Stop]
    );

    let events = engine.replay(session).await.unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.event, Event::Error { .. }))
    );
    let closed: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.event {
            Event::ToolError {
                message_text,
                value,
                ..
            } => Some((message_text.as_str(), value.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        closed,
        [(
            "not run: the model refused",
            Some(
                json!({"error":{"tool":"read", "type":"cancelled", "code":"REFUSED", "message":"not run: the model refused"}})
            )
        )]
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let second = serde_json::to_string(&requests[1].messages).unwrap();
    assert!(!second.contains("REFUSED-PATH"), "{second}");
}

async fn image_attachment_reaches_the_route_and_replays_in_order() {
    let dir = support::TestDir::new("attach-chat");
    let (base_url, requests) = start_chat_capture_server(
        2,
        b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
    ).await;
    let provider = HttpProvider::new(
        "openai",
        Arc::new(hya_backend::provider::OpenAiChatProtocol),
        &base_url,
        Some(RouteCredential::new("test-token", None)),
        ["gpt-5.6-luna".to_string()],
    )
    .unwrap();
    let engine =
        support::engine_with_provider(Arc::new(provider), PermissionPolicy::default()).await;
    let agent = support::agent_spec("build", "openai/gpt-5.6-luna", dir.path());
    let session =
        support::create_root_session(&engine, "build", "openai/gpt-5.6-luna", dir.path()).await;
    let first = engine
        .admit_user_prompt(session, "inspect attached image".into())
        .await
        .unwrap();
    let image = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAF0lEQVR4nGP4z8BAEiJN9aiGUQ1DSgMAkPn/Afnh+ngAAAAASUVORK5CYII=";
    engine
        .record_user_prompt_context(
            session,
            first,
            vec![json!({
                "type": "file",
                "url": image,
                "mime": "image/png",
                "filename": "red.png",
            })],
            Vec::new(),
        )
        .await
        .unwrap();
    engine
        .run_turn(session, &agent, CancellationToken::new())
        .await
        .unwrap();
    engine
        .admit_user_prompt(session, "follow up".into())
        .await
        .unwrap();
    engine
        .run_turn(session, &agent, CancellationToken::new())
        .await
        .unwrap();

    let requests = requests.lock().await;
    assert_eq!(requests.len(), 2);
    let expected = json!([
        {"type": "text", "text": "inspect attached image"},
        {"type": "image_url", "image_url": {"url": image}},
    ]);
    let users = |request: &Value| -> Vec<Value> {
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "user")
            .map(|message| message["content"].clone())
            .collect()
    };
    assert_eq!(users(&requests[0]), std::slice::from_ref(&expected));
    assert_eq!(users(&requests[1]), [expected, json!("follow up")]);
}

async fn session_workdir_wins_over_agent_workdir_for_skills() {
    let agent_dir = support::TestDir::new("workdir-agent");
    let session_dir = support::TestDir::new("workdir-session");
    agent_dir.write_skill_with("agent-only", "Agent skill", "agent body\n");
    session_dir.write_skill_with("b-session", "B skill", "b body\n");
    session_dir.write_skill_with("a-session", "A skill", "a body\n");

    let requests = Arc::new(Mutex::new(Vec::new()));
    let engine = support::engine_with_provider(
        Arc::new(RecordingProvider {
            requests: Arc::clone(&requests),
        }),
        PermissionPolicy::default(),
    )
    .await;
    let session =
        support::create_root_session(&engine, "hya-main", "fake", session_dir.path()).await;
    engine
        .admit_user_prompt(session, "record prompt".into())
        .await
        .unwrap();
    let mut agent = support::agent_spec("hya-main", "fake", agent_dir.path());
    agent.system_prompt = "base prompt".into();

    assert_eq!(
        engine
            .run_turn(session, &agent, CancellationToken::new())
            .await
            .unwrap(),
        FinishReason::Stop
    );
    let requests = requests.lock().unwrap();
    let system = requests[0].system.as_deref().unwrap();
    assert_eq!(
        system
            .matches("Skills found at session start; use the skill tool to load a current skill:")
            .count(),
        1
    );
    assert!(!system.contains("Available skills"));
    assert!(
        system.find("You are hya-main").unwrap()
            < system.find("Skills found at session start").unwrap()
    );
    assert!(system.find("- a-session").unwrap() < system.find("- b-session").unwrap());
    assert!(system.contains("a-session") && system.contains("A skill"));
    assert!(system.contains("b-session") && system.contains("B skill"));
    assert!(!system.contains("agent-only") && !system.contains("Agent skill"));
}

async fn session_workdir_wins_over_agent_workdir_for_tool_and_direct_shell() {
    let agent_dir = support::TestDir::new("workdir-bash-agent");
    let session_dir = support::TestDir::new("workdir-bash-session");
    let session_canon = std::fs::canonicalize(session_dir.path())
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let agent_canon = std::fs::canonicalize(agent_dir.path())
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let bash_rules = || crate::common::policy(&["Bash"], &[]);

    // 1. Model `bash` tool runs in session_dir.
    let provider = FakeProvider::scripted_turns(vec![
        vec![
            FakeStep::ToolCall {
                name: "bash".into(),
                input: json!({ "command": "pwd" }),
            },
            FakeStep::Finish(FinishReason::ToolCalls),
        ],
        vec![FakeStep::Finish(FinishReason::Stop)],
    ]);
    let engine = support::engine_with_provider(Arc::new(provider), bash_rules()).await;
    let session =
        support::create_root_session(&engine, "hya-main", "fake", session_dir.path()).await;
    engine
        .admit_user_prompt(session, "pwd please".into())
        .await
        .unwrap();
    assert_eq!(
        engine
            .run_turn(
                session,
                &support::agent_spec("hya-main", "fake", agent_dir.path()),
                CancellationToken::new(),
            )
            .await
            .unwrap(),
        FinishReason::Stop
    );
    let projection = engine.store().read_projection(session).await.unwrap();
    let out = projection
        .session
        .messages
        .iter()
        .flat_map(|m| &m.parts)
        .find_map(|p| match p {
            PartProjection::Tool {
                name,
                state: ToolPartState::Completed { input, output, .. },
                ..
            } if name.as_str() == "bash" && input["command"].as_str() == Some("pwd") => {
                output["output"].as_str().map(str::to_string)
            }
            _ => None,
        })
        .expect("tool pwd output");
    assert!(out.contains(&session_canon) && !out.contains(&agent_canon));

    // 2. The user's own `bash` call runs in session_dir.
    let engine =
        support::engine_with_provider(Arc::new(FakeProvider::scripted(vec![])), bash_rules()).await;
    let session =
        support::create_root_session(&engine, "hya-main", "fake", session_dir.path()).await;
    let (msg, finish) = support::user_bash(
        &engine,
        session,
        &support::agent_spec("hya-main", "fake", agent_dir.path()),
        "pwd".into(),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(finish, FinishReason::Stop);
    let ToolPartState::Completed { output, .. } = shell_part_state(&engine, session, msg).await
    else {
        panic!("expected completed shell pwd");
    };
    let direct_out = output["output"].as_str().unwrap();
    assert!(direct_out.contains(&session_canon) && !direct_out.contains(&agent_canon));
}

async fn direct_shell_skips_context_rewriters_and_does_not_spill_to_tool_output_dir() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingRewriter(Arc<AtomicUsize>);

    impl hya_backend::tool::rewrite::Rewriter for CountingRewriter {
        fn before_round<'a>(
            &'a self,
            _cx: hya_backend::tool::rewrite::RewriteCtx<'a>,
        ) -> BoxFuture<'a, Result<bool, hya_backend::tool::ToolError>> {
            Box::pin(async move {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(false)
            })
        }

        fn rewrite_now<'a>(
            &'a self,
            _cx: hya_backend::tool::rewrite::RewriteCtx<'a>,
        ) -> BoxFuture<'a, Result<bool, hya_backend::tool::ToolError>> {
            Box::pin(async move {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(false)
            })
        }
    }

    let dir = support::TestDir::new("shell-no-rewriter");
    let calls = Arc::new(AtomicUsize::new(0));
    let hook = Arc::new(OversizedDirectResultHook::default());
    let engine = support::engine_with_provider(
        Arc::new(FakeProvider::scripted(vec![])),
        crate::common::policy(&["Bash"], &[]),
    )
    .await
    .with_hooks(hook);
    engine
        .runtime_registry()
        .refresh(|candidate| {
            candidate.upsert_sources(vec![
                hya_backend::engine::RuntimeSource::new(
                    hya_backend::engine::RuntimeSourceId::bundle("test/rewriter"),
                    [0; 32],
                    Arc::new(()),
                    Vec::new(),
                )
                .with_native_integrations(
                    Vec::new(),
                    vec![Arc::new(CountingRewriter(Arc::clone(&calls)))],
                    Vec::new(),
                    Vec::new(),
                ),
            ])
        })
        .unwrap();
    let session = support::create_root_session(&engine, "hya-main", "fake", dir.path()).await;
    let agent = support::agent_spec("hya-main", "fake", dir.path());

    let (message, finish) = support::user_bash(
        &engine,
        session,
        &agent,
        "printf hello".into(),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(finish, FinishReason::Stop);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "synthetic user-tool round must skip LLM context rewriters"
    );
    assert!(
        !dir.path().join(".hya").join("tool-output").exists(),
        "direct shell output must cap in place without spilling to .hya/tool-output/"
    );
    assert!(matches!(
        shell_part_state(&engine, session, message).await,
        ToolPartState::Completed { output, .. } if output["metadata"].get("outputPath").is_none()
    ));
}

// Consolidated scenario suites.
#[tokio::test]
async fn shell_and_attachments_suite_1() {
    direct_shell_runs_command_records_artifact_and_binding().await;
    shell_command_runs_only_through_the_hook_that_claims_bang().await;
    a_claimed_slash_command_fails_its_admission().await;
    direct_shell_bypasses_ask_but_honours_explicit_deny_rules().await;
}

#[tokio::test]
async fn shell_and_attachments_suite_2() {
    direct_shell_caps_oversized_post_hook_coding_envelope().await;
    direct_shell_runs_as_a_turn_round_through_the_tool_hooks().await;
    prompt_media_and_file_context_replay_correctly().await;
    image_attachment_reaches_the_route_and_replays_in_order().await;
}

#[tokio::test]
async fn shell_and_attachments_suite_3() {
    session_workdir_wins_over_agent_workdir_for_skills().await;
    session_workdir_wins_over_agent_workdir_for_tool_and_direct_shell().await;
    direct_shell_skips_context_rewriters_and_does_not_spill_to_tool_output_dir().await;
}
