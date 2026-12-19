//! Recorded provider inputs replayed against the golden outputs.
use hya_bus::{
    AgentName, Message, MessageId, ModelRef, Part, PartId, ToolCallId, ToolName, ToolPartState,
    ToolSchema,
};
use serde_json::{Value, json};

pub fn model(kind: &str) -> &'static str {
    match kind {
        "anthropic" => "claude-opus-4-6",
        "google" => "gemini-3-pro",
        "grok-build" => "grok-4.5",
        _ => "gpt-5.4",
    }
}

fn text(text: &str) -> Part {
    Part::Text {
        id: PartId::new(),
        text: text.into(),
    }
}

fn user(input: &str) -> Message {
    Message::User {
        id: MessageId::new(),
        parts: vec![text(input)],
    }
}

fn assistant(kind: &str, reasoning: &str, tool: bool) -> Message {
    let meta = match kind {
        "anthropic" => json!({"type":"thinking","signature":"signed"}),
        "google" => json!({"type":"google_thought","thought_signature":"signed"}),
        _ => json!({"type":"reasoning","id":"rs_1","encrypted_content":"sealed"}),
    };
    let mut parts = vec![Part::Reasoning {
        id: PartId::new(),
        text: reasoning.into(),
        provider_data: Some(meta),
    }];
    parts.push(text("assistant text"));
    if tool {
        parts.push(Part::Tool {
            id: PartId::new(),
            call_id: ToolCallId::new(),
            name: ToolName::new("read"),
            state: ToolPartState::Completed {
                input: json!({"path":"example.png"}),
                output: json!({"title":"example.png","output":"read complete","attachments":[
                    {"type":"file","mime":"image/png","url":"data:image/png;base64,aGVsbG8="}
                ]}),
                time_ms: 1,
            },
            provider_data: Some(json!({"call_id":"call_1","thought_signature":"tool-signed"})),
        });
    }
    Message::Assistant {
        id: MessageId::new(),
        model: ModelRef::new(model(kind)),
        agent: AgentName::new("build"),
        parts,
        last_step_start: Some(0),
        finish: None,
        last_round: None,
        tokens: None,
    }
}

pub fn transcript(kind: &str) -> Vec<(usize, Vec<Message>)> {
    let first = vec![
        user("First question"),
        assistant(kind, "first reasoning", true),
    ];
    let mut second = first.clone();
    second.extend([
        user("Second question"),
        assistant(kind, "second reasoning", false),
    ]);
    let mut changed = second.clone();
    changed[3] = assistant(kind, "updated reasoning", true);
    let summary = if matches!(kind, "openai-response" | "grok-build") {
        "HYA_COMPACTED_CONTEXT\n<<<RESPONSES_COMPACT_ITEMS>>>\n[{\"type\":\"compaction\",\"encrypted_content\":\"compact-proof\"}]"
    } else {
        "compacted summary"
    };
    let rewound = vec![
        Message::System {
            id: MessageId::new(),
            content: summary.into(),
        },
        user("Continue"),
    ];
    vec![(0, first), (2, second), (3, changed), (0, rewound)]
}

pub fn tools() -> Vec<ToolSchema> {
    vec![ToolSchema {
        name: ToolName::new("read"),
        description: "Read a file".into(),
        input_schema: json!({"type":"object"}),
        output_schema: None,
    }]
}

pub fn sse(kind: &str) -> &'static [&'static str] {
    match kind {
        "anthropic" => &[
            r#"{"type":"message_start","message":{"usage":{"input_tokens":30,"cache_read_input_tokens":7}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"consider"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"signed"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"call_1","name":"read"}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"example.png\"}"}}"#,
            r#"{"type":"content_block_stop","index":1}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":8}}"#,
            r#"{"type":"message_stop"}"#,
        ],
        "google" => &[
            r#"{"candidates":[{"content":{"parts":[{"thought":true,"text":"consider","thoughtSignature":"signed"}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"id":"call_1","name":"read","args":{"path":"example.png"}},"thoughtSignature":"tool-signed"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":30,"candidatesTokenCount":5,"thoughtsTokenCount":3}}"#,
        ],
        _ => &[
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1"}}"#,
            r#"{"type":"response.reasoning_summary_text.delta","output_index":0,"summary_index":0,"delta":"consider"}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"consider"}]}}"#,
            r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"call_1","name":"read"}}"#,
            r#"{"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"path\":\"example.png\"}"}"#,
            r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"function_call","call_id":"call_1","name":"read"}}"#,
            r#"{"type":"response.completed","response":{"output":[{"type":"reasoning","id":"rs_1","encrypted_content":"sealed"}],"usage":{"input_tokens":30,"output_tokens":8}}}"#,
        ],
    }
}

pub fn stable_event(
    event: &hya_bus::Event,
    ids: &mut std::collections::BTreeMap<String, usize>,
) -> Value {
    let mut event = serde_json::to_value(event).unwrap();
    for key in ["part", "call"] {
        if let Some(value) = event[key].as_str() {
            let next = ids.len();
            let index = *ids.entry(value.into()).or_insert(next);
            event[key] = json!(format!("{key}-{index}"));
        }
    }
    event
}

pub fn session() -> hya_bus::SessionId {
    "hysec_00000000000000000000".parse().unwrap()
}

pub fn message_id() -> MessageId {
    "msg_01920000-0000-7000-8000-000000000000".parse().unwrap()
}
