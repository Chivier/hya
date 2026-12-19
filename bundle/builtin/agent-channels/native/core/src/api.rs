//! Session-scoped mailbox and team inspection routes.

use hya_bus::status::STATUS_INVALID_ARGUMENT;
use hya_bus::wire::{self as w, bundle as b};
use hya_bus::{CallContext, CallError};
use serde_json::{Value, json};

use crate::mail::ChannelKind;
use crate::service::AgentChannelsService;

pub(crate) struct NativeBundleApiReply {
    pub(crate) status: u32,
    pub(crate) body: Value,
}

pub(crate) fn endpoints() -> Vec<b::Endpoint> {
    vec![
            b::Endpoint {
                id: "channels.list".to_string(),
                method: w::HttpMethod::Get as i32,
                scope: b::ApiScope::Session as i32,
                path: "/channels".to_string(),
                description: "List channels visible to the session with unread counts and direct-child team status".to_string(),
            },
            b::Endpoint {
                id: "channels.messages".to_string(),
                method: w::HttpMethod::Get as i32,
                scope: b::ApiScope::Session as i32,
                path: "/channels/{channel}/messages".to_string(),
                description: "Read recent messages on a channel without consuming the session's unread cursor".to_string(),
            },
            b::Endpoint {
                id: "channels.inbox".to_string(),
                method: w::HttpMethod::Get as i32,
                scope: b::ApiScope::Session as i32,
                path: "/inbox".to_string(),
                description: "Inspect the session's unread inbox summary without advancing the cursor".to_string(),
            },
            b::Endpoint {
                id: "channels.team_status".to_string(),
                method: w::HttpMethod::Get as i32,
                scope: b::ApiScope::Session as i32,
                path: "/team-status".to_string(),
                description: "List direct-child member liveness and heartbeat freshness".to_string(),
            },
        ]
}

pub(crate) async fn read(
    runtime: &CallContext<'_>,
    request: &b::HandleRequest,
) -> Result<NativeBundleApiReply, CallError> {
    let Some(session) = request.session.as_deref() else {
        return Ok(NativeBundleApiReply {
            status: 400,
            body: json!({ "error": "session id is required for hya/agent-channels endpoints" }),
        });
    };
    let session = crate::rpc::parse_session(session)?;

    match request.api.as_str() {
        "channels.list" => {
            let channels = match AgentChannelsService::list_channels(runtime, session).await {
                Ok(rows) => rows,
                Err(err) if err.code == STATUS_INVALID_ARGUMENT => {
                    return Ok(NativeBundleApiReply {
                        status: 404,
                        body: json!({ "error": err.message }),
                    });
                }
                Err(err) => return Err(err),
            };
            let team = AgentChannelsService::team_status(runtime, session).await?;
            Ok(NativeBundleApiReply {
                status: 200,
                body: json!({
                    "channels": channels.iter().map(|row| json!({
                        "id": row.id,
                        "kind": if row.kind == ChannelKind::Group { "group" } else { "dm" },
                        "can_speak": row.can_speak,
                        "peer": row.peer,
                        "unread": row.unread,
                    })).collect::<Vec<_>>(),
                    "team": team.iter().map(|row| json!({
                        "handle": row.handle,
                        "status": row.status,
                        "last_active_seconds": row.last_active_seconds,
                    })).collect::<Vec<_>>(),
                }),
            })
        }
        "channels.messages" => {
            let Some(channel) = request.path_params.get("channel") else {
                return Ok(NativeBundleApiReply {
                    status: 400,
                    body: json!({ "error": "missing path parameter `channel`" }),
                });
            };
            let last = request
                .query
                .get("last")
                .and_then(|value| value.parse::<usize>().ok());
            let read =
                match AgentChannelsService::peek_channel_history(runtime, session, channel, last)
                    .await
                {
                    Ok(read) => read,
                    Err(err) if err.code == STATUS_INVALID_ARGUMENT => {
                        return Ok(NativeBundleApiReply {
                            status: 404,
                            body: json!({ "error": err.message }),
                        });
                    }
                    Err(err) => return Err(err),
                };
            Ok(NativeBundleApiReply {
                status: 200,
                body: json!({
                    "channel": read.channel,
                    "count": read.messages.len(),
                    "unread_remaining": read.unread_remaining,
                    "warning": read.warning,
                    "messages": read.messages.iter().map(|(from, body)| json!({
                        "from": from,
                        "body": body,
                    })).collect::<Vec<_>>(),
                }),
            })
        }
        "channels.inbox" => {
            let summary = match AgentChannelsService::inbox_summary(runtime, session).await {
                Ok(summary) => summary,
                Err(err) if err.code == STATUS_INVALID_ARGUMENT => {
                    return Ok(NativeBundleApiReply {
                        status: 404,
                        body: json!({ "error": err.message }),
                    });
                }
                Err(err) => return Err(err),
            };
            Ok(NativeBundleApiReply {
                status: 200,
                body: json!({
                    "handle": summary.handle,
                    "cursor": summary.cursor,
                    "total": summary.total,
                    "unread": summary.unread.iter().map(|mail| json!({
                        "from": mail.from,
                        "channel": mail.channel,
                        "body": mail.body,
                    })).collect::<Vec<_>>(),
                }),
            })
        }
        "channels.team_status" => {
            let members = match AgentChannelsService::team_status(runtime, session).await {
                Ok(rows) => rows,
                Err(err) if err.code == STATUS_INVALID_ARGUMENT => {
                    return Ok(NativeBundleApiReply {
                        status: 404,
                        body: json!({ "error": err.message }),
                    });
                }
                Err(err) => return Err(err),
            };
            Ok(NativeBundleApiReply {
                status: 200,
                body: json!({
                    "members": members.iter().map(|row| json!({
                        "handle": row.handle,
                        "status": row.status,
                        "last_active_seconds": row.last_active_seconds,
                    })).collect::<Vec<_>>(),
                }),
            })
        }
        other => Ok(NativeBundleApiReply {
            status: 404,
            body: json!({ "error": format!("unknown hya/agent-channels endpoint `{other}`") }),
        }),
    }
}
