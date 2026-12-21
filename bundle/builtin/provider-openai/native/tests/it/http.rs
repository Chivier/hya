//! OpenAI Responses over the HTTP transport: auth and catalog
//! headers, model lists, reasoning include, stream decoding, terminal
//! output, in-stream errors, and `/responses/compact`.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::fixtures::{CatalogDiscoveryRequest, HttpProvider, discover_models};
use crate::fixtures::{
    captured_request, catalog_headers, credential, fast_retry, request as req, sse_ok,
    start_scripted_server, start_sse_server,
};
use futures::StreamExt as _;
use hya_bus::{
    AgentName, Envelope, Event, EventSeq, FinishReason, Message, MessageId, ModelRef, Part, PartId,
    PartProjection, Projection, Role, SessionId, SessionKind, TokenUsage, ToolCallId, ToolName,
    ToolPartState, ToolSchema,
};
use hya_provider_openai::OpenAiResponsesProtocol;
use hya_provider_openai_core::codec::{
    CompletionRequest, Protocol, ProviderError, ReasoningEffort,
};
use serde_json::{Value, json};

fn route(
    id: &str,
    base_url: &str,
    key: Option<String>,
    models: impl IntoIterator<Item = String>,
) -> Result<HttpProvider, ProviderError> {
    HttpProvider::new(
        id,
        Arc::new(OpenAiResponsesProtocol),
        base_url,
        key.and_then(|key| credential(&key, None)),
        models,
    )
}

async fn response_events(response: &str) -> Vec<Result<Event, ProviderError>> {
    let (base_url, _rx) = start_sse_server(response.to_string()).await;
    let provider = route(
        "test",
        &base_url,
        Some("test-token".into()),
        ["model".into()],
    )
    .unwrap();
    provider
        .stream(req("test/model"), SessionId::new(), MessageId::new())
        .await
        .unwrap()
        .collect()
        .await
}

#[tokio::test]
async fn catalog_requests_send_bearer_auth() {
    let response = "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
    let (base_url, _, requests) = start_scripted_server(vec![response.into()]).await;
    discover_models(CatalogDiscoveryRequest::new(
        "test",
        Arc::new(OpenAiResponsesProtocol),
        &base_url,
        credential("ResponseToken", None),
    ))
    .await;
    let requests = requests.lock().unwrap();
    assert_eq!(
        catalog_headers(requests.last().unwrap()),
        ["authorization: Bearer ResponseToken"]
    );
}

#[test]
fn model_lists_use_model_resources() {
    let responses = OpenAiResponsesProtocol
        .models_url("https://gateway.example/v1/responses")
        .unwrap();
    assert_eq!(responses, "https://gateway.example/v1/models");
    assert_eq!(
        hya_provider_openai_core::codec::catalog_discovery::parse_catalog_payload(
            &OpenAiResponsesProtocol,
            &json!({ "models": [] })
        )
        .unwrap_err(),
        hya_provider_openai_core::codec::CatalogFailure::Schema
    );
}

#[tokio::test]
async fn responses_sends_non_strict_function_tools() {
    let response =
        sse_ok(&[r#"data: {"type":"response.completed","response":{"status":"completed"}}"#]);
    let (url, _, requests) = start_scripted_server(vec![response]).await;
    let provider = route("openai", &url, Some("token".into()), ["model".into()]).unwrap();
    let schemas = [
        (
            "read",
            json!({
                "type": "object",
                "properties": {"path": {"type": "string"}, "limit": {"type": ["integer", "null"]}},
                "required": ["path"],
            }),
        ),
        (
            "search",
            json!({
                "type": "object",
                "properties": {"query": {"$ref": "#/$defs/Query"}},
                "required": ["query"],
                "$defs": {"Query": {"type": "object", "properties": {"text": {"type": "string"}}}},
            }),
        ),
    ];
    let mut request = req("openai/model");
    request.tools = schemas
        .iter()
        .map(|(name, schema)| ToolSchema {
            name: ToolName::new(*name),
            description: format!("Run {name}"),
            input_schema: schema.clone(),
            output_schema: None,
        })
        .collect();

    let events: Vec<_> = provider
        .stream(request, SessionId::new(), MessageId::new())
        .await
        .unwrap()
        .collect()
        .await;
    assert!(events.iter().all(Result::is_ok), "{events:?}");

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].raw.starts_with("POST /responses HTTP/1.1\r\n"));
    let body: Value = serde_json::from_str(&requests[0].body).unwrap();
    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), schemas.len());
    for (tool, (name, schema)) in tools.iter().zip(schemas) {
        assert_eq!(tool["type"], "function");
        assert_eq!(tool["name"], name);
        assert_eq!(tool["parameters"], schema);
        assert_eq!(tool["strict"], false, "{name}");
    }
}

#[tokio::test]
async fn responses_reasoning_efforts() {
    // OpenAI Responses across None + all 7 ReasoningEfforts.
    let completed = sse_ok(&[
        r#"data: {"type":"response.completed","response":{"status":"completed"}}"#,
        "data: [DONE]",
    ]);
    let efforts = [
        None,
        Some(ReasoningEffort::Off),
        Some(ReasoningEffort::Minimal),
        Some(ReasoningEffort::Low),
        Some(ReasoningEffort::Medium),
        Some(ReasoningEffort::High),
        Some(ReasoningEffort::XHigh),
        Some(ReasoningEffort::Max),
    ];
    let (r_url, _, r_reqs) = start_scripted_server(vec![completed.clone(); efforts.len()]).await;
    let r_prov = route("openai", &r_url, Some("t".into()), ["gpt-5.6-sol".into()]).unwrap();
    for effort in efforts {
        let mut r = req("openai/gpt-5.6-sol");
        r.system = Some("be terse".into());
        r.reasoning = effort;
        let _ = r_prov
            .stream(r, SessionId::new(), MessageId::new())
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
    }
    for (effort, cap) in efforts.into_iter().zip(r_reqs.lock().unwrap().iter()) {
        assert!(cap.raw.starts_with("POST /responses HTTP/1.1\r\n"));
        let b: Value = serde_json::from_str(&cap.body).unwrap();
        assert_eq!(
            (
                b["model"].as_str(),
                b["stream"].as_bool(),
                b["store"].as_bool()
            ),
            (Some("gpt-5.6-sol"), Some(true), Some(false))
        );
        match effort {
            None => assert!(b.get("reasoning").is_none() && b.get("include").is_none()),
            Some(ReasoningEffort::Off) => {
                assert_eq!(b["reasoning"], json!({"effort": "none", "summary": "auto"}));
                assert!(b.get("include").is_none());
            }
            Some(e) => {
                assert_eq!(
                    b["reasoning"],
                    json!({"effort": e.as_str(), "summary": "auto"})
                );
                assert_eq!(b["include"], json!(["reasoning.encrypted_content"]));
            }
        }
    }

    for unsupported in [ReasoningEffort::Ultra, ReasoningEffort::Persistent] {
        let mut r = req("openai/gpt-5.6-sol");
        r.reasoning = Some(unsupported);
        let err = r_prov.encoded_body(r).unwrap_err();
        assert!(
            matches!(
                &err,
                ProviderError::Incompatible(msg)
                    if msg.contains("OpenAI Responses (`openai-response`) does not support")
                        && msg.contains(unsupported.as_str())
            ),
            "expected Incompatible for {unsupported:?}, got {err:?}"
        );
    }

    // Catalog discovery preserves per-model reasoning metadata when published.
    let discovered = hya_provider_openai_core::codec::catalog_discovery::parse_catalog_payload(
        &OpenAiResponsesProtocol,
        &json!({
            "data": [
                {
                    "id": "o3",
                    "default_reasoning_level": "medium",
                    "supported_reasoning_levels": [
                        {"effort": "low"},
                        {"effort": "medium"},
                        {"effort": "high"}
                    ]
                },
                {
                    "id": "gpt-5.6-sol",
                    "reasoning_effort": "high",
                    "reasoning_efforts": ["none", "low", "medium", "high", "xhigh", "max"]
                }
            ]
        }),
    )
    .unwrap();
    assert_eq!(discovered[0].reasoning_default.as_deref(), Some("medium"));
    assert_eq!(
        discovered[0].reasoning_variants,
        vec!["low", "medium", "high"]
    );
    assert_eq!(discovered[1].reasoning_default.as_deref(), Some("high"));
    assert_eq!(
        discovered[1].reasoning_variants,
        vec!["none", "low", "medium", "high", "xhigh", "max"]
    );

    // Non-reasoning GPT-4o / GPT-4.1 and o-series effort bounds return Incompatible errors.
    let strict_prov = route(
        "openai",
        "https://api.openai.com/v1",
        Some("t".into()),
        [
            "gpt-4o".into(),
            "gpt-4.1".into(),
            "o3".into(),
            "o4-mini".into(),
        ],
    )
    .unwrap();
    for non_reasoning in ["openai/gpt-4o", "openai/gpt-4.1"] {
        for effort in [ReasoningEffort::Off, ReasoningEffort::High] {
            let mut r = req(non_reasoning);
            r.reasoning = Some(effort);
            let err = strict_prov.encoded_body(r).unwrap_err();
            assert!(
                matches!(&err, ProviderError::Incompatible(msg) if msg.contains("does not support")),
                "expected Incompatible for {non_reasoning} + {effort:?}, got {err:?}"
            );
        }
    }
    for o_model in ["openai/o3", "openai/o4-mini"] {
        let mut ok_req = req(o_model);
        ok_req.reasoning = Some(ReasoningEffort::High);
        assert!(strict_prov.encoded_body(ok_req).is_ok());

        for bad in [
            ReasoningEffort::Off,
            ReasoningEffort::Minimal,
            ReasoningEffort::XHigh,
            ReasoningEffort::Max,
        ] {
            let mut bad_req = req(o_model);
            bad_req.reasoning = Some(bad);
            let err = strict_prov.encoded_body(bad_req).unwrap_err();
            assert!(
                matches!(
                    &err,
                    ProviderError::Incompatible(msg)
                        if msg.contains("supported: low, medium, high")
                ),
                "expected Incompatible for {o_model} + {bad:?}, got {err:?}"
            );
        }
    }
}

#[tokio::test]
async fn responses_in_stream_failure_is_not_replayed() {
    let failed = r#"data: {"type":"response.failed","response":{"error":{"code":"server_error","message":"The server had an error"}}}"#;
    let ok = sse_ok(&[r#"data: {"type":"response.completed","response":{"status":"completed"}}"#]);
    let (url, conns, _) = start_scripted_server(vec![sse_ok(&[failed]), ok]).await;
    let provider = route("p", &url, Some("t".into()), ["gpt-5".into()])
        .unwrap()
        .with_retry(fast_retry(5));
    let events: Vec<_> = provider
        .stream(req("gpt-5"), SessionId::new(), MessageId::new())
        .await
        .unwrap()
        .collect()
        .await;
    assert_eq!(conns.load(Ordering::SeqCst), 1);
    assert!(matches!(events.as_slice(), [Err(_)]), "{events:?}");
}

#[tokio::test]
async fn responses_compaction_posts_input_items_to_responses_compact() {
    let ok_json = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 25\r\nconnection: close\r\n\r\n{\"output\":[{\"type\":\"x\"}]}";
    let (url, _, reqs) = start_scripted_server(vec![ok_json.into()]).await;
    let oai = route(
        "openai",
        &format!("{url}/v1/"),
        Some("tok".into()),
        ["gpt-5".into()],
    )
    .unwrap();
    let window = oai
        .compact_responses(&ModelRef::new("gpt-5"), &[], Some("summary"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(window.items, [json!({"type": "x"})]);
    let cap = reqs.lock().unwrap();
    assert!(
        cap[0]
            .raw
            .starts_with("POST /v1/responses/compact HTTP/1.1\r\n")
    );
    assert!(
        cap[0]
            .headers
            .lines()
            .any(|l| l == "authorization: Bearer tok")
    );
    assert_eq!(
        cap[0].body,
        r#"{"model":"gpt-5","input":[{"role":"system","content":"summary"}]}"#
    );
}

#[tokio::test]
async fn http_provider_responses_stream_decoding_reasoning_tools_errors_and_replay() {
    // 1. reasoning_text.delta + typed terminal.
    let grok_sse = "data: {\"type\":\"response.reasoning_text.delta\",\"output_index\":0,\"delta\":\"Need a file.\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n";
    let grok_evs = response_events(grok_sse)
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(grok_evs.len(), 4);
    assert!(matches!(&grok_evs[1], Event::ReasoningDelta { delta, .. } if delta == "Need a file."));
    assert!(matches!(
        &grok_evs[3],
        Event::MessageFinished {
            finish: FinishReason::Stop,
            ..
        }
    ));

    // 2. Responses streams require a typed terminal and report malformed JSON.
    for empty_or_done in ["data: [DONE]\n\n", ""] {
        let evs = response_events(empty_or_done).await;
        assert!(matches!(
            evs.as_slice(),
            [Err(ProviderError::Decode(m))] if m == "Responses stream ended without response.completed or response.incomplete"
        ));
    }
    assert!(matches!(
        response_events("data: {not-json}\n\n").await.as_slice(),
        [Err(ProviderError::Json(_))]
    ));

    // 3. Nested response.failed surfaces error message.
    let failed = response_events(
        "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"quota exhausted\"}}}\n\n",
    )
    .await;
    assert!(matches!(failed.as_slice(), [Err(ProviderError::Http(m))] if m == "quota exhausted"));

    // 4. Full Responses decoding: reasoning summary + encrypted_content + 2 parallel tools + text + normalized usage.
    let sse = [
        r#"data: {"type":"response.reasoning_summary_text.delta","output_index":0,"summary_index":0,"delta":"Need a file."}"#,
        r#"data: {"type":"response.output_item.done","output_index":0,"item":{"id":"rs_123","type":"reasoning","summary":[{"type":"summary_text","text":"Need a file."}],"encrypted_content":"opaque"}}"#,
        r#"data: {"type":"response.output_item.added","output_index":1,"item":{"id":"fc_123","type":"function_call","call_id":"call_provider","name":"read","arguments":"","status":"in_progress"}}"#,
        r#"data: {"type":"response.output_item.added","output_index":2,"item":{"id":"fc_456","type":"function_call","call_id":"call_provider_2","name":"search","arguments":"","status":"in_progress"}}"#,
        r#"data: {"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"path\":\"a.txt\"}"}"#,
        r#"data: {"type":"response.function_call_arguments.delta","output_index":2,"delta":"{\"query\":\"needle\"}"}"#,
        r#"data: {"type":"response.output_item.done","output_index":1,"item":{"id":"fc_123","type":"function_call","call_id":"call_provider","name":"read","arguments":"{\"path\":\"a.txt\"}","status":"completed"}}"#,
        r#"data: {"type":"response.output_item.done","output_index":2,"item":{"id":"fc_456","type":"function_call","call_id":"call_provider_2","name":"search","arguments":"{\"query\":\"needle\"}","status":"completed"}}"#,
        r#"data: {"type":"response.output_text.delta","output_index":3,"content_index":0,"delta":"Reading"}"#,
        r#"data: {"type":"response.output_text.done","output_index":3,"content_index":0,"text":"Reading"}"#,
        r#"data: {"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":11,"input_tokens_details":{"cached_tokens":3},"output_tokens":7,"output_tokens_details":{"reasoning_tokens":2}}}}"#,
        r#"data: {"type":"response.completed","response":{"status":"completed"}}"#,
    ]
    .join("\n\n")
        + "\n\n";
    let (url, _rx) = start_sse_server(sse).await;
    let p = route("openai", &url, Some("t".into()), ["gpt-5.6-sol".into()]).unwrap();
    let mut r = req("openai/gpt-5.6-sol");
    r.reasoning = Some(ReasoningEffort::Low);
    let evs: Vec<Event> = p
        .stream(r, SessionId::new(), MessageId::new())
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(evs.len(), 13);
    assert_eq!(serde_json::to_value(&evs[0]).unwrap()["reason"], "low");
    assert!(matches!(
        &evs[12],
        Event::MessageFinished {
            finish: FinishReason::ToolCalls,
            tokens: Some(TokenUsage {
                input: 8,
                output: 7,
                reasoning: 2,
                cache_read: 3,
                cache_write: 0,
                reasoning_unknown: false
            }),
            ..
        }
    ));

    // 5. Replays completed Responses reasoning + tool round verbatim over HTTP.
    let (rep_url, rep_rx) = start_sse_server(
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n"
            .into(),
    )
    .await;
    let rep_p = route("openai", &rep_url, Some("t".into()), ["gpt-5.6-sol".into()]).unwrap();
    let call_id = ToolCallId::new();
    let pdata = json!({"id": "rs_123", "type": "reasoning", "summary": [{"type": "summary_text", "text": "Need a file."}], "encrypted_content": "opaque"});
    let rep_req = CompletionRequest {
        reasoning: Some(ReasoningEffort::Medium),
        messages: vec![
            Message::User {
                id: MessageId::new(),
                parts: vec![Part::Text {
                    id: PartId::new(),
                    text: "read a.txt".into(),
                }],
            },
            Message::Assistant {
                id: MessageId::new(),
                agent: AgentName::new("build"),
                model: ModelRef::new("openai/gpt-5.6-sol"),
                parts: vec![
                    Part::Reasoning {
                        id: PartId::new(),
                        text: "Need a file.".into(),
                        provider_data: Some(pdata.clone()),
                    },
                    Part::Tool {
                        id: PartId::new(),
                        call_id,
                        name: ToolName::new("read"),
                        state: ToolPartState::Completed {
                            input: json!({"path": "a.txt"}),
                            output: json!("contents"),
                            time_ms: 3,
                        },
                        provider_data: None,
                    },
                ],
                finish: Some(FinishReason::ToolCalls),
                tokens: None,
                last_round: None,
                last_step_start: None,
            },
        ],
        ..req("openai/gpt-5.6-sol")
    };
    let _ = rep_p
        .stream(rep_req, SessionId::new(), MessageId::new())
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await;
    let body: Value = serde_json::from_str(&captured_request(rep_rx).await.body).unwrap();
    assert_eq!(body["input"][1], pdata);
    assert_eq!(body["input"][2]["call_id"], call_id.to_string());
    assert_eq!(body["input"][3]["output"], "contents");
}

#[tokio::test]
async fn http_provider_responses_terminal_output_and_summary_edge_cases() {
    // 1. Terminal output closes unfinished reasoning (streamed or unstreamed) once, and never recloses finished reasoning.
    let item = json!({"id": "rs_1", "type": "reasoning", "summary": [{"type": "summary_text", "text": "Plan."}], "encrypted_content": "opaque"});
    let completed = json!({"type": "response.completed", "response": {"status": "completed", "output": [item, {"type": "message", "content": []}], "input_transformations": [{"action": "removed", "type": "reasoning", "reason": "prefix_mismatch"}]}});
    for streamed in [
        "",
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\"summary_index\":0,\"delta\":\"Plan.\"}\n\n",
    ] {
        let evs = response_events(&format!("{streamed}data: {completed}\n\n"))
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            evs.iter()
                .filter(|e| matches!(e, Event::ReasoningEnd { .. }))
                .count(),
            1
        );
        assert!(evs.iter().any(
            |e| matches!(e, Event::ReasoningEnd { provider_data: Some(d), .. } if d == &item)
        ));
    }
    let already_closed = concat!(
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\"summary_index\":0,\"delta\":\"Plan.\"}\n\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"encrypted_content\":\"opaque\"}}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"id\":\"rs_1\",\"type\":\"reasoning\",\"encrypted_content\":\"opaque\"}]}}\n\n",
    );
    let closed_evs = response_events(already_closed)
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        closed_evs
            .iter()
            .filter(|e| matches!(e, Event::ReasoningEnd { .. }))
            .count(),
        1
    );

    // 2. Announced reasoning keeps its place before a streamed call when folded and replayed;
    //    unannounced terminal reasoning after streamed call is skipped.
    let reasoning =
        json!({"id": "rs_1", "type": "reasoning", "summary": [], "encrypted_content": "opaque"});
    let fc = json!({"id": "fc_1", "type": "function_call", "call_id": "call_up", "name": "read", "arguments": "{\"path\":\"a.txt\"}"});
    let announced_sse = [
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": "rs_1", "type": "reasoning", "summary": []}}),
        json!({"type": "response.output_item.added", "output_index": 1, "item": {"id": "fc_1", "type": "function_call", "call_id": "call_up", "name": "read", "arguments": ""}}),
        json!({"type": "response.output_item.done", "output_index": 1, "item": fc}),
        json!({"type": "response.completed", "response": {"status": "completed", "output": [reasoning, fc]}}),
    ]
    .iter()
    .map(|f| format!("data: {f}\n\n"))
    .collect::<String>();
    let (session, user, message) = (SessionId::new(), MessageId::new(), MessageId::new());
    let (u, _) = start_sse_server(announced_sse).await;
    let p = route("openai", &u, Some("t".into()), ["model".into()]).unwrap();
    let mut r = req("openai/model");
    r.reasoning = Some(ReasoningEffort::High);
    let decoded: Vec<Event> = p
        .stream(r, session, message)
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<_, _>>()
        .unwrap();
    let (tool_part, call) = decoded
        .iter()
        .find_map(|e| match e {
            Event::ToolCallRequested { part, call, .. } => Some((*part, *call)),
            _ => None,
        })
        .unwrap();
    let user_part = PartId::new();
    let mut log = vec![
        Event::SessionCreated {
            session,
            parent: None,
            agent: AgentName::new("build"),
            model: ModelRef::new("openai/model"),
            workdir: "/tmp".into(),
            project: None,
            kind: SessionKind::Project,
        },
        Event::MessageStarted {
            session,
            message: user,
            role: Role::User,
            agent: None,
            model: None,
        },
        Event::TextStart {
            session,
            message: user,
            part: user_part,
        },
        Event::TextDelta {
            session,
            message: user,
            part: user_part,
            delta: "read a.txt".into(),
        },
        Event::MessageStarted {
            session,
            message,
            role: Role::Assistant,
            agent: None,
            model: None,
        },
    ];
    log.extend(decoded);
    log.push(Event::ToolResult {
        authorization: None,
        session,
        message,
        part: tool_part,
        call,
        output: json!("contents"),
        time_ms: 3,
    });
    let proj = Projection::from_events(
        &(1..)
            .zip(log)
            .map(|(s, event)| Envelope {
                seq: EventSeq(s),
                ts_millis: 0,
                event,
            })
            .collect::<Vec<_>>(),
    );
    let parts = proj
        .session
        .messages
        .iter()
        .find(|row| row.id == message)
        .unwrap()
        .parts
        .iter()
        .map(|part| match part {
            PartProjection::Text { id, text } => Part::Text {
                id: *id,
                text: text.clone(),
            },
            PartProjection::Reasoning {
                id,
                text,
                provider_data,
                ..
            } => Part::Reasoning {
                id: *id,
                text: text.clone(),
                provider_data: provider_data.clone(),
            },
            PartProjection::Tool {
                id,
                call,
                name,
                state,
                provider_data,
                ..
            } => Part::Tool {
                id: *id,
                call_id: *call,
                name: name.clone(),
                state: state.clone(),
                provider_data: provider_data.clone(),
            },
        })
        .collect();
    let next = CompletionRequest {
        reasoning: Some(ReasoningEffort::High),
        messages: vec![
            Message::User {
                id: user,
                parts: vec![Part::Text {
                    id: user_part,
                    text: "read a.txt".into(),
                }],
            },
            Message::Assistant {
                id: message,
                agent: AgentName::new("build"),
                model: ModelRef::new("openai/model"),
                parts,
                finish: Some(FinishReason::ToolCalls),
                tokens: None,
                last_round: None,
                last_step_start: None,
            },
        ],
        ..req("openai/model")
    };
    let encoded = OpenAiResponsesProtocol.encode(&next).unwrap();
    assert_eq!(encoded["input"][1], reasoning);
    assert_eq!(encoded["input"][2]["call_id"], "call_up");

    let unannounced_sse = [
        json!({"type": "response.output_item.added", "output_index": 1, "item": fc}),
        json!({"type": "response.output_item.done", "output_index": 1, "item": fc}),
        json!({"type": "response.completed", "response": {"status": "completed", "output": [reasoning, fc]}}),
    ]
    .iter()
    .map(|f| format!("data: {f}\n\n"))
    .collect::<String>();
    let unannounced_evs = response_events(&unannounced_sse)
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(
        !unannounced_evs
            .iter()
            .any(|e| matches!(e, Event::ReasoningStart { .. } | Event::ReasoningEnd { .. }))
    );

    // 3. Summary-only done replaced by encrypted terminal item; earlier open text closes before terminal reasoning;
    //    response.incomplete closes reasoning before Length; summary parts join with \n\n.
    let summary = json!({"id": "rs_1", "type": "reasoning", "summary": [{"type": "summary_text", "text": "Need a file."}]});
    let mut encrypted = summary.clone();
    encrypted["encrypted_content"] = json!("opaque");
    for (term, expected) in [
        (
            json!({"type": "response.completed", "response": {"status": "completed", "output": [encrypted]}}),
            encrypted.clone(),
        ),
        (
            json!({"type": "response.completed", "response": {"status": "completed"}}),
            summary.clone(),
        ),
    ] {
        let sse = [
            json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "summary_index": 0, "delta": "Need a file."}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": summary}),
            term,
        ].iter().map(|f| format!("data: {f}\n\n")).collect::<String>();
        let evs = response_events(&sse)
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(matches!(
            evs.as_slice(),
            [Event::ReasoningStart { .. }, Event::ReasoningDelta { delta, .. }, Event::ReasoningEnd { provider_data: Some(d), .. }, Event::MessageFinished { .. }]
                if delta == "Need a file." && d == &expected
        ));
    }

    let text_then_r = [
        json!({"type": "response.output_text.delta", "output_index": 0, "content_index": 0, "delta": "Reading"}),
        json!({"type": "response.completed", "response": {"status": "completed", "output": [{"type": "message", "content": [{"type": "output_text", "text": "Reading"}]}, reasoning]}}),
    ].iter().map(|f| format!("data: {f}\n\n")).collect::<String>();
    let tr_evs = response_events(&text_then_r)
        .await
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(matches!(
        tr_evs.as_slice(),
        [
            Event::TextStart { .. },
            Event::TextDelta { .. },
            Event::TextEnd { .. },
            Event::ReasoningStart { .. },
            Event::ReasoningEnd {
                provider_data: Some(_),
                ..
            },
            Event::MessageFinished { .. }
        ]
    ));

    let inc_evs = response_events(
        &format!("data: {}\n\n", json!({"type": "response.incomplete", "response": {"status": "incomplete", "output": [reasoning]}})),
    ).await.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
    assert!(matches!(
        inc_evs.as_slice(),
        [
            Event::ReasoningStart { .. },
            Event::ReasoningEnd {
                provider_data: Some(_),
                ..
            },
            Event::MessageFinished {
                finish: FinishReason::Length,
                ..
            }
        ]
    ));

    for part_added in [
        "",
        "data: {\"type\":\"response.reasoning_summary_part.added\",\"output_index\":0,\"summary_index\":1,\"part\":{\"type\":\"summary_text\",\"text\":\"\"}}\n\n",
    ] {
        let idx = if part_added.is_empty() {
            "\"summary_index\":1,"
        } else {
            ""
        };
        let sse = format!(
            "data: {{\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\"summary_index\":0,\"delta\":\"A\"}}\n\n{part_added}data: {{\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,{idx}\"delta\":\"B\"}}\n\ndata: {{\"type\":\"response.completed\",\"response\":{{\"status\":\"completed\"}}}}\n\n"
        );
        let text: String = response_events(&sse)
            .await
            .into_iter()
            .map(Result::unwrap)
            .filter_map(|e| match e {
                Event::ReasoningDelta { delta, .. } => Some(delta),
                _ => None,
            })
            .collect();
        assert_eq!(text, "A\n\nB");
    }
}
