//! Cross-provider conformance of routing, decoding, encoding, reasoning replay,
//! media handling, and structured/invalid tool call contracts.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use crate::provider_test_support::{FakeProvider, FakeStep, request as req};
use async_trait::async_trait;
use futures::StreamExt;
use hya_backend::provider::{
    Capabilities, CompletionRequest, EventStream, OpenAiChatProtocol, Protocol, Provider,
    ProviderError, ProviderRouter, ReasoningEffort, preflight,
};
use hya_native_v3_wire::domain::{
    AgentName, Event, FinishReason, Message, MessageId, ModelRef, Part, PartId, Role, SessionId,
    TokenUsage, ToolCallId, ToolName, ToolPartState,
};
use serde_json::{Value, json};

fn summarize(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .map(|e| match e {
            Event::TextStart { .. } => "text_start".to_string(),
            Event::TextDelta { delta, .. } => format!("text_delta:{delta}"),
            Event::TextEnd { .. } => "text_end".to_string(),
            Event::ReasoningStart { .. } => "reasoning_start".to_string(),
            Event::ReasoningDelta { delta, .. } => format!("reasoning_delta:{delta}"),
            Event::ReasoningEnd { .. } => "reasoning_end".to_string(),
            Event::ToolInputStart { name, .. } => format!("tool_start:{name}"),
            Event::ToolInputDelta { .. } => "tool_input_delta".to_string(),
            Event::ToolCallRequested { name, input, .. } => format!("tool_call:{name}:{input}"),
            Event::MessageFinished { finish, .. } => format!("finish:{finish:?}"),
            other => format!("other:{other:?}"),
        })
        .collect()
}

fn decode_with(protocol: &dyn Protocol, lines: &[&str]) -> Vec<Event> {
    let mut decoder = protocol.decoder(SessionId::new(), MessageId::new(), None);
    let mut out = Vec::new();
    for line in lines {
        out.extend(decoder.push(line).unwrap());
    }
    out.extend(decoder.finish().unwrap());
    out
}

fn finished_tokens(events: &[Event]) -> Option<TokenUsage> {
    events.iter().find_map(|event| match event {
        Event::MessageFinished { tokens, .. } => *tokens,
        _ => None,
    })
}

fn assistant_tool_request(input: Value) -> CompletionRequest {
    CompletionRequest {
        messages: vec![
            Message::User {
                id: MessageId::new(),
                parts: vec![Part::Text {
                    id: PartId::new(),
                    text: "read it".to_string(),
                }],
            },
            Message::Assistant {
                id: MessageId::new(),
                agent: AgentName::new("build"),
                model: ModelRef::new("m"),
                parts: vec![
                    Part::Text {
                        id: PartId::new(),
                        text: "ok".to_string(),
                    },
                    Part::Tool {
                        id: PartId::new(),
                        call_id: ToolCallId::new(),
                        name: ToolName::new("read"),
                        state: ToolPartState::Completed {
                            input,
                            output: json!("hello"),
                            time_ms: 3,
                        },
                        provider_data: None,
                    },
                ],
                finish: None,
                tokens: None,
                last_round: None,
                last_step_start: None,
            },
        ],
        ..req("m")
    }
}

fn chat_reasoning(text: &str) -> Part {
    Part::Reasoning {
        id: PartId::new(),
        text: text.into(),
        provider_data: Some(json!({"type": "reasoning_content"})),
    }
}

fn requested_call(events: &[Event]) -> (Value, FinishReason) {
    let input = events
        .iter()
        .find_map(|event| match event {
            Event::ToolCallRequested { input, .. } => Some(input.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool call in {:?}", summarize(events)));
    let finish = events
        .iter()
        .find_map(|event| match event {
            Event::MessageFinished { finish, .. } => Some(*finish),
            _ => None,
        })
        .unwrap();
    (input, finish)
}

struct RecordingProvider {
    capabilities: Capabilities,
    recorded: Mutex<Option<CompletionRequest>>,
}

impl RecordingProvider {
    fn new(capabilities: Capabilities) -> Self {
        Self {
            capabilities,
            recorded: Mutex::new(None),
        }
    }
}

#[async_trait]
impl Provider for RecordingProvider {
    fn id(&self) -> &str {
        "recording"
    }

    fn capabilities(&self, _model: &ModelRef) -> Option<Capabilities> {
        Some(self.capabilities.clone())
    }

    async fn stream(
        &self,
        req: CompletionRequest,
        session: SessionId,
        message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        *self.recorded.lock().unwrap() = Some(req);
        Ok(Box::pin(futures::stream::iter(vec![Ok(
            crate::events::finished(session, message, Role::Assistant, FinishReason::Stop),
        )])))
    }
}

struct FailingProvider {
    calls: AtomicUsize,
    fail_after_stream_start: bool,
    retryable: bool,
}

#[async_trait]
impl Provider for FailingProvider {
    crate::doubles::provider!("failing", Capabilities::default());

    async fn stream(
        &self,
        _req: CompletionRequest,
        _session: SessionId,
        _message: MessageId,
    ) -> Result<EventStream, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let failure = if self.retryable {
            ProviderError::Transport("connection reset".to_string())
        } else {
            ProviderError::HttpStatus {
                status: 400,
                message: "invalid request".to_string(),
                retry_after: None,
            }
        };
        if self.fail_after_stream_start {
            Ok(Box::pin(futures::stream::iter([Err(failure)])))
        } else {
            Err(failure)
        }
    }
}

#[tokio::test]
async fn router_and_fake_provider_routing_capabilities_preflight_and_no_failover() {
    // 1. FakeProvider round-trips canonical events and materializes reasoning/tool/usage.
    let fake_router = ProviderRouter::new().with(Arc::new(FakeProvider::scripted(
        FakeStep::text_round("Hello world"),
    )));
    let events: Vec<Event> = fake_router
        .stream(req("fake"), SessionId::new(), MessageId::new())
        .await
        .unwrap()
        .map(Result::unwrap)
        .collect()
        .await;
    assert_eq!(
        summarize(&events),
        [
            "text_start",
            "text_delta:Hello world",
            "text_end",
            "finish:Stop"
        ]
    );

    let materialized = FakeProvider::materialize(
        &[
            FakeStep::Reasoning("think".to_string()),
            FakeStep::tool("read", json!({ "path": "a" })),
            FakeStep::Usage(TokenUsage {
                input: 1,
                output: 2,
                reasoning: 3,
                cache_read: 0,
                cache_write: 0,
                reasoning_unknown: false,
            }),
            FakeStep::Finish(FinishReason::Stop),
        ],
        SessionId::new(),
        MessageId::new(),
    );
    assert_eq!(
        summarize(&materialized),
        [
            "reasoning_start",
            "reasoning_delta:think",
            "reasoning_end",
            "tool_start:read",
            "tool_input_delta",
            "tool_call:read:{\"path\":\"a\"}",
            "finish:Stop",
        ]
    );
    assert_eq!(
        finished_tokens(&materialized),
        Some(TokenUsage {
            input: 1,
            output: 2,
            reasoning: 3,
            cache_read: 0,
            cache_write: 0,
            reasoning_unknown: false,
        })
    );

    // 2. Empty router returns UnknownModel.
    assert!(matches!(
        ProviderRouter::new()
            .stream(req("locally-unconfigured"), SessionId::new(), MessageId::new())
            .await,
        Err(ProviderError::UnknownModel(m)) if m == "locally-unconfigured"
    ));

    // 3. Router clears reasoning when provider lacks reasoning_request capability.
    let rec = Arc::new(RecordingProvider::new(Capabilities {
        reasoning_request: false,
        ..Capabilities::default()
    }));
    let mut with_reasoning = req("recording");
    with_reasoning.reasoning = Some(ReasoningEffort::High);
    let _ = ProviderRouter::new()
        .with(rec.clone())
        .stream(with_reasoning, SessionId::new(), MessageId::new())
        .await
        .unwrap();
    assert_eq!(
        rec.recorded.lock().unwrap().as_ref().unwrap().reasoning,
        None
    );

    // 4. Router never fails over (retryable pre-stream, non-retryable pre-stream, or in-stream).
    for (fail_after, retryable) in [(false, true), (false, false), (true, true)] {
        let primary = Arc::new(FailingProvider {
            calls: AtomicUsize::new(0),
            fail_after_stream_start: fail_after,
            retryable,
        });
        let backup = Arc::new(RecordingProvider::new(Capabilities::default()));
        let router = ProviderRouter::new()
            .with(primary.clone())
            .with(backup.clone());
        let res = router
            .stream(req("shared-model"), SessionId::new(), MessageId::new())
            .await;
        if fail_after {
            let events: Vec<_> = res.unwrap().collect().await;
            assert!(matches!(
                events.as_slice(),
                [Err(ProviderError::Transport(_))]
            ));
        } else if retryable {
            assert!(matches!(res, Err(ProviderError::Transport(_))));
        } else {
            assert!(matches!(
                res,
                Err(ProviderError::HttpStatus { status: 400, .. })
            ));
        }
        assert_eq!(primary.calls.load(Ordering::SeqCst), 1);
        assert!(backup.recorded.lock().unwrap().is_none());
    }

    // 5. Preflight rejects tools on incapable routes only when tools are present.
    let mut with_tools = req("m");
    with_tools
        .tools
        .push(crate::fixtures::object_tool("read", "read"));
    let incapable = Capabilities::default();
    let capable = Capabilities {
        streaming_tool_calls: true,
        ..Capabilities::default()
    };
    assert!(preflight(&incapable, &with_tools).is_err());
    assert!(preflight(&capable, &with_tools).is_ok());
    assert!(preflight(&incapable, &req("m")).is_ok());
}

#[test]
fn openai_chat_meets_the_canonical_decoding_contract() {
    crate::provider::helpers::assert_canonical_text_tool_usage(
        &OpenAiChatProtocol,
        &[
            r#"{"choices":[{"delta":{"content":"Hello "},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"content":"world"},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            "[DONE]",
        ],
        &[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read","arguments":"{\"path\":\"/tmp/a\"}"}}]},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ],
        &[
            r#"{"choices":[{"delta":{"content":"Hi"},"finish_reason":"stop"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":5},"completion_tokens_details":{"reasoning_tokens":2}}}"#,
            "[DONE]",
        ],
        TokenUsage {
            input: 6,
            output: 3,
            reasoning: 2,
            cache_read: 5,
            cache_write: 0,
            reasoning_unknown: false,
        },
    );

    // Canonical text shape agreement between OpenAI Chat and Fake.
    let openai_text = decode_with(
        &OpenAiChatProtocol,
        &[
            r#"{"choices":[{"delta":{"role":"assistant","content":""},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"content":"Hel"},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"content":"lo"},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            "[DONE]",
        ],
    );
    assert_eq!(
        summarize(&openai_text),
        [
            "text_start",
            "text_delta:Hel",
            "text_delta:lo",
            "text_end",
            "finish:Stop"
        ]
    );

    let openai_hw = decode_with(
        &OpenAiChatProtocol,
        &[
            r#"{"choices":[{"delta":{"content":"Hello world"},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
        ],
    );
    let fake_hw = FakeProvider::materialize(
        &[
            FakeStep::Text("Hello world".to_string()),
            FakeStep::Finish(FinishReason::Stop),
        ],
        SessionId::new(),
        MessageId::new(),
    );
    assert_eq!(summarize(&openai_hw), summarize(&fake_hw));

    // Streamed tool calls.
    let openai_tool = decode_with(
        &OpenAiChatProtocol,
        &[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read","arguments":""}}]},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\""}}]},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":":\"/tmp/a\"}"}}]},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ],
    );
    let expected_streamed_tool = [
        "tool_start:read",
        "tool_input_delta",
        "tool_input_delta",
        "tool_call:read:{\"path\":\"/tmp/a\"}",
        "finish:ToolCalls",
    ];
    assert_eq!(summarize(&openai_tool), expected_streamed_tool);

    // Usage normalization: cached/reasoning, unknown reasoning, underflow clamp.
    let openai_usage = decode_with(
        &OpenAiChatProtocol,
        &[
            r#"{"choices":[{"delta":{"content":"Hi"},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":5},"completion_tokens_details":{"reasoning_tokens":2}}}"#,
            "[DONE]",
        ],
    );
    assert_eq!(
        finished_tokens(&openai_usage),
        Some(TokenUsage {
            input: 6,
            output: 3,
            reasoning: 2,
            cache_read: 5,
            cache_write: 0,
            reasoning_unknown: false,
        })
    );

    let openai_unknown = decode_with(
        &OpenAiChatProtocol,
        &[
            r#"{"choices":[{"delta":{"content":"Hi"},"finish_reason":"stop"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":20,"completion_tokens":4,"prompt_tokens_details":{"cached_tokens":8,"cache_creation_tokens":2}}}"#,
            "[DONE]",
        ],
    );
    assert_eq!(
        finished_tokens(&openai_unknown),
        Some(TokenUsage {
            input: 10,
            output: 4,
            reasoning: 0,
            cache_read: 8,
            cache_write: 2,
            reasoning_unknown: true,
        })
    );

    let openai_underflow = decode_with(
        &OpenAiChatProtocol,
        &[
            r#"{"choices":[{"delta":{"content":"Hi"},"finish_reason":"stop"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":1,"prompt_tokens_details":{"cached_tokens":9},"completion_tokens_details":{"reasoning_tokens":0}}}"#,
            "[DONE]",
        ],
    );
    let clamped = finished_tokens(&openai_underflow).unwrap();
    assert_eq!((clamped.input, clamped.cache_read), (0, 9));
}

#[test]
fn openai_chat_merges_cumulative_usage_before_splitting_cached_input() {
    // A provider can report the inclusive prompt total and its cache breakdown
    // in different frames. Unknown fields exercise the permissive decoder.
    let totals = r#"{"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":3}}"#;
    let details = r#"{"choices":[],"usage":{"prompt_tokens_details":{"cached_tokens":64,"cache_creation_tokens":9},"completion_tokens_details":{"reasoning_tokens":1}}}"#;
    let full = r#"{"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":64,"cache_creation_tokens":9},"completion_tokens_details":{"reasoning_tokens":1}}}"#;
    let extra =
        r#"{"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":3,"vendor":true}}"#;
    let growing = r#"{"choices":[],"usage":{"prompt_tokens":80,"completion_tokens":2,"prompt_tokens_details":{"cached_tokens":12}}}"#;
    for (first, second) in [
        (totals, details),
        (details, totals),
        (totals, full),
        (full, totals),
        (full, full),
        (growing, full),
        (extra, full),
        (full, extra),
    ] {
        let events = decode_with(&OpenAiChatProtocol, &[first, second, "[DONE]"]);
        let usage = finished_tokens(&events).unwrap();
        assert_eq!(usage.prompt(), 100, "{first} then {second}");
        assert_eq!(
            (usage.input, usage.cache_read, usage.cache_write),
            (27, 64, 9)
        );
        assert_eq!((usage.output, usage.reasoning), (3, 1));
    }
}

#[test]
fn openai_chat_reasoning_content_decoding_replay_and_deepseek_empty_padding() {
    // 1. Decodes reasoning_content -> closes before text -> closes before tool_calls.
    let events = decode_with(
        &OpenAiChatProtocol,
        &[
            r#"{"choices":[{"delta":{"role":"assistant","reasoning_content":"Check "},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"reasoning_content":"the repo","content":"I'll look."},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read","arguments":"{\"path\":\"a\"}"}}]},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ],
    );
    assert_eq!(
        summarize(&events),
        [
            "reasoning_start",
            "reasoning_delta:Check ",
            "reasoning_delta:the repo",
            "reasoning_end",
            "text_start",
            "text_delta:I'll look.",
            "text_end",
            "tool_start:read",
            "tool_input_delta",
            "tool_call:read:{\"path\":\"a\"}",
            "finish:ToolCalls",
        ]
    );
    let provider_data = events.iter().find_map(|e| match e {
        Event::ReasoningEnd { provider_data, .. } => provider_data.clone(),
        _ => None,
    });
    assert_eq!(provider_data, Some(json!({"type": "reasoning_content"})));

    // 2. Replays streamed reasoning_content, joins multiple parts with \n\n, and pads earlier turns.
    let mut multi = assistant_tool_request(json!({"path": "a"}));
    let earlier = multi.messages[1].clone();
    multi.messages.insert(1, earlier);
    multi.messages.insert(
        2,
        Message::User {
            id: MessageId::new(),
            parts: vec![Part::Text {
                id: PartId::new(),
                text: "again".into(),
            }],
        },
    );
    if let Message::Assistant { parts, .. } = &mut multi.messages[3] {
        parts.splice(
            0..0,
            [
                chat_reasoning("first thought"),
                chat_reasoning(""),
                chat_reasoning("next thought"),
            ],
        );
        parts.push(chat_reasoning("wrap"));
        parts.push(Part::Text {
            id: PartId::new(),
            text: "done".into(),
        });
    }
    let body = OpenAiChatProtocol.encode(&multi).unwrap();
    let msgs = body["messages"].as_array().unwrap();
    let roles: Vec<_> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(
        roles,
        [
            "user",
            "assistant",
            "tool",
            "user",
            "assistant",
            "tool",
            "assistant"
        ]
    );
    assert_eq!(msgs[1]["reasoning_content"], "");
    assert_eq!(
        msgs[4]["reasoning_content"],
        "first thought\n\nnext thought"
    );
    assert_eq!(msgs[4]["content"], "ok");
    assert_eq!(msgs[4]["tool_calls"][0]["function"]["name"], "read");
    assert_eq!(msgs[6]["reasoning_content"], "wrap");
    assert_eq!(msgs[6]["content"], "done");

    // 3. DeepSeek and other models known to take the field replay empty reasoning_content from turn 1
    //    even before any turn emits reasoning tokens, preventing mid-session retroactive rewrites.
    let mut deepseek = assistant_tool_request(json!({"command": "pwd"}));
    deepseek.model = ModelRef::new("deepseek-flash");
    let ds_body = OpenAiChatProtocol.encode(&deepseek).unwrap();
    assert_eq!(ds_body["messages"][1]["reasoning_content"], "");

    for model_id in [
        "deepseek/deepseek-v4.1-flash-1017@preset/dpsk-pin",
        "glm-5.3",
        "glm-5.3-flash",
        "moonshotai/kimi-k3",
    ] {
        let mut turn2 = assistant_tool_request(json!({"command": "pwd"}));
        turn2.model = ModelRef::new(model_id);
        turn2.reasoning = Some(ReasoningEffort::Max);
        if let Message::Assistant { model, .. } = &mut turn2.messages[1] {
            *model = ModelRef::new(format!("harbor/{model_id}"));
        }
        let turn2_body = OpenAiChatProtocol.encode(&turn2).unwrap();
        assert_eq!(
            turn2_body["messages"][1]["reasoning_content"], "",
            "turn 2 rt=0 should carry empty reasoning_content for {model_id}"
        );
        assert_eq!(turn2_body["messages"][1]["content"], "ok");

        let mut turn3 = turn2.clone();
        let mut step2 = turn2.messages[1].clone();
        if let Message::Assistant { parts, .. } = &mut step2 {
            parts.insert(0, chat_reasoning("now thinking"));
        }
        turn3.messages.push(step2);
        let turn3_body = OpenAiChatProtocol.encode(&turn3).unwrap();
        assert_eq!(
            turn2_body["messages"][1], turn3_body["messages"][1],
            "turn 1 assistant wire representation must stay byte-identical on turn 3 for {model_id}"
        );
    }

    // Official OpenAI proprietary models on Chat Completions still omit reasoning_content.
    let mut oai_proprietary = assistant_tool_request(json!({"command": "pwd"}));
    oai_proprietary.model = ModelRef::new("openai/gpt-5");
    oai_proprietary.reasoning = Some(ReasoningEffort::High);
    assert!(
        OpenAiChatProtocol.encode(&oai_proprietary).unwrap()["messages"][1]
            .get("reasoning_content")
            .is_none()
    );

    // 4. Reasoning-only assistant survives.
    let mut only_r = assistant_tool_request(json!({"path": "a"}));
    only_r.model = ModelRef::new("kimi-thinking");
    if let Message::Assistant { parts, .. } = &mut only_r.messages[1] {
        *parts = vec![chat_reasoning("thinking")];
    }
    let only_body = OpenAiChatProtocol.encode(&only_r).unwrap();
    assert_eq!(only_body["messages"][1]["reasoning_content"], "thinking");
    assert_eq!(only_body["messages"][1]["content"], "");

    // 5. Foreign protocol reasoning (Anthropic thinking) is not resent as reasoning_content.
    let mut foreign = assistant_tool_request(json!({"path": "a"}));
    if let Message::Assistant { parts, .. } = &mut foreign.messages[1] {
        parts.insert(
            0,
            Part::Reasoning {
                id: PartId::new(),
                text: "think".into(),
                provider_data: Some(json!({"type": "thinking", "signature": "sig"})),
            },
        );
    }
    assert!(
        OpenAiChatProtocol.encode(&foreign).unwrap()["messages"][1]
            .get("reasoning_content")
            .is_none()
    );

    // OpenAI Chat captures upstream `id` and `extra_content.google.thought_signature`.
    let chat_events = decode_with(
        &OpenAiChatProtocol,
        &[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_chat_1","extra_content":{"google":{"thought_signature":"sig_xyz"}},"function":{"name":"read","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ],
    );
    let (chat_call, chat_data) = chat_events
        .iter()
        .find_map(|e| match e {
            Event::ToolCallRequested {
                call,
                provider_data,
                ..
            } => Some((*call, provider_data.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        chat_data,
        Some(json!({"call_id": "call_chat_1", "google_thought_signature": "sig_xyz"}))
    );

    let mut chat_req = assistant_tool_request(json!({}));
    chat_req.model = ModelRef::new("google/gemini-2.5-pro");
    if let Message::Assistant { model, parts, .. } = &mut chat_req.messages[1] {
        *model = ModelRef::new("gemini-2.5-pro");
        if let Part::Tool {
            call_id,
            provider_data,
            ..
        } = &mut parts[1]
        {
            *call_id = chat_call;
            *provider_data = chat_data.clone();
        }
    }
    let chat_same = OpenAiChatProtocol.encode(&chat_req).unwrap();
    assert_eq!(
        chat_same["messages"][1]["tool_calls"][0]["id"],
        "call_chat_1"
    );
    assert_eq!(
        chat_same["messages"][1]["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
        "sig_xyz"
    );
    assert_eq!(chat_same["messages"][2]["tool_call_id"], "call_chat_1");

    chat_req.model = ModelRef::new("openai/gpt-5");
    let chat_cross = OpenAiChatProtocol.encode(&chat_req).unwrap();
    assert_eq!(
        chat_cross["messages"][1]["tool_calls"][0]["id"],
        chat_call.to_string()
    );
    assert!(
        chat_cross["messages"][1]["tool_calls"][0]
            .get("extra_content")
            .is_none()
    );

    for (model, effort, expected) in [
        ("moonshotai/Kimi-K3", ReasoningEffort::Max, "max"),
        ("kimi-k3", ReasoningEffort::XHigh, "xhigh"),
        ("moonshotai/Kimi-K3", ReasoningEffort::High, "high"),
        ("gpt-5.5", ReasoningEffort::Max, "max"),
    ] {
        let mut request = req(model);
        request.reasoning = Some(effort);
        assert_eq!(
            OpenAiChatProtocol.encode(&request).unwrap()["reasoning_effort"],
            expected,
            "{model}"
        );
    }

    for unsupported in [ReasoningEffort::Ultra, ReasoningEffort::Persistent] {
        let mut request = req("gpt-5.5");
        request.reasoning = Some(unsupported);
        let err = OpenAiChatProtocol.encode(&request).unwrap_err();
        assert!(
            matches!(
                &err,
                ProviderError::Incompatible(msg)
                    if msg.contains("OpenAI Chat Completions does not support")
                        && msg.contains(unsupported.as_str())
            ),
            "expected Incompatible for {unsupported:?}, got {err:?}"
        );
    }
}

#[test]
fn encoders_emit_reasoning_null_tool_inputs_and_structured_tool_errors() {
    // 1. Reasoning emitted only when set.
    let mut r = req("m");
    r.reasoning = Some(ReasoningEffort::High);
    assert_eq!(
        OpenAiChatProtocol.encode(&r).unwrap()["reasoning_effort"],
        "high"
    );
    r.reasoning = None;
    assert!(
        OpenAiChatProtocol
            .encode(&r)
            .unwrap()
            .get("reasoning_effort")
            .is_none()
    );

    // 2. Tool call & result encoding + Null tool input normalized to {}.
    let oai = OpenAiChatProtocol
        .encode(&assistant_tool_request(json!({"path": "a"})))
        .unwrap();
    let oai_msgs = oai["messages"].as_array().unwrap();
    assert_eq!(
        oai_msgs[1]["tool_calls"][0]["function"]["arguments"],
        "{\"path\":\"a\"}"
    );
    assert_eq!(
        oai_msgs[2]["tool_call_id"],
        oai_msgs[1]["tool_calls"][0]["id"]
    );
    assert_eq!(oai_msgs[2]["content"], "hello");

    assert_eq!(
        OpenAiChatProtocol
            .encode(&assistant_tool_request(Value::Null))
            .unwrap()["messages"][1]["tool_calls"][0]["function"]["arguments"],
        "{}"
    );

    // 3. Structured vs primitive tool errors.
    let err_req = |val: Value, msg: &str| CompletionRequest {
        messages: vec![Message::Assistant {
            id: MessageId::new(),
            agent: AgentName::new("build"),
            model: ModelRef::new("test-model"),
            parts: vec![Part::Tool {
                id: PartId::new(),
                call_id: ToolCallId::new(),
                name: ToolName::new("bash"),
                state: ToolPartState::Error {
                    input: json!({"command": "sleep 10"}),
                    message: msg.to_string(),
                    value: Some(val),
                },
                provider_data: None,
            }],
            finish: None,
            tokens: None,
            last_round: None,
            last_step_start: None,
        }],
        ..req("test-model")
    };
    let structured = json!({
        "error": {"type": "unknown", "message": "Tool execution interrupted"},
        "content": [],
        "structured": {},
    });
    assert_eq!(
        OpenAiChatProtocol
            .encode(&err_req(structured.clone(), "interrupted"))
            .unwrap()["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["content"],
        serde_json::to_string(&structured).unwrap()
    );
    assert_eq!(
        OpenAiChatProtocol
            .encode(&err_req(json!(503), "503"))
            .unwrap()["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["content"],
        "503"
    );
}

#[test]
fn image_content_encoding_and_unsupported_media_rejection() {
    let mut image_req = req("image-model");
    image_req.messages = vec![Message::User {
        id: MessageId::new(),
        parts: vec![
            Part::Text {
                id: PartId::new(),
                text: "inspect".to_string(),
            },
            Part::Media {
                id: PartId::new(),
                media_type: "image/png".to_string(),
                data: "data:image/png;base64,aGVsbG8=".to_string(),
                filename: Some("pixel.png".to_string()),
            },
        ],
    }];

    assert_eq!(
        OpenAiChatProtocol.encode(&image_req).unwrap()["messages"][0]["content"],
        json!([
            {"type": "text", "text": "inspect"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,aGVsbG8="}},
        ])
    );
    // Raw JPEG base64 starting with '/' is encoded as data URL without path rejection.
    let raw_jpeg = "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAgGBgcGBQgHBwcJCQgKDBQNDAsLDBkSEw8UHRofHh0a";
    let mut jpeg_req = image_req.clone();
    if let Message::User { parts, .. } = &mut jpeg_req.messages[0] {
        parts[1] = Part::Media {
            id: PartId::new(),
            media_type: "image/jpeg".to_string(),
            data: raw_jpeg.to_string(),
            filename: Some("pixel.jpg".to_string()),
        };
    }
    assert_eq!(
        OpenAiChatProtocol.encode(&jpeg_req).unwrap()["messages"][0]["content"][1]["image_url"]["url"],
        format!("data:image/jpeg;base64,{raw_jpeg}")
    );

    // Unsupported media type (audio/wav) fails closed.
    let mut audio_req = image_req;
    if let Message::User { parts, .. } = &mut audio_req.messages[0] {
        parts[1] = Part::Media {
            id: PartId::new(),
            media_type: "audio/wav".to_string(),
            data: "ZGF0YQ==".to_string(),
            filename: None,
        };
    }
    assert!(OpenAiChatProtocol.encode(&audio_req).is_err());
}

#[test]
fn decoders_record_invalid_tool_argument_json_and_replay_as_object() {
    const CUT_ARGS: &str = r#"{"command":"ec"#;
    const CUT_ERROR: &str = "EOF while parsing a string at line 1 column 14";
    const TRAILING_ARGS: &str = r#"{"ops":[]}}"#;
    const TRAILING_ERROR: &str = "trailing characters at line 1 column 11";

    let chat = |args: &str, finish: &str| {
        let args = serde_json::to_string(args).unwrap();
        decode_with(
            &OpenAiChatProtocol,
            &[
                &format!(
                    r#"{{"choices":[{{"delta":{{"tool_calls":[{{"index":0,"id":"call_1","function":{{"name":"bash","arguments":{args}}}}}]}},"finish_reason":null}}]}}"#
                ),
                &format!(r#"{{"choices":[{{"delta":{{}},"finish_reason":"{finish}"}}]}}"#),
                "[DONE]",
            ],
        )
    };
    for (label, events, err, finish) in [
        (
            "chat cut",
            chat(CUT_ARGS, "length"),
            CUT_ERROR,
            FinishReason::Length,
        ),
        (
            "chat trailing",
            chat(TRAILING_ARGS, "tool_calls"),
            TRAILING_ERROR,
            FinishReason::ToolCalls,
        ),
    ] {
        let (input, reported) = requested_call(&events);
        assert_eq!(
            hya_backend::provider::invalid_tool_arguments(&input),
            Some(err),
            "{label}"
        );
        assert_eq!(reported, finish, "{label}");
    }

    // An invalid-argument object replays as an object.
    let (input, _) = requested_call(&decode_with(
        &OpenAiChatProtocol,
        &[
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read","arguments":"{\"path\":"}}]},"finish_reason":"length"}]}"#,
        ],
    ));
    assert!(input.is_object());
    let mut request = assistant_tool_request(input.clone());
    if let Message::Assistant { parts, .. } = &mut request.messages[1]
        && let Part::Tool { state, .. } = &mut parts[1]
    {
        *state = ToolPartState::Error {
            input: input.clone(),
            message: "arguments are not valid JSON".to_string(),
            value: None,
        };
    }
    let as_obj = |v: &Value| serde_json::from_str::<Value>(v.as_str().unwrap()).unwrap();
    assert_eq!(
        as_obj(
            &OpenAiChatProtocol.encode(&request).unwrap()["messages"][1]["tool_calls"][0]["function"]
                ["arguments"]
        ),
        input
    );
}

#[test]
fn chat_compat_uses_declarative_wire_fields() {
    use hya_backend::provider::{MaxTokensField, ModelCompat, ReasoningField};

    let mut request = assistant_tool_request(json!({"command": "pwd"}));
    request.system = Some("instructions".into());
    request.max_output_tokens = Some(256);
    let body = OpenAiChatProtocol
        .encode_with_compat(
            &request,
            None,
            false,
            &ModelCompat {
                reasoning_field: Some(ReasoningField::Reasoning),
                require_reasoning_replay: Some(true),
                max_tokens_field: Some(MaxTokensField::MaxCompletionTokens),
                supports_stream_options: Some(false),
                supports_developer_role: Some(true),
                ..ModelCompat::default()
            },
        )
        .unwrap();
    assert_eq!(body["messages"][0]["role"], "developer");
    assert!(
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["role"] == "assistant" && row["reasoning"] == "")
    );
    assert_eq!(body["max_completion_tokens"], 256);
    assert!(body.get("max_tokens").is_none());
    assert!(body.get("stream_options").is_none());

    let events = decode_with(
        &OpenAiChatProtocol,
        &[
            r#"{"choices":[{"delta":{"reasoning_content":"plan\n\t\u263a","content":"say \"hi\"\\"}},{"delta":{"content":"ignore"},"finish_reason":"length"}]}"#,
            r#"{"choices":[{"delta":{"reasoning":"again\t"},"finish_reason":"tool_calls"}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_\u0031","function":{"name":"read","arguments":"{\n\t\"path\":"}},{"index":0,"function":{"arguments":"\"a\\\\b\u263a\"\n}"}}]}}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":5},"completion_tokens_details":{"reasoning_tokens":2}}}"#,
            "[DONE]",
        ],
    );
    assert_eq!(
        summarize(&events),
        [
            "reasoning_start",
            "reasoning_delta:plan\n\t☺",
            "reasoning_end",
            "text_start",
            "text_delta:say \"hi\"\\",
            "text_end",
            "reasoning_start",
            "reasoning_delta:again\t",
            "reasoning_end",
            "tool_start:read",
            "tool_input_delta",
            "tool_input_delta",
            "tool_call:read:{\"path\":\"a\\\\b☺\"}",
            "finish:ToolCalls",
        ]
    );
    let args: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::ToolInputDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(args, ["{\n\t\"path\":", "\"a\\\\b☺\"\n}"]);
    assert!(events.iter().any(|e| matches!(e, Event::ToolCallRequested {
        provider_data: Some(data), ..
    } if data["call_id"] == "call_1")));
    assert!(
        matches!(events.last(), Some(Event::MessageFinished { tokens: Some(tokens), .. })
        if *tokens == TokenUsage { input: 6, output: 3, reasoning: 2, cache_read: 5, cache_write: 0, reasoning_unknown: false })
    );
}

#[test]
fn openai_chat_decoder_streams_refusal_text() {
    // An unknown frame field forces the permissive JSON decoder.
    for extra in ["", r#", "extra":1"#] {
        let start = format!(
            r#"{{"choices":[{{"delta":{{"content":null,"refusal":"I can't "}}}}]{extra}}}"#
        );
        let end = format!(
            r#"{{"choices":[{{"delta":{{"refusal":"help with that."}},"finish_reason":"content_filter"}}]{extra}}}"#
        );
        let events = decode_with(&OpenAiChatProtocol, &[&start, &end, "[DONE]"]);
        assert_eq!(
            summarize(&events),
            [
                "text_start",
                "text_delta:I can't ",
                "text_delta:help with that.",
                "text_end",
                "finish:Refusal"
            ],
            "extra field: {extra:?}"
        );
    }
}

#[test]
fn openai_chat_decoder_permissive_shapes_eof_and_tool_call_routing() {
    use hya_backend::provider::{Decoder as _, OpenAiChatDecoder, ProviderError};

    // 1. Permissive frame shapes, malformed JSON errors, and RawValue wrapper handling.
    {
        let mut decoder = OpenAiChatDecoder::new(SessionId::new(), MessageId::new());
        for ignored in [
            r#"{"choices":[{"delta":{"reasoning_content":null,"reasoning":"ignored","content":42}}]}"#,
            r#"{"choices":[{"delta":{"reasoning_content":{},"reasoning":"ignored"}}]}"#,
            r#"{"choices":[{"delta":[null,null,"ignored",null]}]}"#,
            r#"{"choices":{"delta":{"content":"ignored"}}}"#,
        ] {
            assert!(decoder.push(ignored).unwrap().is_empty());
        }
        for malformed in [
            r#"{"choices":[{"delta":{"content":"ignored"}}],"extra":1e999}"#,
            r#"{"choices":[{"delta":{"content":"ignored"}}],"extra":"\uD800"}"#,
            r#"{"choices":[{"delta":{"content":"ignored"}}, {"unused": [1,]}]}"#,
            r#"{"choices":[{"delta":{"content":"unterminated"#,
        ] {
            let expected = serde_json::from_str::<serde_json::Value>(malformed).unwrap_err();
            let Err(ProviderError::Json(actual)) = decoder.push(malformed) else {
                panic!("expected a JSON error for {malformed}");
            };
            assert_eq!(actual.to_string(), expected.to_string());
        }
        let events = decoder
            .push(r#"{"choices":[{"delta":{"content":"first","content":"last"}}]}"#)
            .unwrap();
        assert_eq!(summarize(&events), ["text_start", "text_delta:last"]);

        let mut decoder = OpenAiChatDecoder::new(SessionId::new(), MessageId::new());
        let invalid = r#"{"choices":[{"delta":{"content":"discard"}},{"$serde_json::private::RawValue":"{"}]}"#;
        let expected = serde_json::from_str::<serde_json::Value>(invalid).unwrap_err();
        let Err(ProviderError::Json(actual)) = decoder.push(invalid) else {
            panic!("expected the legacy raw wrapper error");
        };
        assert_eq!(actual.to_string(), expected.to_string());

        let wrapped = r#"{"$serde_json::private::RawValue":"{\"choices\":[{\"delta\":{\"content\":\"wrapped\"}}]}"}"#;
        assert_eq!(
            summarize(&decoder.push(wrapped).unwrap()),
            ["text_start", "text_delta:wrapped"]
        );
    }

    // 2. EOF without terminal signal is interrupted; terminal signals and null usage on permissive frames decode cleanly.
    {
        let content = r#"{"choices":[{"delta":{"content":"partial"}}]}"#;
        let mut decoder = OpenAiChatDecoder::new(SessionId::new(), MessageId::new());
        decoder.push(content).unwrap();
        let result = decoder.finish();
        assert!(
            matches!(result, Err(ProviderError::StreamInterrupted(_))),
            "{result:?}"
        );
        for terminal in [
            "[DONE]",
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"stop"}],"extra":1}"#,
        ] {
            let events = decode_with(&OpenAiChatProtocol, &[content, terminal]);
            assert_eq!(
                summarize(&events),
                [
                    "text_start",
                    "text_delta:partial",
                    "text_end",
                    "finish:Stop"
                ]
            );
        }

        let events = decode_with(
            &OpenAiChatProtocol,
            &[
                r#"{"choices":[{"delta":{"content":"hi"}}],"usage":null,"prompt_filter_results":[]}"#,
                r#"{"choices":[{"delta":{},"finish_reason":"stop"}],"usage":null,"prompt_filter_results":[]}"#,
                r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":1500,"completion_tokens_details":{"reasoning_tokens":1200}}}"#,
                "[DONE]",
            ],
        );
        let tokens = finished_tokens(&events).unwrap();
        assert_eq!(tokens.reasoning, 1200);
        assert!(!tokens.reasoning_unknown);
    }

    // 3. Empty/omitted arguments, aborted tool calls, wire-index ordering, and reused-index ID routing.
    {
        let empty = r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"list_servers","arguments":""}}]}}]}"#;
        let omitted = r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"list_servers"}}]}}]}"#;
        let tool_calls = r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#;
        for call in [empty, omitted] {
            let events = decode_with(&OpenAiChatProtocol, &[call, tool_calls, "[DONE]"]);
            assert_eq!(
                summarize(&events),
                [
                    "tool_start:list_servers",
                    "tool_call:list_servers:{}",
                    "finish:ToolCalls"
                ]
            );
        }
        let length = r#"{"choices":[{"delta":{},"finish_reason":"length"}]}"#;
        let (input, finish) = requested_call(&decode_with(
            &OpenAiChatProtocol,
            &[empty, length, "[DONE]"],
        ));
        assert!(input.get("invalid_json_arguments").is_some(), "{input}");
        assert_eq!(finish, FinishReason::Length);

        let aborted_calls = r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"missing","function":{"name":"missing"}},{"index":1,"id":"empty","function":{"name":"empty","arguments":""}},{"index":2,"id":"complete","function":{"name":"complete","arguments":"{}"}}]}}]}"#;
        for (reason, expected) in [
            ("content_filter", FinishReason::Refusal),
            ("error", FinishReason::Error),
            ("length", FinishReason::Length),
        ] {
            for extra in ["", r#","extra":1"#] {
                let terminal = format!(r#"{{"choices":[{{"finish_reason":"{reason}"}}]{extra}}}"#);
                let events =
                    decode_with(&OpenAiChatProtocol, &[aborted_calls, &terminal, "[DONE]"]);
                let inputs: Vec<_> = events
                    .iter()
                    .filter_map(|event| match event {
                        Event::ToolCallRequested { input, .. } => Some(input),
                        _ => None,
                    })
                    .collect();
                assert_eq!(inputs.len(), 3);
                for input in &inputs[..2] {
                    assert!(
                        hya_backend::provider::invalid_tool_arguments(input).is_some(),
                        "{reason}: {input}"
                    );
                }
                assert_eq!(*inputs[2], json!({}));
                assert!(
                    matches!(events.last(), Some(Event::MessageFinished { finish, .. }) if *finish == expected),
                    "{reason}"
                );
            }
        }

        let ordered_calls = [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"first","function":{"name":"first","arguments":"{"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"zero","function":{"name":"zero","arguments":"{}"}},{"index":1,"id":"second","function":{"name":"second","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":2,"id":"first","function":{"arguments":"}"}}]}}]}"#,
            r#"{"choices":[{"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ];
        let requested: Vec<_> = summarize(&decode_with(&OpenAiChatProtocol, &ordered_calls))
            .into_iter()
            .filter(|event| event.starts_with("tool_call:"))
            .collect();
        assert_eq!(
            requested,
            [
                "tool_call:zero:{}",
                "tool_call:first:{}",
                "tool_call:second:{}"
            ]
        );

        fn call(index: &str, id: &str, function: &str) -> String {
            format!(
                r#"{{"choices":[{{"delta":{{"tool_calls":[{{{index}{id}"type":"function","function":{function}}}]}}}}]}}"#
            )
        }
        let run_reused = |frames: &[String]| {
            [false, true].map(|permissive| {
                let mut lines: Vec<String> = frames
                    .iter()
                    .map(|f| {
                        if permissive {
                            format!(r#"{},"x":1}}"#, &f[..f.len() - 1])
                        } else {
                            f.clone()
                        }
                    })
                    .collect();
                lines.extend([tool_calls.to_owned(), "[DONE]".to_owned()]);
                let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
                decode_with(&OpenAiChatProtocol, &lines)
                    .into_iter()
                    .filter_map(|e| match e {
                        Event::ToolCallRequested {
                            name,
                            input,
                            provider_data,
                            ..
                        } => Some((
                            name.to_string(),
                            input,
                            provider_data.unwrap()["call_id"].clone(),
                        )),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            })
        };
        let read = r#"{"name":"read","arguments":"{\"path\":\"x\"}"}"#;
        let grep = r#"{"name":"grep","arguments":"{\"q\":\"y\"}"}"#;
        let two = vec![
            ("read".to_owned(), json!({"path": "x"}), json!("a")),
            ("grep".to_owned(), json!({"q": "y"}), json!("b")),
        ];
        let one = vec![two[0].clone()];
        let idx = r#""index":0,"#;
        for (label, frames, expected) in [
            (
                "omitted index",
                vec![
                    call("", r#""id":"a","#, read),
                    call("", r#""id":"b","#, grep),
                ],
                two.clone(),
            ),
            (
                "reused index 0",
                vec![
                    call(idx, r#""id":"a","#, read),
                    call(idx, r#""id":"b","#, grep),
                ],
                two.clone(),
            ),
            (
                "late id",
                vec![
                    call(idx, "", r#"{"name":"read","arguments":"{\"path\":"}"#),
                    call(idx, r#""id":"a","#, r#"{"arguments":"\"x\"}"}"#),
                ],
                one,
            ),
            (
                "id-less after collision",
                vec![
                    call(idx, r#""id":"a","#, read),
                    call(
                        idx,
                        r#""id":"b","#,
                        r#"{"name":"grep","arguments":"{\"q\":"}"#,
                    ),
                    call(idx, "", r#"{"arguments":"\"y\"}"}"#),
                ],
                two.clone(),
            ),
            (
                "interleaved ids",
                vec![
                    call(
                        idx,
                        r#""id":"a","#,
                        r#"{"name":"read","arguments":"{\"path\":"}"#,
                    ),
                    call(idx, r#""id":"b","#, grep),
                    call(idx, r#""id":"a","#, r#"{"arguments":"\"x\""}"#),
                    call(idx, "", r#"{"arguments":"}"}"#),
                ],
                two,
            ),
        ] {
            assert_eq!(run_reused(&frames), [expected.clone(), expected], "{label}");
        }
    }
}
