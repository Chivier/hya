//! Model-facing tools exported by `hya/agent-channels`:
//! `send` and `list_channel` (`report` and `wait` belong to `hya/multi-agent`).

use hya_bundle_native_v3::{arguments, error, output};
use hya_bus::status::STATUS_INVALID_ARGUMENT;
use hya_bus::tools::{Tool, ToolOutput, ToolRequest};
use hya_bus::wire::bundle as b;
use hya_bus::{AttachmentData, CallContext, CallError, Packet, SessionId};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::mail::{ChannelKind, MailEndpoint, MailKind};
use crate::service::AgentChannelsService;

pub(crate) const SEND: u64 = 1;
pub(crate) const LIST: u64 = 2;

pub(crate) struct MailTools;

impl Tool for MailTools {
    async fn effects(
        &self,
        request: Packet<b::EffectsRequest, AttachmentData>,
    ) -> Result<b::EffectsResponse, CallError> {
        let effect_class = if request.message.handle == SEND {
            b::EffectClass::SessionControl
        } else {
            b::EffectClass::ReadOnly
        };
        Ok(b::EffectsResponse {
            footprints: vec![
                b::EffectFootprint {
                    effect_class: effect_class as i32,
                    ..Default::default()
                };
                request.message.arguments.len()
            ],
        })
    }

    async fn execute(
        &self,
        host: &CallContext<'_>,
        handle: u64,
        request: ToolRequest<'_>,
    ) -> Result<ToolOutput, CallError> {
        let session = crate::rpc::parse_session(
            &request
                .message
                .context
                .as_ref()
                .ok_or(STATUS_INVALID_ARGUMENT)?
                .session,
        )?;
        let result = match handle {
            SEND => send(host, session, arguments(&request)?).await?,
            LIST => list(host, session).await?,
            _ => return Err(STATUS_INVALID_ARGUMENT.into()),
        };
        output(result)
    }
}

#[derive(Deserialize)]
struct SendInput {
    #[serde(default)]
    channel: String,
    body: String,
}

fn send_endpoint(raw: &str) -> Option<MailEndpoint> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if raw == "^parent" || raw == "^" {
        return Some(MailEndpoint::Handle("^parent".to_string()));
    }
    if let Some(channel) = raw.strip_prefix('#') {
        return Some(MailEndpoint::Channel(channel.to_string()));
    }
    if raw.starts_with("DM-") || raw.starts_with("announce-") {
        return Some(MailEndpoint::Channel(raw.to_string()));
    }
    Some(MailEndpoint::Handle(raw.to_string()))
}

#[derive(Deserialize)]
struct Receipt {
    from: String,
    to: MailEndpoint,
    recipients: usize,
}

/// The default channel: the unit group `session` leads (an announcement),
/// else its parent.
async fn default_endpoint(
    runtime: &CallContext<'_>,
    session: SessionId,
) -> Result<(MailEndpoint, MailKind), CallError> {
    let (_root, from, team) = AgentChannelsService::resolve_team_handle(runtime, session).await?;
    let group = team
        .channels
        .iter()
        .find(|(_, channel)| {
            channel.kind == ChannelKind::Group && channel.unit.as_deref() == Some(from.as_str())
        })
        .map(|(id, _)| id.clone());
    if let Some(group) = group {
        return Ok((MailEndpoint::Channel(group), MailKind::Announcement));
    }
    match crate::model::scope::parent_path(&from) {
        Some(parent) => Ok((MailEndpoint::Handle(parent.to_string()), MailKind::Message)),
        None => Err(hya_bundle_native_v3::error(hya_bus::status::STATUS_INVALID_ARGUMENT,
            "no default channel: you neither lead a unit nor report to one; address a channel explicitly with `#channel` or a peer handle"
                .to_string(),
        )),
    }
}

fn send_address(endpoint: &MailEndpoint) -> String {
    match endpoint {
        MailEndpoint::Handle(handle) => handle.clone(),
        MailEndpoint::Channel(channel) => format!("#{channel}"),
    }
}

async fn send(
    runtime: &CallContext<'_>,
    session: SessionId,
    input: Value,
) -> Result<Value, CallError> {
    let input: SendInput =
        serde_json::from_value(input).map_err(|e| error(STATUS_INVALID_ARGUMENT, e.to_string()))?;
    if input.body.trim().is_empty() {
        return Err(error(STATUS_INVALID_ARGUMENT, "message body is empty"));
    }
    let (to, kind) = match send_endpoint(&input.channel) {
        Some(endpoint) => (endpoint, MailKind::Message),
        None => default_endpoint(runtime, session).await?,
    };
    let reply = crate::send::send(
        runtime,
        session,
        crate::send::SendRequest {
            to: send_address(&to),
            kind,
            body: input.body,
            user_steer: false,
            harness: false,
        },
    )
    .await?;
    let receipt: Receipt = serde_json::from_value(reply).map_err(|err| {
        error(
            hya_bus::status::STATUS_INTERNAL,
            format!("send receipt: {err}"),
        )
    })?;
    let address = send_address(&receipt.to);
    Ok(json!({
        "title": format!("Sent to {address}"),
        "output": format!(
            "Delivered from {} to {} ({} recipient{}).",
            receipt.from,
            address,
            receipt.recipients,
            if receipt.recipients == 1 { "" } else { "s" }
        ),
        "metadata": {
            "from": receipt.from,
            "to": address,
            "recipients": receipt.recipients,
        },
    }))
}
async fn list(runtime: &CallContext<'_>, session: SessionId) -> Result<Value, CallError> {
    let rows = AgentChannelsService::list_channels(runtime, session).await?;
    let team = AgentChannelsService::team_status(runtime, session).await?;
    let rendered: Vec<String> = rows
        .iter()
        .map(|row| {
            let kind = if row.kind == ChannelKind::Group {
                "group"
            } else {
                "dm"
            };
            match &row.peer {
                Some(peer) => format!(
                    "  #{} · {kind} · peer {peer} · {} unread",
                    row.id, row.unread
                ),
                None => format!(
                    "  #{} · {kind} · {} · {} unread",
                    row.id,
                    if row.can_speak {
                        "you can post"
                    } else {
                        "listen only"
                    },
                    row.unread
                ),
            }
        })
        .collect();
    let team_lines: Vec<String> = team
        .iter()
        .map(|row| {
            let freshness = match row.last_active_seconds {
                Some(seconds) => format!("last active {seconds}s ago (heartbeat)"),
                None => "no heartbeat yet".to_string(),
            };
            format!(
                "  {} · {} · {freshness}",
                crate::model::scope::leaf(&row.handle),
                row.status
            )
        })
        .collect();
    let mut lines = rendered;
    if team_lines.is_empty() {
        if lines.is_empty() {
            lines.push("You have no channels yet.".to_string());
        }
    } else {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        lines.extend(team_lines);
    }
    let output = lines.join("\n");
    let mut result = json!({
        "title": format!("{} channel(s)", rows.len()),
        "output": output,
        "channels": rows.iter().map(|row| json!({
            "id": row.id,
            "kind": if row.kind == ChannelKind::Group { "group" } else { "dm" },
            "can_speak": row.can_speak,
            "peer": row.peer,
            "unread": row.unread,
        })).collect::<Vec<_>>(),
    });
    if !team.is_empty() {
        result["team"] = Value::Array(
            team.iter()
                .map(|row| {
                    json!({
                        "handle": row.handle,
                        "status": row.status,
                        "lastActiveSeconds": row.last_active_seconds,
                    })
                })
                .collect(),
        );
    }
    Ok(result)
}
