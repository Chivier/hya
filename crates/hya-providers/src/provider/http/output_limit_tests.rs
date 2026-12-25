//! Per-model output limits shape the OpenAI-compatible max-tokens field and
//! the catalog rows.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use hya_domain::domain::{AgentName, Message, MessageId, ModelRef, Part, PartId};
use serde_json::Value;

use std::sync::Arc;

use super::{HttpProvider, ModelLimitOverride};
use crate::provider::{
    CompletionRequest, OpenAiChatProtocol, Protocol, Provider as _, ReasoningEffort,
    RouteCredential,
};

const LIMITED: &str = "glm-5.3-flash";
const UNLIMITED: &str = "glm-5.3";

fn route(protocol: impl Protocol + 'static, output: u32) -> HttpProvider {
    HttpProvider::new(
        "12th",
        Arc::new(protocol),
        "https://api.12th.day/v1",
        Some(RouteCredential::new("key", None)),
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

fn request(model: &str, max: Option<u32>, reasoning: Option<ReasoningEffort>) -> CompletionRequest {
    CompletionRequest {
        model: ModelRef::new(model),
        system: None,
        messages: Vec::new(),
        tools: Vec::new(),
        temperature: None,
        max_output_tokens: max,
        reasoning,
        headers: Default::default(),
        account_selector: None,
        skip_transient_retry: false,
    }
}

fn body(route: &HttpProvider, req: CompletionRequest) -> Value {
    route.encoded_body(req).unwrap()
}

#[test]
fn output_limits_shape_max_tokens_and_catalog_rows() {
    let route = route(OpenAiChatProtocol, 131_072);
    assert_eq!(
        body(&route, request(LIMITED, None, None))["max_tokens"],
        131_072
    );
    assert_eq!(
        body(&route, request(LIMITED, Some(500_000), None))["max_tokens"],
        131_072
    );
    let unknown = body(&route, request(UNLIMITED, None, None));
    assert!(unknown.get("max_tokens").is_none(), "got {unknown}");
    assert_eq!(
        body(&route, request(UNLIMITED, Some(64), None))["max_tokens"],
        64
    );
    let caps = route
        .capabilities(&ModelRef::new("12th/glm-5.3-flash"))
        .unwrap();
    assert_eq!((caps.max_output, caps.max_context), (131_072, 1_048_576));
    let row = route
        .catalog()
        .into_iter()
        .find(|row| row.model_id == LIMITED)
        .unwrap();
    assert_eq!(row.capabilities.max_output, 131_072);
}

#[test]
fn bulk_route_matches_column_overrides_and_preserves_exact_ids() {
    use crate::provider::{ModelCatalogSource, ModelMetadata, RouteModel};

    let id = LIMITED.to_owned();
    let alias = format!("12th/{id}");
    let ids = [id.clone(), alias.clone()];
    let meta = ModelMetadata {
        tools: Some(false),
        prompt_cache: Some(false),
        ..Default::default()
    };
    let limit = ModelLimitOverride {
        context: 0,
        output: 77,
    };
    let effort = ReasoningEffort::High;
    let legacy = HttpProvider::new_openai_chat("12th", "https://example.com", None, ids)
        .unwrap()
        .with_model_metadata([(id.clone(), meta.clone())])
        .with_model_sources([(id.clone(), ModelCatalogSource::Discovered)])
        .with_model_reasoning_variants([(id.clone(), vec!["high".into()])])
        .with_model_reasoning_defaults([(id.clone(), Some(effort))])
        .with_model_limits([(id.clone(), limit.clone())])
        .with_model_image_input([(id.clone(), false)])
        .with_model_display_names([(id.clone(), "Flash".into())])
        .with_model_reasoning_declared([(id.clone(), true)]);
    let bulk = route(OpenAiChatProtocol, 1).with_models([
        (alias.clone(), RouteModel::default()),
        (
            id.clone(),
            RouteModel {
                metadata: meta,
                limit: Some(limit),
                source: Some(ModelCatalogSource::Discovered),
                reasoning_variants: Some(vec!["high".into()]),
                reasoning_default: Some(effort),
                image_input: Some(false),
                display_name: Some("Flash".into()),
                reasoning_declared: Some(true),
            },
        ),
    ]);
    assert_eq!(bulk.catalog(), legacy.catalog());
    let model = ModelRef::new(format!("{id}#high"));
    assert_eq!(bulk.capabilities(&model), legacy.capabilities(&model));
    assert_eq!(bulk.reasoning_default(&model), Some(effort));
    assert_eq!(
        bulk.supports_reasoning_effort(&model, ReasoningEffort::Low),
        Some(false)
    );
    assert_eq!(
        bulk.capabilities(&ModelRef::new(alias)).unwrap().max_output,
        0
    );
    let reset = bulk.with_model_reasoning_defaults([(UNLIMITED.into(), Some(effort))]);
    assert_eq!(reset.reasoning_default(&model), None);
    assert!(reset.capabilities(&ModelRef::new(UNLIMITED)).is_none());
}

#[test]
fn empty_reasoning_content_goes_only_to_models_that_take_it() {
    let sent = |id: &str| {
        let route = HttpProvider::new_openai_chat("gw", "https://example.com", None, [id.into()])
            .unwrap()
            .with_model_reasoning_declared([(id.into(), true)]);
        let mut req = request(id, None, Some(ReasoningEffort::High));
        req.messages = vec![Message::Assistant {
            id: MessageId::new(),
            agent: AgentName::new("build"),
            model: ModelRef::new(id),
            parts: vec![Part::Text {
                id: PartId::new(),
                text: "ok".into(),
            }],
            finish: None,
            tokens: None,
            last_round: None,
            last_step_start: None,
        }];
        body(&route, req)["messages"][0]
            .get("reasoning_content")
            .cloned()
    };
    for id in ["magistral-medium-latest", "ft:o4-mini:org::id", "azure-o4"] {
        assert_eq!(sent(id), None, "{id}");
    }
    for id in ["glm-5.3", "moonshotai/kimi-k3", "deepseek-flash"] {
        assert_eq!(sent(id), Some("".into()), "{id}");
    }
}
