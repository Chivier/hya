//! Open-turn terminalization shared by startup crash recovery and the
//! graceful-drain deadline.
//!
//! Invariant: every assistant message ends with exactly one `MessageFinished`,
//! every non-terminal tool part reaches a terminal state, and every member row
//! the turn owns reaches a terminal status (a resident whose `task` call
//! already returned outlives the turn; see [`open_turn_terminal_events`]). A process that died mid-turn breaks that
//! invariant in its log; the next runtime owner repairs it here before any
//! turn runs. `open_assistant_message` and the temporary-grant partial
//! indexes identify candidates without scanning historical event rows.

use hya_native_v3_wire::domain::tool_error::{FailureKind, ToolFailure};
use std::collections::HashSet;

use hya_native_v3_wire::domain::permission::{PermissionGrantScope, PermissionRevocation};
use hya_native_v3_wire::domain::{
    Envelope, Event, FinishCause, FinishReason, OwnerRunId, PartProjection, Projection, Role,
    SessionId, ToolPartState,
};
use sqlx::Row as _;

use crate::store::{SessionStore, StoreError, append_event_in_transaction, replay_projection};

/// Reason text written on tool parts closed by crash recovery.
pub const INTERRUPTED_REASON: &str = "interrupted: the process stopped before this turn finished";

/// What one crash-recovery pass repaired.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct InterruptedTurnRecovery {
    /// Sessions that had at least one open assistant message.
    pub sessions: usize,
    /// Assistant messages closed with `cause: interrupted`.
    pub messages: usize,
    /// Events appended in total (tool errors and message finishes).
    pub events: usize,
}

/// Terminal events that close every open assistant message of `session`:
/// `ToolError` for each pending/running tool part, then one
/// `MessageFinished { Cancelled }` per open assistant message carrying `cause`.
pub(crate) fn open_turn_terminal_events(
    session: SessionId,
    projection: &Projection,
    reason: &str,
    code: &str,
    cause: Option<FinishCause>,
) -> Vec<Event> {
    let mut events = Vec::new();
    for message in &projection.session.messages {
        if message.role != Role::Assistant || message.finish.is_some() {
            continue;
        }
        for part in &message.parts {
            if let PartProjection::Tool {
                id,
                call,
                name,
                state: ToolPartState::Pending { .. } | ToolPartState::Running { .. },
                ..
            } = part
            {
                let kind = if cause == Some(FinishCause::Interrupted) {
                    FailureKind::Interrupted
                } else {
                    FailureKind::Cancelled
                };
                events.push(ToolFailure::new(kind, code, reason).event(
                    session,
                    message.id,
                    *id,
                    *call,
                    name.as_str(),
                ));
            }
        }
        events.push(Event::MessageFinished {
            session,
            message: message.id,
            role: Role::Assistant,
            finish: FinishReason::Cancelled,
            tokens: None,
            cause,
        });
    }
    events
}

// Keep the predicates on each table in sync with migration 0006; the
// positive sequence range visits only persisted rows in the partial index.
const RECOVERY_SESSIONS: &str = r#"
    SELECT session_id FROM open_assistant_message
    UNION
    SELECT grant_row.session_id FROM event_log grant_row INDEXED BY idx_event_log_temporary_grant_issue
    WHERE grant_row.seq > 0
      AND grant_row.payload GLOB '{"type":"permission_grant_issued",*'
      AND json_extract(grant_row.payload, '$.grant.scope') IN ('call', 'step', 'turn')
      AND NOT EXISTS (
          SELECT 1 FROM event_log terminal INDEXED BY idx_event_log_permission_grant_end
          WHERE terminal.session_id = grant_row.session_id AND terminal.seq > grant_row.seq
            AND ((terminal.payload GLOB '{"type":"message_finished",*'
                   AND json_extract(terminal.payload, '$.role') = 'assistant')
                 OR terminal.payload GLOB '{"type":"permission_grant_revoked",*')
            AND (terminal.payload GLOB '{"type":"message_finished",*'
                 OR json_extract(terminal.payload, '$.grant.id')
                    = json_extract(grant_row.payload, '$.grant.id'))
      )"#;

impl SessionStore {
    /// Startup crash recovery: close every assistant turn a dead process left
    /// open, with `cause: interrupted`.
    ///
    /// Requires the runtime-owner claim (the single writer), so no live turn of
    /// this process can be mistaken for an orphan. Idempotent: closing a turn
    /// removes it from the open-turn index, so a second pass finds nothing.
    ///
    /// # Errors
    /// Returns [`StoreError::RuntimeOwnerClaimRequired`] without the claim, or
    /// storage faults. Other per-session failures, such as an undecodable
    /// event, are logged and that session is skipped.
    pub async fn recover_interrupted_turns(
        &self,
        owner: OwnerRunId,
    ) -> Result<InterruptedTurnRecovery, StoreError> {
        self.recover_interrupted_turns_excluding(owner, &HashSet::new())
            .await
    }

    /// Startup crash recovery excluding sessions currently pinned and actively
    /// draining in a predecessor server generation during a live binary upgrade.
    ///
    /// # Errors
    /// Returns [`StoreError::RuntimeOwnerClaimRequired`] without the claim, or
    /// storage faults.
    pub async fn recover_interrupted_turns_excluding(
        &self,
        owner: OwnerRunId,
        exclude: &HashSet<SessionId>,
    ) -> Result<InterruptedTurnRecovery, StoreError> {
        self.require_runtime_owner(owner)?;
        let keys = sqlx::query(RECOVERY_SESSIONS)
            .fetch_all(self.read_pool_checked()?)
            .await?
            .into_iter()
            .map(|row| row.try_get::<Vec<u8>, _>("session_id"))
            .collect::<Result<Vec<_>, _>>()?;
        let mut report = InterruptedTurnRecovery::default();
        for key in keys {
            let session = match crate::store::decode_session_key(&key) {
                Ok(session) => session,
                Err(error) => {
                    tracing::warn!(%error, "skipped interrupted-turn recovery");
                    continue;
                }
            };
            if exclude.contains(&session) {
                continue;
            }
            let closed =
                self.close_open_turns(session, FinishCause::Interrupted, INTERRUPTED_REASON);
            // One unreadable session must not keep the others, or the daemon,
            // from starting; its open turns stay for a later repair.
            let envelopes = match closed.await {
                Ok(envelopes) => envelopes,
                Err(error) if error.is_storage_fault() => return Err(error),
                Err(error) => {
                    tracing::warn!(%error, "skipped interrupted-turn recovery");
                    continue;
                }
            };
            let messages = envelopes
                .iter()
                .filter(|envelope| matches!(envelope.event, Event::MessageFinished { .. }))
                .count();
            if messages > 0 {
                report.sessions += 1;
                report.messages += messages;
            }
            report.events += envelopes.len();
        }
        Ok(report)
    }

    /// Close every open assistant turn of `session` in one writer transaction
    /// (tool parts errored, member rows cancelled, one `MessageFinished
    /// { Cancelled, cause }` per open message). Returns the appended envelopes
    /// for the caller to publish; empty when nothing was open.
    ///
    /// Used by crash recovery and by the graceful drain for a turn that did not
    /// end before the drain deadline.
    ///
    /// # Errors
    /// Returns SQLite / decode failures.
    pub async fn close_open_turns(
        &self,
        session: SessionId,
        cause: FinishCause,
        reason: &str,
    ) -> Result<Vec<Envelope>, StoreError> {
        if let Some(transport) = self.handoff.delegated_or_wait().await {
            let envelopes = transport
                .close_open_turns(session, cause, reason.to_owned())
                .await?;
            self.publish_delegated_envelopes(&envelopes).await;
            return Ok(envelopes);
        }
        // Fold outside the writer transaction first so the (possibly first)
        // full replay lands in the cache; the transaction folds only the tail.
        self.warm_projection(session).await?;
        let mut tx = self.begin_transaction().await?;
        let projection = replay_projection(&self.projections, &mut tx, session).await?;
        let code = match cause {
            FinishCause::Interrupted => "INTERRUPTED",
            _ => "CANCELLED",
        };
        let has_open_message = projection
            .session
            .messages
            .iter()
            .any(|message| message.role == Role::Assistant && message.finish.is_none());
        let events = if has_open_message {
            open_turn_terminal_events(session, &projection, reason, code, Some(cause))
        } else if cause == FinishCause::Interrupted {
            projection
                .session
                .active_grants
                .values()
                .filter(|grant| {
                    matches!(
                        grant.scope,
                        PermissionGrantScope::Call
                            | PermissionGrantScope::Step
                            | PermissionGrantScope::Turn
                    )
                })
                .cloned()
                .map(|grant| Event::PermissionGrantRevoked {
                    session,
                    grant,
                    reason: PermissionRevocation::Expired,
                })
                .collect()
        } else {
            Vec::new()
        };
        let mut envelopes = Vec::with_capacity(events.len());
        for event in events {
            envelopes.push(append_event_in_transaction(&mut tx, session, event).await?);
        }
        // Every open message is closed now; any index row left for this
        // session names a message the log does not hold open (stale).
        sqlx::query("DELETE FROM open_assistant_message WHERE session_id = ?")
            .bind(session.storage_key())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(envelopes)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[tokio::test]
    async fn permission_recovery_searches_partial_indexes() {
        let store = SessionStore::connect_memory().await.unwrap();
        let plan = sqlx::query(&format!("EXPLAIN QUERY PLAN {RECOVERY_SESSIONS}"))
            .fetch_all(store.read_pool_checked().unwrap())
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect::<Vec<_>>()
            .join("\n");
        println!("{plan}");
        assert!(
            plan.contains("SEARCH grant_row USING INDEX idx_event_log_temporary_grant_issue"),
            "{plan}"
        );
        assert!(
            plan.contains("SEARCH terminal USING INDEX idx_event_log_permission_grant_end"),
            "{plan}"
        );
        assert!(
            !plan.contains("SCAN grant_row") && !plan.contains("SCAN terminal"),
            "{plan}"
        );
    }

    #[tokio::test]
    async fn undecodable_session_does_not_block_recovery_of_others() {
        let store = SessionStore::connect_memory().await.unwrap();
        let owner = OwnerRunId::new();
        store.claim_runtime_owner(owner).unwrap();
        let [healthy, broken] = [SessionId::new(), SessionId::new()];
        for session in [healthy, broken] {
            store
                .append_events(
                    session,
                    vec![
                        Event::SessionCreated {
                            session,
                            parent: None,
                            project: None,
                            kind: hya_native_v3_wire::domain::SessionKind::Project,
                            agent: "build".into(),
                            model: "fake".into(),
                            workdir: "/tmp".into(),
                        },
                        Event::MessageStarted {
                            session,
                            message: hya_native_v3_wire::domain::MessageId::new(),
                            role: Role::Assistant,
                            agent: None,
                            model: None,
                        },
                    ],
                )
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO event_log (session_id, ts, payload) VALUES (?, 1, ?)")
            .bind(broken.storage_key())
            .bind(format!(r#"{{"type":"future_event","session":"{broken}"}}"#))
            .execute(&store.writer_pool)
            .await
            .unwrap();

        let report = store.recover_interrupted_turns(owner).await.unwrap();
        assert_eq!((report.sessions, report.messages), (1, 1));
        let open: Vec<Vec<u8>> =
            sqlx::query_scalar("SELECT session_id FROM open_assistant_message")
                .fetch_all(&store.writer_pool)
                .await
                .unwrap();
        assert_eq!(open, [broken.storage_key().to_vec()]);
    }
}
