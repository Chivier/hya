//! Tool-result image attachment on OpenAI Chat: attached only on the
//! immediately following request, gated by model vision capability, and
//! bounded to 2 MiB.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::provider::helpers::tool_images::{
    NOT_SHOWN, PNG, READ_TEXT, assert_images_follow_latest_tool_round, assert_not_sent_again,
    assert_tool_result_image_budget, continuing, read_image, text, tool,
};
use std::sync::Arc;

use axum::{Json, Router, http::header, routing::post};
use hya_backend::app::{config, provider_kinds::ProviderKinds};
use hya_backend::provider::{OpenAiChatProtocol, Protocol};
use hya_native_v3_wire::domain::{MessageId, ModelRef, SessionId};
use serde_json::{Value, json};

#[tokio::test]
async fn configured_models_replay_tool_result_images_unless_image_input_is_disabled() {
    crate::common::isolate!(
        configured_models_replay_tool_result_images_unless_image_input_is_disabled,
        Some("configured_tool_result_images")
    );
    let dir = crate::common::Scratch::new("tool-result-images").unwrap();
    let _lock = crate::app::support::env_lock().await;
    let mut env = crate::app::support::EnvVarGuard::new();
    env.set("HYA_CONFIG", dir.0.join("config.toml"));
    env.set("HYA_MODELS_CONFIG", dir.0.join("models.toml"));
    env.set("XDG_CACHE_HOME", dir.0.join("cache"));
    env.set("XDG_DATA_HOME", dir.0.join("data"));
    env.set("HYA_HOME", "");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = listener.local_addr().unwrap();
    let (sent, mut bodies) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(body): Json<Value>| {
            let sent = sent.clone();
            async move {
                sent.send(body).unwrap();
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    "data: [DONE]\n\n",
                )
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    std::fs::write(
        dir.0.join("models.toml"),
        format!(
            r#"schema_version = 1
[catalog]
models_dev = false
litellm = false
discover_local = false
[providers.image-fixture]
kind = "openai"
base_url = "http://{base}/v1"
api_key = "test"
models = [
    "unknown-input",
    {{ id = "image-input", modalities = {{ input = ["text", "image"] }} }},
    {{ id = "text-input", modalities = {{ input = ["text"] }} }},
]
"#
        ),
    )
    .unwrap();
    let router = config::resolve(
        config::parse().unwrap().unwrap(),
        &Arc::new(ProviderKinds::core()),
    )
    .await
    .unwrap()
    .router;

    for (id, expected) in [
        ("unknown-input", None),
        ("image-input", Some(true)),
        ("text-input", Some(false)),
    ] {
        let mut request = continuing(vec![vec![read_image()]]);
        request.model = ModelRef::new(format!("image-fixture/{id}"));
        let route = router.route(&request.model).unwrap();
        assert_eq!(route.capabilities().image_input, expected, "{id}");
        let sends_images = expected != Some(false);
        assert_eq!(route.sends_tool_images(), sends_images, "{id}");
        let _stream = router
            .stream(request, SessionId::new(), MessageId::new())
            .await
            .unwrap();
        let body = bodies.try_recv().unwrap();
        let messages = body["messages"].as_array().unwrap();
        if sends_images {
            assert_eq!(messages[3]["content"][1]["type"], "image_url", "{id}");
            assert_eq!(messages[3]["content"][1]["image_url"]["url"], PNG, "{id}");
        } else {
            assert_eq!(messages.len(), 3, "{body}");
            assert!(messages[2]["content"].as_str().unwrap().contains(NOT_SHOWN));
        }
    }
    server.abort();
}

#[test]
fn chat_attaches_tool_result_images_on_first_round_only_and_gates_non_vision_models() {
    let read = read_image();
    let first = continuing(vec![vec![read.clone()]]);
    let second = continuing(vec![
        vec![read],
        vec![
            text("A chess board."),
            tool("bash", json!({"output": "ok"})),
        ],
    ]);

    // OpenAI Chat: follow-up user message after tool messages.
    let chat = OpenAiChatProtocol
        .encode_for_model(&first, None, true)
        .unwrap();
    let msgs = chat["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 4);
    assert_eq!(msgs[2]["role"], "tool");
    assert_eq!(msgs[2]["content"], READ_TEXT);
    let call = msgs[1]["tool_calls"][0]["id"].as_str().unwrap();
    assert_eq!(
        msgs[3],
        json!({"role": "user", "content": [
            {"type": "text", "text": format!("Image from the result of tool call {call}:")},
            {"type": "image_url", "image_url": {"url": PNG}},
        ]})
    );
    assert_not_sent_again(
        &OpenAiChatProtocol
            .encode_for_model(&second, None, true)
            .unwrap(),
    );

    // Without image input (`false` or `encode()`): text only with NOT_SHOWN notice.
    let chat_no = OpenAiChatProtocol
        .encode_for_model(&first, None, false)
        .unwrap();
    assert_eq!(chat_no["messages"].as_array().unwrap().len(), 3);
    let s = chat_no["messages"][2]["content"].as_str().unwrap();
    assert!(s.starts_with(READ_TEXT) && s.contains(NOT_SHOWN), "{s}");
    assert_eq!(OpenAiChatProtocol.encode(&first).unwrap(), chat_no);
    assert_tool_result_image_budget(&OpenAiChatProtocol);
    assert_images_follow_latest_tool_round(&OpenAiChatProtocol);
}
