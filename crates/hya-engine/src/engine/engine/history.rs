//! Fork boundaries and reversible edits to a session transcript.
//! The boundary calculation only examines recorded events and a local projection.
mod apply;

use crate::core_kernel::CoreError;
use hya_domain::domain::{Envelope, Event, FileRestore, MessageId, Projection, Role};
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevertOutcome {
    pub message: MessageId,
    pub files: Vec<FileRestore>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForkAt {
    Head,
    Message(MessageId),
    UntilSeq(u64),
}
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ForkError {
    #[error("message not found: {0}")]
    MessageNotFound(MessageId),
    #[error("message {0} is not a user message")]
    NotUserMessage(MessageId),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RevertTarget {
    LastUserMessage,
    Message(MessageId),
}
#[derive(Debug, thiserror::Error)]
pub enum RevertError {
    #[error("session not found")]
    SessionNotFound,
    #[error("session busy")]
    Busy,
    #[error("nothing to revert: the transcript has no user message")]
    NothingToRevert,
    #[error("message not found: {0}")]
    MessageNotFound(MessageId),
    #[error("message {0} is not a user message")]
    NotUserMessage(MessageId),
    #[error("message {0} is already reverted")]
    AlreadyReverted(MessageId),
    #[error("no revert to undo")]
    NoRevertPending,
    #[error("workspace restore refused: {0}")]
    Workspace(CoreError),
    #[error(transparent)]
    Core(#[from] CoreError),
}
impl From<crate::store::StoreError> for RevertError {
    fn from(e: crate::store::StoreError) -> Self {
        Self::Core(CoreError::Store(e))
    }
}

/// Resolve the exclusive boundary, filtering the fork's local projection in
/// place when a sequence cut cannot be represented by a single boundary.
pub fn fork_cut(
    envs: &[Envelope],
    proj: &mut Projection,
    at: ForkAt,
) -> Result<Option<MessageId>, ForkError> {
    let msgs = &mut proj.session.messages;
    match at {
        ForkAt::Head => Ok(None),
        ForkAt::Message(id) => match msgs.iter().find(|m| m.id == id) {
            Some(m) if m.role == Role::User => Ok(Some(id)),
            Some(_) => Err(ForkError::NotUserMessage(id)),
            None => Err(ForkError::MessageNotFound(id)),
        },
        ForkAt::UntilSeq(seq) => {
            let after: BTreeSet<MessageId> = envs
                .iter()
                .filter(|e| e.seq.0 > seq)
                .filter_map(|e| match &e.event {
                    Event::MessageStarted { message, .. } => Some(*message),
                    _ => None,
                })
                .collect();
            let Some(first) = msgs.iter().position(|m| after.contains(&m.id)) else {
                return Ok(None);
            };
            // Compaction can move a newer marker ahead of older messages.
            if msgs[first + 1..].iter().any(|m| !after.contains(&m.id)) {
                msgs.retain(|m| !after.contains(&m.id));
                return Ok(None);
            }
            Ok(Some(msgs[first].id))
        }
    }
}
