//! Per-session content-addressed blobs: file contents for session revert and
//! prompt image attachments.
//!
//! The engine records a file's content before a tool changes it (and before a
//! revert overwrites it) under its sha256 hash, and a prompt turn's images
//! under theirs; events carry only the hash. Rows are scoped to the session
//! and removed with it.

use crate::store::error::sqlite;
use std::collections::HashMap;

use hya_domain::domain::{Envelope, Event, SessionId};
use sqlx::Row;

use crate::store::{SessionStore, StoreError, StoreTransaction};

/// A content-addressed file blob, as (hash, bytes).
pub type FileBlob = (String, Vec<u8>);

impl StoreTransaction<'_> {
    /// Store a blob in this transaction, alongside any events referencing it.
    pub async fn put_file_blob(
        &mut self,
        session: SessionId,
        hash: &str,
        content: &[u8],
    ) -> Result<(), StoreError> {
        insert_file_blob(&mut **self, session, hash, content).await
    }
}

pub(crate) async fn insert_file_blob<'a>(
    executor: impl sqlx::Executor<'a, Database = sqlx::Sqlite>,
    session: SessionId,
    hash: &'a str,
    content: &'a [u8],
) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT OR IGNORE INTO file_blob (session_id, hash, size, content) VALUES (?, ?, ?, ?)",
    )
    .bind(session.storage_key())
    .bind(hash)
    .bind(i64::try_from(content.len()).unwrap_or(i64::MAX))
    .bind(content)
    .execute(executor)
    .await
    .map_err(sqlite)?;
    Ok(())
}

impl SessionStore {
    /// Append an owned cross-session batch in order. A storage stall can acknowledge it before commit.
    pub async fn append_events_batch(
        &self,
        batch: Vec<(SessionId, Event)>,
    ) -> Result<Vec<Envelope>, StoreError> {
        self.append_batch_with_blobs(Vec::new(), batch).await
    }
}

impl SessionStore {
    /// Store `content` under `hash` for `session`. Storing an existing hash
    /// again is a no-op (the caller computed the hash from the content).
    ///
    /// # Errors
    /// Returns the SQLite error when the insert fails.
    pub async fn put_file_blob(
        &self,
        session: SessionId,
        hash: &str,
        content: &[u8],
    ) -> Result<(), StoreError> {
        if let Some(transport) = self.handoff.delegated_or_wait().await {
            let _ = transport
                .append_events(
                    vec![(session, hash.to_string(), content.to_vec())],
                    Vec::new(),
                    false,
                )
                .await?;
            return Ok(());
        }
        if let Some(queue) = &self.write_queue {
            queue.check_payload_bytes(content.len().saturating_add(hash.len()))?;
            return queue
                .submit(
                    vec![(session, hash.to_string(), content.to_vec())],
                    Vec::new(),
                )
                .await
                .map(drop);
        }
        insert_file_blob(&self.writer_pool, session, hash, content).await
    }

    /// Store `blobs` (`(hash, content)`) and append `events` for `session` in
    /// one transaction: either every blob and event is durable or none is.
    /// Returns the appended envelopes for the caller to publish.
    ///
    /// # Errors
    /// Returns the SQLite or serialization error; nothing is written then.
    pub async fn append_events_with_blobs(
        &self,
        session: SessionId,
        blobs: &[FileBlob],
        events: Vec<Event>,
    ) -> Result<Vec<Envelope>, StoreError> {
        let events = events.into_iter().map(|ev| (session, ev)).collect();
        self.append_events_batch_with_blobs(session, blobs.to_vec(), events)
            .await
    }

    /// Submit one atomic batch of blobs for `session` and events on their
    /// respective sessions. Like other queued appends this can acknowledge
    /// from memory during a storage stall.
    pub async fn append_events_batch_with_blobs(
        &self,
        session: SessionId,
        blobs: Vec<FileBlob>,
        events: Vec<(SessionId, Event)>,
    ) -> Result<Vec<Envelope>, StoreError> {
        let blobs = blobs
            .into_iter()
            .map(|(hash, content)| (session, hash, content))
            .collect();
        self.append_batch_with_blobs(blobs, events).await
    }

    /// Append across sessions, including any content-addressed blobs in the batch.
    /// Like ordinary appends, a storage stall can acknowledge the batch before commit.
    pub async fn append_batch_with_blobs(
        &self,
        blobs: Vec<(SessionId, String, Vec<u8>)>,
        events: Vec<(SessionId, Event)>,
    ) -> Result<Vec<Envelope>, StoreError> {
        if let Some(transport) = self.handoff.delegated_or_wait().await {
            let envelopes = transport.append_events(blobs, events, false).await?;
            self.publish_delegated_envelopes(&envelopes).await;
            return Ok(envelopes);
        }
        if let Some(queue) = &self.write_queue {
            queue.check_payload_bytes(
                blobs
                    .iter()
                    .map(|(_, hash, content)| hash.len() + content.len())
                    .sum(),
            )?;
            return queue.submit(blobs, events).await;
        }
        let mut tx = self.begin_transaction().await?;
        crate::store::durable_write::insert_blobs(tx.inner_mut(), &blobs).await?;
        let mut envelopes = Vec::with_capacity(events.len());
        for (target, event) in events {
            envelopes
                .push(crate::store::append_event_in_transaction(&mut tx, target, event).await?);
        }
        tx.commit().await?;
        Ok(envelopes)
    }

    /// The blob stored under `hash` for `session`, if any.
    ///
    /// # Errors
    /// Returns the SQLite error when the query fails.
    pub async fn file_blob(
        &self,
        session: SessionId,
        hash: &str,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        if let Some(queue) = &self.write_queue
            && let Some(content) = queue.queued_blob(session, hash)
        {
            return Ok(Some(content));
        }
        self.run_read_bounded("file_blob", async |conn| {
            let row =
                sqlx::query("SELECT content FROM file_blob WHERE session_id = ? AND hash = ?")
                    .bind(session.storage_key())
                    .bind(hash)
                    .fetch_optional(conn)
                    .await
                    .map_err(sqlite)?;
            Ok(row.map(|row| row.get::<Vec<u8>, _>(0)))
        })
        .await
    }

    /// Read the session's blob hashes and sizes in one query. Include blobs
    /// acknowledged in memory during a storage stall, counting each hash once.
    pub async fn file_blob_inventory(
        &self,
        session: SessionId,
    ) -> Result<HashMap<String, u64>, StoreError> {
        let mut sizes = self
            .write_queue
            .as_ref()
            .map(|queue| queue.queued_blob_sizes(session))
            .unwrap_or_default();
        self.run_read_bounded("file_blob_inventory", async |conn| {
            let rows: Vec<(String, i64)> =
                sqlx::query_as("SELECT hash, size FROM file_blob WHERE session_id = ?")
                    .bind(session.storage_key())
                    .fetch_all(conn)
                    .await
                    .map_err(sqlite)?;
            sizes.extend(rows.into_iter().map(|(hash, size)| (hash, size as u64)));
            Ok(sizes)
        })
        .await
    }

    /// Total bytes of every blob stored for `session`.
    ///
    /// Queries SQLite (`SUM(size)`) plus acknowledged queued blobs whose hash is
    /// not yet on disk in one read transaction, bounded by `read_timeout()`.
    ///
    /// # Errors
    /// Returns the SQLite error or `StorageTimeout` when the query fails or
    /// stalls past the read deadline.
    pub async fn file_blob_bytes(&self, session: SessionId) -> Result<u64, StoreError> {
        let queued_sizes = self
            .write_queue
            .as_ref()
            .map(|queue| queue.queued_blob_sizes(session))
            .unwrap_or_default();
        self.run_read_bounded("file_blob_bytes", async |conn| {
            let key = session.storage_key();
            if queued_sizes.is_empty() {
                let total: i64 = sqlx::query_scalar(
                    "SELECT COALESCE(SUM(size), 0) FROM file_blob WHERE session_id = ?",
                )
                .bind(key)
                .fetch_one(conn)
                .await
                .map_err(sqlite)?;
                return Ok(u64::try_from(total).unwrap_or(0));
            }
            let mut tx = sqlx::Connection::begin(conn).await.map_err(sqlite)?;
            let disk_total: i64 = sqlx::query_scalar(
                "SELECT COALESCE(SUM(size), 0) FROM file_blob WHERE session_id = ?",
            )
            .bind(&key)
            .fetch_one(&mut *tx)
            .await
            .map_err(sqlite)?;
            let mut on_disk = std::collections::HashSet::with_capacity(queued_sizes.len());
            let hashes: Vec<&str> = queued_sizes.keys().map(String::as_str).collect();
            for chunk in hashes.chunks(500) {
                let mut qb =
                    sqlx::QueryBuilder::new("SELECT hash FROM file_blob WHERE session_id = ");
                qb.push_bind(&key);
                qb.push(" AND hash IN (");
                let mut sep = qb.separated(", ");
                for hash in chunk {
                    sep.push_bind(*hash);
                }
                sep.push_unseparated(")");
                let found: Vec<String> = qb
                    .build_query_scalar()
                    .fetch_all(&mut *tx)
                    .await
                    .map_err(sqlite)?;
                on_disk.extend(found);
            }
            tx.commit().await.map_err(sqlite)?;
            let queued_extra: u64 = queued_sizes
                .iter()
                .filter(|(hash, _)| !on_disk.contains(*hash))
                .map(|(_, size)| *size)
                .sum();
            Ok(u64::try_from(disk_total)
                .unwrap_or(0)
                .saturating_add(queued_extra))
        })
        .await
    }
}
