//! Read the session transcript into reviewer rows.

use hya_auto_review_core::{Role, TranscriptRow};
use hya_bus::dispatch::host::session_store;
use hya_bus::status::STATUS_INTERNAL;
use hya_bus::wire::{self as w, host as h};
use hya_bus::{AttachmentData, CallContext, CallError, Packet, SessionId};

/// Characters kept from one tool input or output before the prompt budget
/// applies; keeps the page decode cheap for long outputs.
const TOOL_EXCERPT: usize = 600;

/// The turn key (id of the latest user message) and the transcript rows.
pub async fn read(
    cx: &CallContext<'_>,
    session: SessionId,
) -> Result<(String, Vec<TranscriptRow>), CallError> {
    use w::message_part::Content;
    let mut rows = Vec::new();
    let mut turn_key = String::new();
    let mut cursor = Vec::new();
    loop {
        let reply = cx
            .host()
            .call(
                session_store::READ_PROJECTION,
                Packet::new(h::ReadProjectionRequest {
                    session: session.to_string(),
                    field_mask: Some(w::FieldMask {
                        paths: vec![
                            "messages.text".into(),
                            "messages.tools".into(),
                            "messages.tool_bodies".into(),
                        ],
                    }),
                    page: Some(w::Page { cursor, limit: 64 }),
                    ..Default::default()
                }),
            )
            .await?;
        let view = reply.message.projection.as_ref().ok_or(STATUS_INTERNAL)?;
        for projected in &view.messages {
            let decoded;
            let message = match (&projected.message, &projected.message_body) {
                (Some(message), _) => message,
                (_, Some(body)) => {
                    decoded = hya_bus_transport::decode_message::<w::Message>(
                        &reply.attachment(body)?.bytes,
                        cx.encoding() as u32,
                    )?;
                    &decoded
                }
                _ => continue,
            };
            let role = match message.role() {
                w::MessageRole::User => Role::User,
                w::MessageRole::Assistant => Role::Assistant,
                _ => continue,
            };
            if role == Role::User {
                turn_key = message.message_id.clone();
            }
            let mut text = String::new();
            for part in &message.parts {
                match &part.content {
                    Some(Content::Text(t)) => text.push_str(t),
                    Some(Content::TextBody(reference)) => {
                        text.push_str(&String::from_utf8_lossy(
                            &reply.attachment(reference)?.bytes,
                        ));
                    }
                    Some(Content::Tool(tool)) => {
                        if !text.trim().is_empty() {
                            rows.push(TranscriptRow {
                                role,
                                text: std::mem::take(&mut text),
                                tool: None,
                            });
                        }
                        rows.push(tool_row(&reply, tool));
                    }
                    _ => {}
                }
            }
            if !text.trim().is_empty() {
                rows.push(TranscriptRow {
                    role,
                    text,
                    tool: None,
                });
            }
        }
        cursor = view.next_cursor.clone();
        if cursor.is_empty() {
            return Ok((turn_key, rows));
        }
    }
}

fn tool_row(
    reply: &Packet<h::ReadProjectionResponse, AttachmentData>,
    tool: &w::ToolPart,
) -> TranscriptRow {
    let body = |reference: &Option<w::AttachmentRef>| {
        reference
            .as_ref()
            .and_then(|r| reply.attachment(r).ok())
            .map(|a| excerpt(&String::from_utf8_lossy(&a.bytes)))
            .unwrap_or_default()
    };
    let state = tool.state.clone().unwrap_or_default();
    let mut text = format!("call {} {}", tool.name, body(&state.input));
    let output = body(&state.output);
    if !output.is_empty() {
        text.push_str(&format!("\n→ {output}"));
    }
    if let Some(error) = &state.error_message {
        text.push_str(&format!("\n→ error: {}", excerpt(error)));
    }
    TranscriptRow {
        role: Role::Tool,
        text,
        tool: Some(tool.name.clone()),
    }
}

fn excerpt(text: &str) -> String {
    if text.chars().count() <= TOOL_EXCERPT {
        return text.to_owned();
    }
    let head: String = text.chars().take(TOOL_EXCERPT).collect();
    format!("{head}<truncated />")
}
