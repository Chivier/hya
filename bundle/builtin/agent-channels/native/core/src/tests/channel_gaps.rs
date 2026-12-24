use super::*;
use crate::mail::{ChannelKind, ChannelPolicySnapshot, MAIL_PREVIEW_CHARS, MailEndpoint, MailKind};
use crate::model::{ExtensionEvent, RosterStatus, SubagentMode, TeamProjection};
use crate::send::{self, SendRequest};
use crate::team_reducer::ChannelsTeamReducer;
use hya_bus::{AgentName, Envelope, EventSeq};

const ROOT: &str = "main";
const CHILD: &str = "main/scout-1";
const DM: &str = "DM-12345678";
const GROUP: &str = "announce-12345678";

struct Team {
    host: TestHost,
    root: SessionId,
    child: SessionId,
}

impl Team {
    fn new(resident: bool, channels: bool) -> Self {
        let host = TestHost::new(AGENT_CHANNELS_BUNDLE_ID);
        let root = SessionId::new();
        let child = SessionId::new();
        host.seed(root, Vec::new());
        host.seed(child, Vec::new());
        let team = Self { host, root, child };
        for (handle, agent_session, parent, mode) in [
            (ROOT, root, None, SubagentMode::Transient),
            (
                "scout-1",
                child,
                Some(ROOT.into()),
                if resident {
                    SubagentMode::Resident
                } else {
                    SubagentMode::Transient
                },
            ),
        ] {
            team.push(ExtensionEvent::AgentRegistered {
                session: root,
                agent_session,
                parent,
                mode,
                handle: handle.into(),
                agent_type: AgentName::new("scout"),
            });
        }
        if channels {
            team.push(ExtensionEvent::ChannelCreated {
                session: root,
                channel: DM.into(),
                kind: ChannelKind::Dm,
                unit: None,
                members: vec![ROOT.into(), CHILD.into()],
            });
            team.push(ExtensionEvent::ChannelCreated {
                session: root,
                channel: GROUP.into(),
                kind: ChannelKind::Group,
                unit: Some(ROOT.into()),
                members: vec![ROOT.into(), CHILD.into()],
            });
        }
        team
    }

    fn push(&self, event: ExtensionEvent) {
        let mut log = self.host.events(self.root);
        let seq = EventSeq(log.last().map_or(1, |entry| entry.seq.0 + 1));
        log.push(Envelope {
            seq,
            ts_millis: 0,
            event: event.into_event(),
        });
        self.host.seed(self.root, log);
    }

    fn state(&self) -> TeamProjection {
        let mut view = TeamProjection::default();
        for event in self.host.events(self.root) {
            if let Some(event) = ExtensionEvent::from_event(&event.event) {
                ChannelsTeamReducer::fold(&mut view, event);
            }
        }
        view
    }

    fn scope(&self, session: SessionId) -> Result<(), CallError> {
        if session != self.root {
            self.host.script(
                session_store::SESSION_METADATA,
                Ok(Packet::new(h::SessionMetadataResponse {
                    metadata: Some(h::SessionSummary {
                        session: session.to_string(),
                        parent: Some(self.root.to_string()),
                        ..Default::default()
                    }),
                })),
            )?;
        }
        self.host.script(
            session_store::SESSION_METADATA,
            Ok(Packet::new(h::SessionMetadataResponse {
                metadata: Some(h::SessionSummary {
                    session: self.root.to_string(),
                    ..Default::default()
                }),
            })),
        )?;
        self.snapshot()
    }

    fn snapshot(&self) -> Result<(), CallError> {
        let mut view = Packet::default();
        let snapshot = attach_json(&mut view, &self.state())?;
        view.message = h::ReadProjectionResponse {
            projection: Some(h::ProjectionView {
                through_seq: self
                    .host
                    .events(self.root)
                    .last()
                    .map_or(0, |row| row.seq.0),
                extensions: vec![h::ExtensionState {
                    bundle: AGENT_CHANNELS_BUNDLE_ID.into(),
                    value: Some(snapshot),
                }],
                ..Default::default()
            }),
        };
        self.host.script(session_store::READ_PROJECTION, Ok(view))
    }

    async fn policy(
        &self,
        session: SessionId,
        policy: ChannelPolicySnapshot,
    ) -> Result<(), CallError> {
        let mut req = Packet::new(h::SetTransientStateRequest {
            key: Some(h::TransientStateKey {
                bundle: AGENT_CHANNELS_BUNDLE_ID.into(),
                session: session.to_string(),
                key: contract::CHANNEL_POLICY_KEY.into(),
            }),
            value: None,
        });
        req.message.value = Some(attach_json(&mut req, &policy)?);
        self.host
            .context()
            .host()
            .call(bundle_storage::SET_TRANSIENT_STATE, req)
            .await?;
        Ok(())
    }

    fn transient(&self, value: Value) -> Result<(), CallError> {
        let mut reply = Packet::new(h::GetTransientStateResponse::default());
        reply.message.value = Some(attach_json(&mut reply, &value)?);
        self.host
            .script(bundle_storage::GET_TRANSIENT_STATE, Ok(reply))
    }

    fn mail(&self, from: &str, to: MailEndpoint, body: &str) {
        self.push(ExtensionEvent::MailSent {
            session: self.root,
            from: from.into(),
            to,
            kind: MailKind::Message,
            body: body.into(),
        });
    }

    async fn send(&self, session: SessionId, to: &str, body: &str) -> Result<Value, CallError> {
        self.scope(session)?;
        send::send(&self.host.context(), session, request(to, body)).await
    }
}

fn request(to: &str, body: &str) -> SendRequest {
    SendRequest {
        to: to.into(),
        kind: MailKind::Message,
        body: body.into(),
        user_steer: false,
        harness: false,
    }
}

fn allow() -> ChannelPolicySnapshot {
    let all = crate::policy::BIT_SEND | crate::policy::BIT_STEER;
    ChannelPolicySnapshot {
        unit_leader: all,
        unit_member: all,
        dm_parent: all,
        dm_child: all,
    }
}

#[tokio::test]
async fn send_enforces_policy_user_stop_claim_and_revival() -> Result<(), CallError> {
    let team = Team::new(true, true);
    team.policy(team.root, ChannelPolicySnapshot::default())
        .await?;
    let err = team
        .send(team.root, &format!("#{DM}"), "blocked")
        .await
        .unwrap_err();
    assert!(err.message.contains("direction denied by policy"), "{err}");
    team.policy(team.root, allow()).await?;
    team.transient(json!([CHILD]))?;
    let err = team
        .send(team.root, &format!("#{DM}"), "wake up")
        .await
        .unwrap_err();
    assert!(err.message.contains("the user stopped"), "{err}");
    let err = team
        .send(team.root, &format!("#{DM}"), "no claim")
        .await
        .unwrap_err();
    assert!(err.message.contains("no active actor claim"), "{err}");
    assert!(team.state().mail.is_empty());

    team.push(ExtensionEvent::AgentArchived {
        session: team.root,
        handle: CHILD.into(),
        child: team.child,
    });
    script_bus_api(
        &team.host,
        contract::MULTI_AGENT_BUNDLE_ID,
        409,
        json!({"error":{"message":"member capacity exceeded"}}),
    )?;
    let err = team
        .send(team.root, &format!("#{DM}"), "full")
        .await
        .unwrap_err();
    assert_eq!(err.code, hya_bus::status::STATUS_ABORTED);
    assert_eq!(err.message, "member capacity exceeded");

    let sent = json!({"from": ROOT, "to":{"kind":"channel","id":DM}, "recipients":2});
    script_bus_api(
        &team.host,
        contract::MULTI_AGENT_BUNDLE_ID,
        200,
        json!({"revived":true,"sent":sent}),
    )?;
    assert_eq!(
        team.send(team.root, &format!("#{DM}"), "revive now")
            .await?,
        sent
    );
    // The supervisor, rather than the sender, owns the revival transaction.
    assert!(team.state().mail.is_empty());
    Ok(())
}

#[tokio::test]
async fn contract_send_creates_pair_channels_and_delivers() -> Result<(), CallError> {
    let team = Team::new(false, false);
    let first = team.send(team.child, "^parent", "progress").await?;
    let dm = first["to"]["id"].as_str().unwrap();
    assert!(dm.starts_with("DM-"));
    assert_eq!(first["recipients"], 2);
    let second = team.send(team.root, CHILD, "continue").await?;
    assert_eq!(second["to"]["id"], dm);
    let state = team.state();
    assert_eq!(state.channels.len(), 2);
    assert_eq!(state.channels[dm].log, [0, 1]);
    assert_eq!(state.inboxes[ROOT], [0, 1]);
    assert_eq!(state.inboxes[CHILD], [0, 1]);
    Ok(())
}

#[tokio::test]
async fn contract_send_retries_a_moved_sequence_without_duplicate_channels() -> Result<(), CallError>
{
    let team = Team::new(false, false);
    team.host.script(
        session_store::APPEND_BATCH,
        Err(hya_bus::status::STATUS_ABORTED.into()),
    )?;
    team.snapshot()?;
    let result = team.send(team.root, CHILD, "once").await?;
    assert_eq!(result["recipients"], 2);
    let state = team.state();
    assert_eq!(state.channels.len(), 2);
    assert_eq!(state.mail.len(), 1);
    Ok(())
}

#[tokio::test]
async fn group_mail_skips_terminal_members_and_only_leader_can_announce() -> Result<(), CallError> {
    let team = Team::new(true, true);
    let err = team
        .send(team.child, &format!("#{GROUP}"), "not my unit")
        .await
        .unwrap_err();
    assert!(err.message.contains("only the unit leader"));
    team.push(ExtensionEvent::AgentActivityChanged {
        session: team.root,
        handle: CHILD.into(),
        status: RosterStatus::Failed,
        current_task: None,
    });
    let receipt = team
        .send(team.root, &format!("#{GROUP}"), "broadcast")
        .await?;
    assert_eq!(receipt["recipients"], 1);
    let state = team.state();
    assert!(!state.inboxes.contains_key(CHILD));
    assert_eq!(state.mail[0].kind, MailKind::Announcement);
    let err = team
        .send(team.root, &format!("#{DM}"), "terminal")
        .await
        .unwrap_err();
    assert!(err.message.contains("recipient is stopped or terminal"));
    Ok(())
}

#[tokio::test]
async fn send_refuses_unknown_targets_and_unregistered_senders() -> Result<(), CallError> {
    let team = Team::new(false, false);
    for target in ["stranger", "scout-1/grandchild", "#missing"] {
        let err = team
            .send(team.root, target, "never delivered")
            .await
            .unwrap_err();
        assert_eq!(err.code, hya_bus::status::STATUS_INVALID_ARGUMENT, "{err}");
    }
    let stranger = SessionId::new();
    team.host.seed(stranger, Vec::new());
    let err = team
        .send(stranger, "^parent", "unknown sender")
        .await
        .unwrap_err();
    assert!(err.message.contains("no team handle"), "{err}");
    assert!(team.state().mail.is_empty());
    Ok(())
}

#[tokio::test]
async fn prepare_decides_mail_for_pending_member_without_writing_and_offers_exact_events()
-> Result<(), CallError> {
    use hya_bus::dispatch::bundle::bundle_api::Handler;
    let team = Team::new(false, false);
    let new_child = SessionId::new();
    let before = team.host.events(team.root).len();
    team.scope(team.root)?;
    let mut packet = Packet::new(b::HandleRequest {
        api: "channels.send.prepare".into(),
        session: Some(team.root.to_string()),
        ..Default::default()
    });
    packet.message.body = Some(attach_json(
        &mut packet,
        &json!({
            "pending":[{"handle":"main/new","session":new_child,"mode":"resident"}],
            "mails":[{"to":"main/new","body":"first"},{"to":"main/new","body":"second"}],
        }),
    )?);
    let reply = AgentChannels::new()
        .handle(&team.host.context(), packet)
        .await?;
    assert_eq!(reply.message.status, 200);
    let body: Value = decode_body(&reply, &reply.message.body)?.unwrap();
    assert_eq!(body["expect"], json!([[team.root, before]]));
    assert_eq!(body["replies"][0]["recipients"], 2);
    assert_eq!(body["replies"][1]["to"], body["replies"][0]["to"]);
    let events = body["events"].as_array().unwrap();
    assert_eq!(events.len(), 4);
    for (event, offer) in events.iter().zip(&reply.message.prepared_event_offers) {
        let payload: Value = decode_body(&reply, &offer.payload)?.unwrap();
        assert_eq!(event["payload"], payload);
        assert_eq!(event["kind"], offer.kind);
        assert_eq!(offer.session, team.root.to_string());
    }
    assert_eq!(reply.message.prepared_event_offers.len(), events.len());
    assert_eq!(team.host.events(team.root).len(), before);
    Ok(())
}

#[tokio::test]
async fn reading_a_channel_acknowledges_the_inbox_and_flags_only_incoming_mail()
-> Result<(), CallError> {
    for from in [ROOT, CHILD] {
        let team = Team::new(false, true);
        team.mail(from, MailEndpoint::Channel(DM.into()), "only message");
        team.scope(team.root)?;
        let context = team.host.context();
        let preview =
            AgentChannelsService::peek_channel_history(&context, team.root, DM, None).await?;
        assert_eq!(preview.unread_remaining, usize::from(from == CHILD));
        assert!(!team.state().cursors.contains_key(ROOT));

        team.transient(json!(42))?;
        team.scope(team.root)?;
        let read =
            AgentChannelsService::read_channel_history(&context, None, team.root, DM, None).await?;
        assert_eq!(read.messages, [(from.into(), "only message".into())]);
        assert_eq!(team.state().cursors[ROOT], 1);
        let reply = context
            .host()
            .call(
                bundle_storage::GET_TRANSIENT_STATE,
                Packet::new(h::TransientStateKey {
                    bundle: AGENT_CHANNELS_BUNDLE_ID.into(),
                    session: team.root.to_string(),
                    key: contract::MAIL_CONSUMED_KEY.into(),
                }),
            )
            .await?;
        let mark: Value = decode_body(&reply, &reply.message.value)?.unwrap();
        assert_eq!(mark, json!({"mark":42, "incoming":from == CHILD}));
    }
    Ok(())
}

#[tokio::test]
async fn steer_notices_cut_multibyte_mail_and_name_the_channel_only_for_dm() -> Result<(), CallError>
{
    let team = Team::new(false, true);
    team.policy(team.root, allow()).await?;
    let text = "界".repeat(MAIL_PREVIEW_CHARS + 5);
    team.mail(CHILD, MailEndpoint::Channel(DM.into()), &text);
    team.mail(
        "harness",
        MailEndpoint::Handle(ROOT.into()),
        "harness notice",
    );
    team.scope(team.root)?;
    let notice = AgentChannelsService::prepare_unread_steer(&team.host.context(), team.root)
        .await?
        .unwrap()
        .notice
        .unwrap();
    assert!(notice.contains(&format!(
        "[mail from {CHILD} @{DM}] {}…",
        "界".repeat(MAIL_PREVIEW_CHARS)
    )));
    assert!(notice.contains("[mail from harness] harness notice"));
    assert!(!notice.contains(&text));
    Ok(())
}

#[tokio::test]
async fn steer_hook_is_silent_when_the_host_takes_no_notices() -> Result<(), CallError> {
    let team = Team::new(false, true);
    team.policy(team.root, allow()).await?;
    team.mail(CHILD, MailEndpoint::Channel(DM.into()), "only once");
    let before = team.host.events(team.root).len();
    let bundle = AgentChannels::new();
    let token = team.host.begin();
    let mut input = Packet::new(b::InterceptRequest {
        session: Some(team.root.to_string()),
        point: b::HookPoint::ToolExecuteAfter as i32,
        ..Default::default()
    });
    let reference = attach_json(&mut input, &json!({"output":"quiet tool"}))?;
    input.message.input = Some(b::intercept_request::Input::ToolAfter(b::ToolAfterInput {
        result: Some(w::ToolResult {
            outcome: Some(w::tool_result::Outcome::Output(reference)),
            ..Default::default()
        }),
        notices: false,
        staging_token: token,
        ..Default::default()
    }));
    let response =
        hook::Handler::intercept(&bundle, &team.host.scoped_context(token, 0, 0), input).await?;
    assert!(response.message.outcome.is_none());
    assert!(team.host.finish(token, true)?.is_empty());
    assert_eq!(team.host.events(team.root).len(), before);
    Ok(())
}

#[tokio::test]
async fn harness_notice_reaches_a_live_member_and_cannot_wake_an_archived_one()
-> Result<(), CallError> {
    let team = Team::new(true, true);
    team.host.script(
        bundle_storage::READ_CLAIM,
        Ok(Packet::new(h::ReadClaimResponse {
            lease: Some(h::ClaimLease::default()),
        })),
    )?;
    let mut mail = request(CHILD, "please stop");
    mail.harness = true;
    team.scope(team.root)?;
    let reply = send::send(&team.host.context(), team.root, mail.clone()).await?;
    assert_eq!(reply["recipients"], 1);
    assert_eq!(team.state().mail[0].from, "harness");
    team.push(ExtensionEvent::AgentArchived {
        session: team.root,
        handle: CHILD.into(),
        child: team.child,
    });
    team.scope(team.root)?;
    assert!(
        send::send(&team.host.context(), team.root, mail)
            .await
            .is_err()
    );
    assert_eq!(team.state().mail.len(), 1);
    Ok(())
}

async fn tool_call(
    team: &Team,
    session: SessionId,
    handle: u64,
    args: Value,
) -> Result<Value, CallError> {
    use hya_bus::tools::{Tool, ToolRequest};
    let mut packet = Packet::new(w::Empty {});
    let arguments = Some(attach_json(&mut packet, &args)?);
    let request = ToolRequest {
        message: b::ToolBatchItem {
            context: Some(b::ToolCallContext {
                session: session.to_string(),
                ..Default::default()
            }),
            call: Some(w::ToolInvocation {
                arguments,
                ..Default::default()
            }),
            ..Default::default()
        },
        attachments: &packet.attachments,
    };
    let result = crate::tools::MailTools
        .execute(&team.host.context(), handle, request)
        .await?;
    Ok(serde_json::from_slice(&result.bytes).unwrap())
}

#[tokio::test]
async fn send_default_routes_leader_to_group_and_child_to_parent() -> Result<(), CallError> {
    let team = Team::new(false, true);
    for (session, to, body) in [
        (team.root, format!("#{GROUP}"), "briefing"),
        (team.child, format!("#{DM}"), "result"),
    ] {
        team.scope(session)?;
        team.scope(session)?;
        let result = tool_call(&team, session, crate::tools::SEND, json!({"body":body})).await?;
        assert_eq!(result["metadata"]["to"], to);
    }
    let state = team.state();
    assert_eq!(state.mail[0].kind, MailKind::Announcement);
    assert_eq!(state.mail[1].kind, MailKind::Message);
    Ok(())
}

#[tokio::test]
async fn send_list_and_channel_uri_handler_round_trip() -> Result<(), CallError> {
    use hya_bus::dispatch::bundle::uri_handler::Handler;
    let team = Team::new(false, true);
    team.scope(team.child)?;
    let sent = tool_call(
        &team,
        team.child,
        crate::tools::SEND,
        json!({"channel":"^parent","body":"worker evidence"}),
    )
    .await?;
    assert_eq!(sent["metadata"]["recipients"], 2);
    team.scope(team.root)?;
    team.scope(team.root)?;
    let listed = tool_call(&team, team.root, crate::tools::LIST, json!({})).await?;
    assert!(listed["output"].as_str().unwrap().contains(DM));
    let handler = crate::uri::ChannelUriSchemaHandler;
    team.scope(team.root)?;
    let reply = handler
        .read(
            &team.host.context(),
            Packet::new(b::UriReadRequest {
                context: Some(b::UriContext {
                    session: Some(team.root.to_string()),
                    ..Default::default()
                }),
                uri: format!("channel://{DM}?last=1"),
                ..Default::default()
            }),
        )
        .await?;
    assert_eq!(reply.message.media_type, "text/plain");
    let text = &reply.attachment(&reply.message.body.unwrap())?.bytes;
    assert_eq!(
        std::str::from_utf8(text).unwrap(),
        format!("[{CHILD}] worker evidence")
    );
    assert_eq!(team.state().cursors[ROOT], 1);
    Ok(())
}

#[tokio::test]
async fn bundle_api_serves_read_only_channels_messages_inbox_and_team_status()
-> Result<(), CallError> {
    use hya_bus::dispatch::bundle::bundle_api::Handler;
    let team = Team::new(false, true);
    team.mail(CHILD, MailEndpoint::Channel(DM.into()), "check result");
    team.push(ExtensionEvent::AgentHeartbeat {
        session: team.root,
        handle: CHILD.into(),
        heartbeat_ms: 10,
    });
    let bundle = AgentChannels::new();
    for endpoint in [
        "channels.list",
        "channels.messages",
        "channels.inbox",
        "channels.team_status",
    ] {
        team.scope(team.root)?;
        if endpoint == "channels.list" {
            team.scope(team.root)?;
        }
        let reply = bundle
            .handle(
                &team.host.context(),
                Packet::new(b::HandleRequest {
                    session: Some(team.root.to_string()),
                    api: endpoint.into(),
                    path_params: std::collections::BTreeMap::from([("channel".into(), DM.into())]),
                    ..Default::default()
                }),
            )
            .await?;
        assert_eq!(reply.message.status, 200);
        let body: Value = decode_body(&reply, &reply.message.body)?.unwrap();
        match endpoint {
            "channels.list" => {
                let channels = body["channels"].as_array().unwrap();
                assert!(
                    channels
                        .iter()
                        .any(|row| row["id"] == DM && row["unread"] == 1)
                );
                assert_eq!(body["team"][0]["handle"], CHILD);
            }
            "channels.messages" => assert_eq!(body["messages"][0]["body"], "check result"),
            "channels.inbox" => assert_eq!(body["unread"][0]["body"], "check result"),
            _ => {
                assert_eq!(body["members"][0]["handle"], CHILD);
                assert!(body["members"][0]["last_active_seconds"].is_number());
            }
        }
    }
    assert!(!team.state().cursors.contains_key(ROOT));
    Ok(())
}

#[tokio::test]
async fn an_archived_member_cannot_steer_and_a_self_sent_message_is_silent() -> Result<(), CallError>
{
    let team = Team::new(false, true);
    team.mail(CHILD, MailEndpoint::Channel(DM.into()), "Outgoing");
    team.scope(team.child)?;
    let steer = AgentChannelsService::prepare_unread_steer(&team.host.context(), team.child)
        .await?
        .unwrap();
    assert!(steer.notice.is_none());
    assert!(!steer.consumed_incoming);
    team.push(ExtensionEvent::AgentArchived {
        session: team.root,
        handle: CHILD.into(),
        child: team.child,
    });
    team.scope(team.child)?;
    assert!(
        AgentChannelsService::prepare_unread_steer(&team.host.context(), team.child)
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn a_live_resident_claim_allows_private_mail() -> Result<(), CallError> {
    let team = Team::new(true, true);
    let reply = h::ReadClaimResponse {
        lease: Some(h::ClaimLease::default()),
    };
    team.host
        .script(bundle_storage::READ_CLAIM, Ok(Packet::new(reply)))?;
    let receipt = team.send(team.root, CHILD, "claimed").await?;
    assert_eq!(receipt["recipients"], 2);
    assert_eq!(team.state().mail[0].body, "claimed");
    Ok(())
}

#[tokio::test]
async fn send_still_delivers_after_the_service_stopped() -> Result<(), CallError> {
    let team = Team::new(false, true);
    let bundle = AgentChannels::new();
    let context = team.host.context();
    hya_bus::dispatch::bundle::service::Handler::stop(&bundle, &context, Packet::default()).await?;
    team.scope(team.root)?;
    let result = tool_call(
        &team,
        team.root,
        crate::tools::SEND,
        json!({"channel":DM,"body":"still ready"}),
    )
    .await?;
    assert_eq!(result["metadata"]["recipients"], 2);
    assert_eq!(team.state().mail[0].body, "still ready");
    Ok(())
}

use crate::{ChannelParticipant, ChannelRetention, ChannelScope, ChannelTemplateKind};
use hya_bus::bundle::Bundle;

fn restriction_catalog(identity: &str, templates: &[(&str, &str)]) -> Vec<Bundle> {
    vec![serde_json::from_value(json!({
        "format_version":5, "identity":{"id":identity, "version":"1.0.0", "publisher":"acme"},
        "digest":"fixture",
        "agents":[{"id":"reviewer","role":"subagent","model_policy":{},"resource_view":{},"can_spawn":[],"hook_refs":[]}],
        "tools":[], "skills":[], "mcp":[], "hooks":[], "schemas":[], "apis":[], "permission_modes":[],
        "extensions": templates.iter().map(|(id, template)| json!({
            "local_id":id, "stable_id":format!("bundle:{identity}/extension/{id}"),
            "content":format!("id: {id}\n{template}\n"), "source_path":format!("channels/{id}.yaml"),
            "digest":"fixture","aliases":[],
        })).collect::<Vec<_>>(),
    })).unwrap()]
}
/// The trusted first-party preset grants the defaults; an installed bundle
/// can only narrow them, for the agents or roles it names, and reusing the
/// preset's identity does not make its declaration trusted.
/// (`channel_policy_defaults_bundle_restrictions_and_trust_isolation`.)
#[test]
fn installed_channel_declarations_only_narrow_the_trusted_defaults() {
    let defaults = ChannelPolicy::from_bundles(&[]).unwrap();
    assert!(defaults.allows_unit(
        ChannelCapability::Send,
        "anything",
        ChannelParticipantRole::UnitLeader
    ));
    assert!(defaults.allows_parent_dm(
        ChannelCapability::Report,
        "anything",
        ChannelParticipantRole::Child
    ));

    let restricted = ChannelPolicy::from_bundles(&restriction_catalog(
        "acme/restrict",
        &[
            ("unit", "kind: unit\nparticipants: [{kind: agent, agent: reviewer}]\ncapabilities: [send]\nscope: unit\nretention: team_session"),
            ("dm", "kind: parent_dm\nparticipants: [{kind: role, role: child}]\ncapabilities: []\nscope: vertical\nretention: team_session"),
        ],
    ))
    .unwrap();
    assert!(restricted.allows_unit(
        ChannelCapability::Send,
        "reviewer",
        ChannelParticipantRole::DirectReports
    ));
    assert!(!restricted.allows_unit(
        ChannelCapability::Steer,
        "reviewer",
        ChannelParticipantRole::DirectReports
    ));
    assert!(restricted.allows_unit(
        ChannelCapability::Steer,
        "other",
        ChannelParticipantRole::DirectReports
    ));
    assert!(!restricted.allows_parent_dm(
        ChannelCapability::Report,
        "other",
        ChannelParticipantRole::Child
    ));
    assert!(restricted.allows_parent_dm(
        ChannelCapability::Report,
        "other",
        ChannelParticipantRole::Parent
    ));

    let spoofed = ChannelPolicy::from_bundles(&restriction_catalog(
        crate::policy::AGENT_CHANNELS_PRESET_ID,
        &[("dm", "kind: parent_dm\nparticipants: [{kind: role, role: child}]\ncapabilities: []\nscope: vertical\nretention: team_session")],
    ))
    .unwrap();
    assert!(!spoofed.allows_parent_dm(
        ChannelCapability::Report,
        "reviewer",
        ChannelParticipantRole::Child
    ));
}

/// A catalog bundle's templates get the checks preparation used to make:
/// participants and capabilities sorted, and an invalid template is refused.
/// A refused template closes its kind instead of being skipped (skipping
/// would widen what it narrows), and the policy still compiles, so turns are
/// still admitted.
#[test]
fn catalog_channel_templates_are_canonicalized_and_validated() {
    let catalog = restriction_catalog(
        "acme/ok",
        &[(
            "dm",
            "kind: parent_dm\nparticipants: [{kind: role, role: child}, {kind: role, role: parent}]\ncapabilities: [steer, send]\nscope: vertical\nretention: team_session",
        )],
    );
    let (templates, refused) = crate::template::bundle_templates(&catalog[0]);
    assert!(refused.is_empty(), "{refused:?}");
    assert_eq!(templates.len(), 1);
    assert_eq!(
        templates[0].participants,
        [
            ChannelParticipant::Role {
                role: ChannelParticipantRole::Parent
            },
            ChannelParticipant::Role {
                role: ChannelParticipantRole::Child
            },
        ]
    );
    assert_eq!(
        templates[0].capabilities,
        [ChannelCapability::Send, ChannelCapability::Steer]
    );
    assert_eq!(templates[0].scope, ChannelScope::Vertical);
    assert_eq!(templates[0].retention, ChannelRetention::TeamSession);

    let unit = |rest: &str| {
        format!(
            "kind: unit\nparticipants: [{{kind: role, role: unit_leader}}]\nscope: unit\nretention: team_session\n{rest}"
        )
    };
    let unit_send = |policy: &ChannelPolicy| {
        policy.allows_unit(
            ChannelCapability::Send,
            "reviewer",
            ChannelParticipantRole::UnitLeader,
        )
    };
    let dm_report = |policy: &ChannelPolicy| {
        policy.allows_parent_dm(
            ChannelCapability::Report,
            "reviewer",
            ChannelParticipantRole::Child,
        )
    };
    // Neither the kind nor the template parses: both kinds close.
    for source in [
        unit("").replace("kind: unit", "kind: broadcast"),
        "not: [a, template".to_string(),
    ] {
        let policy = ChannelPolicy::from_bundles(&restriction_catalog(
            "acme/bad",
            &[("bad", source.as_str())],
        ))
        .unwrap();
        assert!(!unit_send(&policy) && !dm_report(&policy), "{source}");
    }
    for templates in [
        vec![("one", unit("")), ("two", unit(""))],
        vec![("bad", unit("").replace("unit_leader", "parent"))],
        vec![("bad", unit("").replace("scope: unit", "scope: vertical"))],
        vec![("bad", unit("").replace("team_session", "forever"))],
        vec![("bad", unit("capabilities: [send, send]"))],
        vec![("bad", unit("surprise: true"))],
        vec![(
            "bad",
            unit("").replace("[{kind: role, role: unit_leader}]", "[]"),
        )],
        vec![(
            "bad",
            unit("").replace(
                "{kind: role, role: unit_leader}",
                "{kind: agent, agent: missing}",
            ),
        )],
        vec![("Bad", unit(""))],
    ] {
        let templates: Vec<(&str, &str)> = templates
            .iter()
            .map(|(id, template)| (*id, template.as_str()))
            .collect();
        let catalog = restriction_catalog("acme/bad", &templates);
        let (valid, refused) = crate::template::bundle_templates(&catalog[0]);
        assert!(valid.is_empty(), "{templates:?}");
        assert!(
            !refused.is_empty()
                && refused
                    .iter()
                    .all(|refused| refused.error.contains("acme/bad")
                        && refused.kind == Some(ChannelTemplateKind::Unit)),
            "{templates:?}: {refused:?}"
        );
        // Only the refused template's kind closes.
        let policy = ChannelPolicy::from_bundles(&catalog).unwrap();
        assert!(!unit_send(&policy) && dm_report(&policy), "{templates:?}");
    }

    // A template's id is its file name.
    let mut renamed = restriction_catalog("acme/renamed", &[("unit", &unit(""))]);
    renamed[0].extensions[0].content = format!("id: other\n{}", unit(""));
    let (valid, refused) = crate::template::bundle_templates(&renamed[0]);
    assert!(valid.is_empty());
    assert!(refused[0].error.contains("file name"), "{refused:?}");
}

/// The templates compiled in as this bundle's own are exactly the
/// `channels/*.yaml` assets its manifest declares.
#[test]
fn own_templates_are_the_manifests_channel_assets() {
    #[derive(serde::Deserialize)]
    struct Manifest {
        assets: Vec<Asset>,
    }
    #[derive(serde::Deserialize)]
    struct Asset {
        path: String,
    }
    let manifest: Manifest =
        serde_norway::from_str(include_str!("../../../../bundle.yaml")).unwrap();
    let mut declared: Vec<_> = manifest
        .assets
        .into_iter()
        .map(|asset| asset.path)
        .filter(|path| path.starts_with("channels/"))
        .collect();
    declared.sort();
    let mut own: Vec<_> = crate::template::OWN_TEMPLATES
        .iter()
        .map(|(path, _)| (*path).to_string())
        .collect();
    own.sort();
    assert_eq!(own, declared);
}

#[tokio::test]
async fn a_send_racing_an_archive_decides_again_and_revives_the_member() -> Result<(), CallError> {
    let team = Team::new(false, true);
    team.scope(team.root)?;
    team.host.script(
        session_store::APPEND_BATCH,
        Err(hya_bus::status::STATUS_ABORTED.into()),
    )?;
    team.push(ExtensionEvent::AgentArchived {
        session: team.root,
        handle: CHILD.into(),
        child: team.child,
    });
    team.snapshot()?;
    let sent = json!({"from":ROOT, "to":{"kind":"channel","id":DM}, "recipients":2});
    script_bus_api(
        &team.host,
        contract::MULTI_AGENT_BUNDLE_ID,
        200,
        json!({"revived":true,"sent":sent}),
    )?;
    assert_eq!(
        send::send(
            &team.host.context(),
            team.root,
            request(CHILD, "after archive")
        )
        .await?,
        sent
    );
    assert!(team.state().mail.is_empty());
    Ok(())
}

fn script_bus_api(
    host: &TestHost,
    provider: &str,
    status: u16,
    body: Value,
) -> Result<(), CallError> {
    let payload =
        serde_json::to_vec(&json!({ "status": status, "body": body })).map_err(|err| {
            hya_bundle_native_v3::error(hya_bus::status::STATUS_INTERNAL, err.to_string())
        })?;
    host.script(
        hya_bus::dispatch::host::capability_directory::INVOKE,
        Ok(Packet::new(h::InvokeCapabilityResponse {
            served_by: Some(h::CapabilityMatch {
                provider: provider.into(),
                spec: None,
            }),
            payload,
            prepared_events: Vec::new(),
        })),
    )
}

#[tokio::test]
async fn channel_history_does_not_publish_a_work_mark_for_unseen_mail() -> Result<(), CallError> {
    let team = Team::new(false, true);
    team.mail(CHILD, MailEndpoint::Channel(DM.into()), "first details");
    team.mail(CHILD, MailEndpoint::Channel(DM.into()), "second details");
    team.transient(json!(8))?;
    team.scope(team.root)?;
    let context = team.host.context();
    let result =
        AgentChannelsService::read_channel_history(&context, None, team.root, DM, Some(1)).await?;
    assert_eq!(result.messages, [(CHILD.into(), "second details".into())]);
    assert_eq!(team.state().cursors[ROOT], 2);
    let reply = context
        .host()
        .call(
            bundle_storage::GET_TRANSIENT_STATE,
            Packet::new(h::TransientStateKey {
                bundle: AGENT_CHANNELS_BUNDLE_ID.into(),
                session: team.root.to_string(),
                key: contract::MAIL_CONSUMED_KEY.into(),
            }),
        )
        .await?;
    assert!(reply.message.value.is_none());
    Ok(())
}

#[tokio::test]
async fn send_tool_accepts_channel_id_hash_and_peer_forms() -> Result<(), CallError> {
    let team = Team::new(false, true);
    for address in [
        DM.to_owned(),
        format!("#{DM}"),
        CHILD.into(),
        "scout-1".into(),
    ] {
        team.scope(team.root)?;
        let result = tool_call(
            &team,
            team.root,
            crate::tools::SEND,
            json!({"channel":address,"body":"direct mail"}),
        )
        .await?;
        assert_eq!(result["metadata"]["to"], format!("#{DM}"));
    }
    let state = team.state();
    assert_eq!(state.channels[DM].log, [0, 1, 2, 3]);
    assert_eq!(state.channels.len(), 2);
    Ok(())
}

#[tokio::test]
async fn clearing_the_policy_removes_the_post_commit_ack_and_keeps_durable_mail()
-> Result<(), CallError> {
    let team = Team::new(false, true);
    team.policy(team.root, allow()).await?;
    let context = team.host.context();
    crate::team_contract::mail_consumed(&context, team.root, 2, true).await;
    team.mail(CHILD, MailEndpoint::Channel(DM.into()), "durable");
    crate::team_contract::clear_policy(&context, team.root).await;
    for key in [contract::CHANNEL_POLICY_KEY, contract::MAIL_CONSUMED_KEY] {
        let reply = context
            .host()
            .call(
                bundle_storage::GET_TRANSIENT_STATE,
                Packet::new(h::TransientStateKey {
                    bundle: AGENT_CHANNELS_BUNDLE_ID.into(),
                    session: team.root.to_string(),
                    key: key.into(),
                }),
            )
            .await?;
        assert!(reply.message.value.is_none());
    }
    assert_eq!(team.state().mail[0].body, "durable");
    Ok(())
}
