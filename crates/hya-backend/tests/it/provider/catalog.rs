//! Shared provider catalog snapshot and model-list discovery parser contracts.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use hya_backend::provider::{
    Capabilities, CatalogFailure, CatalogNotice, DiscoveredModel, ModelCatalogSource, ModelCost,
    OpenAiChatProtocol, ProviderAuthState, ProviderCatalogResult, ProviderCatalogSnapshot,
    ProviderCatalogSource, ProviderCatalogState, ProviderModel, parse_catalog_payload,
    valid_provider_id,
};
use hya_native_v3_wire::domain::ModelRef;
use serde_json::json;

fn model(provider_id: &str, model_id: &str, source: ModelCatalogSource) -> ProviderModel {
    ProviderModel {
        provider_id: provider_id.to_string(),
        model_id: model_id.to_string(),
        capabilities: Capabilities::default(),
        reasoning_variants: Vec::new(),
        reasoning_default: None,
        reasoning: None,
        display_name: None,
        source,
    }
}

fn state(
    provider_id: &str,
    source: ProviderCatalogSource,
    result: ProviderCatalogResult,
) -> ProviderCatalogState {
    ProviderCatalogState {
        provider_id: provider_id.to_string(),
        kind: "openai".to_string(),
        supports_oauth: false,
        min_output_tokens: 1,
        source,
        auth: ProviderAuthState::Unauthenticated,
        result,
    }
}

#[test]
fn catalog_snapshot_provider_and_core_unit_contracts() {
    for id in ["a", "Team_openai-2", "hya", &"a".repeat(64)] {
        assert!(valid_provider_id(id), "valid ID {id:?}");
    }
    for id in ["", "a.b", "a/b", "a b", "é", &"a".repeat(65)] {
        assert!(!valid_provider_id(id), "invalid ID {id:?}");
    }

    let provider = hya_backend::provider::DevProvider::new();
    assert_eq!(hya_backend::provider::Provider::id(&provider), "hya");
    assert!(
        hya_backend::provider::Provider::capabilities(&provider, &ModelRef::new("hya/offline"))
            .is_some()
    );
    assert!(
        hya_backend::provider::Provider::capabilities(&provider, &ModelRef::new("offline"))
            .is_none()
    );
    assert!(
        hya_backend::provider::Provider::capabilities(&provider, &ModelRef::new("hya/anything"))
            .is_none()
    );

    // Retry classification, reasoning effort parsing, OAuth redaction, registry, stream_error, media, compact.
    assert_eq!(
        hya_backend::provider::ProviderError::Transport("x".into()).retry_class(),
        hya_backend::provider::ProviderRetryClass::Transient
    );
    assert_eq!(
        hya_backend::provider::ProviderError::StreamInterrupted("x".into()).retry_class(),
        hya_backend::provider::ProviderRetryClass::InterruptedBody
    );
    assert_eq!(
        hya_backend::provider::ProviderError::Decode("unexpected EOF".into()).retry_class(),
        hya_backend::provider::ProviderRetryClass::TruncatedBody
    );
    assert_eq!(
        hya_backend::provider::ProviderError::Decode("bad".into()).retry_class(),
        hya_backend::provider::ProviderRetryClass::Terminal
    );
    assert_eq!(
        hya_backend::provider::ReasoningEffort::parse("Med"),
        Some(hya_backend::provider::ReasoningEffort::Medium)
    );
    assert_eq!(
        hya_backend::provider::ReasoningEffort::Off.openai_label("gpt-5"),
        None
    );
    assert_eq!(
        hya_backend::provider::ReasoningEffort::Max.openai_label("gpt-5"),
        Some("max")
    );
    let cred = hya_backend::provider::OAuthCredential {
        oauth_type: "t".into(),
        client_id: None,
        access_token: "secret-access".into(),
        refresh_token: "secret-refresh".into(),
        expires_at: "2099-01-01".into(),
        account_id: None,
        id_token: Some("secret-id".into()),
    };
    let dbg = format!("{cred:?}");
    assert!(!dbg.contains("secret-") && dbg.contains("[REDACTED]"));
    let reg = hya_backend::provider::registry::parse_models_dev_json(
        r#"{"openai":{"models":{"gpt-5":{"name":" GPT\u0007 5 ","compat":{"headers":{"x-bad":"1"}},"cost":{"input":1.0,"output":2.0}},"bad":"skip"}}}"#,
    )
    .unwrap();
    let gm = reg.get("openai-compatible", "gpt-5").unwrap();
    assert_eq!(gm.name.as_deref(), Some("GPT 5"));
    assert!(gm.compat.headers.is_empty());
    let emb = hya_backend::provider::registry::embedded_registry();
    for preset_id in [
        "deepseek/deepseek-v4.1-flash-1017@preset/dpsk-pin",
        "deepseek/deepseek-v4.1-flash-1017@preset/dpsk-pin#max",
        "deepseek-v4.1-flash",
    ] {
        let m = emb
            .get("openai-compatible", preset_id)
            .or_else(|| emb.get_by_model_id(preset_id))
            .unwrap();
        assert_eq!(m.limit.context, Some(1_048_576), "{preset_id}");
        assert_eq!(m.compat.require_reasoning_replay, Some(true), "{preset_id}");
    }
    let harbor_http = hya_backend::provider::HttpProvider::new_openai_chat(
        "harbor",
        "http://127.0.0.1:9/v1",
        None,
        ["deepseek/deepseek-v4.1-flash-1017@preset/dpsk-pin".to_string()],
    )
    .unwrap();
    let harbor_caps = hya_backend::provider::Provider::capabilities(
        &harbor_http,
        &ModelRef::new("harbor/deepseek/deepseek-v4.1-flash-1017@preset/dpsk-pin"),
    )
    .unwrap();
    assert_eq!(harbor_caps.max_context, 1_048_576);
    let se = hya_backend::provider::stream_error::classify_error_frame(
        &json!({"type": "rate_limit_error", "message": "slow", "retry_after": 99}),
        &json!({}),
        "fb",
    );
    assert!(matches!(
        se,
        hya_backend::provider::ProviderError::HttpStatus { status: 429, retry_after: Some(d), .. } if d.as_secs() == 30
    ));
    assert_eq!(
        hya_backend::provider::media::base64_decoded_size("aGVsbG8="),
        Some(5)
    );
    assert_eq!(
        hya_backend::provider::media::base64_decoded_size("not!base64"),
        None
    );
    let compact =
        hya_backend::provider::format_responses_compact_system(&[json!({"type": "message"})]);
    assert_eq!(
        hya_backend::provider::parse_responses_compact_items(&compact).unwrap(),
        Some(vec![json!({"type": "message"})])
    );

    // 1. Sorts, deduplicates, preserves provenance & zero-row provider state.
    let live = ProviderCatalogSnapshot::build(
        vec![
            model("zeta", "same", ModelCatalogSource::Configured),
            model("alpha", "z", ModelCatalogSource::Discovered),
            model("alpha", "a", ModelCatalogSource::Discovered),
            model("zeta", "same", ModelCatalogSource::Configured),
        ],
        vec![
            state(
                "zeta",
                ProviderCatalogSource::Configured,
                ProviderCatalogResult::Models,
            ),
            state(
                "empty",
                ProviderCatalogSource::None,
                ProviderCatalogResult::Empty,
            ),
            state(
                "alpha",
                ProviderCatalogSource::Discovered,
                ProviderCatalogResult::Models,
            ),
        ],
        Some(ModelRef::new("alpha/a")),
    );
    assert_eq!(
        live.models()
            .iter()
            .map(|r| (format!("{}/{}", r.provider_id, r.model_id), r.source))
            .collect::<Vec<_>>(),
        [
            ("alpha/a".to_string(), ModelCatalogSource::Discovered),
            ("alpha/z".to_string(), ModelCatalogSource::Discovered),
            ("zeta/same".to_string(), ModelCatalogSource::Configured),
        ]
    );
    assert_eq!(
        live.providers()
            .iter()
            .map(|p| p.provider_id.as_str())
            .collect::<Vec<_>>(),
        ["alpha", "empty", "zeta"]
    );
    assert_eq!(live.default_model(), &ModelRef::new("alpha/a"));
    assert!(live.notice().is_none());

    // 2. Empty snapshot injects canonical hya/offline row & notice; replaces declared hya state.
    let empty = ProviderCatalogSnapshot::build(
        Vec::new(),
        vec![state(
            "openai",
            ProviderCatalogSource::None,
            ProviderCatalogResult::Unavailable,
        )],
        None,
    );
    assert_eq!(empty.models().len(), 1);
    assert_eq!(empty.models()[0].source, ModelCatalogSource::Offline);
    assert_eq!(empty.default_model().as_str(), "hya/offline");
    assert!(matches!(
        empty.notice(),
        Some(CatalogNotice::ConfigureProvider { .. })
    ));
    assert_eq!(
        empty
            .providers()
            .iter()
            .map(|p| p.provider_id.as_str())
            .collect::<Vec<_>>(),
        ["hya", "openai"]
    );

    let replaced_hya = ProviderCatalogSnapshot::build(
        Vec::new(),
        vec![state(
            "hya",
            ProviderCatalogSource::None,
            ProviderCatalogResult::Unavailable,
        )],
        None,
    );
    assert_eq!(replaced_hya.providers().len(), 1);
    assert_eq!(
        replaced_hya.providers()[0].source,
        ProviderCatalogSource::Offline
    );
    assert_eq!(
        replaced_hya.providers()[0].auth,
        ProviderAuthState::NotApplicable
    );
    assert_eq!(
        replaced_hya.providers()[0].result,
        ProviderCatalogResult::Offline
    );

    // 3. Live snapshot strips offline rows/providers; remote rows cannot claim hya/offline.
    let live_stripped = ProviderCatalogSnapshot::build(
        vec![
            model("hya", "offline", ModelCatalogSource::Offline),
            model("openai", "gpt", ModelCatalogSource::Configured),
        ],
        vec![
            state(
                "hya",
                ProviderCatalogSource::Offline,
                ProviderCatalogResult::Offline,
            ),
            state(
                "openai",
                ProviderCatalogSource::Configured,
                ProviderCatalogResult::Models,
            ),
        ],
        None,
    );
    assert_eq!(live_stripped.models().len(), 1);
    assert_eq!(
        live_stripped.models()[0].source,
        ModelCatalogSource::Configured
    );
    assert!(
        !live_stripped
            .providers()
            .iter()
            .any(|p| p.provider_id == "hya")
    );

    let reserved = ProviderCatalogSnapshot::build(
        vec![model("hya", "offline", ModelCatalogSource::Discovered)],
        Vec::new(),
        Some(ModelRef::new("hya/offline")),
    );
    assert_eq!(reserved.models().len(), 1);
    assert_eq!(reserved.models()[0].source, ModelCatalogSource::Offline);

    // 4. Default falls back to snapshot member and canonicalizes unique bare names.
    for requested in ["missing/model", "gpt"] {
        let snap = ProviderCatalogSnapshot::build(
            vec![model("openai", "gpt", ModelCatalogSource::Configured)],
            Vec::new(),
            Some(ModelRef::new(requested)),
        );
        assert_eq!(
            snap.default_model(),
            &ModelRef::new("openai/gpt"),
            "requested={requested}"
        );
    }
}

#[test]
fn catalog_discovery_parses_provider_payloads_and_metadata() {
    // OpenAI data ids with trim, dedup, empty drop, and case sensitivity.
    let openai = parse_catalog_payload(
        &OpenAiChatProtocol,
        &json!({"data": [{"id": " gpt-5 "}, {"id": "gpt-5"}, {"id": ""}, {"id": "GPT-5"}]}),
    )
    .unwrap();
    assert_eq!(
        openai,
        vec![
            DiscoveredModel {
                id: "gpt-5".into(),
                ..DiscoveredModel::default()
            },
            DiscoveredModel {
                id: "GPT-5".into(),
                ..DiscoveredModel::default()
            },
        ]
    );

    let gateway = parse_catalog_payload(
        &OpenAiChatProtocol,
        &json!({"data": [{
            "id": "vendor/model",
            "name": "Vendor Model",
            "context_length": 131_072,
            "top_provider": {"max_completion_tokens": 8_192}
        }]}),
    )
    .unwrap();
    assert_eq!(gateway[0].display_name.as_deref(), Some("Vendor Model"));
    assert_eq!(gateway[0].context_limit, Some(131_072));
    assert_eq!(gateway[0].output_limit, Some(8_192));

    for payload in [
        json!({ "data": [{ "slug": "guessed" }] }),
        json!({ "models": [] }),
    ] {
        assert_eq!(
            parse_catalog_payload(&OpenAiChatProtocol, &payload).unwrap_err(),
            CatalogFailure::Schema,
            "{payload}"
        );
    }
}

#[test]
fn catalog_discovery_drops_invalid_prices() {
    let rows = parse_catalog_payload(
        &OpenAiChatProtocol,
        &json!({"data": [
            {"id": "negative", "pricing": {"prompt": "-1", "completion": "-1"}},
            {"id": "nan", "pricing": {"prompt": "NaN", "completion": "0.000002"}},
            {"id": "inf", "pricing": {"prompt": "0.000001", "completion": "inf"}},
            {"id": "negative-cost", "cost": {"input": -5.0, "output": 7.5}},
            {"id": "bad-cache", "pricing": {
                "prompt": "0.000001", "completion": "0.000002", "input_cache_read": "-1"
            }}
        ]}),
    )
    .unwrap();
    let costs: Vec<_> = rows.iter().map(|r| (r.id.as_str(), r.cost)).collect();
    assert_eq!(
        costs,
        [
            ("negative", None),
            ("nan", None),
            ("inf", None),
            ("negative-cost", None),
            (
                "bad-cache",
                Some(ModelCost {
                    input: 1.0,
                    output: 2.0,
                    cache_read: None,
                    cache_write: None,
                })
            ),
        ]
    );
}
