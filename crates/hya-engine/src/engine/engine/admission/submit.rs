use super::super::admission::{AdmittedTurn, text_message_events};
use super::super::steering::*;
use super::super::{SessionEngine, locks::lock};
use crate::core_kernel::CoreError;
use crate::engine::attachments::PromptAttachment;
use crate::engine::attachments::{blob_hash, file_entry, validate_prompt_attachments};
use hya_domain::domain::{Event, MessageId, SessionId};
use hya_domain::domain::{PartId, Projection, Role};
use serde_json::json;
use std::sync::Arc;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
impl Delivery {
    pub(in crate::engine::engine) fn events(
        &self,
        session: SessionId,
        turn: MessageId,
        assistant: Option<MessageId>,
        events: &mut Vec<Event>,
    ) -> Vec<(String, Vec<u8>)> {
        let mut blobs = Vec::new();
        for input in &self.inputs {
            let message = input.message;
            // The prompt that opens its own turn is keyed, not steered.
            events.push(if message == turn {
                event(
                    session,
                    "opened",
                    json!({
                        "turnId":turn.to_string(), "clientMessageId":input.client,
                        "digest":input.digest
                    }),
                )
            } else {
                event(
                    session,
                    "applied",
                    json!({
                        "turnId":turn.to_string(), "messageId":message.to_string(),
                        "assistantId":assistant.map(|a| a.to_string()), "clientMessageId":input.client,
                        "digest":input.digest
                    }),
                )
            });
            let files = input
                .attachments
                .iter()
                .map(|a| {
                    let hash = blob_hash(&a.data);
                    let file = file_entry(PartId::new(), a, &hash);
                    blobs.push((hash, a.data.clone()));
                    file
                })
                .collect::<Vec<_>>();
            events.extend(text_message_events(
                session,
                message,
                Role::User,
                input.text.clone(),
                (!files.is_empty()).then_some(files),
            ));
        }
        if !self.notices.is_empty() {
            let (notice_id, mut text) = (MessageId::new(), String::from("[Execution updates]\n"));
            for (id, notice) in &self.notices {
                events.push(event(session, "delivered", json!({
                        "turnId": turn.to_string(), "assistantId":assistant.map(|a| a.to_string()),
                        "noticeId": notice_id.to_string(), "executionId":id
                })));
                text.push_str(notice);
                text.push('\n');
            }
            events.extend(text_message_events(
                session,
                notice_id,
                Role::System,
                text,
                None,
            ));
        }
        blobs
    }
}
/// The `applied` (steer) or `opened` (keyed prompt) record holding `client`.
fn keyed<'a>(proj: &'a Projection, client: &str) -> Option<&'a serde_json::Value> {
    proj.extensions.get(BUNDLE)?.as_array()?.iter().find(|e| {
        (e["kind"] == "applied" || e["kind"] == "opened")
            && e["payload"]["clientMessageId"] == client
    })
}
fn recorded(proj: &Projection, turn: MessageId, client: &str, digest: &str) -> Option<Receipt> {
    let record = keyed(proj, client)?;
    let data = &record["payload"];
    if data["turnId"] != turn.to_string() || data["digest"] != digest {
        return Some(Err(CoreError::Invalid(
            "clientMessageId already identifies another input".into(),
        )));
    }
    let message = if record["kind"] == "opened" {
        turn
    } else {
        data["messageId"].as_str()?.parse().ok()?
    };
    Some(Ok(SteerOutcome::Injected { turn, message }))
}

fn input_digest(text: &str, attachments: &mut [PromptAttachment]) -> Result<String, CoreError> {
    validate_prompt_attachments(attachments).map_err(|e| CoreError::Invalid(e.to_string()))?;
    Ok(blob_hash(
        json!([
            text,
            attachments
                .iter()
                .map(|a| { json!([a.name, a.mime, a.path, blob_hash(&a.data)]) })
                .collect::<Vec<_>>()
        ])
        .to_string()
        .as_bytes(),
    ))
}

impl SessionEngine {
    /// Admit a prompt turn as the steering input `client_message_id`, so a
    /// retried steer with that key replays this turn instead of injecting it.
    /// Publish the key with the prompt ([`Self::admit_prompt_turn`]) so a
    /// steer with it is refused while this admission runs.
    pub async fn admit_user_prompt_with_key(
        &self,
        s: SessionId,
        message: MessageId,
        text: String,
        mut attachments: Vec<PromptAttachment>,
        client_message_id: String,
    ) -> Result<MessageId, CoreError> {
        self.ensure_external_turn_allowed(s).await?;
        let digest = input_digest(&text, &mut attachments)?;
        let taken =
            || CoreError::Invalid("clientMessageId already identifies another input".into());
        // A key the session recorded fails before the hooks see the prompt.
        if keyed(&*self.read_projection_shared(s).await?, &client_message_id).is_some() {
            return Err(taken());
        }
        let (binding, agent) = self.admission_binding(s).await?;
        let text = self.user_text_after_hooks(&binding, &agent, s, text).await;
        // One key, one record: check the records and the steers queued in
        // this turn under the inbox writer that orders their commits.
        let inbox = lock(&self.turn_gate.state)
            .active
            .get(&s)
            .and_then(|t| t.steering.clone());
        let _writer = match &inbox {
            Some(inbox) => Some(inbox.writer.lock().await),
            None => None,
        };
        let queued = inbox.as_ref().is_some_and(|i| {
            let state = lock(&i.state);
            state
                .inputs
                .iter()
                .any(|i| i.client.as_ref() == Some(&client_message_id))
        });
        if queued || keyed(&*self.read_projection_shared(s).await?, &client_message_id).is_some() {
            return Err(taken());
        }
        let batch = Delivery {
            inputs: vec![Input {
                message,
                client: Some(client_message_id),
                digest,
                text,
                attachments,
                replies: Vec::new(),
            }],
            notices: Vec::new(),
        };
        let mut events = Vec::new();
        let blobs = batch.events(s, message, None, &mut events);
        let envs = if blobs.is_empty() {
            self.commit_events(None, s, events).await?
        } else {
            self.store
                .append_events_with_blobs(s, &blobs, events)
                .await?
        };
        self.emit_committed(envs).await;
        Ok(message)
    }

    /// Only the owner of a still-open follow completion calls this after its
    /// previous engine lease has settled. Never replace a competing turn:
    /// while another turn holds the session this writes nothing and returns
    /// `NotSteerable`.
    pub async fn resume_turn_steering(
        &self,
        s: SessionId,
        turn: MessageId,
        text: String,
        mut attachments: Vec<PromptAttachment>,
        client_message_id: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<(SteerOutcome, Option<AdmittedTurn>), CoreError> {
        self.ensure_external_turn_allowed(s).await?;
        let digest = input_digest(&text, &mut attachments)?;
        let mut outcome = SteerOutcome::NoActiveTurn;
        let claim = self
            .admit_prompt_turn::<CoreError>(
                s,
                crate::tool::host_runtime::TurnStart::IfIdle,
                cancel,
                turn,
                false,
                None,
                async {
                    // This lease excludes every other writer of a keyed record,
                    // and no inbox is open until it is admitted: the key found
                    // free here stays free until the commit below.
                    let proj = self.read_projection_shared(s).await?;
                    if let Some(key) = client_message_id.as_deref()
                        && let Some(retry) = recorded(&proj, turn, key, &digest)
                    {
                        outcome = retry?;
                        return Ok(None);
                    }
                    if !proj
                        .session
                        .messages
                        .iter()
                        .any(|m| m.id == turn && m.role == Role::User)
                    {
                        outcome = SteerOutcome::TurnMismatch;
                        return Ok(None);
                    }
                    drop(proj);
                    let (binding, agent) = self.admission_binding(s).await?;
                    let text = self.user_text_after_hooks(&binding, &agent, s, text).await;
                    // Shutdown cancels this lease, not the completion. A stop
                    // that began during the hooks withdraws the steer unwritten.
                    let live = lock(&self.turn_gate.state)
                        .active
                        .get(&s)
                        .is_some_and(|t| !t.cancel.is_cancelled() && t.cause.is_none());
                    if cancel.is_cancelled() || !live {
                        return Ok(None);
                    }
                    let message = MessageId::new();
                    let batch = Delivery {
                        inputs: vec![Input {
                            message,
                            client: client_message_id,
                            digest,
                            text,
                            attachments,
                            replies: Vec::new(),
                        }],
                        notices: Vec::new(),
                    };
                    let mut events = Vec::new();
                    let blobs = batch.events(s, turn, None, &mut events);
                    let envs = if blobs.is_empty() {
                        self.commit_events(None, s, events).await?
                    } else {
                        self.store
                            .append_events_with_blobs(s, &blobs, events)
                            .await?
                    };
                    self.emit_committed(envs).await;
                    outcome = SteerOutcome::Injected { turn, message };
                    Ok(Some(turn))
                },
            )
            .await;
        match claim {
            Err(CoreError::TurnAlreadyActive { .. }) => Ok((SteerOutcome::NotSteerable, None)),
            Err(err) => Err(err),
            Ok(admitted) => {
                if let Some(turn) = &admitted {
                    turn.enable_steering();
                }
                Ok((outcome, admitted))
            }
        }
    }

    /// The receipt a steer with `client_message_id` already received in this
    /// session, or `invalid_argument` when the key names another input.
    pub async fn recorded_steer(
        &self,
        s: SessionId,
        turn: MessageId,
        text: &str,
        mut attachments: Vec<PromptAttachment>,
        client_message_id: &str,
    ) -> Result<Option<SteerOutcome>, CoreError> {
        let digest = input_digest(text, &mut attachments)?;
        let proj = self.read_projection_shared(s).await?;
        recorded(&proj, turn, client_message_id, &digest).transpose()
    }

    /// Steer a specific public prompt. This never creates or cancels a turn.
    pub async fn steer_turn(
        &self,
        s: SessionId,
        turn: MessageId,
        text: String,
        mut attachments: Vec<PromptAttachment>,
        client_message_id: Option<String>,
    ) -> Receipt {
        self.ensure_external_turn_allowed(s).await?;
        let digest = input_digest(&text, &mut attachments)?;
        let active = {
            let state = lock(&self.turn_gate.state);
            let active = state.active.get(&s);
            active.map(|t| (t.prompt, t.steering.clone(), t.key.clone()))
        };
        let guard = match active.as_ref().and_then(|(_, inbox, _)| inbox.as_ref()) {
            Some(inbox) => Some(inbox.writer.lock().await),
            None => None,
        };
        if let Some(key) = client_message_id.as_deref() {
            let proj = self.read_projection_shared(s).await?;
            if let Some(outcome) = recorded(&proj, turn, key, &digest) {
                return outcome;
            }
            // The prompt the running turn admits under this key is not a steer.
            if active
                .as_ref()
                .is_some_and(|(_, _, k)| k.as_deref() == Some(key))
            {
                return Err(CoreError::Invalid(
                    "clientMessageId already identifies another input".into(),
                ));
            }
        }
        // A key still queued in the inbox names that input, like a recorded
        // one: the same request joins it, other content or target is invalid.
        let (reply, received) = oneshot::channel();
        let mut reply = Some(reply);
        if let (Some(key), Some((_, Some(inbox), _))) = (client_message_id.as_deref(), &active) {
            let mut state = lock(&inbox.state);
            if let Some(entry) = state
                .inputs
                .iter_mut()
                .find(|i| i.client.as_deref() == Some(key))
            {
                if entry.digest != digest || turn != inbox.turn {
                    return Err(CoreError::Invalid(
                        "clientMessageId already identifies another input".into(),
                    ));
                }
                entry.replies.extend(reply.take());
            }
        }
        // Then the target: only a steer for the active turn is NotSteerable.
        let inbox = match &active {
            None => return Ok(SteerOutcome::NoActiveTurn),
            Some((prompt, None, _)) if *prompt == Some(turn) => {
                return Ok(SteerOutcome::NotSteerable);
            }
            Some((_, None, _)) => return Ok(SteerOutcome::TurnMismatch),
            Some((_, Some(inbox), _)) if turn != inbox.turn => {
                return Ok(SteerOutcome::TurnMismatch);
            }
            Some((_, Some(inbox), _)) => inbox,
        };
        if let Some(reply) = reply {
            let (binding, agent) = self.admission_binding(s).await?;
            let text = self.user_text_after_hooks(&binding, &agent, s, text).await;
            let token = {
                let gate = lock(&self.turn_gate.state);
                let live = gate.active.get(&s).is_some_and(|t| {
                    !t.cancel.is_cancelled()
                        && t.cause.is_none()
                        && t.steering.as_ref().is_some_and(|i| Arc::ptr_eq(inbox, i))
                });
                let mut state = lock(&inbox.state);
                if !live || state.closed {
                    return Ok(SteerOutcome::NoActiveTurn);
                }
                state.inputs.push(Input {
                    message: MessageId::new(),
                    client: client_message_id,
                    digest,
                    text,
                    attachments,
                    replies: vec![reply],
                });
                state.preempt.clone()
            };
            token.cancel();
            inbox.changed.notify_one();
        }
        drop(guard);
        received.await.map_err(|_| CoreError::Cancelled)?
    }
}
