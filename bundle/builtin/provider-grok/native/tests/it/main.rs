//! Integration tests for `hya-provider-grok`, built as one binary: kind
//! registration, catalog headers and rows, session headers, encrypted
//! reasoning, stream terminals, and compaction.

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../../../provider-openai/native/core/tests/support/fixtures.rs"]
mod fixtures;
#[path = "../../../../provider-openai/native/core/tests/support/registration.rs"]
mod registration;

use std::sync::Arc;

use crate::fixtures::{CatalogDiscoveryRequest, HttpProvider, discover_models};
use crate::fixtures::{
    catalog_headers, credential, request as req, sse_ok, start_scripted_server, start_sse_server,
};
use futures::StreamExt as _;
use hya_bus::{Event, FinishReason, MessageId, ModelRef, SessionId};
use hya_provider_grok::GrokBuildProtocol;
use hya_provider_openai_core::codec::{ProviderError, ReasoningEffort};
use serde_json::{Value, json};

const CLIENT_VERSION: &str = "1.2.3";

fn grok(base_url: &str, token: Option<&str>, model: &str) -> HttpProvider {
    HttpProvider::new(
        "grok",
        Arc::new(GrokBuildProtocol::new(CLIENT_VERSION)),
        base_url,
        token.and_then(|token| credential(token, None)),
        [model.to_string()],
    )
    .unwrap()
}

#[test]
fn registers_kind_grok_build() {
    let protocols = registration::protocols::<hya_provider_grok::Bundle>();
    assert_eq!(protocols.len(), 1);
    assert_eq!(protocols[0].kind, "grok-build");
    assert!(
        protocols
            .iter()
            .all(|codec| codec.compact && codec.min_output_tokens == 16)
    );
    let flows = registration::oauth::<hya_provider_grok::Bundle>();
    assert_eq!(flows.len(), 1);
    assert_eq!(flows[0].protocol_handle, 1);
    assert_eq!(flows[0].oauth_type, "grok-build");
    assert!(!flows[0].supports_loopback);
    assert_eq!(
        flows[0].default_base_url,
        "https://cli-chat-proxy.grok.com/v1"
    );
}

#[tokio::test]
async fn catalog_requests_send_the_grok_client_headers() {
    let version = format!("x-grok-client-version: {}", CLIENT_VERSION);
    let cases = [
        (
            credential("GrokToken", None),
            vec![
                "authorization: Bearer GrokToken",
                "x-xai-token-auth: xai-grok-cli",
                version.as_str(),
                "x-grok-client-identifier: grok-cli",
            ],
        ),
        (
            None,
            vec![version.as_str(), "x-grok-client-identifier: grok-cli"],
        ),
    ];
    let response = "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
    let (base_url, _, requests) = start_scripted_server(vec![response.into(); cases.len()]).await;
    for (auth, expected) in cases {
        discover_models(CatalogDiscoveryRequest::new(
            "test",
            Arc::new(GrokBuildProtocol::new(CLIENT_VERSION)),
            &base_url,
            auth,
        ))
        .await;
        let requests = requests.lock().unwrap();
        assert_eq!(catalog_headers(requests.last().unwrap()), expected);
    }
}

#[test]
fn catalog_rows_deduplicate_keep_reasoning_and_skip_media() {
    let payload = serde_json::json!({
        "object": "list",
        "data": [
            {"id": " grok-4.5 ", "reasoning_effort": "high", "reasoning_efforts": [
                {"id": "high", "value": "high"},
                {"id": "medium", "value": "medium"}
            ]},
            {"id": "grok-4.5"},
            {"id": "grok-imagine-image"},
            {"id": "grok-build-0.1"},
            " grok-string ",
            {"model": "grok-model"},
            {"name": "grok-name"},
        ]
    });
    let models = hya_provider_openai_core::codec::catalog_discovery::parse_catalog_payload(
        &GrokBuildProtocol::new(CLIENT_VERSION),
        &payload,
    )
    .unwrap();
    let ids: Vec<_> = models.iter().map(|model| model.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "grok-4.5",
            "grok-build-0.1",
            "grok-string",
            "grok-model",
            "grok-name"
        ],
    );
    assert_eq!(models[0].reasoning_default.as_deref(), Some("high"));
    assert_eq!(models[0].reasoning_variants, vec!["high", "medium"]);
}

#[tokio::test]
async fn completions_send_encrypted_reasoning_include_and_session_headers() {
    let completed = sse_ok(&[
        r#"data: {"type":"response.completed","response":{"status":"completed"}}"#,
        "data: [DONE]",
    ]);
    let efforts = [
        None,
        Some(ReasoningEffort::Off),
        Some(ReasoningEffort::High),
    ];
    let (url, _, reqs) = start_scripted_server(vec![completed; efforts.len()]).await;
    let provider = grok(&url, Some("tok"), "model");
    for effort in efforts {
        let mut r = req("grok/model");
        r.reasoning = effort;
        let _ = provider
            .stream(r, SessionId::new(), MessageId::new())
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        let cap = reqs.lock().unwrap();
        let last = cap.last().unwrap();
        let lc = last.headers.to_ascii_lowercase();
        let body: Value = serde_json::from_str(&last.body).unwrap();
        assert_eq!(
            body["include"],
            json!(["reasoning.encrypted_content"]),
            "{effort:?}"
        );
        assert!(lc.contains("authorization: bearer tok"));
        assert!(lc.contains("x-xai-token-auth: xai-grok-cli"));
        assert!(lc.contains(&format!("x-grok-client-version: {}", CLIENT_VERSION)));
        assert!(lc.contains("x-grok-client-identifier: grok-cli"));
        assert!(lc.contains("x-grok-model-override: model"));
    }
}

async fn events(response: &str) -> Vec<Result<Event, ProviderError>> {
    let (url, _rx) = start_sse_server(response.to_string()).await;
    grok(&url, Some("t"), "model")
        .stream(req("grok/model"), SessionId::new(), MessageId::new())
        .await
        .unwrap()
        .collect()
        .await
}

#[tokio::test]
async fn streams_decode_reasoning_text_and_require_a_typed_terminal() {
    let evs = events("data: {\"type\":\"response.reasoning_text.delta\",\"output_index\":0,\"delta\":\"Need a file.\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n")
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(evs.len(), 4);
    assert!(matches!(&evs[1], Event::ReasoningDelta { delta, .. } if delta == "Need a file."));
    assert!(matches!(
        &evs[3],
        Event::MessageFinished {
            finish: FinishReason::Stop,
            ..
        }
    ));
    for empty_or_done in ["data: [DONE]\n\n", ""] {
        assert!(matches!(
            events(empty_or_done).await.as_slice(),
            [Err(ProviderError::Decode(m))] if m == "Responses stream ended without response.completed or response.incomplete"
        ));
    }
}

#[tokio::test]
async fn compaction_keeps_proxy_headers_and_body() {
    let ok_json = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 13\r\nconnection: close\r\n\r\n{\"output\":[]}";
    let (url, _, reqs) = start_scripted_server(vec![ok_json.into()]).await;
    grok(&format!("{url}/v1/"), Some("GrokToken"), "grok-4.5")
        .compact_responses(&ModelRef::new("grok/grok-4.5"), &[], Some("summary"))
        .await
        .unwrap();
    let cap = reqs.lock().unwrap();
    assert!(
        cap[0]
            .raw
            .starts_with("POST /v1/responses/compact HTTP/1.1\r\n")
    );
    let version = format!("x-grok-client-version: {}", CLIENT_VERSION);
    for h in [
        "authorization: Bearer GrokToken",
        "x-xai-token-auth: xai-grok-cli",
        &version,
        "x-grok-client-identifier: grok-cli",
        "x-grok-model-override: grok-4.5",
    ] {
        assert!(cap[0].headers.lines().any(|l| l == h), "missing {h}");
    }
    assert_eq!(
        cap[0].body,
        r#"{"model":"grok-4.5","input":[{"role":"system","content":"summary"}]}"#
    );
}

#[test]
fn grok_rejects_ultra_and_persistent_reasoning_efforts() {
    let provider = grok(
        "https://cli-chat-proxy.grok.com/v1",
        Some("tok"),
        "grok-4.5",
    );
    for effort in [ReasoningEffort::Ultra, ReasoningEffort::Persistent] {
        let mut r = req("grok/grok-4.5");
        r.reasoning = Some(effort);
        let err = provider.encoded_body(r).unwrap_err();
        assert!(
            matches!(
                &err,
                ProviderError::Incompatible(msg)
                    if msg.contains("Grok does not support") && msg.contains(effort.as_str())
            ),
            "expected Incompatible error for {effort:?}, got {err:?}"
        );
    }
}

#[test]
fn grok_enforces_per_model_and_discovered_reasoning_efforts() {
    let protocol = Arc::new(GrokBuildProtocol::new(CLIENT_VERSION));
    assert_eq!(
        hya_provider_openai_core::codec::Protocol::reasoning_variant_labels(protocol.as_ref()),
        &["none", "low", "medium", "high", "xhigh"]
    );

    let catalog = hya_provider_openai_core::codec::catalog_discovery::parse_catalog_payload(
        protocol.as_ref(),
        &json!({
            "data": [
                {
                    "id": "grok-custom-pro",
                    "reasoning_effort": "medium",
                    "reasoning_efforts": ["low", "medium"]
                },
                {
                    "id": "grok-4.7"
                }
            ]
        }),
    )
    .unwrap();
    assert_eq!(catalog[0].reasoning_variants, vec!["low", "medium"]);
    assert_eq!(
        catalog[1].reasoning_variants,
        vec!["low", "medium", "high", "xhigh"]
    );

    let provider = HttpProvider::new(
        "grok",
        protocol,
        "https://cli-chat-proxy.grok.com/v1",
        credential("tok", None),
        [
            "grok-custom-pro".to_string(),
            "grok-4.3".to_string(),
            "grok-4.5".to_string(),
            "grok-4.7".to_string(),
            "grok-2".to_string(),
        ],
    )
    .unwrap();

    // Discovered model allows low/medium and rejects high/none.
    let mut ok_custom = req("grok/grok-custom-pro");
    ok_custom.reasoning = Some(ReasoningEffort::Medium);
    assert!(provider.encoded_body(ok_custom).is_ok());
    for bad in [ReasoningEffort::Off, ReasoningEffort::High] {
        let mut bad_req = req("grok/grok-custom-pro");
        bad_req.reasoning = Some(bad);
        let err = provider.encoded_body(bad_req).unwrap_err();
        assert!(
            matches!(
                &err,
                ProviderError::Incompatible(msg)
                    if msg.contains("grok-custom-pro") && msg.contains("supported: low, medium")
            ),
            "expected Incompatible for grok-custom-pro + {bad:?}, got {err:?}"
        );
    }

    // Without published levels every label goes out verbatim.
    for (model, effort) in [
        ("grok/grok-4.3", ReasoningEffort::Off),
        ("grok/grok-4.5", ReasoningEffort::Off),
        ("grok/grok-4.5", ReasoningEffort::Minimal),
        ("grok/grok-4.5", ReasoningEffort::XHigh),
        ("grok/grok-4.7", ReasoningEffort::Max),
    ] {
        let mut r = req(model);
        r.reasoning = Some(effort);
        assert_eq!(
            provider.encoded_body(r).unwrap()["reasoning"]["effort"],
            effort.as_str(),
            "{model}"
        );
    }

    // Grok 2 has no effort parameter, so `none` sends none.
    let mut r = req("grok/grok-2");
    r.reasoning = Some(ReasoningEffort::Off);
    assert!(provider.encoded_body(r).unwrap().get("reasoning").is_none());
}

/// Rows without levels get the ones in xAI's reasoning guide.
#[test]
fn grok_rows_without_levels_advertise_documented_ones() {
    let to_xhigh = ["low", "medium", "high", "xhigh"].as_slice();
    for (id, expected) in [
        ("grok-4.3", ["none", "low", "medium"].as_slice()),
        ("grok-4.5", &["low", "medium", "high"]),
        ("grok-4.6", to_xhigh),
        ("grok-4-6", to_xhigh),
        ("grok-4.7", to_xhigh),
        ("grok-4.20-multi-agent", to_xhigh),
        ("grok-4.20-0309-reasoning", &[]),
        ("grok-2", &["none"]),
    ] {
        let rows = hya_provider_openai_core::codec::catalog_discovery::parse_catalog_payload(
            &GrokBuildProtocol::new(CLIENT_VERSION),
            &json!({"data": [{"id": id}]}),
        )
        .unwrap();
        assert_eq!(rows[0].reasoning_variants, expected, "{id}");
    }
}

#[test]
fn grok_catalog_refresh_replaces_published_efforts() {
    let protocol = Arc::new(GrokBuildProtocol::new(CLIENT_VERSION));
    let provider = HttpProvider::new(
        "grok",
        protocol.clone(),
        "https://cli-chat-proxy.grok.com/v1",
        credential("tok", None),
        ["grok-custom".to_string()],
    )
    .unwrap();
    let refresh = |row: serde_json::Value| {
        hya_provider_openai_core::codec::catalog_discovery::parse_catalog_payload(
            protocol.as_ref(),
            &json!({"data": [row]}),
        )
        .unwrap();
    };
    let accepts = |effort| {
        let mut r = req("grok/grok-custom");
        r.reasoning = Some(effort);
        provider.encoded_body(r).is_ok()
    };
    refresh(json!({"id": "grok-custom", "reasoning_efforts": ["low", "medium"]}));
    assert!(!accepts(ReasoningEffort::High));
    refresh(json!({"id": "grok-custom", "reasoning_efforts": ["low", "high"]}));
    assert!(accepts(ReasoningEffort::High));
    assert!(!accepts(ReasoningEffort::Medium));
    // A row that stops publishing levels no longer limits the model.
    refresh(json!({"id": "grok-custom"}));
    assert!(accepts(ReasoningEffort::Medium));
}
