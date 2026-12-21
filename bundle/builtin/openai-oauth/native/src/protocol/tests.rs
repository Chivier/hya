use hya_bus::{AgentName, ModelRef, Part, PartId, ToolCallId, ToolName, ToolPartState, ToolSchema};

use super::*;

fn base_request(model: &str, reasoning: Option<ReasoningEffort>) -> CompletionRequest {
    CompletionRequest {
        model: ModelRef::new(model),
        system: Some("Use instructions".into()),
        messages: Vec::new(),
        tools: Vec::new(),
        temperature: None,
        max_output_tokens: None,
        reasoning,
        headers: Default::default(),
    }
}

#[test]
fn request_shapes_tools_and_history_for_chatgpt_plan_usage() {
    let protocol = ChatGptProtocol::new();
    let model = ModelRef::new("gpt-6.2-sol");
    let request = CompletionRequest {
        model: model.clone(),
        system: Some("Use instructions".into()),
        messages: vec![
            Message::System {
                id: MessageId::new(),
                content: "Prior instructions".into(),
            },
            Message::Assistant {
                id: MessageId::new(),
                agent: AgentName::new("build"),
                model,
                parts: vec![Part::Tool {
                    id: PartId::new(),
                    call_id: ToolCallId::new(),
                    name: ToolName::new("read"),
                    state: ToolPartState::Completed {
                        input: json!({"path": "proof.txt"}),
                        output: json!("fixture"),
                        time_ms: 1,
                    },
                    provider_data: None,
                }],
                last_step_start: Some(0),
                last_round: None,
                finish: None,
                tokens: None,
            },
        ],
        tools: vec![ToolSchema {
            name: ToolName::new("read"),
            description: "Read a file".into(),
            input_schema: json!({"type":"object"}),
            output_schema: None,
        }],
        temperature: Some(0.1),
        max_output_tokens: Some(1024),
        reasoning: Some(ReasoningEffort::Medium),
        headers: Default::default(),
    };
    let body = protocol.encode(&request).unwrap();
    assert_eq!(body["stream"], true);
    assert_eq!(body["store"], false);
    assert_eq!(body["instructions"], "Use instructions");
    assert_eq!(body["reasoning"]["effort"], "medium");
    for field in [
        "temperature",
        "max_output_tokens",
        "top_p",
        "metadata",
        "user",
        "truncation",
        "previous_response_id",
        "background",
        "conversation",
        "max_tool_calls",
        "multi_agent",
        "prompt",
        "prompt_cache_retention",
        "safety_identifier",
        "top_logprobs",
        "moderation",
    ] {
        assert!(body.get(field).is_none(), "{field}");
    }
    assert_eq!(
        body["tools"],
        json!([{
            "type": "namespace", "name": "hya", "description": "Hya tools",
            "tools": [{
                "type": "function", "name": "read", "description": "Read a file",
                "parameters": {"type": "object"},
                "strict": false,
            }],
        }])
    );
    let items = body["input"].as_array().unwrap();
    assert!(items.iter().all(|item| item["role"] != "system"));
    assert_eq!(items[0]["role"], "developer");
    assert_eq!(items[1]["type"], "function_call");
    assert_eq!(items[1]["name"], "read");
    assert_eq!(items[1]["namespace"], "hya");
    assert_eq!(items[2]["type"], "function_call_output");
    assert!(protocol.compaction().is_none());
}

#[test]
fn catalog_preserves_visible_rows_and_parses_reasoning_levels() {
    let protocol = ChatGptProtocol::new();
    let base = "https://api.openai.com/v1";
    assert_eq!(protocol.models_url(base).unwrap(), format!("{base}/models"));
    let models = protocol
        .parse_models(&json!({"models": [
            {
                "slug": "gpt-6.3-astra",
                "visibility": "list",
                "display_name": "GPT-6.3 Astra",
                "default_reasoning_level": "low",
                "multi_agent_reasoning_effort": "xhigh",
                "supported_reasoning_levels": [
                    {"effort": "low", "description": "Fast"},
                    {"effort": "medium", "description": "Balanced"},
                    {"effort": "high", "description": "Deep"},
                    {"effort": "xhigh", "description": "Extra high"},
                    {"effort": "max", "description": "Max"},
                    {"effort": "ultra", "description": "Ultra"},
                    {"effort": "persistent", "description": "Persistent"},
                ]
            },
            {"slug": "gpt-z", "visibility": "list", "display_name": "GPT Z"},
            {"slug": "hidden", "visibility": "hidden"},
            {"slug": "unknown"},
            {"visibility": "hidden"},
            {"slug": "gpt-a", "visibility": "list", "display_name": "GPT A"},
        ]}))
        .unwrap();
    let rows: Vec<_> = models
        .into_iter()
        .map(|model| {
            (
                model.id,
                model.display_name,
                model.reasoning_default,
                model.reasoning_variants,
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            (
                "gpt-6.3-astra".into(),
                Some("GPT-6.3 Astra".into()),
                Some("low".into()),
                vec![
                    "low".into(),
                    "medium".into(),
                    "high".into(),
                    "xhigh".into(),
                    "max".into(),
                    "ultra".into(),
                    "persistent".into(),
                ],
            ),
            ("gpt-z".into(), Some("GPT Z".into()), None, Vec::new()),
            ("gpt-a".into(), Some("GPT A".into()), None, Vec::new()),
        ]
    );
}

#[test]
fn supports_max_ultra_and_persistent_with_codex_wire_mapping() {
    let protocol = ChatGptProtocol::new();

    for alias in ["persistent", "persist", "presist"] {
        assert_eq!(
            ReasoningEffort::parse(alias),
            Some(ReasoningEffort::Persistent)
        );
    }

    let max_body = protocol
        .encode(&base_request("gpt-6.3-astra", Some(ReasoningEffort::Max)))
        .unwrap();
    assert_eq!(
        max_body["reasoning"],
        json!({"effort": "max", "summary": "auto"})
    );
    assert_eq!(max_body["include"], json!(["reasoning.encrypted_content"]));

    let ultra_body = protocol
        .encode(&base_request("gpt-6.2-sol", Some(ReasoningEffort::Ultra)))
        .unwrap();
    assert_eq!(
        ultra_body["reasoning"],
        json!({"effort": "xhigh", "summary": "auto"})
    );
    assert_eq!(
        ultra_body["include"],
        json!(["reasoning.encrypted_content"])
    );

    let persistent_body = protocol
        .encode(&base_request(
            "chatgpt/gpt-6.3-astra#presist",
            ReasoningEffort::parse("presist"),
        ))
        .unwrap();
    assert_eq!(
        persistent_body["reasoning"],
        json!({"effort": "disabled", "summary": "auto"})
    );
    assert_eq!(
        persistent_body["include"],
        json!(["reasoning.encrypted_content"])
    );

    // Discovered catalog overrides `multi_agent_reasoning_effort` and falls back to `max` when omitted.
    protocol
        .parse_models(&json!({"models": [
            {
                "slug": "gpt-custom-ultra",
                "visibility": "list",
                "supported_reasoning_levels": [
                    {"effort": "low"},
                    {"effort": "max"},
                    {"effort": "ultra"},
                ]
            }
        ]}))
        .unwrap();
    let custom_ultra = protocol
        .encode(&base_request(
            "gpt-custom-ultra",
            Some(ReasoningEffort::Ultra),
        ))
        .unwrap();
    assert_eq!(custom_ultra["reasoning"]["effort"], "max");
}

#[test]
fn rejects_unsupported_model_and_effort_combinations_with_clear_error() {
    let protocol = ChatGptProtocol::new();

    for (model, effort, expected_substr) in [
        ("gpt-6.2-sol", ReasoningEffort::Persistent, "persistent"),
        ("gpt-6.1-terra", ReasoningEffort::Persistent, "persistent"),
        ("gpt-6.2-sol", ReasoningEffort::Minimal, "minimal"),
        ("gpt-6.2-sol", ReasoningEffort::Off, "none"),
        ("gpt-6-luna", ReasoningEffort::Ultra, "ultra"),
        ("gpt-6-luna", ReasoningEffort::Persistent, "persistent"),
        ("gpt-5.5", ReasoningEffort::Max, "max"),
        ("gpt-5.5", ReasoningEffort::Ultra, "ultra"),
        ("gpt-5.4-mini", ReasoningEffort::Persistent, "persistent"),
        ("gpt-4o", ReasoningEffort::Low, "low"),
        ("unlisted-model", ReasoningEffort::Ultra, "ultra"),
        ("unlisted-model", ReasoningEffort::Persistent, "persistent"),
    ] {
        let err = protocol
            .encode(&base_request(model, Some(effort)))
            .expect_err(&format!("{model} + {} must fail", effort.as_str()));
        assert!(
            matches!(&err, ProviderError::Incompatible(msg) if msg.contains(model) && msg.contains(expected_substr)),
            "unexpected error for {model} + {}: {err:?}",
            effort.as_str()
        );
    }

    // Discovered catalog restrictions override fallback defaults.
    protocol
        .parse_models(&json!({"models": [{
            "slug": "gpt-6-restricted",
            "visibility": "list",
            "supported_reasoning_levels": [
                {"effort": "low"},
                {"effort": "medium"},
            ]
        }]}))
        .unwrap();
    let err = protocol
        .encode(&base_request(
            "gpt-6-restricted",
            Some(ReasoningEffort::Max),
        ))
        .unwrap_err();
    assert!(
        matches!(&err, ProviderError::Incompatible(msg) if msg.contains("gpt-6-restricted") && msg.contains("supported: low, medium")),
        "{err:?}"
    );
}

#[test]
fn streamed_usage_limit_keeps_the_code_and_usage_link() {
    let protocol = ChatGptProtocol::new();
    let mut decoder = protocol.decoder(SessionId::new(), MessageId::new(), None);
    let error = decoder.push(r#"{"type":"response.failed","response":{"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"App limit reached"}}}"#).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("subscription_sharing_usage_limit_exceeded"));
    assert!(message.contains("App limit reached"));
    assert!(message.contains("https://chatgpt.com/settings/usage"));
}
