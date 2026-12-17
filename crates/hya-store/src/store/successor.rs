//! Accept writes after taking ownership. This adapter submits the same operations
//! as a local client, outside the gate that decides who owns the writer.
use super::{
    BundleClaim, BundleStateEntry, DelegatedWriteTransport, GuardedAppend, SavedPermission,
    SessionStore, StoreError,
};
use futures::future::BoxFuture;
use hya_domain::domain::{Envelope, Event, FinishCause, SessionId};

impl hya_session::store::SuccessorWriter for SessionStore {
    fn predecessor_disconnected(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.try_checkpoint_wal())
    }
}

impl DelegatedWriteTransport for SessionStore {
    fn append_events(
        &self,
        blobs: Vec<(SessionId, String, Vec<u8>)>,
        events: Vec<(SessionId, Event)>,
        interactive: bool,
    ) -> BoxFuture<'_, Result<Vec<Envelope>, StoreError>> {
        Box::pin(async move {
            if interactive && blobs.is_empty() && events.len() == 1 {
                let Some((sid, ev)) = events.into_iter().next() else {
                    return Ok(Vec::new());
                };
                return self.append_interactive_event(sid, ev).await;
            }
            self.append_batch_with_blobs(blobs, events).await
        })
    }

    fn append_guarded(
        &self,
        batch: GuardedAppend,
    ) -> BoxFuture<'_, hya_session::store::GuardedAppendResult> {
        Box::pin(self.append_guarded(batch))
    }

    fn put_scoped_bundle_state(
        &self,
        bundle: String,
        scope: String,
        key: String,
        value: Vec<u8>,
        expected_version: Option<u64>,
    ) -> BoxFuture<'_, Result<BundleStateEntry, StoreError>> {
        Box::pin(async move {
            self.put_scoped_bundle_state(&bundle, &scope, &key, &value, expected_version)
                .await
        })
    }

    fn delete_scoped_bundle_state(
        &self,
        bundle: String,
        scope: String,
        key: String,
    ) -> BoxFuture<'_, Result<bool, StoreError>> {
        Box::pin(async move { self.delete_scoped_bundle_state(&bundle, &scope, &key).await })
    }

    fn acquire_bundle_claim_at(
        &self,
        bundle: String,
        claim_key: String,
        owner: String,
        ttl_ms: Option<u64>,
        metadata: Option<serde_json::Value>,
        now_ms: i64,
    ) -> BoxFuture<'_, Result<BundleClaim, StoreError>> {
        Box::pin(async move {
            self.acquire_bundle_claim_at(
                &bundle,
                &claim_key,
                &owner,
                ttl_ms,
                metadata.as_ref(),
                now_ms,
            )
            .await
        })
    }

    fn renew_bundle_claim_at(
        &self,
        claim: BundleClaim,
        ttl_ms: Option<u64>,
        metadata: Option<serde_json::Value>,
        now_ms: i64,
    ) -> BoxFuture<'_, Result<BundleClaim, StoreError>> {
        Box::pin(async move {
            self.renew_bundle_claim_at(&claim, ttl_ms, metadata.as_ref(), now_ms)
                .await
        })
    }

    fn release_bundle_claim_at(
        &self,
        claim: BundleClaim,
        now_ms: i64,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move { self.release_bundle_claim_at(&claim, now_ms).await })
    }

    fn save_permission(&self, entry: SavedPermission) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move { self.save_permission(&entry).await })
    }

    fn remove_saved_permission(&self, id: String) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move { self.remove_saved_permission(&id).await })
    }

    fn close_open_turns(
        &self,
        session: SessionId,
        cause: FinishCause,
        reason: String,
    ) -> BoxFuture<'_, Result<Vec<Envelope>, StoreError>> {
        Box::pin(async move { self.close_open_turns(session, cause, &reason).await })
    }
}
