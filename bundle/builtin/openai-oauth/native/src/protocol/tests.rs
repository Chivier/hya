use hya_bus::{
    AgentName, BundleAuthor, ModelRef, Packet, Part, PartId, SessionId,
    ToolCallId, ToolName, ToolPartState, ToolSchema,
    dispatch::provider::protocol::Handler,
    test_host::TestHost,
    wire::provider as p,
};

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
    assert!(body.get("instructions").is_none());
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
    assert_eq!(items[0]["content"], "Use instructions");
    assert_eq!(items[2]["type"], "function_call");
    assert_eq!(items[2]["name"], "read");
    assert_eq!(items[2]["namespace"], "hya");
    assert_eq!(items[3]["type"], "function_call_output");
    assert!(protocol.compaction().is_none());
}

#[tokio::test]
async fn abi_places_system_prompt_in_input_and_sends_session_id() {
    let bundle = crate::Bundle::new();
    let host = TestHost::new("hya/openai-oauth");
    let context = host.context();
    let session_id = SessionId::new().to_string();
    let mut request = Packet::new(p::EncodeRequest {
        input: Some(p::EncodeInput {
            handle: 1,
            model: "gpt-6.2-sol".into(),
            base_url: "https://example.test/v1".into(),
            session: Some(session_id.clone()),
            authority: Some(p::RequestAuthority {
                token: 1,
                bearer_token: Some(2),
                purpose: p::RequestPurpose::Completion as i32,
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    });
    request.message.segments.push(p::EncodeSegment {
        kind: p::SegmentKind::System as i32,
        revision: 1,
        content: Some(p::encode_segment::Content::System(p::SystemSegment {
            instructions: Some("stable instructions".into()),
            ..Default::default()
        })),
    });
    let reply = Handler::encode(&bundle, &context, request).await.unwrap();
    let wire = reply.message.request.as_ref().unwrap();
    let mut body = Vec::new();
    for slice in &wire.body_slices {
        if let Some(p::body_slice::Source::Bytes(reference)) = &slice.source {
            body.extend_from_slice(&reply.attachment(reference).unwrap().bytes);
        }
    }
    let body = String::from_utf8(body).unwrap();
    assert!(!body.contains("\"instructions\""), "{body}");
    assert!(
        body.contains("\"input\":[{\"role\":\"developer\",\"content\":\"stable instructions\"}]")
            || body.contains("\"input\":[{\"role\":\"developer\",\"content\":\"stable instructions\"},"),
        "{body}"
    );
    assert!(wire.headers.iter().any(|header| {
        header.name == "session-id"
            && header.value == session_id.as_bytes()
    }));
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
fn only_published_levels_refuse_an_effort() {
    let protocol = ChatGptProtocol::new();
    let wire = |model: &str, effort| {
        let body = protocol.encode(&base_request(model, Some(effort))).unwrap();
        body["reasoning"]["effort"].as_str().map(str::to_owned)
    };

    // Without a catalog row the label goes out verbatim, whatever the built-in table says.
    for (model, effort, expected) in [
        ("gpt-5.6-luna", ReasoningEffort::Max, Some("max")),
        ("gpt-5.5", ReasoningEffort::Max, Some("max")),
        ("gpt-6.2-sol", ReasoningEffort::Minimal, Some("minimal")),
        ("gpt-6.2-sol", ReasoningEffort::Off, Some("none")),
        ("gpt-6.2-sol", ReasoningEffort::Persistent, Some("disabled")),
        ("gpt-4o", ReasoningEffort::Low, Some("low")),
        ("gpt-4o", ReasoningEffort::Off, None),
        ("unlisted-model", ReasoningEffort::XHigh, Some("xhigh")),
        // `ultra` sends the delegation effort of a model that has the preset.
        ("gpt-6.1-sol", ReasoningEffort::Ultra, Some("xhigh")),
        ("gpt-6-astra", ReasoningEffort::Ultra, Some("xhigh")),
        ("gpt-6-sol", ReasoningEffort::Ultra, Some("max")),
        ("gpt-5.6-sol", ReasoningEffort::Ultra, Some("max")),
    ] {
        assert_eq!(
            wire(model, effort).as_deref(),
            expected,
            "{model} {effort:?}"
        );
    }

    // There is no wire value for `ultra` on a model without the preset.
    for model in ["gpt-6-luna", "gpt-5.6-luna", "gpt-5.5", "unlisted-model"] {
        let err = protocol
            .encode(&base_request(model, Some(ReasoningEffort::Ultra)))
            .unwrap_err();
        assert!(
            matches!(&err, ProviderError::Incompatible(msg) if msg.contains(model) && msg.contains("ultra")),
            "{err:?}"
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

/// Rows without levels get the ones the Codex catalog and model pages list.
#[test]
fn rows_without_levels_advertise_known_ones() {
    let protocol = ChatGptProtocol::new();
    let to_max = ["low", "medium", "high", "xhigh", "max"].as_slice();
    let to_ultra = ["low", "medium", "high", "xhigh", "max", "ultra"].as_slice();
    for (slug, default, expected) in [
        ("gpt-6.2-astra", Some("low"), to_ultra),
        ("gpt-6.1-sol", Some("low"), to_ultra),
        ("gpt-6-astra", Some("medium"), to_ultra),
        ("gpt-6-sol", Some("medium"), to_ultra),
        ("gpt-6-luna", Some("medium"), to_max),
        ("gpt-5.6-sol", Some("low"), to_ultra),
        ("gpt-5.6-terra", Some("medium"), to_ultra),
        ("gpt-5.6-luna", Some("medium"), to_max),
        (
            "gpt-5.5",
            Some("medium"),
            &["none", "low", "medium", "high", "xhigh"],
        ),
        (
            "gpt-5.1",
            Some("medium"),
            &["none", "low", "medium", "high"],
        ),
        (
            "gpt-5",
            Some("medium"),
            &["minimal", "low", "medium", "high"],
        ),
        // Not empty: the host would read that as unknown and offer every label.
        ("gpt-4o", None, &["none"]),
    ] {
        let rows = protocol
            .parse_models(&json!({"models": [{"slug": slug, "visibility": "list"}]}))
            .unwrap();
        assert_eq!(rows[0].reasoning_variants, expected, "{slug}");
        assert_eq!(rows[0].reasoning_default.as_deref(), default, "{slug}");
    }
    for label in ["ultra", "persistent"] {
        assert!(!protocol.reasoning_variant_labels().contains(&label));
    }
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
