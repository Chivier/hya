//! Transcript invalidations shared by storage and incremental request construction.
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
