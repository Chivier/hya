//! Apply transcript edits through the turn gate and the event log.
use super::super::{
    SessionEngine,
    restore::{RestorePath, selected_changes},
    turn_gate::TurnLease,
};
use super::{RevertError, RevertOutcome, RevertTarget};
use crate::core_kernel::{
    CoreError,
    kernel::{
        file_snapshot::BatchBlobBudget,
        request::{is_marker, usage_in_current_context},
    },
};
use hya_domain::domain::{
    Event, FileRestore, FileState, MessageId, MessageProjection, PartId, PartProjection,
    Projection, Role, SessionId,
};
use std::sync::Arc;

impl SessionEngine {
    pub async fn record_session_forked(
        &self,
        target: SessionId,
        source: SessionId,
        before: Option<MessageId>,
    ) -> Result<(), CoreError> {
        self.emit(
            target,
            Event::SessionForked {
                session: target,
                source,
                before_message: before,
            },
        )
        .await
    }
    pub async fn copy_messages_to_session(
        &self,
        target: SessionId,
        source: &Projection,
        before: Option<MessageId>,
    ) -> Result<(), CoreError> {
        if let Some(text) = &source.session.initial_context {
            self.emit(
                target,
                Event::InitialContextRecorded {
                    session: target,
                    text: text.clone(),
                },
            )
            .await?;
        }
        let messages = &source.session.messages;
        let end = before
            .and_then(|id| messages.iter().position(|msg| msg.id == id))
            .unwrap_or(messages.len());
        let messages = &messages[..end];
        let marker = messages.iter().rfind(|msg| is_marker(msg));
        let mut resends_folded = false;
        for msg in messages {
            if is_marker(msg) {
                resends_folded = false;
            } else if msg.folded_parts > 0 {
                resends_folded = true;
            }
            self.copy_message(target, source.session.id, msg, marker, resends_folded)
                .await?;
        }
        Ok(())
    }
    async fn copy_message(
        &self,
        session: SessionId,
        from: Option<SessionId>,
        src: &MessageProjection,
        marker: Option<&MessageProjection>,
        resends_folded: bool,
    ) -> Result<(), CoreError> {
        if let Some(from) = from {
            for att in crate::engine::attachments::recorded_attachments(&src.files) {
                if let Some(b) = self.store.file_blob(from, &att.blob).await? {
                    self.store.put_file_blob(session, &att.blob, &b).await?;
                }
            }
        }
        let message = MessageId::new();
        let mut events = vec![Event::MessageStarted {
            session,
            message,
            role: src.role,
            agent: src.agent.clone(),
            model: src.served_model().cloned(),
        }];
        if let Some(generation) = src.config_generation {
            events.push(Event::TurnBindingRecorded {
                session,
                message,
                generation,
                system_sha256: String::new(),
                tools_sha256: String::new(),
            });
        }
        if !src.files.is_empty() || !src.agents.is_empty() {
            events.push(Event::UserPromptContextRecorded {
                session,
                message,
                files: src.files.clone(),
                agents: src.agents.clone(),
            });
        }
        for p in &src.parts {
            let part = PartId::new();
            match p {
                PartProjection::Text { text, .. } => events.extend([
                    Event::TextStart {
                        session,
                        message,
                        part,
                    },
                    Event::TextDelta {
                        session,
                        message,
                        part,
                        delta: text.clone(),
                    },
                    Event::TextEnd {
                        session,
                        message,
                        part,
                    },
                ]),
                PartProjection::Reasoning {
                    text,
                    reason,
                    provider_data,
                    ..
                } => events.extend([
                    Event::ReasoningStart {
                        session,
                        message,
                        part,
                        reason: reason.clone(),
                    },
                    Event::ReasoningDelta {
                        session,
                        message,
                        part,
                        delta: text.clone(),
                    },
                    Event::ReasoningEnd {
                        session,
                        message,
                        part,
                        provider_data: provider_data.clone(),
                    },
                ]),
                PartProjection::Tool {
                    call, name, state, ..
                } => events.extend([
                    Event::ToolInputStart {
                        session,
                        message,
                        part,
                        call: *call,
                        name: name.clone(),
                    },
                    Event::ToolPartUpdated {
                        session,
                        message,
                        part,
                        state: state.clone(),
                    },
                ]),
            }
        }
        if let Some(finish) = src.finish {
            let tokens = match src.role {
                // Resent parts invalidate all later usage anchors in this context window.
                Role::Assistant if resends_folded || !usage_in_current_context(src, marker) => None,
                Role::Assistant => {
                    // Preserve the context anchor without recording new provider usage.
                    src.usage
                        .as_ref()
                        .map(|usage| usage.last_round)
                        .or_else(|| src.tokens.filter(|_| marker.is_none_or(|m| src.id > m.id)))
                }
                _ => src.tokens,
            };
            events.push(Event::MessageFinished {
                session,
                message,
                role: src.role,
                finish,
                tokens,
                cause: None,
            });
        }
        self.emit_batch_for_actor(None, session, events).await
    }
    async fn prepare_revert(
        &self,
        session: SessionId,
    ) -> Result<(TurnLease, Arc<Projection>), RevertError> {
        self.ensure_external_turn_allowed(session).await?;
        let lease = self.turn_gate.try_acquire(session).map_err(|e| match e {
            CoreError::TurnAlreadyActive { .. } | CoreError::Cancelled => RevertError::Busy,
            other => RevertError::Core(other),
        })?;
        let proj = self.store.read_projection_shared(session).await?;
        if proj.session.id.is_none() {
            return Err(RevertError::SessionNotFound);
        }
        Ok((lease, proj))
    }
    pub async fn revert_session(
        &self,
        session: SessionId,
        target: RevertTarget,
    ) -> Result<RevertOutcome, RevertError> {
        let (lease, proj) = self.prepare_revert(session).await?;
        let msgs = &proj.session.messages;
        let idx = match target {
            RevertTarget::LastUserMessage => msgs
                .iter()
                .rposition(|m| m.role == Role::User)
                .ok_or(RevertError::NothingToRevert)?,
            RevertTarget::Message(id) => match msgs.iter().position(|m| m.id == id) {
                Some(i) if msgs[i].role == Role::User => i,
                Some(_) => return Err(RevertError::NotUserMessage(id)),
                None => {
                    return Err(
                        if proj
                            .session
                            .revert
                            .as_ref()
                            .is_some_and(|r| r.hidden.iter().any(|m| m.id == id))
                        {
                            RevertError::AlreadyReverted(id)
                        } else {
                            RevertError::MessageNotFound(id)
                        },
                    );
                }
            },
        };
        let message = msgs[idx].id;
        let targets: Vec<_> = selected_changes(
            msgs[idx..]
                .iter()
                .chain(proj.session.revert.iter().flat_map(|r| &r.hidden)),
        )
        .map(|r| {
            (
                RestorePath {
                    name: r.path.clone(),
                    pinned: r.pinned,
                },
                r.before.clone(),
                r.observed,
            )
        })
        .collect();
        // Save every current file before writing any, so a failed snapshot changes nothing.
        let mut budget = BatchBlobBudget::load(self.store(), session).await?;
        let mut snapshots = Vec::with_capacity(targets.len());
        for (path, _, _) in &targets {
            snapshots.push(match path.destination() {
                Ok(_) => {
                    budget
                        .snapshot_path(self.store(), session, path.path())
                        .await?
                }
                Err(reason) => FileState::Omitted { size: 0, reason },
            });
        }
        let revision = self
            .restore_workspace(&lease, &proj, &msgs[idx..], Some(&mut snapshots))
            .await
            .map_err(RevertError::Workspace)?;
        let mut files = Vec::with_capacity(targets.len());
        for ((path, restored, observed), saved) in targets.into_iter().zip(snapshots) {
            files.push(
                if revision.is_some()
                    && restored.restorable()
                    && path.verify(&restored).await.is_ok()
                {
                    FileRestore {
                        path: path.name,
                        pinned: path.pinned,
                        restored,
                        saved,
                        observed,
                        error: None,
                    }
                } else {
                    self.restore_file(session, path, restored, saved, observed)
                        .await
                },
            );
        }
        let mut events = Vec::from_iter(revision);
        events.push(Event::SessionReverted {
            session,
            message,
            files: files.clone(),
        });
        self.emit_batch_for_actor(None, session, events).await?;
        Ok(RevertOutcome { message, files })
    }
    pub async fn unrevert_session(
        &self,
        session: SessionId,
    ) -> Result<Vec<FileRestore>, RevertError> {
        let (lease, proj) = self.prepare_revert(session).await?;
        let revert = proj
            .session
            .revert
            .clone()
            .ok_or(RevertError::NoRevertPending)?;
        let revision = self
            .restore_workspace(&lease, &proj, &revert.hidden, None)
            .await
            .map_err(RevertError::Workspace)?;
        let mut files = Vec::with_capacity(revert.files.len());
        let target = |file: &FileRestore| RestorePath {
            pinned: file.pinned,
            name: file.path.clone(),
        };
        for f in revert.files {
            if f.error.is_none()
                && f.restored.restorable()
                && (revision.is_some() || !f.saved.restorable())
            {
                let path = target(&f);
                let result = match &f.saved {
                    FileState::Omitted { size, .. } => match path.destination() {
                        Err(reason) => Err(reason),
                        Ok(p)
                            if revision.is_some()
                                && tokio::fs::metadata(&p)
                                    .await
                                    .is_ok_and(|m| m.is_file() && m.len() == *size) =>
                        {
                            Ok(())
                        }
                        Ok(_) => Err("workspace did not restore the saved file".into()),
                    },
                    saved => path.verify(saved).await,
                };
                // Only fall back to local redo when we have the saved bytes.
                if result.is_ok() || !f.saved.restorable() {
                    files.push(FileRestore {
                        restored: f.saved,
                        saved: f.restored,
                        error: result.err(),
                        ..f
                    });
                    continue;
                }
            }
            files.push(if f.can_redo() {
                self.restore_file(session, target(&f), f.saved, f.restored, f.observed)
                    .await
            } else {
                let error = if f.error.is_none() && !f.restored.restorable() && f.saved.restorable()
                {
                    target(&f).verify(&f.saved).await.err()
                } else {
                    f.error
                };
                FileRestore {
                    restored: f.saved,
                    saved: f.restored,
                    error,
                    ..f
                }
            });
        }
        let mut events = Vec::from_iter(revision);
        events.push(Event::SessionUnreverted {
            session,
            files: files.clone(),
        });
        self.emit_batch_for_actor(None, session, events).await?;
        Ok(files)
    }
    async fn restore_file(
        &self,
        session: SessionId,
        target: RestorePath,
        restored: FileState,
        saved: FileState,
        observed: bool,
    ) -> FileRestore {
        let error = match (&saved, restored.restorable()) {
            // A revert would lose content that redo could not bring back.
            (FileState::Omitted { reason, .. }, true) => Some(format!(
                "current content could not be saved ({reason}); file left unchanged"
            )),
            (_, true) if restored == saved => target.verify(&saved).await.err(),
            (_, true) => target
                .write_state(self.store(), session, &restored, &saved)
                .await
                .err(),
            _ => None,
        };
        FileRestore {
            path: target.name,
            pinned: target.pinned,
            restored,
            saved,
            observed,
            error,
        }
    }
}

#[cfg(test)]
mod tests;
