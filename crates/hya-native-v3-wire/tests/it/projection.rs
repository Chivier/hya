//! Projection replay: cursor/timestamps, attribution, overrides, compaction, usage, and extensions.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use hya_native_v3_wire::domain::{
    AgentName, CompactionStrategy, ConfigGeneration, Envelope, Event, EventSeq, FinishReason,
    Message, MessageError, MessageId, ModelRef, OutputSplit, Part, PartId, PartProjection,
    Projection, ProjectionReducer, ProjectionReducerRegistry, Role, SessionId, SessionKind,
    SessionUsage, StepCut, TokenUsage, ToolCallId, ToolPartState, UsagePurpose, UsageTotals,
};
use serde_json::json;

fn env(seq: u64, event: Event) -> Envelope {
    Envelope {
        seq: EventSeq(seq),
        ts_millis: 0,
        event,
    }
}
fn env_at(seq: u64, ts_millis: i64, event: Event) -> Envelope {
    Envelope {
        seq: EventSeq(seq),
        ts_millis,
        event,
    }
}
fn created(session: SessionId, agent: &str, model: &str) -> Event {
    Event::SessionCreated {
        session,
        parent: None,
        agent: AgentName::new(agent),
        model: ModelRef::new(model),
        workdir: "/tmp".into(),
        project: None,
        kind: SessionKind::Project,
    }
}

#[test]
fn projection_replay_live_cursor_timestamps_and_attribution() {
    let session = SessionId::new();
    let m1 = MessageId::new();
    let m2 = MessageId::new();
    let u1 = MessageId::new();
    let p1 = PartId::new();

    // Live zero-seq deltas apply without advancing durable cursor and move time_updated forward.
    let mut p = Projection::default();
    p.apply(&env_at(1, 100, created(session, "build", "fake/alpha")));
    p.apply(&env_at(
        2,
        1_000,
        Event::MessageStarted {
            session,
            message: m1,
            role: Role::Assistant,
            agent: Some(AgentName::new("build")),
            model: Some(ModelRef::new("fake/alpha")),
        },
    ));
    p.apply(&env_at(
        3,
        1_100,
        Event::TurnBindingRecorded {
            session,
            message: m1,
            generation: ConfigGeneration::from_raw(3),
            system_sha256: "sys".into(),
            tools_sha256: "tls".into(),
        },
    ));
    p.apply(&env_at(
        0,
        1_500,
        Event::TextStart {
            session,
            message: m1,
            part: p1,
        },
    ));
    p.apply(&env_at(
        0,
        1_700,
        Event::TextDelta {
            session,
            message: m1,
            part: p1,
            delta: "hello".into(),
        },
    ));
    assert_eq!(p.last_seq, 3);
    assert_eq!(p.session.messages[0].time_created, Some(1_000));
    assert_eq!(p.session.messages[0].time_updated, Some(1_700));
    assert_eq!(
        p.session.messages[0].config_generation,
        Some(ConfigGeneration::from_raw(3))
    );
    assert_eq!(
        p.session.messages[0].served_model(),
        Some(&ModelRef::new("fake/alpha"))
    );
    assert!(
        matches!(&p.session.messages[0].parts[0], PartProjection::Text { text, .. } if text == "hello")
    );

    // UsageRecorded overrides served_model while preserving requested model; switches don't rewrite prior messages.
    p.apply(&env_at(
        4,
        2_000,
        Event::UsageRecorded {
            session,
            message: Some(m1),
            step: Some(0),
            model: ModelRef::new("fake/fallback"),
            cost: None,
            purpose: UsagePurpose::Turn,
            tokens: TokenUsage {
                input: 1,
                output: 1,
                ..Default::default()
            },
        },
    ));
    p.apply(&env_at(
        5,
        2_100,
        Event::SessionTitled {
            session,
            title: "t".into(),
        },
    ));
    p.apply(&env_at(
        6,
        2_200,
        Event::ModelSwitched {
            session,
            model: ModelRef::new("fake/beta"),
        },
    ));
    p.apply(&env_at(
        7,
        2_300,
        Event::AgentSwitched {
            session,
            agent: AgentName::new("plan"),
        },
    ));
    p.apply(&env_at(
        8,
        2_400,
        Event::MessageStarted {
            session,
            message: m2,
            role: Role::Assistant,
            agent: Some(AgentName::new("plan")),
            model: Some(ModelRef::new("fake/beta")),
        },
    ));
    p.apply(&env_at(
        9,
        3_000,
        Event::MessageFinished {
            session,
            message: m1,
            role: Role::Assistant,
            finish: FinishReason::Stop,
            tokens: None,
            cause: None,
        },
    ));
    assert_eq!(p.last_seq, 9);
    assert_eq!(
        p.session.messages[0].model,
        Some(ModelRef::new("fake/alpha"))
    );
    assert_eq!(
        p.session.messages[0].served_model(),
        Some(&ModelRef::new("fake/fallback"))
    );
    assert_eq!(
        (
            p.session.messages[0].time_created,
            p.session.messages[0].time_updated
        ),
        (Some(1_000), Some(3_000))
    );
    assert_eq!(
        (
            p.session.messages[1].agent.as_ref(),
            p.session.messages[1].model.as_ref()
        ),
        (
            Some(&AgentName::new("plan")),
            Some(&ModelRef::new("fake/beta"))
        )
    );

    // Legacy MessageStarted without attribution decodes and omits fields on re-encode; Message::id works on all variants.
    let legacy: Event = serde_json::from_str(
        r#"{"type":"message_started","session":"hysec_ABCDEFGHIJKLMNOPQRST","message":"00000000-0000-0000-0000-000000000002","role":"assistant"}"#,
    ).unwrap();
    assert!(matches!(
        &legacy,
        Event::MessageStarted {
            agent: None,
            model: None,
            ..
        }
    ));
    let encoded = serde_json::to_string(&legacy).unwrap();
    assert!(!encoded.contains("agent") && !encoded.contains("model"));
    assert_eq!(
        Message::User {
            id: u1,
            parts: vec![]
        }
        .id(),
        u1
    );
    assert_eq!(
        Message::System {
            id: m1,
            content: String::new()
        }
        .id(),
        m1
    );
    assert_eq!(
        Message::Assistant {
            id: m2,
            agent: "a".into(),
            model: "m".into(),
            parts: vec![],
            finish: None,
            tokens: None,
            last_round: None,
            last_step_start: None,
        }
        .id(),
        m2
    );
}

#[test]
fn projection_provider_data_and_step_boundaries() {
    let session = SessionId::new();
    let msg = MessageId::new();
    let r_part = PartId::new();
    let t_part = PartId::new();
    let call = ToolCallId::new();
    let r_meta = json!({"type": "reasoning", "id": "rs_123", "encrypted_content": "opaque"});
    let t_meta = json!({"call_id": "toolu_01ABC", "thought_signature": "sig_xyz"});

    // Legacy reasoning, tool_call_requested, and step_started JSON decode without optional fields.
    assert!(matches!(
        serde_json::from_value::<Event>(
            json!({"type":"reasoning_start","session":session,"message":msg,"part":r_part})
        )
        .unwrap(),
        Event::ReasoningStart { reason: None, .. }
    ));
    assert!(matches!(
        serde_json::from_value::<Event>(
            json!({"type":"reasoning_end","session":session,"message":msg,"part":r_part})
        )
        .unwrap(),
        Event::ReasoningEnd {
            provider_data: None,
            ..
        }
    ));
    let old_step = json!({"type":"step_started","session":session,"message":msg,"step":2});
    assert_eq!(
        serde_json::to_value(serde_json::from_value::<Event>(old_step.clone()).unwrap()).unwrap(),
        old_step
    );
    let legacy_tc: Event = serde_json::from_str(
        r#"{"type":"tool_call_requested","session":"hysec_ABCDEFGHIJKLMNOPQRST","message":"00000000-0000-0000-0000-000000000002","part":"00000000-0000-0000-0000-000000000003","call":"00000000-0000-0000-0000-000000000004","name":"read","input":{}}"#,
    ).unwrap();
    assert!(
        !serde_json::to_string(&legacy_tc)
            .unwrap()
            .contains("provider_data")
    );
    let part_tool = Part::Tool {
        id: t_part,
        call_id: call,
        name: "read".into(),
        state: ToolPartState::Pending { input: json!({}) },
        provider_data: None,
    };
    assert!(
        !serde_json::to_string(&part_tool)
            .unwrap()
            .contains("provider_data")
    );

    // Replay reasoning + tool provider_data and verify step boundary survives snapshot + prior part deletion.
    let log = vec![
        env_at(
            1,
            1,
            Event::MessageStarted {
                session,
                message: msg,
                role: Role::Assistant,
                agent: None,
                model: None,
            },
        ),
        env_at(
            2,
            2,
            Event::StepStarted {
                session,
                message: msg,
                step: 0,
                view: None,
            },
        ),
        env_at(
            3,
            3,
            Event::ReasoningStart {
                session,
                message: msg,
                part: r_part,
                reason: Some("low".into()),
            },
        ),
        env_at(
            4,
            4,
            Event::ReasoningDelta {
                session,
                message: msg,
                part: r_part,
                delta: "visible summary".into(),
            },
        ),
        env_at(
            5,
            5,
            Event::ReasoningEnd {
                session,
                message: msg,
                part: r_part,
                provider_data: Some(r_meta.clone()),
            },
        ),
        env_at(
            6,
            6,
            Event::StepStarted {
                session,
                message: msg,
                step: 1,
                view: None,
            },
        ),
        env_at(
            7,
            7,
            Event::ToolInputStart {
                session,
                message: msg,
                part: t_part,
                call,
                name: "read".into(),
            },
        ),
        env_at(
            8,
            8,
            Event::ToolCallRequested {
                session,
                message: msg,
                part: t_part,
                call,
                name: "read".into(),
                input: json!({"path":"a"}),
                provider_data: Some(t_meta.clone()),
            },
        ),
        env_at(
            9,
            9,
            Event::ToolResult {
                session,
                message: msg,
                part: t_part,
                call,
                output: json!({"output":"ok"}),
                time_ms: 5,
                authorization: None,
            },
        ),
        env_at(
            10,
            10,
            Event::PartDeleted {
                session,
                message: msg,
                part: r_part,
            },
        ),
    ];
    let before_del = Projection::from_events(&log[..9]);
    assert_eq!(before_del.session.messages[0].last_step_start, Some(1));
    assert_eq!(before_del.session.messages[0].step_starts, [0, 1]);
    assert_eq!(
        before_del.session.messages[0].parts[0],
        PartProjection::Reasoning {
            id: r_part,
            text: "visible summary".into(),
            reason: Some("low".into()),
            provider_data: Some(r_meta)
        }
    );
    assert!(matches!(
        &before_del.session.messages[0].parts[1],
        PartProjection::Tool { provider_data, state: ToolPartState::Completed { .. }, .. } if provider_data.as_ref() == Some(&t_meta)
    ));
    let mut resumed = Projection::decode_snapshot(&before_del.encode_snapshot().unwrap()).unwrap();
    resumed.apply(&log[9]);
    let full = Projection::from_events(&log);
    assert_eq!(resumed, full);
    assert_eq!(full.session.messages[0].last_step_start, Some(0));
    assert_eq!(full.session.messages[0].step_starts, [0, 0]);
    assert_eq!(full.session.messages[0].parts.len(), 1);
    assert_eq!(full.session.messages[0].parts[0].id(), t_part);
}

#[test]
fn projection_overrides_permission_mode_and_initial_context() {
    let session = SessionId::new();
    let plain = Projection::from_events(&[env(1, created(session, "general", "provider/base"))]);
    assert!(
        !serde_json::to_string(&plain)
            .unwrap()
            .contains("permission_mode")
    );

    let log = vec![
        env(1, created(session, "general", "provider/base")),
        env(
            2,
            Event::SessionAgentModelOverrideSet {
                session,
                agent: "general".into(),
                model: Some("p/first".into()),
            },
        ),
        env(
            3,
            Event::SessionAgentModelOverrideSet {
                session,
                agent: "plan".into(),
                model: Some("p/other".into()),
            },
        ),
        env(
            4,
            Event::SessionAgentModelOverrideSet {
                session,
                agent: "general".into(),
                model: Some("p/replaced".into()),
            },
        ),
        env(
            5,
            Event::SessionAgentModelOverrideSet {
                session,
                agent: "general".into(),
                model: None,
            },
        ),
        env(
            6,
            Event::SessionPermissionModeSet {
                session,
                mode: "yolo".into(),
            },
        ),
        env(
            7,
            Event::SessionPermissionModeSet {
                session,
                mode: "acme/approver/careful".into(),
            },
        ),
        env(
            8,
            Event::InitialContextRecorded {
                session,
                text: "first".into(),
            },
        ),
        env(
            9,
            Event::InitialContextRecorded {
                session,
                text: "ignored".into(),
            },
        ),
        env(10, Event::InitialContextInvalidated { session }),
        env(
            11,
            Event::InitialContextRecorded {
                session,
                text: "second".into(),
            },
        ),
    ];
    let bytes = serde_json::to_vec(&log).unwrap();
    let replayed: Vec<Envelope> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(replayed, log);
    let p = Projection::from_events(&replayed);
    assert_eq!(p.session.agent_model_overrides.get("general"), None);
    assert_eq!(
        p.session.agent_model_overrides.get("plan"),
        Some(&ModelRef::new("p/other"))
    );
    assert_eq!(
        p.session.permission_mode.as_deref(),
        Some("acme/approver/careful")
    );
    assert_eq!(p.session.initial_context.as_deref(), Some("second"));
}

#[test]
fn projection_compaction_and_step_cuts() {
    let session = SessionId::new();
    let (u1, a1, marker1, marker2) = (
        MessageId::new(),
        MessageId::new(),
        MessageId::new(),
        MessageId::new(),
    );
    let (p0, p1, p2, p3) = (PartId::new(), PartId::new(), PartId::new(), PartId::new());

    // Whole-message fold moves marker right after to_message (before retained in-flight message).
    let in_flight = MessageId::new();
    let whole_log = vec![
        env(
            1,
            Event::MessageStarted {
                session,
                message: u1,
                role: Role::User,
                agent: None,
                model: None,
            },
        ),
        env(
            2,
            Event::MessageStarted {
                session,
                message: in_flight,
                role: Role::Assistant,
                agent: None,
                model: None,
            },
        ),
        env(
            3,
            Event::MessageStarted {
                session,
                message: marker1,
                role: Role::System,
                agent: None,
                model: None,
            },
        ),
        env(
            4,
            Event::ContextCompacted {
                session,
                message: marker1,
                strategy: CompactionStrategy::Rewrite,
                from_message: u1,
                to_message: u1,
                folded_count: 1,
                input_tokens_est: 100,
                threshold: 50,
                step_cut: None,
            },
        ),
    ];
    let whole_ids: Vec<_> = Projection::from_events(&whole_log)
        .session
        .messages
        .iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(whole_ids, vec![u1, marker1, in_flight]);

    // Step-cut folds leading parts of in-flight assistant message, places marker before kept_head,
    // and PartDeleted of a folded part decrements folded_parts.
    let step_log = vec![
        env(
            1,
            Event::MessageStarted {
                session,
                message: u1,
                role: Role::User,
                agent: None,
                model: None,
            },
        ),
        env(
            2,
            Event::MessageStarted {
                session,
                message: a1,
                role: Role::Assistant,
                agent: None,
                model: None,
            },
        ),
        env(
            3,
            Event::TextStart {
                session,
                message: a1,
                part: p0,
            },
        ),
        env(
            4,
            Event::TextStart {
                session,
                message: a1,
                part: p1,
            },
        ),
        env(
            5,
            Event::TextStart {
                session,
                message: a1,
                part: p2,
            },
        ),
        env(
            6,
            Event::TextStart {
                session,
                message: a1,
                part: p3,
            },
        ),
        env(
            7,
            Event::MessageStarted {
                session,
                message: marker1,
                role: Role::System,
                agent: None,
                model: None,
            },
        ),
        env(
            8,
            Event::ContextCompacted {
                session,
                message: marker1,
                strategy: CompactionStrategy::Rewrite,
                from_message: u1,
                to_message: a1,
                folded_count: 1,
                input_tokens_est: 100,
                threshold: 50,
                step_cut: Some(StepCut {
                    through_part: p1,
                    kept_head: u1,
                }),
            },
        ),
        env(
            9,
            Event::PartDeleted {
                session,
                message: a1,
                part: p0,
            },
        ),
        env(
            10,
            Event::MessageStarted {
                session,
                message: marker2,
                role: Role::System,
                agent: None,
                model: None,
            },
        ),
        env(
            11,
            Event::ContextCompacted {
                session,
                message: marker2,
                strategy: CompactionStrategy::Rewrite,
                from_message: u1,
                to_message: a1,
                folded_count: 2,
                input_tokens_est: 200,
                threshold: 50,
                step_cut: Some(StepCut {
                    through_part: p2,
                    kept_head: u1,
                }),
            },
        ),
    ];
    let p_mid = Projection::from_events(&step_log[..9]);
    let mid_ids: Vec<_> = p_mid.session.messages.iter().map(|m| m.id).collect();
    assert_eq!(mid_ids, vec![marker1, u1, a1]);
    assert_eq!(p_mid.session.messages[2].folded_parts, 1);
    let p_end = Projection::from_events(&step_log);
    let end_ids: Vec<_> = p_end.session.messages.iter().map(|m| m.id).collect();
    assert_eq!(end_ids, vec![marker1, marker2, u1, a1]);
    assert_eq!(p_end.session.messages[3].folded_parts, 2);
}

#[test]
fn projection_usage_and_errors() {
    let session = SessionId::new();
    let msg = MessageId::new();
    let known = |output, reasoning| TokenUsage {
        input: 10,
        output,
        reasoning,
        cache_read: 2,
        cache_write: 1,
        reasoning_unknown: false,
    };

    // Output split preserves partial knowledge and clamps thinking <= output; merge sums sessions.
    let mut totals = UsageTotals::default();
    totals.add_round(&known(30, 12));
    totals.add_round(&TokenUsage {
        output: 50,
        reasoning_unknown: true,
        ..Default::default()
    });
    assert_eq!(
        totals.output_split(),
        OutputSplit {
            thinking: 12,
            visible: 18,
            unknown: 50
        }
    );
    assert_eq!(totals.prompt(), 13);
    let mut clamp = UsageTotals::default();
    clamp.add_round(&known(5, 9));
    assert_eq!((clamp.reasoning, clamp.output_split().visible), (5, 0));

    let mut sa = SessionUsage::default();
    sa.record(&"m1".into(), UsagePurpose::Turn, &known(10, 2));
    let mut sb = SessionUsage::default();
    sb.record(&"m1".into(), UsagePurpose::Title, &known(5, 0));
    sb.record(&"m2".into(), UsagePurpose::Turn, &known(7, 1));
    sa.merge(&sb);
    assert_eq!(
        (
            sa.by_model[&"m1".into()].output,
            sa.by_model[&"m1".into()].rounds,
            sa.total().output
        ),
        (15, 2, 22)
    );
    assert_eq!(
        serde_json::from_str::<UsagePurpose>("\"evaluator\"").unwrap(),
        UsagePurpose::Other
    );

    // Projection folds UsageRecorded by model & purpose without double-counting MessageFinished.tokens,
    // and folds failed_message Error onto its message only.
    let empty_proj = Projection::from_events(&[env(1, created(session, "build", "m1"))]);
    assert!(
        serde_json::to_value(&empty_proj).unwrap()["session"]
            .get("usage")
            .is_none()
    );

    let p = Projection::from_events(&[
        env(1, created(session, "build", "m1")),
        env(
            2,
            Event::MessageStarted {
                session,
                message: msg,
                role: Role::Assistant,
                agent: None,
                model: None,
            },
        ),
        env(
            3,
            Event::UsageRecorded {
                session,
                message: Some(msg),
                step: Some(0),
                model: "m1".into(),
                cost: Some(0.025),
                purpose: UsagePurpose::Turn,
                tokens: known(20, 4),
            },
        ),
        env(
            4,
            Event::UsageRecorded {
                session,
                message: None,
                step: None,
                model: "m2".into(),
                cost: None,
                purpose: UsagePurpose::Title,
                tokens: known(5, 0),
            },
        ),
        env(
            5,
            Event::Error {
                session: Some(session),
                code: "global".into(),
                message: "ignored".into(),
                failed_message: None,
            },
        ),
        env(
            6,
            Event::Error {
                session: Some(session),
                code: "provider_error".into(),
                message: "boom".into(),
                failed_message: Some(msg),
            },
        ),
        env(
            7,
            Event::MessageFinished {
                session,
                message: msg,
                role: Role::Assistant,
                finish: FinishReason::Error,
                tokens: Some(known(999, 0)),
                cause: None,
            },
        ),
    ]);
    assert_eq!(p.session.usage.total().output, 25);
    assert_eq!(p.session.messages[0].cost.amount, Some(0.025));
    assert!(!p.session.messages[0].cost.partial);
    assert_eq!(p.session.cost.amount, Some(0.025));
    assert!(p.session.cost.partial);
    assert_eq!(p.session.usage.by_purpose[&UsagePurpose::Turn].rounds, 1);
    assert_eq!(p.session.usage.by_purpose[&UsagePurpose::Title].rounds, 1);
    assert_eq!(
        p.session.messages[0].error,
        Some(MessageError {
            code: "provider_error".into(),
            message: "boom".into()
        })
    );
}

#[test]
fn projection_extensions_and_snapshots() {
    struct CounterReducer;
    impl ProjectionReducer for CounterReducer {
        fn bundle_id(&self) -> &str {
            "hya/workflow"
        }
        fn version(&self) -> u32 {
            2
        }
        fn fold_extension(
            &self,
            p: &mut Projection,
            _s: SessionId,
            kind: &str,
            payload: &serde_json::Value,
        ) {
            let n = p
                .extensions
                .get("hya/workflow")
                .and_then(|v| v["n"].as_u64())
                .unwrap_or(0)
                + 1;
            p.extensions.insert(
                "hya/workflow".into(),
                json!({"n": n, "kind": kind, "payload": payload}),
            );
        }
    }

    let session = SessionId::new();
    let reducers = ProjectionReducerRegistry::new().with_reducer(Arc::new(CounterReducer));
    let log = vec![
        env(
            1,
            Event::Extension {
                session,
                bundle: "hya/workflow".into(),
                kind: "step".into(),
                payload: json!({"a": 1}),
            },
        ),
        env(
            2,
            Event::Extension {
                session,
                bundle: "unknown/bundle".into(),
                kind: "note".into(),
                payload: json!({"b": 2}),
            },
        ),
    ];
    let p = Projection::from_events_with(&log, &reducers);
    assert_eq!(
        p.extensions["hya/workflow"],
        json!({"n": 1, "kind": "step", "payload": {"a": 1}})
    );
    assert_eq!(
        p.extensions["unknown/bundle"],
        json!([{"kind": "note", "payload": {"b": 2}}])
    );
    let snap = p.encode_snapshot_with(&reducers.signature()).unwrap();
    assert!(Projection::decode_snapshot_with(&snap, "hya/workflow@1").is_err());
    assert_eq!(
        Projection::decode_snapshot_with(&snap, &reducers.signature()).unwrap(),
        p
    );
}

#[test]
fn replay_preserves_only_host_recorded_interaction_starters() {
    let session = SessionId::new();
    let log = [
        env(
            1,
            Event::SessionMetadataSet {
                session,
                metadata: json!({"hya.interaction_starters": ["legacy/user-data"]}),
            },
        ),
        env(
            2,
            Event::InteractionStarterRecorded {
                session,
                bundle: "hya/first".into(),
            },
        ),
        env(
            3,
            Event::SessionMetadataSet {
                session,
                metadata: json!([1, 2]),
            },
        ),
        env(
            4,
            Event::InteractionStarterRecorded {
                session,
                bundle: "hya/second".into(),
            },
        ),
        env(
            5,
            Event::InteractionStarterRecorded {
                session,
                bundle: "hya/first".into(),
            },
        ),
    ];
    assert_eq!(
        Projection::from_events(&log).session.metadata,
        Some(json!({
            "hya.interaction_metadata": [1, 2],
            "hya.interaction_starters": ["hya/first", "hya/second"],
        }))
    );
}
