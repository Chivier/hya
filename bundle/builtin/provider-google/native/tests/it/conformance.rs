//! Gemini decoding and encoding: canonical events, media, thought
//! signatures, call clusters, model switches, reasoning, invalid arguments.

use crate::fixtures::{
    assert_canonical_text_tool_usage, assistant_tool_request, decode_frames as decode_with,
    request as req, summarize,
};
use hya_bus::{
    AgentName, Event, FinishReason, Message, MessageId, ModelRef, Part, PartId, ToolCallId,
    ToolName, ToolPartState, ToolSchema,
};
use hya_provider_google::GoogleProtocol;
use hya_provider_openai_core::codec::{CompletionRequest, Protocol, ReasoningEffort};
use serde_json::json;

#[test]
fn google_meets_the_canonical_decoding_contract() {
    assert_canonical_text_tool_usage(
        &GoogleProtocol,
        &[
            r#"{"candidates":[{"content":{"parts":[{"text":"Hello "}],"role":"model"}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"text":"world"}],"role":"model"}}]}"#,
            r#"{"candidates":[{"content":{"parts":[]},"finishReason":"STOP"}]}"#,
        ],
        &[
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"path":"/tmp/a"}}}],"role":"model"},"finishReason":"STOP"}]}"#,
        ],
        &[
            r#"{"candidates":[{"content":{"parts":[{"text":"Hi"}],"role":"model"},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":17,"candidatesTokenCount":6,"thoughtsTokenCount":4,"cachedContentTokenCount":9}}"#,
        ],
        hya_bus::TokenUsage {
            input: 8,
            output: 10,
            reasoning: 4,
            cache_read: 9,
            cache_write: 0,
            reasoning_unknown: false,
        },
    );
    let text = decode_with(
        &GoogleProtocol,
        &[
            r#"{"candidates":[{"content":{"parts":[{"text":"Hel"}],"role":"model"}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"text":"lo"}],"role":"model"}}]}"#,
            r#"{"candidates":[{"content":{"parts":[]},"finishReason":"STOP"}]}"#,
        ],
    );
    assert_eq!(
        summarize(&text),
        [
            "text_start",
            "text_delta:Hel",
            "text_delta:lo",
            "text_end",
            "finish:Stop"
        ]
    );
    let tool = decode_with(
        &GoogleProtocol,
        &[
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"path":"/tmp/a"}}}],"role":"model"},"finishReason":"STOP"}]}"#,
        ],
    );
    assert_eq!(
        summarize(&tool),
        [
            "tool_start:read",
            "tool_call:read:{\"path\":\"/tmp/a\"}",
            "finish:ToolCalls"
        ]
    );
}

#[test]
fn google_encoding_media_and_thought_signatures_clusters_and_model_switch() {
    use hya_bus::context::{GOOGLE_TEXT_SIGNATURE_TYPE, GOOGLE_THOUGHT_TYPE};

    // 1. System, user, tools, and audio/video inlineData media encoding.
    let media_req = CompletionRequest {
        system: Some("be terse".to_string()),
        messages: vec![Message::User {
            id: MessageId::new(),
            parts: vec![
                Part::Text {
                    id: PartId::new(),
                    text: "inspect these".to_string(),
                },
                Part::Media {
                    id: PartId::new(),
                    media_type: "audio/wav".to_string(),
                    data: "ZGF0YQ==".to_string(),
                    filename: Some("clip.wav".to_string()),
                },
                Part::Media {
                    id: PartId::new(),
                    media_type: "video/mp4".to_string(),
                    data: "ZGF0YQ==".to_string(),
                    filename: Some("clip.mp4".to_string()),
                },
            ],
        }],
        tools: vec![ToolSchema {
            name: ToolName::new("read"),
            description: "read a file".to_string(),
            input_schema: json!({"type": "object"}),
            output_schema: None,
        }],
        ..req("gemini-2.0-flash")
    };
    let media_body = GoogleProtocol.encode(&media_req).unwrap();
    assert_eq!(
        media_body["systemInstruction"]["parts"][0]["text"],
        "be terse"
    );
    assert_eq!(
        media_body["tools"][0]["functionDeclarations"][0]["name"],
        "read"
    );
    let parts = media_body["contents"][0]["parts"].as_array().unwrap();
    assert_eq!(parts[1]["inlineData"]["mimeType"], "audio/wav");
    assert_eq!(parts[2]["inlineData"]["mimeType"], "video/mp4");

    // 2. Decode thought/text/parallel functionCall signatures, replay multi-step clusters,
    //    coalesce mid-conversation System, strip on cross-model switch, and check Gemini 2.5 vs 3.
    let events = decode_with(
        &GoogleProtocol,
        &[
            r#"{"candidates":[{"content":{"parts":[{"thought":true,"text":"plan step 1","thoughtSignature":"sig_t1"},{"text":"checking","thoughtSignature":"sig_txt"},{"functionCall":{"id":"fc_1","name":"read","args":{"path":"a"}},"thoughtSignature":"sig_fc1"},{"functionCall":{"id":"fc_2","name":"glob","args":{"pattern":"*"}}}],"role":"model"},"finishReason":"STOP"}]}"#,
        ],
    );
    assert!(
        events
            .iter()
            .all(|e| !matches!(e, Event::TextDelta { delta, .. } if delta.contains("plan step 1")))
    );
    let rdata: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::ReasoningEnd { provider_data, .. } => provider_data.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(
        rdata,
        vec![
            json!({"type": GOOGLE_THOUGHT_TYPE, "thought_signature": "sig_t1"}),
            json!({"type": GOOGLE_TEXT_SIGNATURE_TYPE, "thought_signature": "sig_txt"}),
        ]
    );
    let tools: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::ToolCallRequested {
                call,
                name,
                provider_data,
                ..
            } => Some((name.to_string(), *call, provider_data.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        tools[0].2,
        Some(json!({"call_id": "fc_1", "thought_signature": "sig_fc1"}))
    );
    assert_eq!(tools[1].2, Some(json!({"call_id": "fc_2"})));

    let replay_req = CompletionRequest {
        system: Some("static system".into()),
        reasoning: Some(ReasoningEffort::High),
        messages: vec![
            Message::User {
                id: MessageId::new(),
                parts: vec![Part::Text {
                    id: PartId::new(),
                    text: "start".into(),
                }],
            },
            Message::Assistant {
                id: MessageId::new(),
                agent: AgentName::new("build"),
                model: ModelRef::new("gemini-3-pro-preview"),
                parts: vec![
                    Part::Reasoning {
                        id: PartId::new(),
                        text: "Claude leak".into(),
                        provider_data: Some(json!({"type": "thinking", "signature": "cl_sig"})),
                    },
                    Part::Reasoning {
                        id: PartId::new(),
                        text: "plan step 1".into(),
                        provider_data: Some(json!({
                            "type": GOOGLE_THOUGHT_TYPE,
                            "thought_signature": "sig_t1"
                        })),
                    },
                    Part::Text {
                        id: PartId::new(),
                        text: "checking".into(),
                    },
                    Part::Reasoning {
                        id: PartId::new(),
                        text: String::new(),
                        provider_data: Some(json!({
                            "type": GOOGLE_TEXT_SIGNATURE_TYPE,
                            "thought_signature": "sig_txt"
                        })),
                    },
                    Part::Tool {
                        id: PartId::new(),
                        call_id: tools[0].1,
                        name: ToolName::new("read"),
                        state: ToolPartState::Completed {
                            input: json!({"path": "a"}),
                            output: json!("content a"),
                            time_ms: 1,
                        },
                        provider_data: tools[0].2.clone(),
                    },
                    Part::Tool {
                        id: PartId::new(),
                        call_id: tools[1].1,
                        name: ToolName::new("glob"),
                        state: ToolPartState::Completed {
                            input: json!({"pattern": "*"}),
                            output: json!("a"),
                            time_ms: 1,
                        },
                        provider_data: tools[1].2.clone(),
                    },
                    Part::Tool {
                        id: PartId::new(),
                        call_id: ToolCallId::new(),
                        name: ToolName::new("read"),
                        state: ToolPartState::Completed {
                            input: json!({"path": "b"}),
                            output: json!("content b"),
                            time_ms: 1,
                        },
                        provider_data: Some(json!({
                            "call_id": "fc_3",
                            "thought_signature": "sig_fc3"
                        })),
                    },
                ],
                finish: Some(FinishReason::ToolCalls),
                tokens: None,
                last_round: None,
                last_step_start: None,
            },
            Message::System {
                id: MessageId::new(),
                content: "HYA_COMPACTED_CONTEXT\nsummary".into(),
            },
        ],
        ..req("google/gemini-3-pro-preview#high")
    };
    let body = GoogleProtocol.encode(&replay_req).unwrap();
    assert_eq!(
        body["systemInstruction"],
        json!({"parts": [{"text": "static system"}]})
    );
    assert_eq!(
        body["generationConfig"]["thinkingConfig"],
        json!({"thinkingLevel": "high", "includeThoughts": true})
    );
    let contents = body["contents"].as_array().unwrap();
    assert_eq!(contents.len(), 5);
    let step1 = contents[1]["parts"].as_array().unwrap();
    assert_eq!(
        step1[0],
        json!({"thought": true, "text": "plan step 1", "thoughtSignature": "sig_t1"})
    );
    assert_eq!(
        step1[1],
        json!({"text": "checking", "thoughtSignature": "sig_txt"})
    );
    assert_eq!(
        step1[2],
        json!({"functionCall": {"id": "fc_1", "name": "read", "args": {"path": "a"}}, "thoughtSignature": "sig_fc1"})
    );
    assert_eq!(contents[2]["parts"][0]["functionResponse"]["id"], "fc_1");
    assert_eq!(contents[2]["parts"][1]["functionResponse"]["id"], "fc_2");
    assert_eq!(contents[3]["parts"][0]["thoughtSignature"], "sig_fc3");
    assert_eq!(contents[4]["parts"][0]["functionResponse"]["id"], "fc_3");
    assert_eq!(
        contents[4]["parts"][1]["text"],
        "HYA_COMPACTED_CONTEXT\nsummary"
    );

    let mut switched = replay_req.clone();
    switched.model = ModelRef::new("gemini-3.5-flash");
    let encoded = GoogleProtocol.encode(&switched).unwrap()["contents"].to_string();
    for stripped in ["sig_fc1", "sig_t1", "sig_txt", "fc_1", "\"thought\":true"] {
        assert!(!encoded.contains(stripped), "leaked {stripped}");
    }

    let mut legacy = replay_req;
    legacy.model = ModelRef::new("gemini-2.5-pro");
    let legacy_body = GoogleProtocol.encode(&legacy).unwrap();
    assert_eq!(
        legacy_body["generationConfig"]["thinkingConfig"],
        json!({"thinkingBudget": 16000, "includeThoughts": true})
    );
}

#[test]
fn reasoning_sets_the_thinking_budget_and_invalid_arguments_replay_as_objects() {
    let mut r = req("m");
    r.reasoning = Some(ReasoningEffort::High);
    assert_eq!(
        GoogleProtocol.encode(&r).unwrap()["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        16000
    );
    assert_eq!(
        GoogleProtocol.reasoning_variant_labels(),
        ["minimal", "low", "medium", "high", "xhigh", "max"]
    );

    let input = json!({"invalid_json_arguments": {"text": "{\"path\":", "error": "EOF"}});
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
    assert_eq!(
        GoogleProtocol.encode(&request).unwrap()["contents"][1]["parts"][1]["functionCall"]["args"],
        input
    );
}

#[test]
fn policy_blocks_finish_as_refusal_and_keep_streamed_text() {
    for reason in [
        "SAFETY",
        "PROHIBITED_CONTENT",
        "BLOCKLIST",
        "SPII",
        "IMAGE_SAFETY",
        "IMAGE_PROHIBITED_CONTENT",
    ] {
        let stop =
            format!(r#"{{"candidates":[{{"content":{{"parts":[]}},"finishReason":"{reason}"}}]}}"#);
        let events = decode_with(
            &GoogleProtocol,
            &[
                r#"{"candidates":[{"content":{"parts":[{"text":"Partial"}],"role":"model"}}]}"#,
                &stop,
            ],
        );
        assert_eq!(
            summarize(&events),
            [
                "text_start",
                "text_delta:Partial",
                "text_end",
                "finish:Refusal"
            ],
            "{reason}"
        );
    }
    for reason in [
        "SAFETY",
        "OTHER",
        "BLOCKLIST",
        "PROHIBITED_CONTENT",
        "IMAGE_SAFETY",
    ] {
        let blocked = format!(
            r#"{{"promptFeedback":{{"blockReason":"{reason}","safetyRatings":[]}},"usageMetadata":{{"promptTokenCount":5}}}}"#
        );
        let events = decode_with(&GoogleProtocol, &[&blocked]);
        assert_eq!(summarize(&events), ["finish:Refusal"], "prompt {reason}");
    }
    let unspecified = decode_with(
        &GoogleProtocol,
        &[r#"{"promptFeedback":{"blockReason":"BLOCK_REASON_UNSPECIFIED"}}"#],
    );
    assert_eq!(summarize(&unspecified), ["finish:Stop"]);
}

#[test]
fn recitation_max_tokens_and_tool_calls_keep_their_finish() {
    let finish = |frames: &[&str]| summarize(&decode_with(&GoogleProtocol, frames));
    assert_eq!(
        finish(&[
            r#"{"candidates":[{"content":{"parts":[{"text":"Quote"}],"role":"model"},"finishReason":"RECITATION"}]}"#
        ]),
        ["text_start", "text_delta:Quote", "text_end", "finish:Error"]
    );
    assert_eq!(
        finish(&[
            r#"{"candidates":[{"content":{"parts":[{"text":"Long"}],"role":"model"},"finishReason":"MAX_TOKENS"}]}"#
        ]),
        ["text_start", "text_delta:Long", "text_end", "finish:Length"]
    );
    assert_eq!(
        finish(&[
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"read","args":{"path":"/tmp/a"}}}],"role":"model"},"finishReason":"SAFETY"}]}"#
        ]),
        [
            "tool_start:read",
            r#"tool_call:read:{"path":"/tmp/a"}"#,
            "finish:ToolCalls"
        ]
    );
}
