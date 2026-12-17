//! Payload-free invalidations emitted alongside the cached projection fold.

use hya_domain::domain::Event;
pub use hya_session::store::TranscriptChange;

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
