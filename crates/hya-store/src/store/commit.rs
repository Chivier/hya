//! Select a delegated, queued or local commit without changing the event transaction.
use super::{
    BundleClaim, GuardedAppend, SessionStore, StoreError,
    durable_write::{DurableWrite, Guards, Mutation, MutationKind, Value, insert_blobs},
};
use crate::store::error::sqlite;
use futures::future::BoxFuture;
use hya_domain::domain::{Envelope, Event, SessionId, now_millis};
use sqlx::SqliteConnection;

struct MutationWithInput<P, F> {
    input: P,
    execute: F,
}

impl<P, F, T> Mutation for MutationWithInput<P, F>
where
    P: Send + Sync,
    F: for<'a> Fn(&'a P, &'a mut SqliteConnection) -> BoxFuture<'a, Result<T, StoreError>>
        + Send
        + Sync,
    T: Send + Sync + 'static,
{
    fn execute<'a>(
        &'a self,
        conn: &'a mut SqliteConnection,
    ) -> BoxFuture<'a, Result<Value, StoreError>> {
        Box::pin(async move { Ok(Box::new((self.execute)(&self.input, conn).await?) as Value) })
    }
}

impl SessionStore {
    /// Append a batch durably. The fence, expected sequences and claim acquisitions
    /// are checked before appending events. Releases run after the append.
    /// A failure rolls back the entire submission, including its blobs and claims.
    pub async fn append_guarded(
        &self,
        batch: GuardedAppend,
    ) -> Result<(Vec<Envelope>, Vec<BundleClaim>), StoreError> {
        if let Some(transport) = self.handoff.delegated_or_wait().await {
            let (envelopes, claims) = transport.append_guarded(batch).await?;
            self.publish_delegated_envelopes(&envelopes).await;
            return Ok((envelopes, claims));
        }
        let GuardedAppend {
            fence,
            expect,
            acquire,
            events,
            release,
            blobs,
        } = batch;
        let guards = Guards {
            fence,
            expect,
            acquire,
            release,
        };
        if let Some(queue) = &self.write_queue {
            let bytes = guards.bytes();
            let mut result = queue
                .submit_durable(DurableWrite::Guarded(guards), bytes, blobs, events)
                .await?;
            return Ok((std::mem::take(&mut result.envelopes), result.into_value()));
        }
        let mut tx = self.begin_transaction().await?;
        let now = now_millis();
        let acquired = guards.check_and_acquire(tx.inner_mut(), now).await?;
        insert_blobs(tx.inner_mut(), &blobs).await?;
        let mut envelopes = Vec::with_capacity(events.len());
        for (session, event) in events {
            envelopes
                .push(crate::store::append_event_in_transaction(&mut tx, session, event).await?);
        }
        guards.release(tx.inner_mut(), now).await?;
        tx.commit().await?;
        Ok((envelopes, acquired))
    }

    /// Append `events` durably as a barrier before external side effects.
    ///
    /// Unlike [`Self::append_guarded`], this outlasts a transient storage
    /// stall. While the writer is only degraded (for example an external
    /// SQLite write lock held past the write timeout), it waits for the queue
    /// to recover and resubmits, up to the queue's durable barrier wait
    /// (`DURABLE_BARRIER_WAIT_FACTOR` times the write timeout). It fails with
    /// [`StoreError::StoreDegraded`] when the writer halts permanently, the
    /// wait expires, or `cancel` fires. An attempt already executing against a
    /// locked database is not abandoned (it could still commit), so expiry and
    /// cancellation take effect when that attempt returns, within one write
    /// timeout. It returns only once the events are committed to SQLite.
    pub async fn append_durable_barrier(
        &self,
        events: Vec<(SessionId, Event)>,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<Vec<Envelope>, StoreError> {
        let Some(queue) = &self.write_queue else {
            return Ok(self
                .append_guarded(GuardedAppend {
                    events,
                    ..GuardedAppend::default()
                })
                .await?
                .0);
        };
        let deadline = std::time::Instant::now() + queue.durable_barrier_wait();
        loop {
            let error = match self
                .append_guarded(GuardedAppend {
                    events: events.clone(),
                    ..GuardedAppend::default()
                })
                .await
            {
                Ok((envelopes, _)) => return Ok(envelopes),
                Err(error) => error,
            };
            // A rejected barrier never committed: the queue refuses it before
            // execution, or SQLite fails before COMMIT. Events put the barrier's
            // group in writer-assigned sequence mode, where an ambiguous COMMIT
            // failure halts the writer, which the halt check below catches. An
            // empty barrier has nothing to duplicate.
            if !error.is_transient_write_fault() || queue.is_halted() {
                return Err(error);
            }
            // Report a lock error from the last attempt as the degradation it is.
            let give_up = || match &error {
                StoreError::Sqlite(_) => StoreError::StoreDegraded {
                    reason: error.to_string(),
                },
                _ => error.clone(),
            };
            if cancel.is_cancelled() || std::time::Instant::now() >= deadline {
                return Err(give_up());
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(give_up()),
                ready = queue.wait_writable(deadline) => ready?,
            }
        }
    }

    pub(super) async fn mutate_owned<P, F, T>(
        &self,
        owner: hya_domain::domain::OwnerRunId,
        kind: MutationKind,
        bytes: usize,
        input: P,
        execute: F,
    ) -> Result<T, StoreError>
    where
        P: Send + Sync + 'static,
        F: for<'a> Fn(&'a P, &'a mut SqliteConnection) -> BoxFuture<'a, Result<T, StoreError>>
            + Send
            + Sync
            + 'static,
        T: Send + Sync + 'static,
    {
        self.require_runtime_owner(owner)?;
        self.mutate(
            kind,
            bytes,
            (std::sync::Arc::clone(&self.runtime_owner), input, execute),
            move |(runtime, input, execute), conn| {
                Box::pin(async move {
                    runtime.require(owner)?;
                    execute(input, conn).await
                })
            },
        )
        .await
    }

    pub(super) async fn mutate<P, F, T>(
        &self,
        kind: MutationKind,
        bytes: usize,
        input: P,
        execute: F,
    ) -> Result<T, StoreError>
    where
        P: Send + Sync + 'static,
        F: for<'a> Fn(&'a P, &'a mut SqliteConnection) -> BoxFuture<'a, Result<T, StoreError>>
            + Send
            + Sync
            + 'static,
        T: Send + Sync + 'static,
    {
        if let Some(queue) = &self.write_queue {
            let mutation = Box::new(MutationWithInput { input, execute });
            return Ok(queue
                .submit_durable(
                    DurableWrite::Mutation(kind, mutation),
                    bytes,
                    Vec::new(),
                    Vec::new(),
                )
                .await?
                .into_value());
        }
        let mut tx = self
            .writer_pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(sqlite)?;
        let value = execute(&input, &mut tx).await?;
        tx.commit().await.map_err(sqlite)?;
        Ok(value)
    }
}
