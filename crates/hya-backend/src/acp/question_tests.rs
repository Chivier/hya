#![allow(clippy::unwrap_used)]

use super::{Agent, Backend, endpoint};
use crate::engine::{EventBus, RuntimeRegistry, SessionEngine};
use crate::provider::ProviderRouter;
use crate::provider_test_support::{FakeProvider, FakeStep};
use crate::server::{AppState, router};
use crate::store::SessionStore;
use crate::tool::{
    InteractionPlane, PermissionModel, PermissionPlane, PermissionPolicy, QuestionAnswer,
    QuestionInfo, QuestionKind, QuestionPrompt, Tool, ToolCtx, ToolError, ToolPermission,
    ToolRegistry,
};
use agent_client_protocol::{Channel, ConnectTo, TransportFrame};
use futures::{StreamExt as _, future::BoxFuture};
use hya_native_v3_wire::domain::{FinishReason, ToolName, ToolSchema};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::net::TcpListener;

struct AskTool(Vec<QuestionPrompt>);

impl Tool for AskTool {
    fn name(&self) -> &str {
        "test_question"
    }

    fn schema(&self) -> ToolSchema {
        ToolSchema {
            name: ToolName::new(self.name()),
            description: "Ask test questions".into(),
            input_schema: json!({"type": "object"}),
            output_schema: None,
        }
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCtx,
        _: Value,
    ) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            let answers = ctx
                .interaction
                .ask_many(self.0.clone())
                .await
                .map_err(|error| ToolError::Other(error.to_string()))?;
            if answers.contains(&QuestionAnswer::Cancelled) {
                return Err(ToolError::Cancelled);
            }
            Ok(json!({"output": format!("{answers:?}")}))
        })
    }
}

fn send(editor: &Channel, frame: Value) {
    editor
        .tx
        .unbounded_send(TransportFrame::Single(
            serde_json::from_value(frame).unwrap(),
        ))
        .unwrap();
}

async fn receive(editor: &mut Channel) -> Value {
    match tokio::time::timeout(Duration::from_secs(10), editor.rx.next())
        .await
        .unwrap()
    {
        Some(TransportFrame::Single(frame)) => serde_json::to_value(frame).unwrap(),
        frame => panic!("expected an ACP frame, got {frame:?}"),
    }
}

async fn response(editor: &mut Channel, id: u64) -> Value {
    loop {
        let frame = receive(editor).await;
        if frame["method"] != "session/update" {
            assert_eq!(frame["id"], id, "{frame}");
            assert!(frame.get("result").is_some(), "{frame}");
            return frame["result"].clone();
        }
    }
}

async fn ask(
    questions: Vec<QuestionPrompt>,
    capabilities: Value,
    mut reply: impl FnMut(&Value) -> Value,
) -> (usize, Value) {
    let workdir = tempfile::tempdir().unwrap();
    let provider = FakeProvider::scripted(vec![
        FakeStep::ToolCall {
            name: "test_question".into(),
            input: json!({}),
        },
        FakeStep::Finish(FinishReason::ToolCalls),
    ]);
    let (interaction, rx) = InteractionPlane::new();
    let (permission, _) =
        PermissionPlane::new(PermissionPolicy::with_mode(PermissionModel::Bypass));
    let registry = ToolRegistry::default();
    registry.register_builtin(
        Arc::new(AskTool(questions)),
        ToolPermission::Tool,
        [],
        "hya/bare",
        None,
    );
    let runtime = RuntimeRegistry::new(registry, crate::app::builtin_agent_catalog().unwrap())
        .with_pure_skills(true);
    let engine = SessionEngine::new(
        SessionStore::connect_memory().await.unwrap(),
        Arc::new(ProviderRouter::new().with(Arc::new(provider))),
        Arc::new(runtime),
        permission,
        EventBus::default(),
    )
    .with_interaction(interaction)
    .with_pure_context(true);
    let state = AppState::builder(
        Arc::new(engine),
        Arc::new(crate::app::agent_base_with_model("fake/model", None)),
    )
    .with_scratch_root(workdir.path().join("scratch"))
    .with_question_requests(rx)
    .build();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend = Backend {
        url: format!("http://{}", listener.local_addr().unwrap()).into(),
        ..Default::default()
    };
    let app = router(state.clone());
    let stop = tokio_util::sync::CancellationToken::new();
    let server = tokio::spawn(
        axum::serve(listener, app)
            .with_graceful_shutdown(stop.clone().cancelled_owned())
            .into_future(),
    );
    let stop_guard = stop.drop_guard();
    let agent = Arc::new(Agent {
        backend: Arc::new(backend),
        ..Default::default()
    });
    let (mut editor, adapter) = Channel::duplex();
    let task = tokio::spawn(endpoint(&agent).connect_to(adapter));

    send(
        &editor,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": 1, "clientCapabilities": capabilities}}),
    );
    response(&mut editor, 1).await;
    send(
        &editor,
        json!({"jsonrpc": "2.0", "id": 2, "method": "session/new",
        "params": {"cwd": workdir.path(), "mcpServers": []}}),
    );
    let session = response(&mut editor, 2).await["sessionId"].clone();
    send(
        &editor,
        json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": session, "prompt": [{"type": "text", "text": "Ask the questions"}]}}),
    );

    let mut requests = 0;
    let mut outcome = Value::Null;
    loop {
        let frame = receive(&mut editor).await;
        if frame["method"] == "session/update" {
            let update = &frame["params"]["update"];
            if matches!(update["status"].as_str(), Some("completed" | "failed")) {
                outcome = update.clone();
            }
        } else if frame.get("method").is_some() {
            requests += 1;
            let result = reply(&frame);
            send(
                &editor,
                json!({"jsonrpc": "2.0", "id": frame["id"], "result": result}),
            );
        } else {
            assert_eq!(frame["id"], 3, "{frame}");
            assert_eq!(frame["result"]["stopReason"], "end_turn", "{frame}");
            break;
        }
    }

    agent.shutdown.cancel();
    drop(editor);
    task.await.unwrap().unwrap();
    state.shutdown().await;
    drop(stop_guard);
    server.await.unwrap().unwrap();
    (requests, outcome)
}

fn select(title: &str, multiple: bool, custom: bool) -> QuestionPrompt {
    let kind = QuestionKind::Select {
        options: vec!["A".into(), "B".into()],
        allow_custom: custom,
    };
    let mut info = QuestionInfo::from_prompt_kind(title, &kind);
    info.multiple = multiple;
    info.options[0].description = "First option".into();
    QuestionPrompt::new(info, kind)
}

#[tokio::test]
async fn acp_question_batch_uses_one_form_with_custom_and_multi_select() {
    let note = QuestionKind::FreeText {
        default: Some("default note".into()),
    };
    let questions = vec![
        select("Pick one?", false, true),
        select("Pick several?", true, false),
        QuestionPrompt::new(QuestionInfo::from_prompt_kind("Note?", &note), note),
    ];
    let (requests, outcome) = ask(questions, json!({"elicitation": {"form": {}}}), |frame| {
        assert_eq!(frame["method"], "elicitation/create", "{frame}");
        let schema = &frame["params"]["requestedSchema"];
        let properties = &schema["properties"];
        assert_eq!(properties["q0"]["enum"], json!(["A", "B"]));
        assert!(
            properties["q0"]["description"]
                .as_str()
                .unwrap()
                .contains("A: First option")
        );
        assert_eq!(properties["q0_other"]["type"], "string");
        assert!(properties.get("q0_custom").is_none());
        assert_eq!(properties["q1"]["type"], "array");
        assert_eq!(properties["q1"]["items"]["enum"], json!(["A", "B"]));
        assert_eq!(properties["q2"]["default"], "default note");
        assert_eq!(schema["required"], json!(["q1"]));
        json!({"action": "accept", "content": {"q0": "B", "q0_other": "other", "q1": ["B", "A"]}})
    })
    .await;
    assert_eq!(requests, 1, "{outcome}");
    assert_eq!(outcome["status"], "completed", "{outcome}");
    assert_eq!(
        outcome["content"][0]["content"]["text"],
        r#"[FreeText("other"), SelectedMany([1, 0]), FreeText("default note")]"#
    );
}

#[tokio::test]
async fn acp_other_fields_pair_with_single_and_multi_select() {
    let questions = vec![select("One?", false, true), select("Many?", true, true)];
    let (requests, outcome) = ask(questions, json!({"elicitation": {"form": {}}}), |frame| {
        let schema = &frame["params"]["requestedSchema"];
        let properties = &schema["properties"];
        assert_eq!(properties.as_object().unwrap().len(), 4);
        assert_eq!(properties["q0_other"]["type"], "string");
        assert_eq!(properties["q1_other"]["type"], "string");
        assert!(schema["required"].as_array().is_none_or(Vec::is_empty));
        json!({"action": "accept", "content": {"q0_other": " X ", "q1_other": "Y"}})
    })
    .await;
    assert_eq!(requests, 1);
    assert_eq!(
        outcome["content"][0]["content"]["text"],
        r#"[FreeText("X"), FreeText("Y")]"#
    );
}

#[tokio::test]
async fn acp_question_batch_uses_sequential_choosers_or_cancels() {
    for cancel in [false, true] {
        let mut step = 0;
        let (requests, outcome) = ask(
            vec![
                select("First?", false, true),
                select("Second?", false, false),
            ],
            json!({}),
            |frame| {
                assert_eq!(frame["method"], "session/request_permission", "{frame}");
                let params = &frame["params"];
                assert_eq!(params["toolCall"]["title"], ["First?", "Second?"][step]);
                assert_eq!(
                    params["options"],
                    json!([
                        {"optionId": "opt_0", "name": "A", "kind": "allow_once"},
                        {"optionId": "opt_1", "name": "B", "kind": "allow_once"},
                        {"optionId": "cancel", "name": "Cancel", "kind": "reject_once"},
                    ])
                );
                let choice = if cancel {
                    "cancel"
                } else {
                    ["opt_1", "opt_0"][step]
                };
                step += 1;
                json!({"outcome": {"outcome": "selected", "optionId": choice}})
            },
        )
        .await;
        if cancel {
            assert_eq!(requests, 1, "{outcome}");
            assert_eq!(outcome["status"], "failed");
            assert_eq!(outcome["content"][0]["content"]["text"], "cancelled");
        } else {
            assert_eq!(requests, 2, "{outcome}");
            assert_eq!(outcome["status"], "completed", "{outcome}");
            assert_eq!(
                outcome["content"][0]["content"]["text"],
                "[Selected(1), Selected(0)]"
            );
        }
    }
}

#[tokio::test]
async fn acp_question_batch_reports_missing_form_capability() {
    let (requests, outcome) = ask(
        vec![
            select("First?", false, false),
            select("Pick several?", true, false),
        ],
        json!({}),
        |frame| panic!("unexpected client request: {frame}"),
    )
    .await;
    assert_eq!(requests, 0);
    assert_eq!(outcome["status"], "failed");
    assert_eq!(
        outcome["content"][0]["content"]["text"],
        "ACP client does not advertise `elicitation.form`, which is required to display free-text or multi-select questions"
    );
}

#[tokio::test]
async fn acp_form_deduplicates_multi_select_answers_in_selection_order() {
    let (requests, outcome) = ask(
        vec![select("Pick several?", true, false)],
        json!({"elicitation": {"form": {}}}),
        |_| json!({"action": "accept", "content": {"q0": ["B", "A", "B"]}}),
    )
    .await;
    assert_eq!(requests, 1);
    assert_eq!(outcome["status"], "completed", "{outcome}");
    assert_eq!(
        outcome["content"][0]["content"]["text"],
        "[SelectedMany([1, 0])]"
    );
}

#[tokio::test]
async fn acp_form_rejects_out_of_enum_answers_without_aborting_the_prompt() {
    for (multiple, custom, answer) in [
        (false, false, json!("unknown")),
        (true, false, json!(["B", "unknown"])),
        (true, true, json!(["unknown"])),
        (false, true, json!("unknown")),
    ] {
        let (requests, outcome) = ask(
            vec![select("Pick?", multiple, custom)],
            json!({"elicitation": {"form": {}}}),
            |_| json!({"action": "accept", "content": {"q0": answer}}),
        )
        .await;
        assert_eq!(requests, 1);
        assert_eq!(outcome["status"], "failed", "{outcome}");
        assert_eq!(outcome["content"][0]["content"]["text"], "cancelled");
    }
}

#[tokio::test]
async fn acp_large_form_keeps_questions_and_custom_fields_in_order() {
    let questions = (0..11)
        .map(|i| select(&format!("Question {i}?"), false, true))
        .collect();
    let (requests, outcome) = ask(questions, json!({"elicitation": {"form": {}}}), |frame| {
        let properties = frame["params"]["requestedSchema"]["properties"]
            .as_object()
            .unwrap();
        let actual: Vec<_> = properties
            .iter()
            .map(|(key, field)| (key.clone(), field["title"].as_str().unwrap().to_owned()))
            .collect();
        let expected: Vec<_> = (0..11)
            .flat_map(|i| {
                [
                    (format!("q{i:02}"), format!("Question {i}?")),
                    (
                        format!("q{i:02}_other"),
                        format!("Question {i}? (other / custom)"),
                    ),
                ]
            })
            .collect();
        assert_eq!(actual, expected);
        let mut content: serde_json::Map<_, _> =
            (0..11).map(|i| (format!("q{i:02}"), json!("A"))).collect();
        content.insert("q01_other".into(), json!("other"));
        content.insert("q10".into(), json!("B"));
        json!({"action": "accept", "content": content})
    })
    .await;
    assert_eq!(requests, 1);
    assert_eq!(outcome["status"], "completed", "{outcome}");
    let mut expected = vec![QuestionAnswer::Selected(0); 11];
    expected[1] = QuestionAnswer::FreeText("other".into());
    expected[10] = QuestionAnswer::Selected(1);
    assert_eq!(
        outcome["content"][0]["content"]["text"],
        format!("{expected:?}")
    );
}

#[tokio::test]
async fn acp_form_trims_custom_answers_and_ignores_blank_text() {
    for (content, status, text) in [
        (
            json!({"q0": "B", "q0_other": " \t "}),
            "completed",
            "[Selected(1)]",
        ),
        (json!({"q0_other": "   "}), "failed", "cancelled"),
        (
            json!({"q0": "B", "q0_custom": "  other  "}),
            "completed",
            r#"[FreeText("other")]"#,
        ),
    ] {
        let (requests, outcome) = ask(
            vec![select("Pick?", false, true)],
            json!({"elicitation": {"form": {}}}),
            |_| json!({"action": "accept", "content": content}),
        )
        .await;
        assert_eq!(requests, 1);
        assert_eq!(outcome["status"], status, "{outcome}");
        assert_eq!(outcome["content"][0]["content"]["text"], text);
    }
}
