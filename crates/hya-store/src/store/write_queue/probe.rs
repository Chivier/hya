//! Store-level tests observe queue state through snapshots and controlled stalls.
//! Mutable queue guards and admission bookkeeping stay in the queue module.
use super::*;

impl WriteQueue {
    pub(in crate::store) const INTERACTIVE_SLOTS: usize = INTERACTIVE_OPS;
    pub(in crate::store) const INTERACTIVE_CAPACITY: usize = INTERACTIVE_BYTES as usize;
    pub(in crate::store) const GROUP_LIMIT: usize = MAX_GROUP_OPS;
    pub(in crate::store) const RAW_TIMEOUT: Duration = RAW_BARRIER_TIMEOUT;

    pub(in crate::store) fn queued_count(&self) -> usize {
        self.0.0.state().queue.len()
    }
    pub(in crate::store) fn waiting_bulk(&self) -> usize {
        self.0.0.state().bulk.len()
    }
    pub(in crate::store) fn accepts_in_memory(&self) -> bool {
        self.0.0.state().acknowledge_in_ram
    }
    pub(in crate::store) fn free_bulk(&self) -> (usize, usize) {
        let b = &self.0.0.bulk_budget;
        (b.ops.available_permits(), b.bytes.available_permits())
    }
    pub(in crate::store) fn free_interactive(&self) -> (usize, usize) {
        let b = &self.0.0.interactive_budget;
        (b.ops.available_permits(), b.bytes.available_permits())
    }
    pub(in crate::store) fn bulk_limit(&self) -> usize {
        self.0.0.bulk_budget.max_bytes as usize
    }
    pub(in crate::store) async fn occupy_bulk(&self) -> Result<impl Drop + '_, StoreError> {
        let inner = &self.0.0;
        let b = &inner.bulk_budget;
        inner.reserve_admission(&b.bytes, b.max_bytes).await
    }
    pub(in crate::store) fn pending_snapshot_count(&self) -> usize {
        self.0.0.state().pending_snapshots.len()
    }
    pub(in crate::store) fn snapshot_ready(&self) -> bool {
        self.0.0.state().snapshot_ready.is_some()
    }
    pub(in crate::store) fn snapshot_encodes(&self) -> u64 {
        self.0.0.snapshot_encodes.load(Ordering::Relaxed)
    }
    pub(in crate::store) fn drained(&self) -> bool {
        self.0.0.state().is_drained()
    }
    pub(in crate::store) fn checkpointer(&self) -> &Arc<WalCheckpointer> {
        &self.0.0.wal
    }
    pub(in crate::store) fn database(&self) -> &Path {
        &self.0.0.db_path
    }
    pub(in crate::store) fn stall_for_baseline(&self) {
        self.0.0.state().degraded = Some("baseline stall".to_owned())
    }
    pub(in crate::store) fn finish_baseline(&self, count: usize, waiting: bool) {
        let mut state = self.0.0.state();
        assert_eq!(state.queue.len(), count);
        assert!(
            state
                .queue
                .iter()
                .all(|entry| entry.waiter.is_some() == waiting)
        );
        state.queue.clear();
    }
}
