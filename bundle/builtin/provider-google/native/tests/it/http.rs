//! Gemini over the HTTP transport: API key header, model-list paging,
//! route thought policy, media, Gemini 3 thinking level, output limits.

use std::sync::Arc;

use crate::fixtures::{CatalogDiscoveryRequest, HttpProvider, ModelLimitOverride, discover_models};
use crate::fixtures::{
    captured_request, catalog_headers, credential, request as req, start_scripted_server,
    start_sse_server,
};
use futures::StreamExt as _;
use hya_bus::{Event, Message, MessageId, Part, PartId, SessionId};
use hya_provider_google::GoogleProtocol;
use hya_provider_openai_core::codec::{CompletionRequest, ProviderError, ReasoningEffort};
use serde_json::{Value, json};

fn route(
    id: &str,
    label: &str,
    base_url: &str,
    key: Option<String>,
    models: impl IntoIterator<Item = String>,
) -> Result<HttpProvider, ProviderError> {
    assert_eq!(label, "google");
    HttpProvider::new(
        id,
        Arc::new(GoogleProtocol),
        base_url,
        key.and_then(|key| credential(&key, None)),
        models,
    )
}

#[tokio::test]
async fn catalog_requests_send_the_api_key_header() {
    let response = "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
    let (base_url, _, requests) = start_scripted_server(vec![response.into()]).await;
    discover_models(CatalogDiscoveryRequest::new(
        "test",
        Arc::new(GoogleProtocol),
        &base_url,
        credential("GoogleKey", None),
    ))
    .await;
    let requests = requests.lock().unwrap();
    assert_eq!(
        catalog_headers(requests.last().unwrap()),
        ["x-goog-api-key: GoogleKey"]
    );
}

#[test]
fn model_list_keeps_generate_content_models_and_their_limits() {
    let google = hya_provider_openai_core::codec::catalog_discovery::parse_catalog_payload(
        &GoogleProtocol,
        &json!({
            "models": [
                {
                    "name": "models/gemini-2.5-pro",
                    "displayName": "Gemini X",
                    "inputTokenLimit": 1_048_576,
                    "outputTokenLimit": 65_536,
                    "supportedGenerationMethods": ["generateContent"]
                },
                {"name": "models/embed", "supportedGenerationMethods": ["embedContent"]}
            ]
        }),
    )
    .unwrap();
    assert_eq!(google.len(), 1);
    assert_eq!(google[0].id, "gemini-2.5-pro");
    assert_eq!(google[0].display_name.as_deref(), Some("Gemini X"));
    assert_eq!(google[0].context_limit, Some(1_048_576));
    assert_eq!(google[0].output_limit, Some(65_536));
}

#[test]
fn output_limit_defaults_and_clamps_max_output_tokens() {
    const LIMITED: &str = "glm-5.3-flash";
    const UNLIMITED: &str = "glm-5.3";
    let route = |protocol: GoogleProtocol, output: u32| {
        HttpProvider::new(
            "12th",
            Arc::new(protocol),
            "https://api.12th.day/v1",
            credential("key", None),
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
    };
    let request =
        |model: &str, max: Option<u32>, _reasoning: Option<ReasoningEffort>| CompletionRequest {
            max_output_tokens: max,
            ..req(model)
        };
    let body = |route: &HttpProvider, req: CompletionRequest| -> Value {
        route.encoded_body(req).unwrap()
    };
    let google = route(GoogleProtocol, 65_536);
    assert_eq!(
        body(&google, request(LIMITED, Some(100_000), None))["generationConfig"]["maxOutputTokens"],
        65_536
    );
    let unknown = body(&google, request(UNLIMITED, None, None));
    assert!(unknown.get("generationConfig").is_none(), "got {unknown}");
}

#[tokio::test]
async fn http_provider_google_route_thought_policy_media_and_gemini3_thinking_level() {
    let (url, rx) = start_sse_server(
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"thought\":true,\"text\":\"plan\",\"thoughtSignature\":\"s1\"},{\"text\":\"ok\"}],\"role\":\"model\"},\"finishReason\":\"STOP\"}]}\n\n".into(),
    )
    .await;
    let provider = route(
        "google",
        "google",
        &url,
        Some("g-token".into()),
        ["gemini-3-pro-preview".into()],
    )
    .unwrap();
    assert_eq!(
        provider.reasoning_replay_policy(),
        hya_provider_openai_core::codec::ReasoningReplayPolicy::GoogleThought
    );
    assert!(!provider.reasoning_replay_policy().expands_next_prompt());

    let r = CompletionRequest {
        system: Some("sys".into()),
        reasoning: Some(ReasoningEffort::Medium),
        messages: vec![Message::User {
            id: MessageId::new(),
            parts: vec![
                Part::Text {
                    id: PartId::new(),
                    text: "hi".into(),
                },
                Part::Media {
                    id: PartId::new(),
                    media_type: "AuDio/WAV".into(),
                    data: "data:AUDIO/wav;BASE64,Zg==".into(),
                    filename: None,
                },
            ],
        }],
        ..req("google/gemini-3-pro-preview")
    };
    let evs: Vec<_> = provider
        .stream(r, SessionId::new(), MessageId::new())
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    let captured = captured_request(rx).await;
    assert!(
        captured
            .headers
            .lines()
            .any(|l| l == "x-goog-api-key: g-token")
    );
    assert!(captured.raw.starts_with(
        "POST /v1beta/models/gemini-3-pro-preview:streamGenerateContent?alt=sse HTTP/1.1\r\n"
    ));
    let body: Value = serde_json::from_str(&captured.body).unwrap();
    assert!(
        captured
            .body
            .contains(r#"{"inlineData":{"mimeType":"audio/wav","data":"Zg=="}}"#)
    );
    assert_eq!(
        body["generationConfig"]["thinkingConfig"],
        json!({"thinkingLevel": "medium", "includeThoughts": true})
    );
    assert!(evs.iter().any(|e| matches!(
        e, Event::ReasoningEnd { provider_data: Some(d), .. } if d["type"] == "google_thought" && d["thought_signature"] == "s1"
    )));
}

#[test]
fn google_rejects_ultra_and_persistent_reasoning_efforts() {
    let provider = route(
        "google",
        "google",
        "https://generativelanguage.googleapis.com",
        Some("g-token".into()),
        ["gemini-2.5-pro".into(), "gemini-3-pro-preview".into()],
    )
    .unwrap();
    for model in ["google/gemini-2.5-pro", "google/gemini-3-pro-preview"] {
        for effort in [ReasoningEffort::Ultra, ReasoningEffort::Persistent] {
            let mut r = req(model);
            r.reasoning = Some(effort);
            let err = provider.encoded_body(r).unwrap_err();
            assert!(
                matches!(
                    &err,
                    ProviderError::Incompatible(msg)
                        if msg.contains("Google Gemini does not support")
                            && msg.contains(effort.as_str())
                ),
                "expected Incompatible error for {model} + {effort:?}, got {err:?}"
            );
        }
    }
}

#[test]
fn google_advertises_documented_levels_and_sends_labels_verbatim() {
    let to_high = ["low", "medium", "high"].as_slice();
    let to_xhigh = ["low", "medium", "high", "xhigh"].as_slice();
    let all_levels = ["minimal", "low", "medium", "high", "xhigh"].as_slice();
    let budgets = ["minimal", "low", "medium", "high", "xhigh", "max"].as_slice();
    for (id, thinking, expected) in [
        ("gemini-4-carbon", Some(true), to_high),
        ("gemini-4-argon", Some(true), to_high),
        ("gemini-4-neon", Some(true), to_xhigh),
        ("gemini-4-hydrogen", None, to_xhigh),
        ("gemini-helium", Some(true), all_levels),
        ("gemini-3.8-flash", Some(true), to_high),
        ("gemini-3.1-pro-preview", Some(true), to_high),
        ("gemini-3-pro-preview", Some(true), &["low", "high"]),
        (
            "gemini-3.1-flash-lite-image",
            Some(true),
            &["minimal", "high"],
        ),
        (
            "gemini-3.1-flash-lite",
            Some(true),
            &["minimal", "low", "medium", "high"],
        ),
        // Not in the documented table.
        ("gemini-4-pro", Some(true), all_levels),
        ("gemini-2.5-pro", Some(true), budgets),
        ("gemini-1.5-pro", Some(false), &["none"]),
        ("gemini-1.5-pro", None, &[]),
    ] {
        let mut row = json!({
            "name": format!("models/{id}"),
            "supportedGenerationMethods": ["generateContent"]
        });
        if let Some(thinking) = thinking {
            row["thinking"] = json!(thinking);
        }
        let rows = hya_provider_openai_core::codec::catalog_discovery::parse_catalog_payload(
            &GoogleProtocol,
            &json!({"models": [row]}),
        )
        .unwrap();
        assert_eq!(rows[0].reasoning_variants, expected, "{id} {thinking:?}");
    }

    let models = [
        "gemini-4-carbon",
        "gemini-3.8-flash",
        "gemini-helium",
        "gemini-1.5-pro",
    ];
    let provider = route(
        "google",
        "google",
        "https://generativelanguage.googleapis.com",
        Some("g-token".into()),
        models.map(String::from),
    )
    .unwrap();
    let config = |model: &str, effort| {
        let mut r = req(&format!("google/{model}"));
        r.reasoning = Some(effort);
        provider.encoded_body(r).unwrap()["generationConfig"]["thinkingConfig"].clone()
    };
    for model in &models[..3] {
        for effort in [
            ReasoningEffort::High,
            ReasoningEffort::XHigh,
            ReasoningEffort::Max,
        ] {
            assert_eq!(
                config(model, effort),
                json!({"thinkingLevel": effort.as_str(), "includeThoughts": true}),
                "{model}"
            );
        }
        assert!(config(model, ReasoningEffort::Off).is_null());
    }
    // The model table does not refuse a request.
    assert_eq!(
        config("gemini-1.5-pro", ReasoningEffort::High)["thinkingBudget"],
        16000
    );
}
