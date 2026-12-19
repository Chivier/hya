//! Session-scoped reads of mail history through the channel URI schema.

use crate::service::AgentChannelsService;
use hya_bus::conversion::json as attach_json;
use hya_bus::dispatch::bundle::uri_handler;
use hya_bus::status::STATUS_INVALID_ARGUMENT;
use hya_bus::wire::bundle as b;
use hya_bus::{AttachmentData, CallContext, CallError, Packet};
use hya_bus_transport::media::MEDIA_TEXT;
use serde_json::json;

/// Parse `channel://<id>[?last=N]` into `(channel_id, Option<last>)`.
///
/// # Errors
/// Returns [`CallError`] if the URI does not carry the `channel://`
/// scheme prefix or has an empty channel id.
pub fn parse_channel_uri(uri: &str) -> Result<(String, Option<usize>), CallError> {
    let rest = uri.strip_prefix("channel://").ok_or_else(|| {
        hya_bundle_native_v3::error(
            hya_bus::status::STATUS_INVALID_ARGUMENT,
            format!("invalid channel URI `{uri}`"),
        )
    })?;
    let (id, query) = match rest.split_once('?') {
        Some((id, query)) => (id, Some(query)),
        None => (rest, None),
    };
    let last = query.and_then(|text| {
        text.split('&')
            .find_map(|pair| pair.strip_prefix("last="))
            .and_then(|v| v.parse::<usize>().ok())
    });
    let id = id.trim().to_string();
    if id.is_empty() {
        return Err(hya_bundle_native_v3::error(
            hya_bus::status::STATUS_INVALID_ARGUMENT,
            "channel:// URI requires a non-empty channel id".to_string(),
        ));
    }
    Ok((id, last))
}

/// Reads channel mail and acknowledges its cursor.
pub struct ChannelUriSchemaHandler;

impl uri_handler::Handler<CallContext<'_>, AttachmentData> for ChannelUriSchemaHandler {
    async fn read(
        &self,
        runtime: &CallContext<'_>,
        request: Packet<b::UriReadRequest, AttachmentData>,
    ) -> Result<Packet<b::UriReadResponse, AttachmentData>, CallError> {
        let (channel, last) = parse_channel_uri(&request.message.uri)?;
        let ctx = request.message.context.ok_or(STATUS_INVALID_ARGUMENT)?;
        let session =
            crate::rpc::parse_session(ctx.session.as_deref().ok_or(STATUS_INVALID_ARGUMENT)?)?;
        let read =
            AgentChannelsService::read_channel_history(runtime, ctx.fence, session, &channel, last)
                .await?;
        let count = read.messages.len();
        let rendered: Vec<String> = read
            .messages
            .iter()
            .map(|(from, body)| format!("[{from}] {body}"))
            .collect();
        let body = if rendered.is_empty() {
            format!("#{} has no messages yet.", read.channel)
        } else {
            rendered.join("\n")
        };
        let output = match read.warning.as_deref() {
            Some(warning) => format!("[warning] {warning}\n{body}"),
            None => body,
        };
        let tail = if read.unread_remaining > 0 {
            format!(
                "\n\n{} unread message(s) remain in your inbox — run `list_channel` \
                 for per-channel counts.",
                read.unread_remaining
            )
        } else {
            String::new()
        };
        let mut reply = Packet::new(b::UriReadResponse {
            media_type: "text/plain".into(),
            ..Default::default()
        });
        reply.message.body = Some(reply.attach(AttachmentData {
            media: MEDIA_TEXT,
            bytes: format!("{output}{tail}").into_bytes(),
        })?);
        reply.message.metadata = Some(attach_json(
            &mut reply,
            &json!({
                "type": "channel",
                "channel": read.channel,
                "count": count,
                "unreadRemaining": read.unread_remaining,
                "warning": read.warning,
            }),
        )?);
        Ok(reply)
    }
}
