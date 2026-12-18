use hya_bus::{AgentName, ModelRef, Part, PartId, ToolCallId, ToolName, ToolPartState, ToolSchema};

use super::*;

#[test]
fn request_shapes_tools_and_history_for_chatgpt_plan_usage() {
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
    let body = ChatGptProtocol.encode(&request).unwrap();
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
    assert!(ChatGptProtocol.compaction().is_none());
}

#[test]
fn catalog_preserves_visible_rows_in_server_order() {
    let base = "https://api.openai.com/v1";
    assert_eq!(
        ChatGptProtocol.models_url(base).unwrap(),
        format!("{base}/models")
    );
    let models = ChatGptProtocol
        .parse_models(&json!({"models": [
            {"slug": "gpt-z", "visibility": "list", "display_name": "GPT Z"},
            {"slug": "hidden", "visibility": "hidden"},
            {"slug": "unknown"},
            {"visibility": "hidden"},
            {"slug": "gpt-a", "visibility": "list", "display_name": "GPT A"},
        ]}))
        .unwrap();
    let rows: Vec<_> = models
        .into_iter()
        .map(|model| (model.id, model.display_name))
        .collect();
    assert_eq!(
        rows,
        [
            ("gpt-z".into(), Some("GPT Z".into())),
            ("gpt-a".into(), Some("GPT A".into())),
        ]
    );
}

#[test]
fn streamed_usage_limit_keeps_the_code_and_usage_link() {
    let mut decoder = ChatGptProtocol.decoder(SessionId::new(), MessageId::new(), None);
    let error = decoder.push(r#"{"type":"response.failed","response":{"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"App limit reached"}}}"#).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("subscription_sharing_usage_limit_exceeded"));
    assert!(message.contains("App limit reached"));
    assert!(message.contains("https://chatgpt.com/settings/usage"));
}
