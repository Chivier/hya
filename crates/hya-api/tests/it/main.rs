//! Consolidated contract, protojson, mirror, and HTTP SDK tests for `hya-api`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use axum::{
    Router,
    http::{StatusCode, Uri},
};
use hya_api::cursor::{decode_offset, encode_offset};
use hya_api::error::Code;
use hya_api::protobuf::{self, Struct, Timestamp, Value, value};
use hya_api::sdk::{Client, ClientError, Sdk, SdkError, SessionMirror};
use hya_api::v2::{self as pb, part_info::Kind as PK, stream_event::Payload as P};
use prost::Message;

async fn serve_router(app: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, server)
}

#[test]
fn cursor_and_wire_error_codes_round_trip() {
    assert_eq!(decode_offset("").ok(), Some(0));
    for offset in [0u64, 1, 42, u32::MAX as u64, u64::MAX] {
        assert_eq!(decode_offset(&encode_offset(offset)).ok(), Some(offset));
    }
    for bad in ["!!!", "AA", "aaaaaaaaaaaaaaa"] {
        assert!(decode_offset(bad).is_err());
    }

    for (code, wire, http, grpc) in [
        (
            Code::InvalidArgument,
            "invalid_argument",
            400,
            tonic::Code::InvalidArgument,
        ),
        (
            Code::SessionBusy,
            "session_busy",
            409,
            tonic::Code::FailedPrecondition,
        ),
        (
            Code::BundleApiFailed,
            "bundle_api_failed",
            502,
            tonic::Code::Unavailable,
        ),
    ] {
        assert_eq!(code.as_str(), wire);
        assert_eq!(Code::from_wire(wire), Some(code));
        assert_eq!(code.http_status(), http);
        assert_eq!(code.grpc_code(), grpc);
    }
    assert_eq!(Code::from_wire("unknown"), None);
}

#[test]
fn timestamp_and_value_protojson_mapping() {
    for (ms, seconds, nanos) in [
        (-1001, -2, 999_000_000),
        (-1, -1, 999_000_000),
        (0, 0, 0),
        (1234, 1, 234_000_000),
    ] {
        assert_eq!(Timestamp::from_millis(ms), Timestamp { seconds, nanos });
    }
    let text = |seconds, nanos| serde_json::to_string(&Timestamp { seconds, nanos });
    assert_eq!(text(0, 0).unwrap(), r#""1970-01-01T00:00:00+00:00""#);
    assert_eq!(
        text(1_700_000_000, 123_000_000).unwrap(),
        r#""2023-11-14T22:13:20.123+00:00""#
    );
    assert!(text(5, -1).is_err());
    assert_eq!(
        serde_json::from_str::<Timestamp>(r#""2023-11-14T22:13:20.5+05:30""#).unwrap(),
        Timestamp {
            seconds: 1_700_000_000 - 19_800,
            nanos: 500_000_000,
        }
    );
    let val: Value = serde_json::from_str(r#"[1,null,{"a":[true,"x"]}]"#).unwrap();
    assert_eq!(
        serde_json::to_string(&val).unwrap(),
        r#"[1.0,null,{"a":[true,"x"]}]"#
    );
    assert_eq!(
        serde_json::from_str::<Value>("null").unwrap(),
        Value { kind: None }
    );
    assert_eq!(
        serde_json::to_string(&Value {
            kind: Some(value::Kind::NullValue(0)),
        })
        .unwrap(),
        "null"
    );
    assert!(serde_json::from_str::<Value>("9007199254740991").is_ok());
    assert!(serde_json::from_str::<Value>("9007199254740992").is_err());
    assert!(
        serde_json::to_string(&Value {
            kind: Some(value::Kind::NumberValue(f64::NAN)),
        })
        .is_err()
    );
    assert!(serde_json::from_str::<Struct>("[]").is_err());
}

#[test]
fn question_batch_is_not_a_legacy_question_on_the_wire() {
    use pb::respond_interaction_request::Response;

    #[derive(Clone, PartialEq, Message)]
    struct LegacyRequest {
        #[prost(string, tag = "1")]
        request: String,
        #[prost(message, optional, tag = "3")]
        question: Option<LegacyQuestion>,
    }

    #[derive(Clone, PartialEq, Message)]
    struct LegacyQuestion {
        #[prost(string, tag = "1")]
        answer: String,
        #[prost(bool, tag = "2")]
        rejected: bool,
    }

    let single = pb::RespondInteractionRequest {
        request: "ask".into(),
        response: Some(Response::Question(pb::QuestionResponse {
            answer: "blue".into(),
            ..Default::default()
        })),
    };
    let legacy = LegacyRequest::decode(single.encode_to_vec().as_slice()).unwrap();
    assert_eq!(legacy.question.as_ref().unwrap().answer, "blue");
    assert_eq!(
        pb::RespondInteractionRequest::decode(legacy.encode_to_vec().as_slice()).unwrap(),
        single
    );

    let batch = pb::RespondInteractionRequest {
        request: "ask".into(),
        response: Some(Response::QuestionBatch(pb::QuestionBatchResponse {
            answers: vec![
                pb::QuestionAnswer {
                    labels: vec!["blue".into()],
                },
                pb::QuestionAnswer {
                    labels: vec!["ship it".into()],
                },
            ],
        })),
    };
    let wire = batch.encode_to_vec();
    assert_eq!(
        pb::RespondInteractionRequest::decode(wire.as_slice()).unwrap(),
        batch
    );
    let legacy = LegacyRequest::decode(wire.as_slice()).unwrap();
    assert_eq!(legacy.request, "ask");
    assert_eq!(
        legacy.question, None,
        "legacy server must see a missing response"
    );
}

#[test]
fn v2_protojson_round_trips_and_pbjson_edge_cases() {
    let ev = pb::StreamEvent {
        seq: 9_007_199_254_740_993,
        session: "s1".into(),
        time_recorded: Some(protobuf::Timestamp {
            seconds: 0,
            nanos: 0,
        }),
        payload: Some(pb::stream_event::Payload::SessionDeleted(
            pb::SessionDeleted {},
        )),
    };
    let json = serde_json::to_value(&ev).unwrap();
    assert_eq!(json["seq"], "9007199254740993");
    assert_eq!(json["timeRecorded"], "1970-01-01T00:00:00+00:00");
    assert_eq!(json["sessionDeleted"], serde_json::json!({}));
    assert_eq!(serde_json::from_value::<pb::StreamEvent>(json).unwrap(), ev);

    let pty = pb::PtyServerFrame {
        frame: Some(pb::pty_server_frame::Frame::Output(vec![0xff, 0x00])),
    };
    let pty_json = serde_json::to_value(&pty).unwrap();
    assert_eq!(pty_json, serde_json::json!({"output": "/wA="}));
    assert_eq!(
        serde_json::from_value::<pb::PtyServerFrame>(pty_json).unwrap(),
        pty
    );
    assert!(serde_json::from_str::<pb::SessionInfo>(r#"{"unknownField": 1}"#).is_err());

    let req = pb::CreateSessionRequest {
        kind: pb::SessionKind::Temporary as i32,
        ..Default::default()
    };
    let req_json = serde_json::to_value(&req).unwrap();
    assert_eq!(
        req_json,
        serde_json::json!({"kind": "SESSION_KIND_TEMPORARY"})
    );
    assert_eq!(
        serde_json::from_value::<pb::CreateSessionRequest>(req_json).unwrap(),
        req
    );
    assert_eq!(
        serde_json::from_str::<pb::CreateSessionRequest>(r#"{"kind": 2}"#).unwrap(),
        req
    );

    assert!(serde_json::from_str::<pb::StreamEvent>(r#"{"seq": 9007199254740993.0}"#).is_err());
    assert!(serde_json::from_str::<pb::StreamEvent>(r#"{"seq": 1.0}"#).is_err());
    assert!(serde_json::from_str::<pb::CreateSessionRequest>("[]").is_err());
    assert!(serde_json::from_str::<pb::CreateSessionRequest>(r#"{"agent": null}"#).is_err());
    assert!(serde_json::from_str::<pb::ListSessionsResponse>(r#"{"sessions": null}"#).is_err());
    let req =
        serde_json::from_str::<pb::CreateSessionRequest>(r#"{"workdir": null, "workdir": "/tmp"}"#)
            .unwrap();
    assert_eq!(req.workdir.as_deref(), Some("/tmp"));
    assert!(
        serde_json::from_str::<pb::CreateSessionRequest>(r#"{"workdir": "/tmp", "workdir": null}"#)
            .is_err()
    );
    assert!(serde_json::from_str::<pb::PtyServerFrame>(r#"{"exit": 0, "output": null}"#).is_err());
    assert_eq!(
        serde_json::from_str::<pb::PtyServerFrame>(r#"{"output": null, "exit": 0}"#).unwrap(),
        pb::PtyServerFrame {
            frame: Some(pb::pty_server_frame::Frame::Exit(0)),
        }
    );

    let decoded = serde_json::from_str::<pb::PtyServerFrame>(r#"{"output": "Zg="}"#).unwrap();
    assert_eq!(
        serde_json::to_value(decoded).unwrap(),
        serde_json::json!({"output": "Zg=="})
    );
    let url_decoded = serde_json::from_str::<pb::PtyServerFrame>(r#"{"output": "_wA"}"#).unwrap();
    assert_eq!(
        url_decoded,
        pb::PtyServerFrame {
            frame: Some(pb::pty_server_frame::Frame::Output(vec![0xff, 0x00])),
        }
    );

    let unknown_err = serde_json::from_str::<pb::CreateSessionRequest>(r#"{"agnt": "build"}"#)
        .unwrap_err()
        .to_string();
    assert!(
        unknown_err.contains("agnt") && unknown_err.contains("agent"),
        "{unknown_err}"
    );
    let oneof_unknown = serde_json::from_str::<pb::PtyServerFrame>(r#"{"bogus": 1}"#)
        .unwrap_err()
        .to_string();
    assert!(oneof_unknown.contains("output") && oneof_unknown.contains("uploadFailed"));
    for raw in [
        r#"{"kind": "TEMPORARY"}"#,
        r#"{"kind": 99}"#,
        r#"{"kind": -1}"#,
    ] {
        let bad_enum = serde_json::from_str::<pb::CreateSessionRequest>(raw)
            .unwrap_err()
            .to_string();
        assert!(bad_enum.contains("SESSION_KIND_TEMPORARY"), "{bad_enum}");
    }
}

fn frame_at(seq: u64, secs: Option<i64>, p: P) -> pb::StreamFrame {
    let time_recorded = secs.map(|s| {
        let mut ts = pb::StreamEvent::default().time_recorded.unwrap_or_default();
        ts.seconds = s;
        ts
    });
    pb::StreamFrame {
        frame: Some(pb::stream_frame::Frame::Event(pb::StreamEvent {
            seq,
            session: "s".into(),
            time_recorded,
            payload: Some(p),
        })),
    }
}
fn frame(seq: u64, p: P) -> pb::StreamFrame {
    frame_at(seq, None, p)
}
fn started(part: &str) -> P {
    P::PartStarted(pb::PartStarted {
        message: "m".into(),
        part: part.into(),
        kind: "text".into(),
        ..Default::default()
    })
}
fn appended(part: &str, d: &str) -> P {
    P::PartAppended(pb::PartAppended {
        message: "m".into(),
        part: part.into(),
        text_delta: d.into(),
    })
}
fn text_of(m: &SessionMirror) -> Vec<(String, String)> {
    m.messages()[0]
        .parts
        .iter()
        .map(|p| {
            (
                p.id.clone(),
                match &p.kind {
                    Some(PK::Text(t)) => t.text.clone(),
                    _ => String::new(),
                },
            )
        })
        .collect()
}

#[test]
fn mirror_folds_lifecycle_parts_tool_calls_resync_and_revert() {
    let mut m = SessionMirror::default();
    m.apply(&frame_at(
        1,
        Some(10),
        P::MessageStarted(pb::MessageStarted {
            message: "m".into(),
            role: pb::Role::Assistant as i32,
            agent: "hya-plan".into(),
            model: "fake/beta".into(),
        }),
    ));
    m.apply(&frame(0, started("p")));
    m.apply(&frame(0, appended("p", "Hel")));
    m.apply(&frame(0, appended("p", "lo")));
    m.apply(&frame(2, started("p")));
    assert_eq!(text_of(&m), vec![("p".into(), "Hello".into())]);
    m.apply(&frame(
        3,
        P::PartReplaced(pb::PartReplaced {
            message: "m".into(),
            part: "p".into(),
            text: "Hello, world".into(),
        }),
    ));
    m.apply(&frame(0, appended("p", " stale")));
    m.apply(&frame(3, appended("p", "!!")));
    assert_eq!(text_of(&m), vec![("p".into(), "Hello, world".into())]);
    let att = pb::PartInfo {
        id: "a".into(),
        kind: Some(PK::Attachment(pb::AttachmentPart {
            name: "pixel.png".into(),
            mime: "image/png".into(),
            size: 4,
            ..Default::default()
        })),
    };
    m.apply(&frame(
        4,
        P::PartsAdded(pb::PartsAdded {
            message: "m".into(),
            parts: vec![att.clone(), att],
        }),
    ));
    m.apply(&frame(5, started("cut")));
    m.apply(&frame(
        6,
        P::PartDeleted(pb::PartDeleted {
            message: "m".into(),
            part: "cut".into(),
        }),
    ));
    m.apply(&frame(0, appended("cut", "stale")));
    m.apply(&frame(
        7,
        P::ErrorReported(pb::ErrorReported {
            message: "m".into(),
            code: "provider_error".into(),
            error_message: "bad".into(),
        }),
    ));
    m.apply(&frame_at(
        8,
        Some(12),
        P::MessageFinished(pb::MessageFinished {
            message: "m".into(),
            finish: pb::FinishReason::Error as i32,
            usage: None,
            cause: pb::FinishCause::ProviderError as i32,
        }),
    ));
    let msg = m.message("m").unwrap();
    assert_eq!(
        (
            msg.agent.as_str(),
            msg.model.as_str(),
            msg.parts.len(),
            m.last_seq
        ),
        ("hya-plan", "fake/beta", 2, 8)
    );
    assert_eq!(
        (
            msg.time_created.as_ref().unwrap().seconds,
            msg.time_updated.as_ref().unwrap().seconds
        ),
        (10, 12)
    );
    assert_eq!(msg.error.as_ref().unwrap().message, "bad");
    assert!(m.apply(&frame(
        9,
        P::SessionReverted(pb::SessionReverted {
            message_id: "m".into(),
            undone: false,
            files: vec![],
        })
    )));
    assert!(!m.apply(&frame(
        9,
        P::SessionReverted(pb::SessionReverted {
            message_id: String::new(),
            undone: true,
            files: vec![],
        })
    )));

    for cancel in [false, true] {
        let mut m = SessionMirror::default();
        m.apply(&frame(
            1,
            P::MessageStarted(pb::MessageStarted {
                message: "m".into(),
                role: pb::Role::Assistant as i32,
                ..Default::default()
            }),
        ));
        m.apply(&frame(
            2,
            P::PartStarted(pb::PartStarted {
                message: "m".into(),
                part: "t".into(),
                kind: "tool_call".into(),
                tool: "read".into(),
                call_id: "c".into(),
            }),
        ));
        m.apply(&frame(0, appended("t", r#"{"path":"pre"#)));
        assert!(m.apply(&pb::StreamFrame {
            frame: Some(pb::stream_frame::Frame::Resync(pb::ResyncFrame {
                last_seq: 2,
            })),
        }));
        m.apply(&frame(0, appended("t", r#"fix"}"#)));
        let tool = |m: &SessionMirror| match &m.messages()[0].parts[0].kind {
            Some(PK::ToolCall(t)) => t.clone(),
            _ => panic!(),
        };
        assert_eq!(tool(&m).input_json, "");
        if cancel {
            let failure = r#"{"error":{"tool":"read","type":"cancelled","code":"CANCELLED","message":"cancelled"}}"#;
            m.apply(&frame(
                3,
                P::ToolStateChanged(pb::ToolStateChanged {
                    message: "m".into(),
                    part: "t".into(),
                    state: pb::ToolExecutionState::Error as i32,
                    error_code: "cancelled".into(),
                    error_json: failure.into(),
                    ..Default::default()
                }),
            ));
            assert_eq!(tool(&m).input_json, "");
            assert_eq!(tool(&m).error_json, failure);
        } else {
            m.apply(&frame(
                3,
                P::ToolStateChanged(pb::ToolStateChanged {
                    message: "m".into(),
                    part: "t".into(),
                    state: pb::ToolExecutionState::Running as i32,
                    input_json: r#"{"path":"ok"}"#.into(),
                    ..Default::default()
                }),
            ));
            m.apply(&frame(0, appended("t", "stale")));
            m.apply(&frame(
                4,
                P::ToolStateChanged(pb::ToolStateChanged {
                    message: "m".into(),
                    part: "t".into(),
                    state: pb::ToolExecutionState::Ok as i32,
                    output_json: "\"done\"".into(),
                    duration_ms: 12,
                    ..Default::default()
                }),
            ));
            let t = tool(&m);
            assert_eq!(
                (t.input_json.as_str(), t.output_json.as_str(), t.duration_ms),
                (r#"{"path":"ok"}"#, "\"done\"", 12)
            );
        }
    }
    let mut seeded = SessionMirror::from_session(
        &pb::SessionInfo {
            last_seq: 9,
            extensions: Some(
                serde_json::from_value(serde_json::json!({"hya/wf": {"k": "v"}})).unwrap(),
            ),
            ..Default::default()
        },
        vec![pb::MessageInfo {
            id: "m".into(),
            parts: vec![pb::PartInfo {
                id: "t".into(),
                kind: Some(PK::ToolCall(pb::ToolCallPart {
                    tool: "read".into(),
                    call_id: "c".into(),
                    state: pb::ToolExecutionState::Pending as i32,
                    ..Default::default()
                })),
            }],
            ..Default::default()
        }],
    );
    seeded.apply(&frame(0, appended("t", "suffix")));
    seeded.apply(&frame(
        10,
        P::ExtensionEvent(pb::ExtensionEvent {
            session_id: "s".into(),
            bundle: "hya/a".into(),
            kind: "ev".into(),
            payload: None,
        }),
    ));
    assert_eq!(
        seeded.extension("hya/wf").unwrap()["k"],
        serde_json::json!("v")
    );
    assert_eq!(seeded.extension_events().len(), 1);
    assert!(
        matches!(&seeded.messages()[0].parts[0].kind, Some(PK::ToolCall(t)) if t.input_json.is_empty())
    );
}

#[test]
fn mirror_skips_replayed_durable_deltas_on_seeded_text_parts() {
    let mut m = SessionMirror::from_messages(
        vec![pb::MessageInfo {
            id: "m".into(),
            role: pb::Role::User as i32,
            parts: vec![
                pb::PartInfo {
                    id: "seeded_text".into(),
                    kind: Some(PK::Text(pb::TextPart {
                        text: "hello".into(),
                    })),
                },
                pb::PartInfo {
                    id: "seeded_chunks".into(),
                    kind: Some(PK::Text(pb::TextPart {
                        text: "hello".into(),
                    })),
                },
                pb::PartInfo {
                    id: "seeded_live_only".into(),
                    kind: Some(PK::Text(pb::TextPart {
                        text: "hello".into(),
                    })),
                },
                pb::PartInfo {
                    id: "seeded_completed".into(),
                    kind: Some(PK::Text(pb::TextPart {
                        text: "hello".into(),
                    })),
                },
                pb::PartInfo {
                    id: "seeded_reasoning".into(),
                    kind: Some(PK::Reasoning(pb::ReasoningPart {
                        text: "think".into(),
                        ..Default::default()
                    })),
                },
                pb::PartInfo {
                    id: "seeded_empty".into(),
                    kind: Some(PK::Text(pb::TextPart {
                        text: String::new(),
                    })),
                },
                pb::PartInfo {
                    id: "replaced".into(),
                    kind: Some(PK::Text(pb::TextPart { text: "old".into() })),
                },
                pb::PartInfo {
                    id: "deleted".into(),
                    kind: Some(PK::Text(pb::TextPart {
                        text: "gone".into(),
                    })),
                },
            ],
            ..Default::default()
        }],
        1,
    );

    // Replayed durable prefix matching seeded text is skipped, while subsequent
    // real durable deltas still append; ephemeral deltas remain ignored.
    m.apply(&frame(2, appended("seeded_text", "hello")));
    m.apply(&frame(0, appended("seeded_text", "ephemeral")));
    m.apply(&frame(3, appended("seeded_text", " world")));

    // Multi-chunk replayed durable prefix is consumed before appending new deltas.
    m.apply(&frame(4, appended("seeded_chunks", "hel")));
    m.apply(&frame(5, appended("seeded_chunks", "lo")));
    m.apply(&frame(6, appended("seeded_chunks", " world")));

    // A non-matching durable delta without replay appends immediately and clears seeded state.
    m.apply(&frame(7, appended("seeded_live_only", " world")));

    // PartCompleted clears seeded state even if a later delta matches the old prefix.
    m.apply(&frame(
        8,
        P::PartCompleted(pb::PartCompleted {
            message: "m".into(),
            part: "seeded_completed".into(),
        }),
    ));
    m.apply(&frame(9, appended("seeded_completed", "hello")));

    m.apply(&frame(10, appended("seeded_reasoning", "think")));
    m.apply(&frame(11, appended("seeded_reasoning", " more")));

    // Durable deltas on seeded empty parts and newly started parts still apply.
    m.apply(&frame(12, appended("seeded_empty", "arrived")));
    m.apply(&frame(13, started("fresh")));
    m.apply(&frame(14, appended("fresh", "new text")));

    // PartReplaced and PartDeleted clear the seeded marker.
    m.apply(&frame(
        15,
        P::PartReplaced(pb::PartReplaced {
            message: "m".into(),
            part: "replaced".into(),
            text: "reset".into(),
        }),
    ));
    m.apply(&frame(16, appended("replaced", "+more")));

    m.apply(&frame(
        17,
        P::PartDeleted(pb::PartDeleted {
            message: "m".into(),
            part: "deleted".into(),
        }),
    ));
    m.apply(&frame(18, started("deleted")));
    m.apply(&frame(19, appended("deleted", "reborn")));

    let parts: Vec<(String, String)> = m
        .message("m")
        .unwrap()
        .parts
        .iter()
        .map(|p| {
            let text = match &p.kind {
                Some(PK::Text(t)) => t.text.clone(),
                Some(PK::Reasoning(r)) => r.text.clone(),
                _ => String::new(),
            };
            (p.id.clone(), text)
        })
        .collect();
    assert_eq!(
        parts,
        vec![
            ("seeded_text".into(), "hello world".into()),
            ("seeded_chunks".into(), "hello world".into()),
            ("seeded_live_only".into(), "hello world".into()),
            ("seeded_completed".into(), "hellohello".into()),
            ("seeded_reasoning".into(), "think more".into()),
            ("seeded_empty".into(), "arrived".into()),
            ("replaced".into(), "reset+more".into()),
            ("fresh".into(), "new text".into()),
            ("deleted".into(), "reborn".into()),
        ]
    );
}

#[tokio::test]
async fn daemon_timeouts_leave_turn_waits_and_streams_unbounded() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().fallback(move || {
        let (rel, blk) = tokio::sync::oneshot::channel();
        tx.send(rel).unwrap();
        async move {
            let _ = blk.await;
            axum::Json(serde_json::json!({}))
        }
    });
    let (base, server) = serve_router(app).await;
    let sdk = Arc::new(Sdk::for_local_daemon(base, "").unwrap());

    let ordinary = {
        let sdk = sdk.clone();
        tokio::spawn(async move { sdk.get_session("test").await })
    };
    let rel = rx.recv().await.unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    assert!(matches!(ordinary.await.unwrap(), Err(SdkError::Http(e)) if e.is_timeout()));
    tokio::time::resume();
    let _ = rel.send(());

    let wait = {
        let sdk = sdk.clone();
        tokio::spawn(async move {
            sdk.wait_turn("test", "turn", Duration::from_secs(120))
                .await
        })
    };
    let rel = rx.recv().await.unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    assert!(!wait.is_finished());
    tokio::time::resume();
    rel.send(()).unwrap();
    wait.await.unwrap().unwrap();

    let steer = {
        let sdk = sdk.clone();
        tokio::spawn(async move { sdk.steer_turn(&pb::SteerTurnRequest::default()).await })
    };
    let rel = rx.recv().await.unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    assert!(!steer.is_finished());
    tokio::time::resume();
    rel.send(()).unwrap();
    steer.await.unwrap().unwrap();

    for global in [false, true] {
        let sdk = sdk.clone();
        let call = tokio::spawn(async move {
            if global {
                sdk.invoke_global_bundle_api_unbounded(
                    "a/b",
                    reqwest::Method::POST,
                    "/run",
                    None,
                    None,
                )
                .await
            } else {
                sdk.invoke_session_bundle_api_unbounded(
                    "test",
                    "a/b",
                    reqwest::Method::POST,
                    "/run",
                    None,
                    None,
                )
                .await
            }
        });
        let rel = rx.recv().await.unwrap();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(31)).await;
        assert!(!call.is_finished());
        tokio::time::resume();
        rel.send(()).unwrap();
        call.await.unwrap().unwrap();
    }

    let stream = tokio::spawn(async move { sdk.stream_session("test", 0).await });
    let rel = rx.recv().await.unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    assert!(!stream.is_finished());
    tokio::time::resume();
    rel.send(()).unwrap();
    let _ = stream.await.unwrap().unwrap();
    server.abort();
}

#[tokio::test]
async fn transport_encoding_errors_and_prompt_validation() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().fallback(move |uri: Uri| {
        tx.send(uri.path().to_owned()).unwrap();
        async { axum::Json(serde_json::json!({})) }
    });
    let (base, server) = serve_router(app).await;
    let (sdk, client) = (Sdk::new(&base, ""), Client::new(&base));
    let (s, t) = ("session/a b?c#d%é", "turn/x ?#%");
    let (es, et) = ("session%2Fa%20b%3Fc%23d%25%C3%A9", "turn%2Fx%20%3F%23%25");
    let root = format!("/v2/sessions/{es}");
    macro_rules! path {
        ($call:expr, $exp:expr) => {{
            let _ = $call.await.unwrap();
            assert_eq!(rx.recv().await.unwrap(), $exp);
        }};
    }
    path!(sdk.get_session(s), root);
    path!(client.get_session(s), root);
    path!(client.get_turn(s, t), format!("{root}/turns/{et}"));
    path!(
        client.cancel_turn_request(&pb::CancelTurnRequest {
            session: s.into(),
            turn: t.into(),
            only_if_current: true,
        }),
        format!("{root}/turns/{et}/cancel")
    );
    path!(
        client.list_interaction_members(&pb::ListInteractionMembersRequest {
            request: s.into(),
            page: None,
        }),
        format!("/v2/interactions/{es}/members")
    );
    let mut ask = pb::Interaction {
        id: s.into(),
        ..Default::default()
    };
    assert!(matches!(
        client.respond_permission_group(&ask, pb::PermissionGroupResponse::default()).await,
        Err(ClientError::Api { code, .. }) if code == "failed_precondition"
    ));
    ask.group = Some(pb::PermissionGroupInfo::default());
    path!(
        client.respond_permission_group(&ask, pb::PermissionGroupResponse::default()),
        format!("/v2/interactions/{es}/respond")
    );
    path!(
        sdk.update_session(pb::UpdateSessionRequest {
            session: s.into(),
            ..Default::default()
        }),
        root
    );
    path!(
        sdk.create_turn(
            s,
            pb::create_turn_request::Kind::Prompt(pb::PromptTurn::default())
        ),
        format!("{root}/turns")
    );
    path!(
        sdk.wait_turn(s, t, Duration::from_millis(1)),
        format!("{root}/turns/{et}/wait")
    );
    path!(sdk.cancel_turn(s, t), format!("{root}/turns/{et}/cancel"));
    path!(
        sdk.steer_turn(&pb::SteerTurnRequest {
            session: s.into(),
            turn: t.into(),
            prompt: Some(pb::PromptTurn {
                text: "steer".into(),
                ..Default::default()
            }),
            client_message_id: Some("C2".into()),
        }),
        format!("{root}/turns/{et}/steer")
    );
    assert!(!sdk.supports_steering().await);
    assert_eq!(rx.recv().await.unwrap(), "/v2/health");
    path!(sdk.list_messages(s), format!("{root}/messages"));
    path!(sdk.todo(s), format!("{root}/todo"));
    path!(sdk.list_events(s, 0), format!("{root}/events"));
    path!(sdk.list_raw_events(s, 0), format!("{root}/events"));
    path!(
        sdk.invoke_session_bundle_api(s, "hya/a", reqwest::Method::POST, "/x", None, None),
        format!("{root}/bundles/hya%2Fa/x")
    );
    path!(
        sdk.invoke_global_bundle_api("hya/b", reqwest::Method::GET, "/y", None, None),
        "/v2/bundles/hya%2Fb/api/y"
    );
    path!(
        client.invoke_session_bundle_api(s, "hya/b", reqwest::Method::GET, "/z", None, None),
        format!("{root}/bundles/hya%2Fb/z")
    );
    path!(
        sdk.respond_interaction(
            s,
            pb::respond_interaction_request::Response::Permission(pb::PermissionResponse::default())
        ),
        format!("/v2/interactions/{es}/respond")
    );
    path!(sdk.stream_session(s, 0), format!("{root}/events/stream"));
    path!(client.get_project(s), format!("/v2/projects/{es}"));
    server.abort();

    for body in ["", "backend stopping", "{}"] {
        let (base, srv) = serve_router(
            Router::new().fallback(move || async move { (StatusCode::SERVICE_UNAVAILABLE, body) }),
        )
        .await;
        assert!(
            matches!(Sdk::new(&base, "").get_session("x").await.unwrap_err(), SdkError::Api { code, message } if code == "503" && message.contains("503"))
        );
        assert!(
            Client::new(&base)
                .list_projects()
                .await
                .unwrap_err()
                .to_string()
                .contains("503")
        );
        assert!(
            matches!(Sdk::new(&base, "").stream_session("x", 0).await.err().unwrap(), SdkError::Http(e) if e.status() == Some(StatusCode::SERVICE_UNAVAILABLE))
        );
        srv.abort();
    }

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (base, srv) = serve_router(Router::new().fallback(move |uri: Uri| {
        tx.send(uri.path().to_owned()).unwrap();
        async { axum::Json(serde_json::json!({"turn": {}})) }
    }))
    .await;
    assert!(
        matches!(Client::new(&base).prompt_text("t", "hi").await.unwrap_err(), ClientError::Api { code, .. } if code == "invalid_response")
    );
    assert!(
        matches!(Sdk::new(&base, "").prompt("t", "hi").await.unwrap_err(), SdkError::Api { code, .. } if code == "invalid_response")
    );
    assert_eq!(rx.try_recv().unwrap(), "/v2/sessions/t/turns");
    assert_eq!(rx.try_recv().unwrap(), "/v2/sessions/t/turns");
    assert!(rx.try_recv().is_err());
    srv.abort();
}

#[cfg(feature = "server")]
#[test]
fn unary_bindings_preserve_paths_json_and_grpc_status() {
    let route = |name: &str| {
        hya_api::binding::ROUTES
            .iter()
            .find(|r| r.grpc == name)
            .unwrap()
    };
    let get = route("/hya.v2.Session/GetSession");
    assert_eq!((get.method, get.path), ("GET", "/v2/sessions/{session}"));
    let bytes = pb::GetSessionRequest {
        session: "s1".into(),
    }
    .encode_to_vec();
    assert_eq!((get.request)(&bytes).unwrap()["session"], "s1");
    assert_eq!(
        (get.request)(&[0xff]).unwrap_err().code(),
        tonic::Code::Internal
    );

    let health = route("/hya.v2.Process/GetHealth");
    let bytes = (health.response)(
        br#"{"ok":true,"generation":"9007199254740993","capabilities":["steering"]}"#,
    )
    .unwrap();
    let response = pb::GetHealthResponse::decode(bytes).unwrap();
    assert!(response.ok);
    assert_eq!(response.generation, 9_007_199_254_740_993);
    assert_eq!(response.capabilities, vec!["steering"]);
    let err = (health.response)(br#"{"unknown":0}"#).unwrap_err();
    assert_eq!(err.code(), tonic::Code::Internal);
    assert!(err.message().starts_with("decode response: "));

    let steer = route("/hya.v2.Turn/SteerTurn");
    assert_eq!(
        (steer.method, steer.path),
        ("POST", "/v2/sessions/{session}/turns/{turn}/steer")
    );
    let request = pb::SteerTurnRequest {
        session: "s1".into(),
        turn: "U1".into(),
        prompt: Some(pb::PromptTurn {
            text: "先看连接池".into(),
            ..Default::default()
        }),
        client_message_id: Some("C2".into()),
    };
    let fields = (steer.request)(&request.encode_to_vec()).unwrap();
    assert_eq!(fields["session"], "s1");
    assert_eq!(fields["turn"], "U1");
    assert_eq!(fields["prompt"]["text"], "先看连接池");
    assert_eq!(fields["clientMessageId"], "C2");
    let bytes =
        (steer.response)(br#"{"outcome":"injected","turnId":"U1","messageId":"U2"}"#).unwrap();
    let response = pb::SteerTurnResponse::decode(bytes).unwrap();
    assert_eq!(response.outcome, "injected");
    assert_eq!(response.turn_id, "U1");
    assert_eq!(response.message_id, "U2");
}

#[tokio::test]
async fn steering_capability_probe_distinguishes_old_and_new_daemons() {
    let app = Router::new().route(
        "/v2/health",
        axum::routing::get(|| async {
            axum::Json(serde_json::json!({"ok": true, "capabilities": ["steering"]}))
        }),
    );
    let (base, server) = serve_router(app).await;
    let (sdk, client) = (Sdk::new(&base, ""), Client::new(&base));
    assert!(sdk.supports_steering().await);
    assert!(client.supports_steering().await);
    server.abort();

    // A daemon from before the capability field has no capabilities and no reply to decode.
    for body in [serde_json::json!({"ok": true}), serde_json::json!({})] {
        let (base, server) = serve_router(Router::new().route(
            "/v2/health",
            axum::routing::get(move || {
                let body = body.clone();
                async move { axum::Json(body) }
            }),
        ))
        .await;
        assert!(!Sdk::new(&base, "").supports_steering().await);
        server.abort();
    }
    // Transport failure is conservative, never a claimed capability.
    assert!(
        !Sdk::for_local_daemon("http://127.0.0.1:1", "")
            .unwrap()
            .supports_steering()
            .await
    );
}

#[test]
fn page_limits_and_offsets_cover_empty_and_truncated_pages() {
    use hya_api::cursor::paginate;

    let (rows, first) = paginate((0..600).collect(), &None).unwrap();
    assert_eq!(rows, (0..50).collect::<Vec<_>>());
    assert!(first.has_more);
    let mut request = pb::PageRequest {
        cursor: first.next_cursor,
        limit: 900,
    };
    let (rows, page) = paginate((0..600).collect(), &Some(request.clone())).unwrap();
    assert_eq!(rows, (50..550).collect::<Vec<_>>());
    assert_eq!(decode_offset(&page.next_cursor).unwrap(), 550);
    request.cursor = encode_offset(u64::MAX);
    let (rows, page) = paginate(vec![1], &Some(request.clone())).unwrap();
    assert!(rows.is_empty() && !page.has_more && page.next_cursor.is_empty());
    request.cursor = "???".into();
    assert!(paginate(vec![1], &Some(request)).is_err());
}

#[cfg(feature = "server")]
#[test]
fn binding_objects_preserve_nested_json_and_default_non_objects() {
    use hya_api::binding::{from_struct, to_struct};
    use serde_json::json;

    let nested = json!({"inputs": [null, true, {"n": -2.25, "s": "文本"}]});
    assert_eq!(from_struct(&to_struct(nested.clone())), nested);
    for scalar in [json!(null), json!([1]), json!("")] {
        assert_eq!(from_struct(&to_struct(scalar)), json!({}));
    }
}

#[tokio::test]
async fn stream_session_descendants_query_and_paginated_interactions() {
    use axum::extract::Query;
    use hya_api::cursor::paginate;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let fail_second_page = Arc::new(AtomicBool::new(false));
    let page_requests = Arc::new(AtomicUsize::new(0));
    let all_items: Arc<Vec<pb::Interaction>> = Arc::new(
        (0..65)
            .map(|i| pb::Interaction {
                id: format!("int-{i:03}"),
                session: format!("sess-{}", i % 3),
                ..Default::default()
            })
            .collect(),
    );

    let fail_flag = fail_second_page.clone();
    let req_count = page_requests.clone();
    let items_ref = all_items.clone();
    let app = Router::new()
        .route(
            "/v2/sessions/{id}/events/stream",
            axum::routing::get(move |uri: Uri| {
                tx.send(uri.query().unwrap_or_default().to_owned()).unwrap();
                async { "" }
            }),
        )
        .route(
            "/v2/interactions",
            axum::routing::get(move |Query(q): Query<HashMap<String, String>>| {
                let fail_flag = fail_flag.clone();
                let req_count = req_count.clone();
                let items_ref = items_ref.clone();
                async move {
                    let n = req_count.fetch_add(1, Ordering::SeqCst);
                    if n > 0 && fail_flag.load(Ordering::SeqCst) {
                        return Err((StatusCode::SERVICE_UNAVAILABLE, "page failed"));
                    }
                    let cursor = q.get("page.cursor").cloned().unwrap_or_default();
                    let limit = q
                        .get("page.limit")
                        .and_then(|v| v.parse::<u32>().ok())
                        .unwrap_or(0);
                    let (interactions, page) = paginate(
                        (*items_ref).clone(),
                        &Some(pb::PageRequest { cursor, limit }),
                    )
                    .unwrap();
                    Ok(axum::Json(pb::ListInteractionsResponse {
                        interactions,
                        page: Some(page),
                    }))
                }
            }),
        );

    let (base, server) = serve_router(app).await;
    let sdk = Sdk::new(&base, "");

    let _ = sdk.stream_session("s1", 7).await.unwrap();
    assert_eq!(rx.recv().await.unwrap(), "sinceSeq=7");

    let _ = sdk
        .stream_session_with_descendants("s1", 7, false)
        .await
        .unwrap();
    assert_eq!(rx.recv().await.unwrap(), "sinceSeq=7");

    let _ = sdk
        .stream_session_with_descendants("s1", 7, true)
        .await
        .unwrap();
    assert_eq!(
        rx.recv().await.unwrap(),
        "sinceSeq=7&includeDescendants=true"
    );

    let fetched = sdk.list_all_interactions().await.unwrap();
    assert_eq!(fetched.len(), 65);
    assert_eq!(fetched.first().unwrap().id, "int-000");
    assert_eq!(fetched.last().unwrap().id, "int-064");
    assert_eq!(page_requests.load(Ordering::SeqCst), 2);

    page_requests.store(0, Ordering::SeqCst);
    fail_second_page.store(true, Ordering::SeqCst);
    let err = sdk.list_all_interactions().await.unwrap_err();
    assert!(matches!(err, SdkError::Api { code, .. } if code == "503"));
    assert_eq!(page_requests.load(Ordering::SeqCst), 2);

    server.abort();
}

#[tokio::test]
async fn incomplete_interaction_pages_are_not_complete_snapshots() {
    for cursor in ["", "repeated"] {
        let app = Router::new().route(
            "/v2/interactions",
            axum::routing::get(move || async move {
                axum::Json(pb::ListInteractionsResponse {
                    interactions: vec![pb::Interaction::default()],
                    page: Some(pb::PageInfo {
                        has_more: true,
                        next_cursor: cursor.into(),
                    }),
                })
            }),
        );
        let (base, server) = serve_router(app).await;
        let result = Sdk::new(&base, "").list_all_interactions().await;
        assert!(result.is_err(), "incomplete page accepted: {cursor:?}");
        server.abort();
    }
}
