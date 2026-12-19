//! OpenAI Responses decoding and encoding: upstream call ids, replay
//! filtering, images, unsupported media, and invalid tool arguments.

use crate::fixtures::{
    assistant_tool_request, decode_frames as decode_with, request as req, requested_call,
};
use hya_bus::{
    AgentName, Event, FinishReason, Message, MessageId, ModelRef, Part, PartId, ToolName,
    ToolPartState,
};
use hya_provider_openai::OpenAiResponsesProtocol;
use hya_provider_openai_core::codec::{CompletionRequest, Protocol};
use serde_json::{Value, json};

#[test]
fn responses_upstream_call_id_and_foreign_state_stripping() {
    // OpenAI Responses preserves upstream `call_id` (not `fc_` id), replays same-model reasoning,
    // and strips cross-model or foreign reasoning & call IDs.
    let resp_events = decode_with(
        &OpenAiResponsesProtocol,
        &[
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_999","call_id":"call_resp_1","name":"read","arguments":"{}"}}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"fc_999","call_id":"call_resp_1","name":"read","arguments":"{}"}}"#,
            r#"{"type":"response.completed","response":{"status":"completed"}}"#,
        ],
    );
    let (resp_call, resp_data) = resp_events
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
    assert_eq!(resp_data, Some(json!({"call_id": "call_resp_1"})));

    let make_resp_req = |served: &str, target: &str, reasoning_data: Value| CompletionRequest {
        messages: vec![Message::Assistant {
            id: MessageId::new(),
            agent: AgentName::new("build"),
            model: ModelRef::new(served),
            parts: vec![
                Part::Reasoning {
                    id: PartId::new(),
                    text: "thought".into(),
                    provider_data: Some(reasoning_data),
                },
                Part::Tool {
                    id: PartId::new(),
                    call_id: resp_call,
                    name: ToolName::new("read"),
                    state: ToolPartState::Completed {
                        input: json!({}),
                        output: json!("ok"),
                        time_ms: 1,
                    },
                    provider_data: resp_data.clone(),
                },
            ],
            finish: None,
            tokens: None,
            last_round: None,
            last_step_start: None,
        }],
        ..req(target)
    };

    let native_item = json!({"id": "rs_1", "type": "reasoning", "encrypted_content": "enc"});
    let same = OpenAiResponsesProtocol
        .encode(&make_resp_req(
            "gpt-5.6-sol",
            "openai/gpt-5.6-sol#high",
            native_item.clone(),
        ))
        .unwrap();
    assert_eq!(same["input"][0], native_item);
    assert_eq!(same["input"][1]["call_id"], "call_resp_1");
    assert!(same["input"][1].get("id").is_none());
    assert_eq!(same["input"][2]["call_id"], "call_resp_1");

    let cross = OpenAiResponsesProtocol
        .encode(&make_resp_req("gpt-5.6-sol", "gpt-6-astra", native_item))
        .unwrap();
    assert!(
        cross["input"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i.get("type").and_then(|v| v.as_str()) != Some("reasoning"))
    );
    assert_eq!(cross["input"][0]["call_id"], resp_call.to_string());

    let foreign = OpenAiResponsesProtocol
        .encode(&make_resp_req(
            "gpt-5.6-sol",
            "gpt-5.6-sol",
            json!({"type": "thinking", "signature": "sig"}),
        ))
        .unwrap();
    assert!(
        foreign["input"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i.get("type").and_then(|v| v.as_str()) != Some("thinking"))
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
        OpenAiResponsesProtocol.encode(&image_req).unwrap()["input"][0]["content"],
        json!([
            {"type": "input_text", "text": "inspect"},
            {"type": "input_image", "image_url": "data:image/png;base64,aGVsbG8="},
        ])
    );

    // Raw JPEG base64 starting with '/' is encoded as a data URL.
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
        OpenAiResponsesProtocol.encode(&jpeg_req).unwrap()["input"][0]["content"][1]["image_url"],
        format!("data:image/jpeg;base64,{raw_jpeg}")
    );

    let mut audio_req = image_req;
    if let Message::User { parts, .. } = &mut audio_req.messages[0] {
        parts[1] = Part::Media {
            id: PartId::new(),
            media_type: "audio/wav".to_string(),
            data: "ZGF0YQ==".to_string(),
            filename: None,
        };
    }
    assert!(OpenAiResponsesProtocol.encode(&audio_req).is_err());
}

#[test]
fn decoder_records_invalid_tool_argument_json_and_replays_it_as_an_object() {
    const CUT_ARGS: &str = r#"{"command":"ec"#;
    const CUT_ERROR: &str = "EOF while parsing a string at line 1 column 14";
    const TRAILING_ARGS: &str = r#"{"ops":[]}}"#;
    const TRAILING_ERROR: &str = "trailing characters at line 1 column 11";
    let responses = |args: &str, done: bool| {
        let args = serde_json::to_string(args).unwrap();
        let last = if done {
            format!(
                r#"{{"type":"response.output_item.done","output_index":0,"item":{{"type":"function_call","call_id":"call_1","name":"bash","arguments":{args}}}}}"#
            )
        } else {
            format!(
                r#"{{"type":"response.function_call_arguments.delta","output_index":0,"delta":{args}}}"#
            )
        };
        let terminal = if done {
            "response.completed"
        } else {
            "response.incomplete"
        };
        decode_with(
            &OpenAiResponsesProtocol,
            &[
                r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"call_1","name":"bash","arguments":""}}"#,
                &last,
                &format!(r#"{{"type":"{terminal}","response":{{}}}}"#),
            ],
        )
    };
    for (label, events, err, finish) in [
        (
            "cut",
            responses(CUT_ARGS, false),
            CUT_ERROR,
            FinishReason::Length,
        ),
        (
            "trailing",
            responses(TRAILING_ARGS, true),
            TRAILING_ERROR,
            FinishReason::ToolCalls,
        ),
    ] {
        let (input, reported) = requested_call(&events);
        assert_eq!(
            hya_provider_openai_core::codec::wire::invalid_tool_arguments(&input),
            Some(err),
            "{label}"
        );
        assert_eq!(reported, finish, "{label}");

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
        let body = OpenAiResponsesProtocol.encode(&request).unwrap();
        let call = body["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["type"] == "function_call")
            .unwrap();
        let arguments: Value = serde_json::from_str(call["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(arguments, input, "{label}");
    }
}
