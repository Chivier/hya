//! Queue submissions whose result depends on committed SQLite state.

use std::any::Any;

use futures::future::BoxFuture;
use hya_native_v3_wire::domain::{Envelope, Event, EventSeq, SessionId, now_millis};
use sqlx::{Sqlite, SqliteConnection, Transaction};

use crate::store::{BundleClaim, SessionStore, StoreError};

/// Request to acquire one claim in a guarded append.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ClaimRequest {
    /// Owning bundle identifier.
    pub bundle: String,
    /// Resource key inside the bundle.
    pub claim_key: String,
    /// Requested claim owner.
    pub owner: String,
    /// Lease lifetime in milliseconds, or none for a claim without expiry.
    pub ttl_ms: Option<u64>,
    /// Bundle-provided claim metadata.
    pub metadata: serde_json::Value,
}

/// Atomic event append with optional claim and sequence guards.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct GuardedAppend {
    /// Claim that must still be active when the batch runs.
    pub fence: Option<BundleClaim>,
    /// Expected last event sequence per session.
    pub expect: Vec<(SessionId, EventSeq)>,
    /// Claims to acquire before appending events.
    pub acquire: Vec<ClaimRequest>,
    /// Events to append in order, paired with their destination sessions.
    pub events: Vec<(SessionId, Event)>,
    /// Claims to release after the append.
    pub release: Vec<BundleClaim>,
    /// Content-addressed blob rows as (session, hash, bytes).
    pub blobs: Vec<(SessionId, String, Vec<u8>)>,
}

pub(super) type Value = Box<dyn Any + Send + Sync>;

#[derive(Default)]
pub(super) struct WriteResult {
    pub envelopes: Vec<Envelope>,
    pub value: Option<Value>,
    pub snapshot_written: bool,
}

pub(super) trait Mutation: Send + Sync {
    fn execute<'a>(
        &'a self,
        conn: &'a mut SqliteConnection,
    ) -> BoxFuture<'a, Result<Value, StoreError>>;
}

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

#[derive(Clone, Copy)]
pub(super) enum MutationKind {
    BundleClaim,
    BundleState,
    Other,
}

#[allow(clippy::large_enum_variant)]
pub(super) enum DurableWrite {
    Guarded(Guards),
    Mutation(MutationKind, Box<dyn Mutation>),
    Snapshot {
        session: SessionId,
        seq: u64,
        reducers_epoch: u64,
        payload: Vec<u8>,
    },
}

pub(super) struct Guards {
    fence: Option<BundleClaim>,
    expect: Vec<(SessionId, EventSeq)>,
    acquire: Vec<ClaimRequest>,
    release: Vec<BundleClaim>,
}

impl Guards {
    pub(super) fn fence_only(&self) -> bool {
        self.fence.is_some()
            && self.expect.is_empty()
            && self.acquire.is_empty()
            && self.release.is_empty()
    }

    fn bytes(&self) -> usize {
        let claim_bytes =
            |claim: &BundleClaim| claim.bundle.len() + claim.claim_key.len() + claim.owner.len();
        self.fence
            .iter()
            .chain(&self.release)
            .map(claim_bytes)
            .sum::<usize>()
            + self.expect.len() * std::mem::size_of::<(SessionId, EventSeq)>()
            + self
                .acquire
                .iter()
                .map(|request| {
                    request.bundle.len()
                        + request.claim_key.len()
                        + request.owner.len()
                        + request.metadata.to_string().len()
                })
                .sum::<usize>()
    }

    pub(super) fn is_unconditional(&self) -> bool {
        self.fence.is_none()
            && self.expect.is_empty()
            && self.acquire.is_empty()
            && self.release.is_empty()
    }

    pub(super) fn fence_only_claim(&self) -> Option<&BundleClaim> {
        if self.expect.is_empty() && self.acquire.is_empty() && self.release.is_empty() {
            self.fence.as_ref()
        } else {
            None
        }
    }

    pub(super) async fn check_and_acquire(
        &self,
        conn: &mut SqliteConnection,
        now: i64,
    ) -> Result<Vec<BundleClaim>, StoreError> {
        if let Some(fence) = &self.fence {
            SessionStore::fence_bundle_claim_on(conn, fence, now).await?;
        }
        crate::store::expect_last_seqs_on(conn, &self.expect).await?;
        let mut acquired = Vec::with_capacity(self.acquire.len());
        for request in &self.acquire {
            acquired.push(
                SessionStore::acquire_bundle_claim_on(
                    conn,
                    &request.bundle,
                    &request.claim_key,
                    &request.owner,
                    request.ttl_ms,
                    Some(&request.metadata),
                    now,
                )
                .await?,
            );
        }
        Ok(acquired)
    }

    pub(super) async fn release(
        &self,
        conn: &mut SqliteConnection,
        now: i64,
    ) -> Result<(), StoreError> {
        for claim in &self.release {
            SessionStore::release_bundle_claim_on(conn, claim, now).await?;
        }
        Ok(())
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
        owner: hya_native_v3_wire::domain::OwnerRunId,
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
        let mut tx = self.writer_pool.begin_with("BEGIN IMMEDIATE").await?;
        let value = execute(&input, &mut tx).await?;
        tx.commit().await?;
        Ok(value)
    }
}

impl WriteResult {
    fn into_value<T: Send + Sync + 'static>(self) -> T {
        let Some(value) = self.value.and_then(|value| value.downcast().ok()) else {
            unreachable!("the writer returns the submitting operation's result type");
        };
        *value
    }
}

pub(super) async fn insert_blobs(
    tx: &mut Transaction<'_, Sqlite>,
    blobs: &[(SessionId, String, Vec<u8>)],
) -> Result<(), StoreError> {
    for (session, hash, content) in blobs {
        sqlx::query(
            "INSERT OR IGNORE INTO file_blob (session_id, hash, size, content) VALUES (?, ?, ?, ?)",
        )
        .bind(session.storage_key())
        .bind(hash)
        .bind(i64::try_from(content.len()).unwrap_or(i64::MAX))
        .bind(content.as_slice())
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}
