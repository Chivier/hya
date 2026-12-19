#![allow(clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use hya_bus::conversion::{decode_body, json as attach_json};
use hya_bus::dispatch::{
    bundle::{commit_observer, hook},
    host::{bundle_storage, session_store},
};
use hya_bus::test_host::TestHost;
use hya_bus::wire::{self as w, bundle as b, host as h};
use hya_bus::{CallError, Event, Packet, SessionId};
use serde_json::{Value, json};

use super::*;
use crate::policy::ChannelPolicy;

#[test]
fn channel_read_tool_uri_parser_and_policy_helpers() {
    assert_eq!(
        parse_channel_uri("channel://DM-12345678?last=10").unwrap(),
        ("DM-12345678".to_string(), Some(10))
    );
    assert!(parse_channel_uri("channel://").is_err());

    let mut val = json!({"output": "hello"});
    append_steer_notice(&mut val, "\n\nmail");
    assert_eq!(val["output"], "hello\n\nmail");

    let empty_policy = ChannelPolicy::empty();
    assert!(!empty_policy.allows_unit(
        ChannelCapability::Send,
        "build",
        ChannelParticipantRole::UnitLeader
    ));

    // The trusted defaults come from this bundle's own templates.
    let defaults = ChannelPolicy::from_bundles(&[]).unwrap();
    assert!(defaults.allows_unit(
        ChannelCapability::Send,
        "build",
        ChannelParticipantRole::UnitLeader
    ));
}

#[test]
fn the_headless_line_counts_the_leads_unread_mail() {
    assert_eq!(crate::contract_hook::unread_mail_line(0), None);
    assert_eq!(
        crate::contract_hook::unread_mail_line(2).unwrap(),
        "Your inbox has 2 unread message(s).\n  → Read and integrate the new mail before completing the run."
    );
}

#[tokio::test]
async fn tool_after_uses_each_calls_token_and_advances_only_after_commit() -> Result<(), CallError>
{
    let mut host = TestHost::new(AGENT_CHANNELS_BUNDLE_ID);
    let session = SessionId::new();
    host.seed(session, Vec::new());
    let receipt = Arc::new(Mutex::new(Vec::new()));
    let observed = receipt.clone();
    host.observe_commits(move |_, notice| observed.lock().unwrap().push(notice));

    let bundle = AgentChannels::new();
    let mut stages = Vec::new();
    for mark in [4, 5] {
        host.script(
            session_store::SESSION_METADATA,
            Ok(Packet::new(h::SessionMetadataResponse {
                metadata: Some(h::SessionSummary {
                    session: session.to_string(),
                    ..Default::default()
                }),
            })),
        )?;
        let mut watermark = Packet::default();
        let reference = attach_json(&mut watermark, &mark)?;
        watermark.message = h::GetTransientStateResponse {
            value: Some(reference),
        };
        host.script(bundle_storage::GET_TRANSIENT_STATE, Ok(watermark))?;
        let mut view = Packet::default();
        let snapshot = attach_json(
            &mut view,
            &json!({
                "mail":[{"from":"harness","to":{"kind":"handle","id":"main"},"body":"test mail"}],
                "inboxes":{"main":[0]},
                "roster":{"main":{"handle":"main","session":session,"mode":"transient","status":"idle"}}
            }),
        )?;
        view.message = h::ReadProjectionResponse {
            projection: Some(h::ProjectionView {
                extensions: vec![h::ExtensionState {
                    bundle: AGENT_CHANNELS_BUNDLE_ID.into(),
                    value: Some(snapshot),
                }],
                ..Default::default()
            }),
        };
        host.script(session_store::READ_PROJECTION, Ok(view))?;
        host.script(bundle_storage::GET_TRANSIENT_STATE, Ok(Packet::default()))?;

        let token = host.begin();
        stages.push(token);
        let mut input = Packet::new(b::InterceptRequest {
            session: Some(session.to_string()),
            point: b::HookPoint::ToolExecuteAfter as i32,
            ..Default::default()
        });
        let output = attach_json(&mut input, &json!({"output":"tool output"}))?;
        input.message.input = Some(b::intercept_request::Input::ToolAfter(b::ToolAfterInput {
            result: Some(w::ToolResult {
                outcome: Some(w::tool_result::Outcome::Output(output)),
                ..Default::default()
            }),
            notices: true,
            staging_token: token,
            ..Default::default()
        }));
        let reply =
            hook::Handler::intercept(&bundle, &host.scoped_context(token, 0, 0), input).await?;
        let Some(b::intercept_response::Outcome::ToolAfter(result)) = &reply.message.outcome else {
            panic!("missing enriched tool result");
        };
        let Some(w::tool_result::Outcome::Output(reference)) = result.outcome else {
            panic!("missing tool output");
        };
        let body: Value = decode_body(&reply, &Some(reference))?.unwrap();
        assert!(body["output"].as_str().unwrap().contains("test mail"));
    }
    assert!(receipt.lock().unwrap().is_empty());
    assert!(host.events(session).is_empty());
    assert!(host.finish(stages[0], false)?.is_empty());
    let committed = host.finish(stages[1], true)?;
    assert!(
        matches!(&committed[0].event, Event::Extension { kind, .. } if kind == "mail_consumed")
    );

    let notice = receipt.lock().unwrap().pop().unwrap();
    assert_eq!(notice.staging_token, stages[1]);
    commit_observer::Handler::committed(bundle.hook.as_ref(), &host.context(), Packet::new(notice))
        .await?;
    let acknowledged = host
        .context()
        .host()
        .call(
            bundle_storage::GET_TRANSIENT_STATE,
            Packet::new(h::TransientStateKey {
                bundle: AGENT_CHANNELS_BUNDLE_ID.into(),
                session: session.to_string(),
                key: contract::MAIL_CONSUMED_KEY.into(),
            }),
        )
        .await?;
    let acknowledgement: Value = decode_body(&acknowledged, &acknowledged.message.value)?.unwrap();
    assert_eq!(acknowledgement, json!({"mark":5,"incoming":true}));
    Ok(())
}

mod channel_gaps;
