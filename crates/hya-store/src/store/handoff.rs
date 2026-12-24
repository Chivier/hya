//! Durable restore prompts for sessions interrupted by a process stop.

use crate::store::error::sqlite;
use hya_domain::domain::{
    Envelope, Event, FinishReason, MessageId, OwnerRunId, PartId, PartProjection, Role, SessionId,
    ToolPartState,
};
use sqlx::Row;

use crate::store::{
    SessionStore, StoreError, append_event_in_transaction, decode_session_key, replay_projection,
};

pub use hya_session::store::PendingResume;

impl SessionStore {
    /// Discover pending restores in creation order without consuming them.
    pub async fn list_pending_resumes(&self) -> Result<Vec<PendingResume>, StoreError> {
        let rows = sqlx::query(
            "SELECT session_id, message_id FROM pending_resume ORDER BY created_at, session_id",
        )
        .fetch_all(self.read_pool_checked()?)
        .await
        .map_err(sqlite)?;
        rows.iter()
            .map(|row| {
                let key: Vec<u8> = row.try_get("session_id").map_err(sqlite)?;
                Ok(PendingResume {
                    session: decode_session_key(&key)?,
                    message: row
                        .try_get::<String, _>("message_id")
                        .map_err(sqlite)?
                        .parse()
                        .map_err(|error| sqlx::Error::Decode(Box::new(error)))
                        .map_err(sqlite)?,
                })
            })
            .collect()
    }

    /// Append a pending prompt once, retaining the row until an assistant starts,
    /// with an optional extra suffix paragraph (such as interrupted subagent
    /// handles) on the restore prompt. Returns the prompt's id and the appended
    /// events (none when an earlier process already injected it). Missing
    /// messages, missing/archived/child sessions, and an injected prompt that is
    /// no longer visible (reverted) lose their restore.
    pub async fn take_restart_resume_with_suffix(
        &self,
        session: SessionId,
        owner: OwnerRunId,
        suffix: Option<&str>,
    ) -> Result<Option<(MessageId, Vec<Envelope>)>, StoreError> {
        self.require_runtime_owner(owner)?;
        let mut tx = self.begin_transaction().await?;
        let row = sqlx::query(
            "SELECT message_id, prompt_message_id FROM pending_resume WHERE session_id = ?",
        )
        .bind(session.storage_key())
        .fetch_optional(&mut *tx)
        .await
        .map_err(sqlite)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let projection = replay_projection(&self.projections, &mut tx, session).await?;
        let interrupted: String = row.try_get("message_id").map_err(sqlite)?;
        let injected = row
            .try_get::<Option<Vec<u8>>, _>("prompt_message_id")
            .map_err(sqlite)?
            .map(|bytes| {
                uuid::Uuid::from_slice(&bytes)
                    .map(MessageId::from_uuid)
                    .map_err(|error| sqlx::Error::Decode(Box::new(error)))
            })
            .transpose()
            .map_err(sqlite)?;
        let visible = |id: MessageId| projection.session.messages.iter().any(|m| m.id == id);
        let interrupted = projection
            .session
            .messages
            .iter()
            .find(|message| message.id.to_string() == interrupted)
            .filter(|_| {
                projection.session.id.is_some()
                    && projection.session.parent.is_none()
                    && !projection.session.is_archived()
                    && injected.is_none_or(visible)
            });
        let Some(interrupted) = interrupted else {
            sqlx::query("DELETE FROM pending_resume WHERE session_id = ?")
                .bind(session.storage_key())
                .execute(&mut *tx)
                .await
                .map_err(sqlite)?;
            tx.commit().await?;
            return Ok(None);
        };
        if let Some(prompt) = injected {
            tx.commit().await?;
            return Ok(Some((prompt, Vec::new())));
        }
        let interrupted_turn = projection
            .session
            .messages
            .iter()
            .position(|message| message.id == interrupted.id)
            .and_then(|index| {
                projection
                    .session
                    .messages
                    .iter()
                    .take(index)
                    .rev()
                    .find(|message| message.role == Role::User)
            })
            .map(|message| message.id.to_string());
        let unfinished = interrupted
            .parts
            .iter()
            .filter_map(|part| match part {
                PartProjection::Tool {
                    call, name, state, ..
                } if !matches!(state, ToolPartState::Completed { .. }) => {
                    Some(format!("- {name} (call {call})"))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        let tools = if unfinished.is_empty() {
            "None.".to_string()
        } else {
            unfinished.join("\n")
        };
        let mut text = format!(
            "Your previous turn was interrupted by a restart.\n\nTool calls that did not complete successfully:\n{tools}\n\n\
             Unanswered permission and question requests were cancelled. Unfinished calls are not \
             successes; side effects may have happened before interruption. Review the existing \
             transcript and decide what to redo, then continue the task."
        );
        if let Some(extra) = suffix.filter(|s| !s.is_empty()) {
            text.push_str(extra);
        }
        let message = MessageId::new();
        let part = PartId::new();
        let events = [
            // Link the new turn to its interrupted assistant atomically. Clients
            // must not infer recovery from the text of a user message.
            Event::Extension {
                session,
                bundle: "hya.restart".into(),
                kind: "restored".into(),
                payload: serde_json::json!({"interruptedMessageId": interrupted.id, "interruptedTurnId": interrupted_turn, "turnId": message}),
            },
            Event::MessageStarted {
                session,
                message,
                role: Role::User,
                agent: None,
                model: None,
            },
            Event::TextStart {
                session,
                message,
                part,
            },
            Event::TextDelta {
                session,
                message,
                part,
                delta: text,
            },
            Event::TextEnd {
                session,
                message,
                part,
            },
            Event::MessageFinished {
                session,
                message,
                role: Role::User,
                finish: FinishReason::Stop,
                tokens: None,
                cause: None,
            },
        ];
        let mut envelopes = Vec::with_capacity(events.len());
        for event in events {
            envelopes.push(append_event_in_transaction(&mut tx, session, event).await?);
        }
        sqlx::query("UPDATE pending_resume SET prompt_message_id = ? WHERE session_id = ?")
            .bind(message.as_uuid().as_bytes().as_slice())
            .bind(session.storage_key())
            .execute(&mut *tx)
            .await
            .map_err(sqlite)?;
        tx.commit().await?;
        Ok(Some((message, envelopes)))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use hya_domain::domain::FinishCause;

    use super::*;

    async fn interrupted(store: &SessionStore) -> (SessionId, MessageId) {
        let session = SessionId::new();
        store
            .append_event(
                session,
                &crate::events::project_session(session, None, "test", "test/model", "/tmp"),
            )
            .await
            .unwrap();
        let message = MessageId::new();
        store
            .append_event(
                session,
                &crate::events::started(session, message, Role::Assistant),
            )
            .await
            .unwrap();
        store
            .close_open_turns(session, FinishCause::Shutdown, "stopping")
            .await
            .unwrap();
        (session, message)
    }
    #[tokio::test]
    async fn failed_prompt_append_does_not_consume_the_restore() {
        let store = SessionStore::connect_memory().await.unwrap();
        let owner = OwnerRunId::new();
        store.claim_runtime_owner(owner).unwrap();
        let (session, _) = interrupted(&store).await;
        sqlx::query("CREATE TRIGGER fail_restore BEFORE INSERT ON event_log BEGIN SELECT RAISE(ABORT, 'injected append failure'); END")
        .execute(&store.writer_pool).await.unwrap();
        assert!(
            store
                .take_restart_resume_with_suffix(session, owner, None)
                .await
                .is_err()
        );
        assert_eq!(store.list_pending_resumes().await.unwrap().len(), 1);
        sqlx::query("DROP TRIGGER fail_restore")
            .execute(&store.writer_pool)
            .await
            .unwrap();
        assert!(
            !store
                .take_restart_resume_with_suffix(session, owner, None)
                .await
                .unwrap()
                .unwrap()
                .1
                .is_empty()
        );
    }

    #[tokio::test]
    async fn missing_session_restore_does_not_create_a_ghost() {
        let store = SessionStore::connect_memory().await.unwrap();
        let owner = OwnerRunId::new();
        store.claim_runtime_owner(owner).unwrap();
        let (session, _) = interrupted(&store).await;
        sqlx::query("DELETE FROM event_log WHERE session_id = ?")
            .bind(session.storage_key())
            .execute(&store.writer_pool)
            .await
            .unwrap();
        assert!(
            store
                .take_restart_resume_with_suffix(session, owner, None)
                .await
                .unwrap()
                .is_none()
        );
        assert!(!store.session_exists(session).await.unwrap());
        assert!(store.list_pending_resumes().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn failed_restore_write_rolls_back_the_shutdown_finish() {
        let store = SessionStore::connect_memory().await.unwrap();
        let owner = OwnerRunId::new();
        store.claim_runtime_owner(owner).unwrap();
        let (session, _) = interrupted(&store).await;
        let message = MessageId::new();
        store
            .append_event(
                session,
                &crate::events::started(session, message, Role::Assistant),
            )
            .await
            .unwrap();
        sqlx::query("CREATE TRIGGER fail_resume BEFORE INSERT ON pending_resume BEGIN SELECT RAISE(ABORT, 'injected resume failure'); END").execute(&store.writer_pool).await.unwrap();
        assert!(
            store
                .append_event(
                    session,
                    &Event::MessageFinished {
                        session,
                        message,
                        role: Role::Assistant,
                        finish: FinishReason::Cancelled,
                        tokens: None,
                        cause: Some(FinishCause::Shutdown),
                    }
                )
                .await
                .is_err()
        );
        let projection = store.read_projection(session).await.unwrap();
        assert_eq!(projection.session.messages.last().unwrap().finish, None);
    }
}
