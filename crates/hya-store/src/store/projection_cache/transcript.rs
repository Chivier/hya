//! Payload-free invalidations emitted alongside the cached projection fold.

use hya_domain::domain::{Event, MessageId, PartId};

/// A transcript payload mutation in the projection fold. The reader still
/// takes row order, metadata, and all message content from the projection.
#[derive(Clone, Copy)]
pub enum TranscriptChange {
    /// A text, reasoning or tool part was created or updated.
    Part(MessageId, PartId),
    /// A part was removed and its row's layout may have shifted.
    PartDeleted(MessageId, PartId),
    /// Prompt file metadata changed.
    Files(MessageId),
    /// An extension reducer may have changed tool output eviction notices.
    Extension,
}

impl TranscriptChange {
    /// Extract the request-relevant payload invalidation from a durable event.
    pub fn from_event(event: &Event) -> Option<Self> {
        match event {
            Event::TextStart { message, part, .. }
            | Event::TextDelta { message, part, .. }
            | Event::TextReplace { message, part, .. }
            | Event::ReasoningStart { message, part, .. }
            | Event::ReasoningDelta { message, part, .. }
            | Event::ReasoningEnd { message, part, .. }
            | Event::ReasoningReplace { message, part, .. }
            | Event::ToolInputStart { message, part, .. }
            | Event::ToolCallRequested { message, part, .. }
            | Event::ToolResult { message, part, .. }
            | Event::ToolError { message, part, .. }
            | Event::ToolPartUpdated { message, part, .. } => Some(Self::Part(*message, *part)),
            Event::PartDeleted { message, part, .. } => Some(Self::PartDeleted(*message, *part)),
            Event::UserPromptContextRecorded { message, .. } => Some(Self::Files(*message)),
            Event::Extension { .. } => Some(Self::Extension),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) struct Journal {
    base: u64,
    tip: u64,
    changes: Vec<(u64, TranscriptChange)>,
}

impl Journal {
    pub(super) fn take(
        &mut self,
        same_epoch: bool,
        after: u64,
        through: u64,
    ) -> Option<Vec<TranscriptChange>> {
        let complete = same_epoch && self.base <= after && after < through && through <= self.tip;
        let end = self.changes.partition_point(|(seq, _)| *seq <= through);
        let changes = self.changes.drain(..end);
        if complete {
            self.base = through;
            Some(
                changes
                    .filter_map(|(seq, change)| (seq > after).then_some(change))
                    .collect(),
            )
        } else {
            None
        }
    }

    pub(super) fn at(seq: u64) -> Self {
        Self {
            base: seq,
            tip: seq,
            changes: Vec::new(),
        }
    }

    pub(super) fn extend(&mut self, mut next: Self) {
        if self.tip != next.base {
            *self = next;
        } else {
            self.tip = next.tip;
            self.changes.append(&mut next.changes);
        }
    }

    pub(super) fn record(&mut self, from: u64, to: u64, event: &Event) {
        if self.tip != from {
            self.changes.clear();
            self.base = from;
        }
        self.tip = to;
        if let Some(change) = TranscriptChange::from_event(event) {
            self.changes.push((to, change));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hya_domain::domain::{Role, SessionId};

    #[tokio::test]
    async fn changes_cover_in_memory_projection_cuts_and_leave_newer_parts_pending()
    -> Result<(), crate::store::StoreError> {
        let store = crate::store::SessionStore::connect_memory().await?;
        let session = SessionId::new();
        let message = MessageId::new();
        let part = PartId::new();
        store
            .append_event(
                session,
                &crate::events::started(session, message, Role::Assistant),
            )
            .await?;
        let initial = store.read_projection_shared(session).await?.last_seq;
        let mut cursor = store.track_transcript(session);
        store
            .append_event(session, &crate::events::text_start(session, message, part))
            .await?;
        let started = store.read_projection_shared(session).await?.last_seq;
        store
            .append_event(
                session,
                &crate::events::text_replace(session, message, part, "first".into()),
            )
            .await?;
        let replaced = store.read_projection_shared(session).await?.last_seq;

        for (after, through) in [(initial, started), (started, replaced)] {
            let changes = cursor.take(after, through);
            assert!(matches!(
                changes.as_deref(),
                Some([TranscriptChange::Part(row, id)]) if *row == message && *id == part
            ));
        }
        assert!(cursor.take(initial, replaced).is_none());
        Ok(())
    }
}
