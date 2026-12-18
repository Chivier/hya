//! Tool-result images on OpenAI Responses: inside `function_call_output`,
//! only on the request right after their call, within 2 MiB; and the
//! per-model output limit.

use std::sync::Arc;

use crate::fixtures::tool_images::{
    NOT_SHOWN, PNG, READ_TEXT, assert_images_follow_latest_tool_round, assert_not_sent_again,
    assert_tool_result_image_budget, continuing, read_image, text, tool,
};
use crate::fixtures::{HttpProvider, ModelLimitOverride};
use hya_provider_openai::OpenAiResponsesProtocol;
use hya_provider_openai_core::codec::{CompletionRequest, Protocol};
use serde_json::{Value, json};

#[test]
fn responses_attach_tool_result_images_on_first_round_only_and_gate_non_vision_models() {
    let read = read_image();
    let first = continuing(vec![vec![read.clone()]]);
    let second = continuing(vec![
        vec![read],
        vec![
            text("A chess board."),
            tool("bash", json!({"output": "ok"})),
        ],
    ]);

    // OpenAI Responses: inside function_call_output.
    let resp = OpenAiResponsesProtocol
        .encode_for_model(&first, None, true)
        .unwrap();
    assert_eq!(resp["input"][2]["type"], "function_call_output");
    assert_eq!(
        resp["input"][2]["output"],
        json!([
            {"type": "input_text", "text": READ_TEXT},
            {"type": "input_image", "image_url": PNG},
        ])
    );
    assert_not_sent_again(
        &OpenAiResponsesProtocol
            .encode_for_model(&second, None, true)
            .unwrap(),
    );

    let resp_no = OpenAiResponsesProtocol
        .encode_for_model(&first, None, false)
        .unwrap();
    let s = resp_no["input"][2]["output"].as_str().unwrap();
    assert!(s.starts_with(READ_TEXT) && s.contains(NOT_SHOWN), "{s}");
    assert_eq!(OpenAiResponsesProtocol.encode(&first).unwrap(), resp_no);
}

#[test]
fn responses_tool_result_images_enforce_two_mib_budget_preserving_first_image() {
    assert_tool_result_image_budget(&OpenAiResponsesProtocol);
}

#[test]
fn responses_tool_result_images_follow_latest_tool_round_only() {
    assert_images_follow_latest_tool_round(&OpenAiResponsesProtocol);
}

const LIMITED: &str = "glm-5.3-flash";
const UNLIMITED: &str = "glm-5.3";

fn route(protocol: OpenAiResponsesProtocol, output: u32) -> HttpProvider {
    HttpProvider::new(
        "12th",
        Arc::new(protocol),
        "https://api.12th.day/v1",
        crate::fixtures::credential("key", None),
        [LIMITED.to_string(), UNLIMITED.to_string()],
    )
    .unwrap()
    .with_model_limits([(
        LIMITED.to_string(),
        ModelLimitOverride {
            context: 1_048_576,
            output,
        },
    )])
}

fn request(model: &str, max: Option<u32>, _reasoning: Option<()>) -> CompletionRequest {
    CompletionRequest {
        max_output_tokens: max,
        ..crate::fixtures::request(model)
    }
}

fn body(route: &HttpProvider, req: CompletionRequest) -> Value {
    route.encoded_body(req).unwrap()
}

#[test]
fn responses_output_limit_defaults_max_output_tokens() {
    let responses = route(OpenAiResponsesProtocol, 131_072);
    assert_eq!(
        body(&responses, request(LIMITED, None, None))["max_output_tokens"],
        131_072
    );
    let unknown = body(&responses, request(UNLIMITED, None, None));
    assert!(unknown.get("max_output_tokens").is_none(), "got {unknown}");
}
