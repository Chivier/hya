//! Payload-free invalidations emitted alongside the cached projection fold.

use std::sync::Arc;

use hya_native_v3_wire::domain::{Event, MessageId, PartId, SessionId};

use super::ProjectionCache;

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

/// Single-turn cursor over invalidations in a session's in-process fold.
#[must_use = "transcript changes are tracked only while the cursor is held"]
pub struct TranscriptChanges {
    pub(super) cache: Arc<ProjectionCache>,
    pub(super) session: SessionId,
    pub(super) epoch: u64,
}

impl TranscriptChanges {
    /// Drain changes after the previous cut through the supplied projection
    /// cut. A rebuild or a gap in the cached fold returns `None`.
    pub fn take(&mut self, after: u64, through: u64) -> Option<Vec<TranscriptChange>> {
        let mut entries = self.cache.entries();
        let journal = entries.transcript_journals.get_mut(&self.session)?;
        let epoch = self.cache.reducers_epoch();
        let same_epoch = std::mem::replace(&mut self.epoch, epoch) == epoch;
        if same_epoch && after == through {
            return Some(Vec::new());
        }
        let complete =
            same_epoch && journal.base <= after && after < through && through <= journal.tip;
        let end = journal.changes.partition_point(|(seq, _)| *seq <= through);
        let changes = journal.changes.drain(..end);
        if complete {
            journal.base = through;
            Some(
                changes
                    .filter_map(|(seq, change)| (seq > after).then_some(change))
                    .collect(),
            )
        } else {
            None
        }
    }
}

impl Drop for TranscriptChanges {
    fn drop(&mut self) {
        self.cache
            .entries()
            .transcript_journals
            .remove(&self.session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hya_native_v3_wire::domain::Role;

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
