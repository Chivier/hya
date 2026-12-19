//! Staged unread-mail delivery and its post-commit watermark notification.

use std::collections::HashMap;
use std::sync::Mutex;

use hya_bus::conversion::{decode_body, json as attach_json};
use hya_bus::dispatch::{bundle::commit_observer, host::session_store};
use hya_bus::status::STATUS_INTERNAL;
use hya_bus::wire::{self as w, bundle as b, host as h};
use hya_bus::{AttachmentData, CallContext, CallError, Event, Packet, SessionId};
use serde_json::{Value, json};

use crate::service::AgentChannelsService;

pub(crate) const COMMIT: u64 = 7;

struct Consumed {
    session: SessionId,
    mark: u64,
    incoming: bool,
}

/// Acknowledgements pending a host commit receipt.
#[derive(Default)]
pub struct UnreadMailSteerHook {
    // A failed transaction emits no receipt. Session teardown clears these entries.
    pending: Mutex<HashMap<u64, Consumed>>,
}

impl UnreadMailSteerHook {
    pub(crate) async fn after(
        &self,
        host: &CallContext<'_>,
        session: SessionId,
        request: &Packet<b::InterceptRequest, AttachmentData>,
        input: &b::ToolAfterInput,
    ) -> Result<Packet<b::InterceptResponse, AttachmentData>, CallError> {
        use w::tool_result::Outcome;
        let Some(result) = input.result.as_ref().filter(|_| input.notices) else {
            return Ok(Packet::default());
        };
        let Some(Outcome::Output(reference)) = result.outcome else {
            return Ok(Packet::default());
        };
        let Some(prepared) = AgentChannelsService::prepare_unread_steer(host, session).await?
        else {
            return Ok(Packet::default());
        };
        let Event::Extension {
            session: root,
            bundle,
            kind,
            payload,
        } = prepared.ack
        else {
            return Err(STATUS_INTERNAL.into());
        };
        let staging_token = input.staging_token;
        let mut stage = Packet::new(h::StageExtensionEventRequest {
            staging_token,
            target_session: root.to_string(),
            bundle,
            kind,
            payload: None,
            receipt_id: Some(COMMIT),
        });
        stage.message.payload = Some(attach_json(&mut stage, &payload)?);
        let mut reply = Packet::default();
        if let Some(notice) = prepared.notice {
            let mut output =
                decode_body::<_, Value>(request, &Some(reference))?.ok_or(STATUS_INTERNAL)?;
            append_steer_notice(&mut output, &notice);
            let reference = attach_json(&mut reply, &output)?;
            reply.message = b::InterceptResponse {
                outcome: Some(b::intercept_response::Outcome::ToolAfter(w::ToolResult {
                    outcome: Some(Outcome::Output(reference)),
                    ..result.clone()
                })),
                ..Default::default()
            };
        }
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                staging_token,
                Consumed {
                    session,
                    mark: prepared.mark,
                    incoming: prepared.consumed_incoming,
                },
            );
        if let Err(err) = host
            .host()
            .call(session_store::STAGE_EXTENSION_EVENT, stage)
            .await
        {
            self.take(staging_token);
            return Err(err);
        }
        Ok(reply)
    }

    fn take(&self, token: u64) -> Option<Consumed> {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&token)
    }

    pub(crate) fn clear(&self, session: SessionId) {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|_, consumed| consumed.session != session);
    }
}

impl commit_observer::Handler<CallContext<'_>, AttachmentData> for UnreadMailSteerHook {
    async fn committed(
        &self,
        host: &CallContext<'_>,
        request: Packet<b::CommitNotice, AttachmentData>,
    ) -> Result<Packet<w::Empty, AttachmentData>, CallError> {
        if let Some(consumed) = self.take(request.message.staging_token) {
            crate::team_contract::mail_consumed(
                host,
                consumed.session,
                consumed.mark,
                consumed.incoming,
            )
            .await;
        }
        Ok(Packet::default())
    }
}

/// Splice a steer notice into a tool result's model-facing text.
pub fn append_steer_notice(output: &mut Value, notice: &str) {
    let Value::Object(object) = output else {
        *output = json!({
            "result": std::mem::take(output),
            "steer": notice.trim_start(),
        });
        return;
    };
    let (key, updated) = match (object.get("output"), object.get("steer")) {
        (Some(Value::String(text)), _) => ("output", format!("{text}{notice}")),
        (_, Some(Value::String(text))) => ("steer", format!("{text}{notice}")),
        _ => ("steer", notice.trim_start().to_string()),
    };
    object.insert(key.to_string(), Value::String(updated));
}
