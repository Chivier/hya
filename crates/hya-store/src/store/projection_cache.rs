//! Replay-consistent projection cache.
//!
//! `read_projection` used to decode and fold a session's whole event log on
//! every call. This module keeps the shared reducer's output cached at two
//! levels, both pure caches of the event log (never a source of truth):
//!
//! - an in-process map `session -> Arc<Projection>` shared by every clone of a
//!   [`crate::store::SessionStore`], advanced by writer publication and SQLite
//!   folds of events after the cached projection's `last_seq`;
//! - durable rows in `projection_snapshot`, written every
//!   [`DEFAULT_SNAPSHOT_INTERVAL`] newly folded events, so a restarted process
//!   folds only the tail instead of the whole log.
//!
//! Invariants that make "cached base + tail" equal a full replay:
//!
//! - `event_log` is append-only per session (the only removal is
//!   `delete_session`, which drops every row of the session and its
//!   descendants) and `seq` is a
//!   global AUTOINCREMENT assigned under SQLite's single writer, so commit
//!   order equals `seq` order and every event with `seq <= last_seq` of a
//!   session is visible once the event at `last_seq` is.
//! - Every SQLite fold re-reads the base's anchor event (`seq = last_seq` of the same
//!   session). A missing anchor — deleted session, restored older database —
//!   discards the base and folds the full log.
//! - A durable snapshot is trusted only under the running
//!   [`PROJECTION_REDUCER_VERSION`] and only if it decodes; otherwise it is
//!   ignored and later overwritten.
//! - Folds inside a writer transaction may see the transaction's own
//!   uncommitted events, so they read the cache but never write it back.

mod cow;
mod transcript;

pub use transcript::{TranscriptChange, TranscriptChanges};

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use arc_swap::ArcSwap;

use futures::{StreamExt as _, TryStreamExt as _, stream::FuturesUnordered};
use hashlink::LinkedHashMap;
use hya_native_v3_wire::domain::{
    Envelope, EventSeq, PROJECTION_REDUCER_VERSION, Projection, SessionId,
};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row as _, SqliteConnection};

use crate::store::{
    StoreError, projection_size,
    stateful_reducer::{Registry, Sidecar, StatefulReducer, States, replace_tool_outputs},
};

pub(super) const STATEFUL_PUBLICATION_LIMIT: usize = 8;

/// Newly folded events after which a read persists a durable snapshot.
pub(crate) const DEFAULT_SNAPSHOT_INTERVAL: u64 = 1_024;

/// Default estimated projection heap budget (1.5 GiB per store).
pub const DEFAULT_PROJECTION_CACHE_BYTES: usize = 1_610_612_736;

/// Shared in-process projection cache (one per opened database).
pub(crate) struct ProjectionCache {
    entries: Mutex<Entries>,
    reducers_epoch: AtomicU64,
    stateful: ArcSwap<Registry>,
    session_pins: ArcSwap<HashMap<SessionId, Arc<Registry>>>,
    pin_edit: Mutex<()>,
    snapshot_interval: AtomicU64,
    spill: Arc<tokio::sync::Mutex<()>>,
    spill_requests: AtomicU64,
    #[cfg(test)]
    materialization_pause: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

type TakenBatch<'a, 'cache> = Option<
    Result<
        (
            Entry,
            &'a [&'a Envelope],
            u64,
            Option<transcript::Journal>,
            PublicationCharge<'cache>,
        ),
        bool,
    >,
>;

struct PublicationCharge<'a> {
    cache: &'a ProjectionCache,
    bytes: usize,
}

impl Drop for PublicationCharge<'_> {
    fn drop(&mut self) {
        self.cache.entries().in_flight_bytes -= self.bytes;
    }
}

struct Entry {
    registry: Arc<Registry>,
    sidecar: Option<Arc<Sidecar>>,
    charged_sidecar_bytes: usize,
    rendered_clean: bool,
    projection: Arc<Projection>,
    overlay: Option<Arc<cow::Overlay>>,
    view_bytes: usize,
    persisted_seq: u64,
    skipped_snapshot_seq: u64,
    unpersisted: u64,
    // None means no exact disk watermark. It is evicted with the projection.
    committed_seq: Option<u64>,
    bytes: usize,
}

impl Entry {
    fn sidecar_bytes(&self) -> usize {
        self.sidecar.as_ref().map_or(0, |sidecar| sidecar.bytes())
    }

    fn base(&self) -> Base {
        Base {
            registry: Arc::clone(&self.registry),
            sidecar: self.sidecar.clone(),
            rendered_clean: self.rendered_clean,
            projection: Arc::clone(&self.projection),
            persisted_seq: self.persisted_seq,
            unpersisted: self.unpersisted,
            bytes: Some(self.view_bytes),
        }
    }

    fn last_seq(&self) -> u64 {
        self.overlay
            .as_ref()
            .map_or(self.projection.last_seq, |overlay| overlay.last_seq())
    }

    fn snapshot_due(&self, interval: u64) -> bool {
        let seq = self.last_seq();
        let interval = if self.skipped_snapshot_seq == 0 {
            interval
        } else {
            interval.max(DEFAULT_SNAPSHOT_INTERVAL)
        };
        self.committed_seq == Some(seq)
            && seq > self.persisted_seq.max(self.skipped_snapshot_seq)
            && self.unpersisted >= interval
    }

    fn materialize(&mut self) {
        if let Some(overlay) = self.overlay.take() {
            let base = std::mem::take(&mut self.projection);
            self.projection = Arc::new(Arc::unwrap_or_clone(overlay).materialize(base));
            self.view_bytes = projection_size::projection_bytes(&self.projection);
            self.charged_sidecar_bytes = self.sidecar_bytes();
            self.bytes = self.view_bytes + self.charged_sidecar_bytes;
        }
    }

    fn apply(&mut self, env: &Envelope) {
        let shared = Arc::strong_count(&self.projection) > 1;
        if shared
            && (self.overlay.is_some()
                || !self.projection.session.messages.is_empty()
                || !self.projection.extensions.is_empty()
                || self.projection.session.revert.is_some())
        {
            let overlay = self
                .overlay
                .get_or_insert_with(|| Arc::new(cow::Overlay::new(&self.projection)));
            if Arc::make_mut(overlay).apply(&self.projection, env) {
                self.bytes = self.view_bytes + overlay.bytes() + self.charged_sidecar_bytes;
                return;
            }
        }
        self.materialize();
        if shared
            && self.projection.session.messages.is_empty()
            && self.projection.extensions.is_empty()
            && self.projection.session.revert.is_none()
        {
            self.projection = Arc::new(cow::metadata(&self.projection));
            self.view_bytes = projection_size::projection_bytes(&self.projection);
        }
        let old = Arc::as_ptr(&self.projection);
        let projection = Arc::make_mut(&mut self.projection);
        if !std::ptr::eq(old, projection) {
            self.view_bytes = projection_size::projection_bytes(projection);
        }
        projection_size::apply(projection, &mut self.view_bytes, env);
        self.bytes = self.view_bytes + self.charged_sidecar_bytes;
    }
}

#[derive(Default)]
struct Pin {
    count: usize,
    /// Last estimate, including sessions too large to retain in the cache.
    bytes: usize,
}

struct Entries {
    idle: LinkedHashMap<SessionId, Entry>,
    pinned: LinkedHashMap<SessionId, Entry>,
    pins: HashMap<SessionId, Pin>,
    transcript_journals: HashMap<SessionId, transcript::Journal>,
    bytes: usize,
    pinned_bytes: usize,
    budget: usize,
    spill_target: Option<(SessionId, usize)>,
    oversized: LinkedHashMap<SessionId, Entry>,
    retained: LinkedHashMap<usize, (Weak<Projection>, usize)>,
    retained_bytes: usize,
    in_flight_bytes: usize,
}

impl Entries {
    fn get(&mut self, session: SessionId) -> Option<&mut Entry> {
        self.idle
            .to_back(&session)
            .or_else(|| self.pinned.to_back(&session))
    }

    fn remove(&mut self, session: SessionId, owned_refs: usize) -> Option<Entry> {
        let entry = self
            .idle
            .remove(&session)
            .or_else(|| self.pinned.remove(&session))?;
        self.retire(&entry, owned_refs);
        Some(entry)
    }

    fn retire(&mut self, entry: &Entry, owned_refs: usize) {
        self.bytes -= entry.bytes;
        self.retain_view(&entry.projection, entry.view_bytes, owned_refs);
    }

    fn retain_view(&mut self, view: &Arc<Projection>, bytes: usize, owned_refs: usize) {
        if Arc::strong_count(view) > owned_refs {
            let key = Arc::as_ptr(view) as usize;
            if self
                .retained
                .insert(key, (Arc::downgrade(view), bytes))
                .is_none()
            {
                self.retained_bytes += bytes;
            }
        }
    }

    fn reap_retained(&mut self, limit: usize) {
        for _ in 0..self.retained.len().min(limit) {
            let Some((key, (projection, bytes))) = self.retained.pop_front() else {
                break;
            };
            if projection.strong_count() == 0 {
                self.retained_bytes -= bytes;
            } else {
                self.retained.insert(key, (projection, bytes));
            }
        }
    }

    fn total_bytes(&self) -> usize {
        self.bytes + self.retained_bytes + self.in_flight_bytes
    }

    fn spill_target(&mut self) -> Option<usize> {
        let (requester, target) = self.spill_target?;
        if !self.pins.contains_key(&requester)
            || self.pinned.contains_key(&requester)
            || self.pinned_bytes + self.retained_bytes <= self.budget
        {
            self.spill_target = None;
            return None;
        }
        Some(target)
    }

    fn set_pinned_bytes(&mut self, session: SessionId, bytes: usize) {
        if let Some(pin) = self.pins.get_mut(&session) {
            self.pinned_bytes = self.pinned_bytes - pin.bytes + bytes;
            pin.bytes = bytes;
        }
    }

    fn clear(&mut self) {
        for journal in self.transcript_journals.values_mut() {
            *journal = transcript::Journal::default();
        }
        while let Some((_, entry)) = self
            .idle
            .pop_front()
            .or_else(|| self.pinned.pop_front())
            .or_else(|| self.oversized.pop_front())
        {
            self.retire(&entry, 1);
        }
        self.pinned_bytes = 0;
        self.spill_target = None;
        for pin in self.pins.values_mut() {
            pin.bytes = 0;
        }
    }

    fn clear_unpinned_reducers(&mut self, pinned_sessions: &HashMap<SessionId, Arc<Registry>>) {
        if pinned_sessions.is_empty() {
            self.clear();
            return;
        }
        let drop_idle: Vec<SessionId> = self
            .idle
            .keys()
            .copied()
            .filter(|s| !pinned_sessions.contains_key(s))
            .collect();
        for session in drop_idle {
            if let Some(entry) = self.idle.remove(&session) {
                self.retire(&entry, 1);
            }
            if let Some(journal) = self.transcript_journals.get_mut(&session) {
                *journal = transcript::Journal::default();
            }
        }
        let drop_pinned: Vec<SessionId> = self
            .pinned
            .keys()
            .copied()
            .filter(|s| !pinned_sessions.contains_key(s))
            .collect();
        for session in drop_pinned {
            if let Some(entry) = self.pinned.remove(&session) {
                self.retire(&entry, 1);
                self.set_pinned_bytes(session, 0);
            }
            if let Some(journal) = self.transcript_journals.get_mut(&session) {
                *journal = transcript::Journal::default();
            }
        }
        let drop_oversized: Vec<SessionId> = self
            .oversized
            .keys()
            .copied()
            .filter(|s| !pinned_sessions.contains_key(s))
            .collect();
        for session in drop_oversized {
            if let Some(entry) = self.oversized.remove(&session) {
                self.retire(&entry, 1);
                self.set_pinned_bytes(session, 0);
            }
        }
        self.spill_target();
    }

    fn trim_idle(&mut self, target: usize) {
        while self.total_bytes() > target {
            let Some((_, entry)) = self.idle.pop_front() else {
                break;
            };
            self.retire(&entry, 1);
        }
    }

    fn request_spill(&mut self, session: SessionId, target: usize) {
        if self.spill_target().is_none_or(|old| target <= old) {
            self.spill_target = Some((session, target));
        }
    }

    fn stage_oversized(&mut self, session: SessionId, entry: Entry) {
        // A spill is an optimization for durable data. Keep one candidate
        // even if the snapshot cannot be rendered or persisted.
        if let Some((_, old)) = self.oversized.pop_front() {
            self.retire(&old, 1);
        }
        self.set_pinned_bytes(session, entry.bytes);
        self.bytes += entry.bytes;
        self.oversized.insert(session, entry);
    }

    fn insert(&mut self, session: SessionId, entry: Entry) {
        self.remove(session, 1);
        self.set_pinned_bytes(session, entry.bytes);
        if entry.bytes > self.budget {
            return;
        }
        let key = Arc::as_ptr(&entry.projection) as usize;
        let already_charged = self.retained.get(&key).map_or(0, |(_, bytes)| *bytes);
        let target = self.budget - entry.bytes + already_charged;
        self.reap_retained(if self.total_bytes() > target {
            usize::MAX
        } else {
            1
        });
        self.trim_idle(target);
        let pinned = self.pins.contains_key(&session);
        if self.total_bytes() > target {
            if pinned {
                self.request_spill(session, target);
            }
            return;
        }
        if self.retained.remove(&key).is_some() {
            self.retained_bytes -= already_charged;
        }
        self.bytes += entry.bytes;
        if pinned {
            self.pinned.insert(session, entry);
        } else {
            self.idle.insert(session, entry);
        }
    }
}

/// Keeps a session in the active tier until every owner drops its guard.
#[must_use = "the projection is pinned only while the guard is held"]
pub struct ProjectionPinGuard {
    cache: Arc<ProjectionCache>,
    session: SessionId,
}

impl Drop for ProjectionPinGuard {
    fn drop(&mut self) {
        let mut entries = self.cache.entries();
        let Some(pin) = entries.pins.get_mut(&self.session) else {
            return;
        };
        pin.count -= 1;
        if pin.count == 0 {
            entries.set_pinned_bytes(self.session, 0);
            entries.pins.remove(&self.session);
            if let Some(entry) = entries.pinned.remove(&self.session) {
                entries.idle.insert(self.session, entry);
            }
            if let Some(entry) = entries.oversized.remove(&self.session) {
                entries.retire(&entry, 1);
            }
            entries.reap_retained(64);
            entries.spill_target();
        }
    }
}

/// Starting point for one fold.
pub(crate) struct Base {
    pub(crate) registry: Arc<Registry>,
    pub(crate) sidecar: Option<Arc<Sidecar>>,
    pub(crate) rendered_clean: bool,
    pub(crate) projection: Arc<Projection>,
    pub(crate) persisted_seq: u64,
    pub(crate) unpersisted: u64,
    pub(crate) bytes: Option<usize>,
}

/// Database read completed; applying the decoded tail requires no await.
pub(crate) struct PreparedFold {
    projection: Arc<Projection>,
    tail: Vec<Envelope>,
    applied: u64,
    rebuilt: bool,
    bytes: Option<usize>,
    missing_anchor: Option<Arc<Projection>>,
    sidecar: Option<Arc<Sidecar>>,
    rendered_clean: bool,
    registry: Arc<Registry>,
    stateful: Option<Arc<Registry>>,
    generation: Option<u64>,
}

impl PreparedFold {
    pub(crate) async fn finish_isolated_async(
        mut self,
        session: SessionId,
    ) -> Result<Arc<Projection>, StoreError> {
        let Some(registry) = self.stateful else {
            return Ok(self.finish().projection);
        };
        let mut states = self
            .sidecar
            .as_ref()
            .map_or_else(Arc::default, |sidecar| sidecar.states.clone());
        let mut dirty = !self.rendered_clean;
        if !self.tail.is_empty() {
            let projection = Arc::make_mut(&mut self.projection);
            let mut bytes = projection_size::projection_bytes(projection);
            let refs: Vec<&Envelope> = self.tail.iter().collect();
            // This fold is never cached, so a failed owner only degrades it.
            let (tail_dirty, _) = apply_stateful_tail_async(
                session,
                projection,
                &mut bytes,
                &mut states,
                &registry,
                &refs,
                None,
            )
            .await;
            dirty |= tail_dirty;
        }
        if !dirty {
            return Ok(self.projection);
        }
        states.view_async(&self.projection).await
    }

    pub(crate) fn with_base_bytes(mut self, bytes: Option<usize>) -> Self {
        if !self.rebuilt {
            self.bytes = bytes;
        }
        self
    }

    pub(crate) fn final_seq(&self) -> u64 {
        self.tail
            .last()
            .map_or(self.projection.last_seq, |env| env.seq.0)
    }

    pub(crate) fn finish(mut self) -> Folded {
        if !self.tail.is_empty() {
            let projection = Arc::make_mut(&mut self.projection);
            for envelope in self.tail {
                projection.apply(&envelope);
            }
        }
        Folded {
            registry: self.registry,
            sidecar: None,
            rendered_clean: true,
            projection: self.projection,
            applied: self.applied,
            rebuilt: self.rebuilt,
            degraded: false,
        }
    }
}

/// Result of folding a session log onto a base.
pub(crate) struct Folded {
    pub(crate) registry: Arc<Registry>,
    pub(crate) sidecar: Option<Arc<Sidecar>>,
    pub(crate) rendered_clean: bool,
    pub(crate) projection: Arc<Projection>,
    /// Events applied on top of the base (the whole log when `rebuilt`).
    pub(crate) applied: u64,
    /// The base was absent or its anchor was gone: the whole log was folded.
    pub(crate) rebuilt: bool,
    /// A bundle reducer failed and its state is absent: never cache or
    /// snapshot this fold.
    pub(crate) degraded: bool,
}

impl Folded {
    pub(crate) fn into_base(self, persisted_seq: u64, unpersisted: u64) -> Base {
        Base {
            registry: self.registry,
            projection: self.projection,
            sidecar: self.sidecar,
            rendered_clean: self.rendered_clean,
            persisted_seq,
            unpersisted,
            bytes: None,
        }
    }
}

impl ProjectionCache {
    pub(crate) fn new() -> Self {
        Self {
            entries: Mutex::new(Entries {
                idle: LinkedHashMap::new(),
                pinned: LinkedHashMap::new(),
                pins: HashMap::new(),
                transcript_journals: HashMap::new(),
                bytes: 0,
                pinned_bytes: 0,
                budget: DEFAULT_PROJECTION_CACHE_BYTES,
                spill_target: None,
                oversized: LinkedHashMap::new(),
                retained: LinkedHashMap::new(),
                retained_bytes: 0,
                in_flight_bytes: 0,
            }),
            reducers_epoch: AtomicU64::new(0),
            stateful: ArcSwap::from_pointee(Registry::default()),
            session_pins: ArcSwap::from_pointee(HashMap::new()),
            pin_edit: Mutex::new(()),
            snapshot_interval: AtomicU64::new(DEFAULT_SNAPSHOT_INTERVAL),
            spill: Arc::new(tokio::sync::Mutex::new(())),
            spill_requests: AtomicU64::new(0),
            #[cfg(test)]
            materialization_pause: Mutex::new(None),
        }
    }

    pub(crate) fn pin(self: &Arc<Self>, session: SessionId) -> ProjectionPinGuard {
        let mut entries = self.entries();
        entries.pins.entry(session).or_default().count += 1;
        if let Some(entry) = entries.idle.remove(&session) {
            entries.set_pinned_bytes(session, entry.bytes);
            entries.pinned.insert(session, entry);
        }
        ProjectionPinGuard {
            cache: Arc::clone(self),
            session,
        }
    }

    pub(crate) fn track_transcript(self: &Arc<Self>, session: SessionId) -> TranscriptChanges {
        self.entries()
            .transcript_journals
            .insert(session, transcript::Journal::default());
        TranscriptChanges {
            cache: Arc::clone(self),
            session,
            epoch: self.reducers_epoch(),
        }
    }

    pub(crate) fn under_pressure(&self) -> bool {
        let mut entries = self.entries();
        let high_water = entries.budget - entries.budget / 10;
        if entries.pinned_bytes + entries.retained_bytes < high_water {
            return false;
        }
        entries.reap_retained(usize::MAX);
        entries.pinned_bytes + entries.retained_bytes >= high_water
    }

    pub(crate) fn set_budget(&self, bytes: usize) {
        let mut entries = self.entries();
        // Runtime composition sets this before the first turn or service.
        entries.trim_idle(bytes);
        while entries.bytes > bytes {
            let Some((_, entry)) = entries.pinned.pop_front() else {
                break;
            };
            entries.retire(&entry, 1);
        }
        entries.budget = bytes;
        entries.spill_target = None;
    }

    pub(crate) fn bytes(&self) -> usize {
        let mut entries = self.entries();
        entries.reap_retained(usize::MAX);
        entries.total_bytes()
    }

    pub(crate) fn is_pinned_uncached(&self, session: SessionId) -> bool {
        let entries = self.entries();
        entries.pins.contains_key(&session) && !entries.pinned.contains_key(&session)
    }

    pub(crate) fn kick_spill(
        self: &Arc<Self>,
        writer: &sqlx::SqlitePool,
        timeout: std::time::Duration,
    ) {
        if !self.needs_spill() {
            return;
        }
        self.spill_requests.fetch_add(1, Ordering::AcqRel);
        let Ok(guard) = Arc::clone(&self.spill).try_lock_owned() else {
            return;
        };
        let cache = Arc::clone(self);
        let writer = writer.clone();
        tokio::spawn(async move {
            loop {
                let observed = cache.spill_requests.load(Ordering::Acquire);
                if !cache.spill_one(&writer, timeout).await {
                    drop(guard);
                    if observed != cache.spill_requests.load(Ordering::Acquire) {
                        cache.kick_spill(&writer, timeout);
                    }
                    break;
                }
                tokio::task::yield_now().await;
            }
        });
    }

    fn needs_spill(&self) -> bool {
        let entries = self.entries();
        entries.spill_target.is_some() || !entries.oversized.is_empty()
    }

    pub(crate) async fn spill_pinned(
        self: &Arc<Self>,
        writer: &sqlx::SqlitePool,
        timeout: std::time::Duration,
    ) {
        if !self.needs_spill() {
            return;
        }
        let observed = self.spill_requests.load(Ordering::Acquire);
        let Ok(guard) = self.spill.try_lock() else {
            return;
        };
        self.spill_one(writer, timeout).await;
        drop(guard);
        if observed != self.spill_requests.load(Ordering::Acquire) {
            self.kick_spill(writer, timeout);
        }
    }

    async fn spill_one(&self, writer: &sqlx::SqlitePool, timeout: std::time::Duration) -> bool {
        let (session, view, _epoch, oversized) = {
            let mut entries = self.entries();
            if let Some((&session, entry)) = entries.oversized.front() {
                (
                    session,
                    self.materialized(entry),
                    self.reducers_epoch(),
                    true,
                )
            } else {
                entries.reap_retained(8);
                let Some(target) = entries.spill_target() else {
                    return false;
                };
                entries.trim_idle(target);
                if entries.total_bytes() <= target {
                    entries.spill_target = None;
                    return false;
                }
                // Rotate held entries with a fixed probe budget. A held
                // projection can become eligible on a subsequent notification.
                let mut victim = None;
                for _ in 0..entries.pinned.len().min(8) {
                    let Some((&session, entry)) = entries.pinned.front() else {
                        break;
                    };
                    if Arc::strong_count(&entry.projection) == 1 {
                        victim = Some(session);
                        break;
                    }
                    entries.pinned.to_back(&session);
                }
                let Some(session) = victim else { return false };
                let Some(entry) = entries.pinned.get(&session) else {
                    return false;
                };
                if entry.persisted_seq == entry.last_seq() {
                    entries.remove(session, 1);
                    return true;
                }
                (
                    session,
                    self.materialized(entry),
                    self.reducers_epoch(),
                    false,
                )
            }
        };
        let base = self.finish_materialization(session, view, oversized);
        let last_seq = base.projection.last_seq;
        let rendered = match self.render_async(session, &base).await {
            Ok(view) => view,
            Err(error) => {
                tracing::debug!(%session, %error, "projection spill snapshot not rendered");
                return false;
            }
        };
        let sig = base.registry.signature();
        let reg_id = base.registry.id();
        let payload = match tokio::task::spawn_blocking(move || {
            encode_snapshot_bounded(
                &rendered,
                &sig,
                crate::store::wal::DEFAULT_CEILING as usize - 1,
            )
        })
        .await
        {
            Ok(Ok(payload)) => Some(payload),
            Ok(Err(error)) if is_snapshot_too_large(&error) => None,
            Ok(Err(error)) => {
                tracing::debug!(%session, %error, "projection spill snapshot not encoded");
                return false;
            }
            Err(error) => {
                tracing::debug!(%session, %error, "projection spill snapshot task failed");
                return false;
            }
        };
        let written = if let Some(payload) = payload {
            let result =
                crate::store::write_queue::run_with_timeout("spill_projection", timeout, async {
                    let mut conn = writer.acquire().await?;
                    persist_snapshot(&mut conn, session, last_seq, &payload).await
                })
                .await;
            match result {
                Ok(true) => true,
                Ok(false) if oversized => false,
                Ok(false) => return false,
                Err(error) => {
                    tracing::debug!(%session, %error, "projection spill snapshot not persisted");
                    return false;
                }
            }
        } else {
            false
        };
        let projection = base.projection;
        let mut entries = self.entries();
        if self.registry_for(session).id() != reg_id {
            return false;
        }
        if oversized {
            if entries
                .oversized
                .get(&session)
                .is_some_and(|entry| Arc::ptr_eq(&entry.projection, &projection))
            {
                drop(projection);
                if let Some(entry) = entries.oversized.remove(&session) {
                    entries.retire(&entry, 1);
                }
            }
        } else if let Some(entry) = entries.pinned.get_mut(&session)
            && Arc::ptr_eq(&entry.projection, &projection)
        {
            if !written {
                drop(projection);
                entries.remove(session, 1);
                return true;
            }
            entry.persisted_seq = last_seq;
            entry.skipped_snapshot_seq = 0;
            entry.unpersisted = 0;
            drop(projection);
            if let Some(target) = entries.spill_target() {
                entries.trim_idle(target);
                if entries.total_bytes() > target
                    && entries
                        .pinned
                        .get(&session)
                        .is_some_and(|entry| Arc::strong_count(&entry.projection) == 1)
                {
                    entries.remove(session, 1);
                }
            }
        }
        true
    }

    pub(crate) fn stateful(&self) -> Arc<Registry> {
        self.stateful.load_full()
    }

    /// Wait-free lookup of the active reducer registry for `session`: returns
    /// the session's pinned generation registry if pinned, else the current
    /// default registry.
    pub(crate) fn registry_for(&self, session: SessionId) -> Arc<Registry> {
        let pins = self.session_pins.load();
        if !pins.is_empty()
            && let Some(reg) = pins.get(&session)
        {
            return Arc::clone(reg);
        }
        self.stateful.load_full()
    }

    pub(crate) fn signature(&self) -> String {
        self.stateful.load().signature()
    }

    pub(crate) fn set_stateful_reducers(
        &self,
        reducers: Vec<Arc<dyn StatefulReducer>>,
    ) -> Result<(), StoreError> {
        let next = Arc::new(Registry::new(reducers)?);
        self.set_stateful_registry(next);
        Ok(())
    }

    pub(crate) fn set_stateful_registry(&self, next: Arc<Registry>) {
        let _pin_guard = self
            .pin_edit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut entries = self.entries();
        let pins = self.session_pins.load();
        entries.clear_unpinned_reducers(&pins);
        self.stateful.store(next);
        self.reducers_epoch.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn pin_session_reducers(&self, session: SessionId, registry: Arc<Registry>) {
        let _pin_guard = self
            .pin_edit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let target_id = registry.id();
        let mut next = (**self.session_pins.load()).clone();
        next.insert(session, registry);
        self.session_pins.store(Arc::new(next));
        let mut entries = self.entries();
        let mismatched = entries
            .get(session)
            .is_some_and(|e| e.registry.id() != target_id);
        if mismatched {
            entries.remove(session, 1);
            entries.set_pinned_bytes(session, 0);
            if let Some(journal) = entries.transcript_journals.get_mut(&session) {
                *journal = transcript::Journal::default();
            }
        }
        if entries
            .oversized
            .get(&session)
            .is_some_and(|e| e.registry.id() != target_id)
            && let Some(entry) = entries.oversized.remove(&session)
        {
            entries.retire(&entry, 1);
            entries.set_pinned_bytes(session, 0);
        }
    }

    pub(crate) fn unpin_session_reducers(&self, sessions: &[SessionId]) {
        if sessions.is_empty() {
            return;
        }
        let _pin_guard = self
            .pin_edit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current = self.session_pins.load();
        if current.is_empty() || !sessions.iter().any(|s| current.contains_key(s)) {
            return;
        }
        let mut next = (**current).clone();
        let mut removed = Vec::new();
        for &s in sessions {
            if next.remove(&s).is_some() {
                removed.push(s);
            }
        }
        self.session_pins.store(Arc::new(next));
        let default_id = self.stateful.load().id();
        let mut entries = self.entries();
        for session in removed {
            if entries
                .get(session)
                .is_some_and(|e| e.registry.id() != default_id)
            {
                entries.remove(session, 1);
                entries.set_pinned_bytes(session, 0);
                if let Some(journal) = entries.transcript_journals.get_mut(&session) {
                    *journal = transcript::Journal::default();
                }
            }
            if entries
                .oversized
                .get(&session)
                .is_some_and(|e| e.registry.id() != default_id)
                && let Some(entry) = entries.oversized.remove(&session)
            {
                entries.retire(&entry, 1);
                entries.set_pinned_bytes(session, 0);
            }
        }
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, Entries> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn reducers_epoch(&self) -> u64 {
        self.reducers_epoch.load(Ordering::Acquire)
    }

    pub(crate) fn snapshot_interval(&self) -> u64 {
        self.snapshot_interval.load(Ordering::Relaxed)
    }

    pub(crate) fn set_snapshot_interval(&self, events: u64) {
        self.snapshot_interval
            .store(events.max(1), Ordering::Relaxed);
    }

    pub(crate) fn known_sessions(&self) -> Vec<SessionId> {
        let entries = self.entries();
        entries
            .idle
            .iter()
            .chain(entries.pinned.iter())
            .filter_map(|(&id, entry)| entry.projection.session.id.map(|_| id))
            .collect()
    }

    fn materialized(&self, entry: &Entry) -> (Base, Option<Arc<cow::Overlay>>) {
        (entry.base(), entry.overlay.clone())
    }

    fn finish_materialization(
        &self,
        session: SessionId,
        (mut base, overlay): (Base, Option<Arc<cow::Overlay>>),
        oversized: bool,
    ) -> Base {
        let Some(overlay) = overlay else { return base };
        #[cfg(test)]
        {
            let pause = self
                .materialization_pause
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(pause) = pause {
                pause();
            }
        }
        let projection = Arc::new((*overlay).clone().materialize(base.projection));
        let bytes = projection_size::projection_bytes(&projection);
        let mut entries = self.entries();
        let current = if oversized {
            entries.oversized.get(&session)
        } else {
            entries.get(session).map(|entry| &*entry)
        };
        if current
            .and_then(|entry| entry.overlay.as_ref())
            .is_some_and(|current| Arc::ptr_eq(current, &overlay))
        {
            let mut entry = if oversized {
                let entry = entries
                    .oversized
                    .remove(&session)
                    .unwrap_or_else(|| unreachable!("checked entry exists"));
                entries.retire(&entry, 1);
                entry
            } else {
                entries
                    .remove(session, 1)
                    .unwrap_or_else(|| unreachable!("checked entry exists"))
            };
            entry.overlay = None;
            entry.projection = Arc::clone(&projection);
            entry.view_bytes = bytes;
            entry.charged_sidecar_bytes = entry.sidecar_bytes();
            entry.bytes = bytes + entry.charged_sidecar_bytes;
            base.persisted_seq = entry.persisted_seq;
            base.unpersisted = entry.unpersisted;
            if oversized {
                entries.bytes += entry.bytes;
                entries.set_pinned_bytes(session, entry.bytes);
                entries.oversized.insert(session, entry);
            } else {
                entries.insert(session, entry);
            }
        }
        base.projection = projection;
        base.bytes = Some(bytes);
        base
    }

    #[cfg(test)]
    pub(crate) fn render(
        &self,
        session: SessionId,
        base: &Base,
    ) -> Result<Arc<Projection>, StoreError> {
        if base.rendered_clean {
            return Ok(Arc::clone(&base.projection));
        }
        let Some(sidecar) = &base.sidecar else {
            return Ok(Arc::clone(&base.projection));
        };
        let mut view_proj = Projection::clone(&base.projection);
        sidecar.states.populate_extensions(&mut view_proj)?;
        let view_bytes = projection_size::projection_bytes(&view_proj);
        let rendered = Arc::new(view_proj);
        self.install_rendered(session, base, sidecar, &rendered, view_bytes);
        Ok(rendered)
    }

    pub(crate) async fn render_async(
        &self,
        session: SessionId,
        base: &Base,
    ) -> Result<Arc<Projection>, StoreError> {
        if base.rendered_clean {
            return Ok(Arc::clone(&base.projection));
        }
        let Some(sidecar) = &base.sidecar else {
            return Ok(Arc::clone(&base.projection));
        };
        let values = sidecar.states.snapshot_values_async().await?;
        let mut view_proj = Projection::clone(&base.projection);
        for (owner, value) in values {
            view_proj.extensions.insert(owner, value);
        }
        let view_bytes = projection_size::projection_bytes(&view_proj);
        let rendered = Arc::new(view_proj);
        self.install_rendered(session, base, sidecar, &rendered, view_bytes);
        Ok(rendered)
    }

    fn install_rendered(
        &self,
        session: SessionId,
        base: &Base,
        sidecar: &Arc<Sidecar>,
        rendered: &Arc<Projection>,
        view_bytes: usize,
    ) {
        let mut entries = self.entries();
        if let Some(entry) = entries.get(session)
            && entry.overlay.is_none()
            && Arc::ptr_eq(&entry.projection, &base.projection)
            && entry
                .sidecar
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(sidecar, current))
        {
            let old_bytes = entry.bytes;
            let old_view = std::mem::replace(&mut entry.projection, Arc::clone(rendered));
            let old_view_bytes = entry.view_bytes;
            entry.rendered_clean = true;
            entry.view_bytes = view_bytes;
            entry.charged_sidecar_bytes = entry.sidecar_bytes();
            entry.bytes = entry.view_bytes + entry.charged_sidecar_bytes;
            let new_bytes = entry.bytes;
            entries.retain_view(&old_view, old_view_bytes, 1);
            entries.reap_retained(1);
            entries.bytes = entries.bytes.saturating_sub(old_bytes) + new_bytes;
            entries.set_pinned_bytes(session, new_bytes);
            let budget = entries.budget;
            entries.trim_idle(budget);
            if entries.total_bytes() > budget {
                entries.request_spill(session, budget);
            }
        }
    }

    /// The cached base for `session`, if any and matching its active reducer registry.
    pub(crate) fn get(&self, session: SessionId) -> Option<Base> {
        let target_id = self.registry_for(session).id();
        let view = {
            let mut entries = self.entries();
            let entry = entries.get(session)?;
            if entry.registry.id() != target_id {
                return None;
            }
            self.materialized(entry)
        };
        Some(self.finish_materialization(session, view, false))
    }

    /// The cached base for `session` only if it matches `registry`.
    pub(crate) fn get_for_registry(&self, session: SessionId, registry: &Registry) -> Option<Base> {
        let target_id = registry.id();
        let view = {
            let mut entries = self.entries();
            let entry = entries.get(session)?;
            if entry.registry.id() != target_id {
                return None;
            }
            self.materialized(entry)
        };
        Some(self.finish_materialization(session, view, false))
    }

    #[cfg(test)]
    pub(crate) fn verified_projection(
        &self,
        session: SessionId,
        queued_seq: u64,
    ) -> Option<Arc<Projection>> {
        self.verified_base(session, queued_seq)
            .map(|base| base.projection)
    }

    pub(crate) fn verified_base(&self, session: SessionId, queued_seq: u64) -> Option<Base> {
        let target_id = self.registry_for(session).id();
        let mut entries = self.entries();
        let entry = entries.get(session)?;
        if entry.registry.id() != target_id {
            return None;
        }
        let visible_seq = entry.committed_seq?.max(queued_seq);
        if entry.last_seq() != visible_seq {
            return None;
        }
        let view = self.materialized(entry);
        drop(entries);
        Some(self.finish_materialization(session, view, false))
    }

    pub(crate) fn is_checkpoint_candidate(
        &self,
        session: SessionId,
        projection: &Arc<Projection>,
        epoch: u64,
    ) -> bool {
        let mut entries = self.entries();
        self.reducers_epoch() == epoch
            && entries.get(session).is_some_and(|entry| {
                entry.last_seq() == projection.last_seq
                    && Arc::ptr_eq(&entry.projection, projection)
                    && entry.snapshot_due(self.snapshot_interval())
            })
    }

    // A periodic snapshot must describe committed rows only and match the
    // default reducer registry (since `write_queue` encodes under `self.signature()`).
    pub(crate) fn periodic_snapshot(&self, session: SessionId) -> Option<(Base, u64)> {
        let default_id = self.stateful.load().id();
        let mut entries = self.entries();
        let entry = entries.get(session)?;
        if entry.registry.id() != default_id {
            return None;
        }
        if entry.snapshot_due(self.snapshot_interval()) {
            let epoch = self.reducers_epoch();
            let view = self.materialized(entry);
            drop(entries);
            let base = self.finish_materialization(session, view, false);
            let mut entries = self.entries();
            if self.reducers_epoch() == epoch
                && entries.get(session).is_some_and(|entry| {
                    entry.last_seq() == base.projection.last_seq
                        && Arc::ptr_eq(&entry.projection, &base.projection)
                        && entry.snapshot_due(self.snapshot_interval())
                })
            {
                return Some((base, epoch));
            }
        }
        None
    }

    pub(super) fn invalidate_after_handoff(&self) {
        self.entries().clear();
    }

    pub(crate) fn invalidate_watermarks(&self, sessions: impl IntoIterator<Item = SessionId>) {
        let mut entries = self.entries();
        let Entries { idle, pinned, .. } = &mut *entries;
        for session in sessions {
            if let Some(entry) = idle.get_mut(&session).or_else(|| pinned.get_mut(&session)) {
                entry.committed_seq = None;
            }
        }
    }

    /// Back off until another normal snapshot interval of events has arrived.
    pub(crate) fn mark_oversized_snapshot(&self, session: SessionId, seq: u64, epoch: u64) {
        let mut entries = self.entries();
        if self.reducers_epoch() == epoch
            && let Some(entry) = entries.get(session)
            && entry.last_seq() >= seq
            && seq > entry.persisted_seq.max(entry.skipped_snapshot_seq)
        {
            entry.skipped_snapshot_seq = seq;
            entry.unpersisted = 0;
        }
    }

    /// Update snapshot durability counters only if `session` is still cached at `last_seq`.
    /// Never re-inserts a fold that was evicted or invalidated during snapshot encoding.
    pub(crate) fn mark_persisted(&self, session: SessionId, last_seq: u64, epoch: u64) {
        let mut entries = self.entries();
        if self.reducers_epoch() != epoch {
            return;
        }
        let Entries { idle, pinned, .. } = &mut *entries;
        let entry = idle.get_mut(&session).or_else(|| pinned.get_mut(&session));
        if let Some(entry) = entry
            && entry.last_seq() == last_seq
        {
            entry.persisted_seq = last_seq;
            entry.skipped_snapshot_seq = 0;
            entry.unpersisted = 0;
        }
    }

    pub(super) fn apply_envelopes_ram<'a>(
        &self,
        events: impl Iterator<Item = (SessionId, &'a Envelope)>,
    ) {
        let mut sessions = BTreeMap::<_, Vec<_>>::new();
        for (session, event) in events {
            sessions.entry(session).or_default().push(event);
        }
        for (session, envelopes) in sessions {
            let registry = self.registry_for(session);
            self.apply_session_envelopes_sync(session, &envelopes, false, &registry);
        }
    }

    pub(crate) fn apply_envelopes_async<'a>(
        &'a self,
        events: impl Iterator<Item = (SessionId, &'a Envelope)>,
        committed: bool,
    ) -> impl std::future::Future<Output = Vec<SessionId>> + Send + 'a {
        let mut sessions = BTreeMap::<SessionId, Vec<&'a Envelope>>::new();
        for (session, event) in events {
            sessions.entry(session).or_default().push(event);
        }
        async move {
            let mut due = Vec::new();
            let mut pure_core = BTreeMap::new();
            let mut stateful = Vec::new();
            for (session, events) in sessions {
                let registry = self.registry_for(session);
                if committed && events.iter().all(|event| registry.route(event).is_none()) {
                    pure_core.insert(session, events);
                } else {
                    stateful.push((session, events, registry));
                }
            }
            let default_reg = self.stateful();
            self.apply_core_sessions_in_place(&pure_core, &default_reg, &mut due);
            let mut pending = FuturesUnordered::new();
            for (session, events, registry) in stateful {
                pending.push(async move {
                    self.apply_session_envelopes_async(session, &events, committed, &registry)
                        .await
                        .then_some(session)
                });
                if pending.len() == STATEFUL_PUBLICATION_LIMIT {
                    due.extend(pending.next().await.flatten());
                }
            }
            while let Some(session) = pending.next().await {
                due.extend(session);
            }
            due
        }
    }

    pub(super) fn apply_core_sessions_in_place(
        &self,
        sessions: &BTreeMap<SessionId, Vec<&Envelope>>,
        registry: &Arc<Registry>,
        due: &mut Vec<SessionId>,
    ) {
        let list: Vec<_> = sessions
            .iter()
            .map(|(&session, envs)| (session, envs.as_slice()))
            .collect();
        self.apply_core_refs_in_place(&list, registry, due);
    }

    /// Mutate cached entries directly in place in small chunks, avoiding per-session
    /// LinkedHashMap remove/reinsert, retire, and repeated trim_idle scans.
    fn apply_core_refs_in_place(
        &self,
        sessions: &[(SessionId, &[&Envelope])],
        registry: &Arc<Registry>,
        due: &mut Vec<SessionId>,
    ) {
        const CHUNK: usize = 32;
        let interval = self.snapshot_interval();
        let mut pinned_stateful = Vec::new();
        for chunk in sessions.chunks(CHUNK) {
            let mut entries = self.entries();
            let default_reg = self.stateful();
            let default_matches = Arc::ptr_eq(registry, &default_reg);
            entries.reap_retained(chunk.len());
            let budget = entries.budget;
            let mut grew = false;
            let mut oversized_sessions = Vec::new();
            for &(session, envelopes) in chunk {
                if envelopes.is_empty() {
                    continue;
                }
                let session_reg = self.registry_for(session);
                if session_reg.id() == default_reg.id() && !default_matches {
                    continue;
                }
                if !session_reg.is_empty()
                    && envelopes.iter().any(|env| session_reg.route(env).is_some())
                {
                    pinned_stateful.push((session, envelopes, session_reg));
                    continue;
                }
                let last = envelopes[envelopes.len() - 1].seq.0;
                let (old_bytes, new_bytes, is_due, is_oversized, changes, retired_view) = {
                    let Entries {
                        idle,
                        pinned,
                        transcript_journals,
                        pins,
                        ..
                    } = &mut *entries;
                    let Some(entry) = idle.get_mut(&session).or_else(|| pinned.get_mut(&session))
                    else {
                        continue;
                    };
                    if entry.registry.id() != session_reg.id() {
                        continue;
                    }
                    if let Some(seq) = &mut entry.committed_seq {
                        *seq = (*seq).max(last);
                    }
                    let base_seq = entry.last_seq();
                    let tail = &envelopes[envelopes.partition_point(|env| env.seq.0 <= base_seq)..];
                    if tail.is_empty() {
                        if entry.snapshot_due(interval) {
                            due.push(session);
                        }
                        continue;
                    }
                    let old_bytes = entry.bytes;
                    let old_shared = (Arc::strong_count(&entry.projection) > 1)
                        .then(|| (Arc::clone(&entry.projection), entry.view_bytes));
                    let track_journal = transcript_journals.contains_key(&session);
                    let mut changes = track_journal.then(|| transcript::Journal::at(base_seq));
                    for &env in tail {
                        let from = entry.last_seq();
                        entry.apply(env);
                        if let Some(journal) = &mut changes {
                            journal.record(from, entry.last_seq(), &env.event);
                        }
                        entry.unpersisted += 1;
                    }
                    let retired_view =
                        old_shared.filter(|(old, _)| !Arc::ptr_eq(old, &entry.projection));
                    let new_bytes = entry.bytes;
                    let is_due = entry.snapshot_due(interval);
                    let is_oversized = new_bytes > budget && pins.contains_key(&session);
                    (
                        old_bytes,
                        new_bytes,
                        is_due,
                        is_oversized,
                        changes,
                        retired_view,
                    )
                };
                if let Some((old, old_view_bytes)) = retired_view {
                    entries.retain_view(&old, old_view_bytes, 1);
                    grew = true;
                }
                if let Some(changes) = changes
                    && let Some(journal) = entries.transcript_journals.get_mut(&session)
                {
                    journal.extend(changes);
                }
                entries.bytes = entries.bytes.saturating_sub(old_bytes) + new_bytes;
                entries.set_pinned_bytes(session, new_bytes);
                if new_bytes > old_bytes {
                    grew = true;
                }
                if is_oversized {
                    oversized_sessions.push(session);
                } else if is_due {
                    due.push(session);
                }
            }
            for session in oversized_sessions {
                if let Some(entry) = entries.pinned.remove(&session) {
                    entries.bytes -= entry.bytes;
                    entries.stage_oversized(session, entry);
                }
            }
            if grew && entries.total_bytes() > budget {
                entries.reap_retained(64);
                entries.trim_idle(budget);
                if entries.total_bytes() > budget
                    && let Some(&(last_session, _)) = chunk.last()
                {
                    entries.request_spill(last_session, budget);
                }
            }
        }
        for (session, envelopes, session_reg) in pinned_stateful {
            if self.apply_session_envelopes_sync(session, envelopes, true, &session_reg) {
                due.push(session);
            }
        }
    }

    fn take_entry_for_batch<'a>(
        &self,
        session: SessionId,
        envelopes: &'a [&'a Envelope],
        committed: bool,
        registry: &Arc<Registry>,
    ) -> TakenBatch<'a, '_> {
        let mut entries = self.entries();
        if !Arc::ptr_eq(registry, &self.registry_for(session)) {
            return None;
        }
        let (entry, tail, base_seq) = if let Some(entry) = entries.get(session) {
            if entry.registry.id() != registry.id() {
                return None;
            }
            let last = envelopes[envelopes.len() - 1].seq.0;
            if committed && let Some(seq) = &mut entry.committed_seq {
                *seq = (*seq).max(last);
            }
            let base_seq = entry.last_seq();
            let tail = &envelopes[envelopes.partition_point(|env| env.seq.0 <= base_seq)..];
            if tail.is_empty() {
                return Some(Err(
                    committed && entry.snapshot_due(self.snapshot_interval())
                ));
            }
            let entry = entries
                .remove(session, 1)
                .unwrap_or_else(|| unreachable!("checked entry exists"));
            Some((entry, tail, base_seq))
        } else if !committed
            && envelopes.iter().any(|env| {
                matches!(
                    env.event,
                    hya_native_v3_wire::domain::Event::SessionCreated { .. }
                )
            })
        {
            let projection = Arc::new(Projection::default());
            let bytes = projection_size::projection_bytes(&projection);
            let entry = Entry {
                registry: Arc::clone(registry),
                sidecar: None,
                charged_sidecar_bytes: 0,
                rendered_clean: true,
                projection,
                overlay: None,
                view_bytes: bytes,
                bytes,
                persisted_seq: 0,
                skipped_snapshot_seq: 0,
                unpersisted: 0,
                committed_seq: None,
            };
            Some((entry, envelopes, 0))
        } else {
            None
        }?;
        let journal = entries
            .transcript_journals
            .contains_key(&session)
            .then(|| transcript::Journal::at(base_seq));
        // Concurrent reducers keep their projections after leaving the cache lock.
        let charge = PublicationCharge {
            cache: self,
            bytes: entry.bytes,
        };
        entries.in_flight_bytes += charge.bytes;
        Some(Ok((entry, tail, base_seq, journal, charge)))
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_session_batch(
        &self,
        session: SessionId,
        entry: Entry,
        base_seq: u64,
        changes: Option<transcript::Journal>,
        committed: bool,
        registry: &Arc<Registry>,
    ) -> bool {
        let mut entries = self.entries();
        if !Arc::ptr_eq(registry, &self.registry_for(session)) {
            return false;
        }
        if let Some(existing) = entries.get(session) {
            if existing.last_seq() >= entry.last_seq() {
                return false;
            }
            if existing.last_seq() > base_seq {
                entries.remove(session, 1);
                return false;
            }
        }
        if let Some(changes) = changes
            && let Some(journal) = entries.transcript_journals.get_mut(&session)
        {
            journal.extend(changes);
        }
        self.insert_applied(&mut entries, session, entry, committed)
    }

    fn apply_session_envelopes_sync(
        &self,
        session: SessionId,
        envelopes: &[&Envelope],
        committed: bool,
        registry: &Arc<Registry>,
    ) -> bool {
        if envelopes.is_empty() {
            return false;
        }
        let (mut entry, tail, base_seq, mut changes, charge) =
            match self.take_entry_for_batch(session, envelopes, committed, registry) {
                Some(Ok(taken)) => taken,
                Some(Err(due)) => return due,
                None => return false,
            };
        let mut start = 0;
        while start < tail.len() {
            if !registry.is_empty()
                && let Some((owner, _)) = registry.route(tail[start])
            {
                let end = (start + 1..tail.len())
                    .find(|&i| registry.route(tail[i]).map(|(owner, _)| owner) != Some(owner))
                    .unwrap_or(tail.len());
                entry.materialize();
                let mut states = entry
                    .sidecar
                    .take()
                    .map_or_else(Arc::default, |sidecar| sidecar.states.clone());
                let old = Arc::as_ptr(&entry.projection);
                let projection = Arc::make_mut(&mut entry.projection);
                let mut bytes = if std::ptr::eq(old, projection) {
                    entry.view_bytes
                } else {
                    projection_size::projection_bytes(projection)
                };
                let (dirty, failed) = apply_stateful_tail(
                    session,
                    projection,
                    &mut bytes,
                    &mut states,
                    registry,
                    tail[start..end].iter().copied(),
                    changes.as_mut(),
                );
                if failed {
                    // The taken entry is dropped: a degraded fold is never cached.
                    return false;
                }
                if dirty {
                    entry.rendered_clean = false;
                }
                entry.sidecar = Sidecar::new(states);
                entry.view_bytes = bytes;
                entry.charged_sidecar_bytes = entry.sidecar_bytes();
                entry.bytes = entry.view_bytes + entry.charged_sidecar_bytes;
                entry.unpersisted += (end - start) as u64;
                start = end;
            } else {
                let env = tail[start];
                let from = entry.last_seq();
                entry.apply(env);
                if let Some(changes) = &mut changes {
                    changes.record(from, entry.last_seq(), &env.event);
                }
                entry.unpersisted += 1;
                start += 1;
            }
        }
        drop(charge);
        self.commit_session_batch(session, entry, base_seq, changes, committed, registry)
    }

    pub(super) async fn apply_session_envelopes_async(
        &self,
        session: SessionId,
        envelopes: &[&Envelope],
        committed: bool,
        _default_registry: &Arc<Registry>,
    ) -> bool {
        if envelopes.is_empty() {
            return false;
        }
        let registry = self.registry_for(session);
        let (mut entry, tail, base_seq, mut changes, charge) =
            match self.take_entry_for_batch(session, envelopes, committed, &registry) {
                Some(Ok(taken)) => taken,
                Some(Err(due)) => return due,
                None => return false,
            };
        let mut start = 0;
        while start < tail.len() {
            if !registry.is_empty()
                && let Some((owner, _)) = registry.route(tail[start])
            {
                let end = (start + 1..tail.len())
                    .find(|&i| registry.route(tail[i]).map(|(owner, _)| owner) != Some(owner))
                    .unwrap_or(tail.len());
                entry.materialize();
                let mut states = entry
                    .sidecar
                    .take()
                    .map_or_else(Arc::default, |sidecar| sidecar.states.clone());
                let old = Arc::as_ptr(&entry.projection);
                let projection = Arc::make_mut(&mut entry.projection);
                let mut bytes = if std::ptr::eq(old, projection) {
                    entry.view_bytes
                } else {
                    projection_size::projection_bytes(projection)
                };
                let (dirty, failed) = apply_stateful_tail_async(
                    session,
                    projection,
                    &mut bytes,
                    &mut states,
                    &registry,
                    &tail[start..end],
                    changes.as_mut(),
                )
                .await;
                if failed {
                    // The taken entry is dropped: a degraded fold is never cached.
                    return false;
                }
                if dirty {
                    entry.rendered_clean = false;
                }
                entry.sidecar = Sidecar::new(states);
                entry.view_bytes = bytes;
                entry.charged_sidecar_bytes = entry.sidecar_bytes();
                entry.bytes = entry.view_bytes + entry.charged_sidecar_bytes;
                entry.unpersisted += (end - start) as u64;
                start = end;
            } else {
                let env = tail[start];
                let from = entry.last_seq();
                entry.apply(env);
                if let Some(changes) = &mut changes {
                    changes.record(from, entry.last_seq(), &env.event);
                }
                entry.unpersisted += 1;
                start += 1;
            }
        }
        drop(charge);
        self.commit_session_batch(session, entry, base_seq, changes, committed, &registry)
    }

    /// Advance an active cached fold without holding the cache mutex while running reducers.
    /// RAM acknowledgements may also initialize a provisional fold from `SessionCreated`.
    #[cfg(test)]
    pub(crate) fn apply_envelope(
        &self,
        session: SessionId,
        env: &Envelope,
        committed: bool,
    ) -> bool {
        let registry = self.registry_for(session);
        self.apply_session_envelopes_sync(session, &[env], committed, &registry)
    }

    fn insert_applied(
        &self,
        entries: &mut Entries,
        session: SessionId,
        entry: Entry,
        committed: bool,
    ) -> bool {
        let due = committed && entry.snapshot_due(self.snapshot_interval());
        if committed && entry.bytes > entries.budget && entries.pins.contains_key(&session) {
            entries.stage_oversized(session, entry);
            false
        } else {
            entries.insert(session, entry);
            due
        }
    }

    /// Fold off-lock, then check the writer epoch while holding the cache mutex.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn advance_async<'a>(
        &'a self,
        session: SessionId,
        prepared: PreparedFold,
        mut persisted_seq: u64,
        mut unpersisted: u64,
        tail: impl Iterator<Item = &'a Envelope>,
        committed_seq: Option<u64>,
        can_publish: impl Fn() -> bool + Send + 'a,
    ) -> impl std::future::Future<Output = (Folded, u64, u64, bool)> + Send + 'a {
        let extra_tail: Vec<&'a Envelope> = tail.collect();
        async move {
            let fold_registry = prepared.registry;
            let fold_reg_id = fold_registry.id();
            let check_registry = prepared.generation.is_some();
            let mut sidecar = prepared.sidecar;
            let mut rendered_clean = prepared.rendered_clean;
            let mut bytes = prepared
                .bytes
                .unwrap_or_else(|| projection_size::projection_bytes(&prepared.projection));
            let mut projection = prepared.projection;
            if prepared.rebuilt {
                persisted_seq = 0;
                unpersisted = prepared.applied - prepared.tail.len() as u64;
                rendered_clean = true;
            }
            let mut transcript_changes = None;
            let mut degraded = false;
            if !prepared.tail.is_empty() || !extra_tail.is_empty() {
                {
                    let mut entries = self.entries();
                    if !prepared.rebuilt && entries.transcript_journals.contains_key(&session) {
                        transcript_changes = Some(transcript::Journal::at(projection.last_seq));
                    }
                    if Arc::strong_count(&projection) == 2
                        && (!check_registry || self.registry_for(session).id() == fold_reg_id)
                        && can_publish()
                        && entries.get(session).is_some_and(|entry| {
                            entry.overlay.is_none() && Arc::ptr_eq(&entry.projection, &projection)
                        })
                        && Arc::strong_count(&projection) == 2
                    {
                        // The cache and this fold own the two references. Move the
                        // cache's reference out before mutating the unique view.
                        entries.remove(session, 2);
                    }
                }
                let old = Arc::as_ptr(&projection);
                let current = Arc::make_mut(&mut projection);
                if !std::ptr::eq(old, current) {
                    bytes = projection_size::projection_bytes(current);
                }
                if let Some(registry) = prepared.stateful {
                    let mut states = sidecar
                        .as_ref()
                        .map_or_else(Arc::default, |sidecar| sidecar.states.clone());
                    let mut events: Vec<&Envelope> =
                        Vec::with_capacity(prepared.tail.len() + extra_tail.len());
                    events.extend(prepared.tail.iter());
                    events.extend(extra_tail.iter().copied());
                    unpersisted += events.len() as u64;
                    let dirty;
                    (dirty, degraded) = apply_stateful_tail_async(
                        session,
                        current,
                        &mut bytes,
                        &mut states,
                        &registry,
                        &events,
                        transcript_changes.as_mut(),
                    )
                    .await;
                    if dirty {
                        rendered_clean = false;
                    }
                    sidecar = Sidecar::new(states);
                } else {
                    let mut apply = |env: &Envelope| {
                        let from = current.last_seq;
                        projection_size::apply(current, &mut bytes, env);
                        if let Some(changes) = &mut transcript_changes
                            && current.last_seq > from
                        {
                            changes.record(from, current.last_seq, &env.event);
                        }
                        unpersisted += 1;
                    };
                    prepared.tail.iter().for_each(&mut apply);
                    extra_tail.iter().copied().for_each(apply);
                }
            }
            let mut folded = Folded {
                registry: Arc::clone(&fold_registry),
                projection,
                sidecar,
                rendered_clean,
                applied: prepared.applied,
                rebuilt: prepared.rebuilt,
                degraded,
            };
            let mut entries = self.entries();
            if degraded
                || (check_registry && self.registry_for(session).id() != fold_reg_id)
                || !can_publish()
            {
                return (folded, persisted_seq, unpersisted, false);
            }
            if let Some(anchor) = prepared.missing_anchor
                && entries
                    .get(session)
                    .is_some_and(|entry| Arc::ptr_eq(&entry.projection, &anchor))
            {
                drop(anchor);
                entries.remove(session, 1);
                entries.set_pinned_bytes(session, 0);
            }
            if folded.projection.last_seq == 0 {
                if entries.get(session).is_none() {
                    entries.set_pinned_bytes(session, 0);
                }
                return (folded, persisted_seq, unpersisted, true);
            }
            if let Some(existing) = entries.get(session)
                && existing.last_seq() >= folded.projection.last_seq
            {
                if existing.last_seq() == folded.projection.last_seq {
                    existing.committed_seq = committed_seq;
                }
                let view = self.materialized(existing);
                drop(entries);
                let base = self.finish_materialization(session, view, false);
                folded.projection = base.projection;
                folded.sidecar = base.sidecar;
                folded.rendered_clean = base.rendered_clean;
                folded.applied = 0;
                folded.rebuilt = false;
                return (folded, base.persisted_seq, base.unpersisted, true);
            }
            if let Some(journal) = entries.transcript_journals.get_mut(&session) {
                if let Some(changes) = transcript_changes {
                    journal.extend(changes);
                } else if folded.rebuilt {
                    *journal = transcript::Journal::at(folded.projection.last_seq);
                }
            }
            let charged_sidecar_bytes =
                folded.sidecar.as_ref().map_or(0, |sidecar| sidecar.bytes());
            entries.insert(
                session,
                Entry {
                    registry: fold_registry,
                    charged_sidecar_bytes,
                    rendered_clean: folded.rendered_clean,
                    projection: Arc::clone(&folded.projection),
                    sidecar: folded.sidecar.clone(),
                    overlay: None,
                    view_bytes: bytes,
                    persisted_seq,
                    skipped_snapshot_seq: 0,
                    unpersisted,
                    committed_seq,
                    bytes: bytes + charged_sidecar_bytes,
                },
            );
            (folded, persisted_seq, unpersisted, true)
        }
    }

    /// Drop every entry for `sessions` (e.g. a deleted session and its
    /// descendants); unknown sessions are ignored.
    pub(crate) fn remove_all(&self, sessions: impl IntoIterator<Item = SessionId>) {
        let removed: Vec<SessionId> = sessions.into_iter().collect();
        if !removed.is_empty() {
            let _pin_guard = self
                .pin_edit
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let current = self.session_pins.load();
            if !current.is_empty() && removed.iter().any(|s| current.contains_key(s)) {
                let mut next = (**current).clone();
                for s in &removed {
                    next.remove(s);
                }
                self.session_pins.store(Arc::new(next));
            }
        }
        let mut entries = self.entries();
        for session in removed {
            entries.remove(session, 1);
            if let Some(entry) = entries.oversized.remove(&session) {
                entries.retire(&entry, 1);
            }
            entries.set_pinned_bytes(session, 0);
            entries.transcript_journals.remove(&session);
        }
        entries.reap_retained(64);
        entries.spill_target();
    }
}

fn seq_param(seq: u64) -> i64 {
    i64::try_from(seq).unwrap_or(i64::MAX)
}

fn row_seq(row: &SqliteRow) -> Result<u64, StoreError> {
    let seq: i64 = row.try_get("seq")?;
    Ok(seq.max(0) as u64)
}

fn decode_row(row: &SqliteRow, session: SessionId) -> Result<Envelope, StoreError> {
    let ts_millis: i64 = row.try_get("ts")?;
    let payload: &str = row.try_get("payload")?;
    let event = crate::store::decode_event(payload, session, row_seq(row)? as i64)?;
    Ok(Envelope {
        seq: EventSeq(row_seq(row)?),
        ts_millis,
        event,
    })
}

/// The durable snapshot of `session`, when one exists under the running
/// reducer version and signature and decodes.
pub(crate) async fn load_snapshot(
    conn: &mut SqliteConnection,
    session: SessionId,
    expected_signature: &str,
) -> Result<Option<Projection>, StoreError> {
    let row = sqlx::query(
        "SELECT reducer_version, last_seq, payload FROM projection_snapshot WHERE session_id = ?",
    )
    .bind(session.storage_key())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let version: i64 = row.try_get("reducer_version")?;
    if version != i64::from(PROJECTION_REDUCER_VERSION) {
        return Ok(None);
    }
    let last_seq: i64 = row.try_get("last_seq")?;
    let payload: &[u8] = row.try_get("payload")?;
    match Projection::decode_snapshot_with(payload, expected_signature) {
        Ok(projection) if seq_param(projection.last_seq) == last_seq => Ok(Some(projection)),
        Ok(_) => Ok(None),
        Err(error) => {
            tracing::debug!(%session, "ignoring undecodable projection snapshot: {error}");
            Ok(None)
        }
    }
}

pub(crate) async fn load_base(
    conn: &mut SqliteConnection,
    session: SessionId,
    signature: &str,
    registry: &Arc<Registry>,
) -> Result<Option<Base>, StoreError> {
    let Some(mut projection) = load_snapshot(conn, session, signature).await? else {
        return Ok(None);
    };
    let sidecar = if registry.is_empty() {
        None
    } else {
        match States::restore_async(registry, session, &mut projection).await {
            Ok(states) => Sidecar::new(states),
            // The full refold isolates a failing reducer.
            Err(error) => {
                tracing::warn!(
                    %session,
                    %error,
                    "reducer snapshot not restored; refolding the log"
                );
                return Ok(None);
            }
        }
    };
    Ok(Some(Base {
        registry: Arc::clone(registry),
        sidecar,
        rendered_clean: true,
        persisted_seq: projection.last_seq,
        unpersisted: 0,
        projection: Arc::new(projection),
        bytes: None,
    }))
}

/// Fold `session`'s log onto `base`, or the whole log when `base` is absent,
/// empty, or no longer anchored in the log.
pub(crate) async fn fold_with_states(
    conn: &mut SqliteConnection,
    session: SessionId,
    base: Option<Arc<Projection>>,
    sidecar: Option<Arc<Sidecar>>,
    rendered_clean: bool,
    stateful: Option<(Arc<Registry>, u64)>,
) -> Result<PreparedFold, StoreError> {
    let generation = stateful.as_ref().map(|(_, epoch)| *epoch);
    let registry = stateful
        .as_ref()
        .map_or_else(|| Arc::new(Registry::default()), |(r, _)| Arc::clone(r));
    let stateful = (!registry.is_empty()).then(|| Arc::clone(&registry));
    let key = session.storage_key();
    let base = base.filter(|base| base.last_seq > 0);
    if let Some(base) = &base {
        let from = base.last_seq;
        let mut anchored = false;
        let mut tail = Vec::new();
        let mut applied = 0_u64;
        {
            let mut rows = sqlx::query(
                "SELECT seq, ts, payload FROM event_log \
                 WHERE session_id = ? AND seq >= ? ORDER BY seq",
            )
            .bind(&key)
            .bind(seq_param(from))
            .fetch(&mut *conn);
            while let Some(row) = rows.try_next().await? {
                if !anchored {
                    if row_seq(&row)? != from {
                        break;
                    }
                    anchored = true;
                    continue;
                }
                let envelope = decode_row(&row, session)?;
                tail.push(envelope);
                applied += 1;
            }
        }
        if anchored {
            return Ok(PreparedFold {
                projection: Arc::clone(base),
                tail,
                applied,
                rebuilt: false,
                bytes: None,
                missing_anchor: None,
                sidecar,
                rendered_clean,
                registry,
                stateful,
                generation,
            });
        }
    }
    let mut projection = Projection::default();
    let mut tail = Vec::new();
    let mut applied = 0_u64;
    {
        let mut rows =
            sqlx::query("SELECT seq, ts, payload FROM event_log WHERE session_id = ? ORDER BY seq")
                .bind(&key)
                .fetch(&mut *conn);
        while let Some(row) = rows.try_next().await? {
            let env = decode_row(&row, session)?;
            if stateful.is_some() {
                tail.push(env);
            } else {
                projection.apply(&env);
            }
            applied += 1;
        }
    }
    crate::store::projection_size::compact_projection_extensions(&mut projection);
    Ok(PreparedFold {
        projection: Arc::new(projection),
        tail,
        applied,
        rebuilt: true,
        bytes: None,
        missing_anchor: base,
        sidecar: None,
        rendered_clean: true,
        registry,
        stateful,
        generation,
    })
}

/// Upsert a pre-encoded durable snapshot for `session` at `last_seq`.
///
struct SnapshotBuffer {
    bytes: Vec<u8>,
    limit: usize,
}

impl io::Write for SnapshotBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let needed = self.bytes.len() + buf.len();
        if needed > self.limit {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        if needed > self.bytes.capacity() {
            let capacity = needed
                .max(self.bytes.capacity().saturating_mul(2))
                .min(self.limit);
            self.bytes.reserve_exact(capacity - self.bytes.len());
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn encode_snapshot_bounded(
    projection: &Projection,
    signature: &str,
    limit: usize,
) -> Result<Vec<u8>, StoreError> {
    let mut buffer = SnapshotBuffer {
        bytes: Vec::new(),
        limit,
    };
    projection.write_snapshot_with(&mut buffer, signature)?;
    Ok(buffer.bytes)
}

pub(super) fn is_snapshot_too_large(error: &StoreError) -> bool {
    matches!(error, StoreError::Json(error) if error.io_error_kind() == Some(io::ErrorKind::FileTooLarge))
}

/// Written only while the anchor event still exists, so a snapshot racing a
/// `delete_session` is a no-op. An older fold cannot replace a newer snapshot.
pub(crate) async fn persist_snapshot(
    conn: &mut SqliteConnection,
    session: SessionId,
    last_seq: u64,
    payload: &[u8],
) -> Result<bool, StoreError> {
    let key = session.storage_key();
    let last_seq = seq_param(last_seq);
    let result = sqlx::query(
        "INSERT INTO projection_snapshot (session_id, reducer_version, last_seq, payload) \
         SELECT ?1, ?2, ?3, ?4 \
         WHERE EXISTS (SELECT 1 FROM event_log WHERE seq = ?3 AND session_id = ?1) \
         ON CONFLICT(session_id) DO UPDATE SET \
             reducer_version = excluded.reducer_version, \
             last_seq = excluded.last_seq, \
             payload = excluded.payload
         WHERE excluded.last_seq >= projection_snapshot.last_seq",
    )
    .bind(key)
    .bind(i64::from(PROJECTION_REDUCER_VERSION))
    .bind(last_seq)
    .bind(payload)
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected() != 0)
}

/// Returns whether a bundle view changed and whether a reducer failed.
#[allow(clippy::too_many_arguments)]
fn apply_stateful_tail<'a>(
    session: SessionId,
    projection: &mut Projection,
    bytes: &mut usize,
    states: &mut Arc<States>,
    stateful: &Registry,
    events: impl Iterator<Item = &'a Envelope>,
    mut journal: Option<&mut transcript::Journal>,
) -> (bool, bool) {
    let mut events = events.peekable();
    let mut batch = Vec::new();
    let mut any_dirty = false;
    let mut failed = BTreeSet::new();
    while let Some(event) = events.next() {
        let from = projection.last_seq;
        if event.seq.0 <= from {
            continue;
        }
        let Some((owner, route)) = stateful.route(event) else {
            projection_size::apply(projection, bytes, event);
            if let Some(journal) = &mut journal {
                journal.record(from, projection.last_seq, &event.event);
            }
            continue;
        };
        batch.push(event);
        while batch.len() < crate::store::STATEFUL_REDUCER_BATCH_EVENTS
            && let Some(next) =
                events.next_if(|next| stateful.route(next).map(|(owner, _)| owner) == Some(owner))
        {
            batch.push(next);
        }
        for event in &batch {
            let from = projection.last_seq;
            if stateful.owns(owner) {
                projection.last_seq = event.seq.0;
            } else {
                projection_size::apply(projection, bytes, event);
            }
            if let Some(journal) = &mut journal {
                journal.record(from, projection.last_seq, &event.event);
            }
        }
        let (overrides, dirty) = States::apply(states, session, route, &batch, &mut failed);
        any_dirty |= dirty;
        batch.clear();
        if !overrides.is_empty() {
            replace_tool_outputs(projection, overrides);
            *bytes = projection_size::projection_bytes(projection);
        }
    }
    // A failed owner's earlier view must not outlive its dropped generation.
    projection
        .extensions
        .retain(|owner, _| !failed.contains(owner));
    (any_dirty, !failed.is_empty())
}

#[allow(clippy::too_many_arguments)]
async fn apply_stateful_tail_async<'a>(
    session: SessionId,
    projection: &mut Projection,
    bytes: &mut usize,
    states: &mut Arc<States>,
    stateful: &'a Registry,
    events: &'a [&'a Envelope],
    mut journal: Option<&mut transcript::Journal>,
) -> (bool, bool) {
    let mut i = 0;
    let mut any_dirty = false;
    let mut failed = BTreeSet::new();
    while i < events.len() {
        let event = events[i];
        let from = projection.last_seq;
        if event.seq.0 <= from {
            i += 1;
            continue;
        }
        let Some((owner, route)) = stateful.route(event) else {
            projection_size::apply(projection, bytes, event);
            if let Some(journal) = &mut journal {
                journal.record(from, projection.last_seq, &event.event);
            }
            i += 1;
            continue;
        };
        let mut end = i + 1;
        while end < events.len()
            && end - i < crate::store::STATEFUL_REDUCER_BATCH_EVENTS
            && stateful.route(events[end]).map(|(owner, _)| owner) == Some(owner)
        {
            end += 1;
        }
        let batch = &events[i..end];
        for event in batch {
            let from = projection.last_seq;
            if stateful.owns(owner) {
                projection.last_seq = event.seq.0;
            } else {
                projection_size::apply(projection, bytes, event);
            }
            if let Some(journal) = &mut journal {
                journal.record(from, projection.last_seq, &event.event);
            }
        }
        let (overrides, dirty) =
            States::apply_async(states, session, route, batch, &mut failed).await;
        any_dirty |= dirty;
        if !overrides.is_empty() {
            replace_tool_outputs(projection, overrides);
            *bytes = projection_size::projection_bytes(projection);
        }
        i = end;
    }
    // A failed owner's earlier view must not outlive its dropped generation.
    projection
        .extensions
        .retain(|owner, _| !failed.contains(owner));
    (any_dirty, !failed.is_empty())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use hya_native_v3_wire::domain::{Event, Projection, SessionId};

    use crate::store::{SessionStore, append_event_in_transaction, replay_projection};

    async fn titled(store: &SessionStore, session: SessionId) {
        store
            .append_event(
                session,
                &Event::SessionTitled {
                    session,
                    title: "x".repeat(4096),
                },
            )
            .await
            .unwrap();
        store.read_projection_shared(session).await.unwrap();
    }

    #[test]
    fn bounded_snapshot_uses_the_same_encoding_and_rejects_an_extra_byte() {
        let mut projection = Projection::default();
        projection.session.title = Some("x".repeat(4096));
        let encoded = projection.encode_snapshot_with("test").unwrap();
        let limit = encoded.len();
        assert_eq!(
            super::encode_snapshot_bounded(&projection, "test", limit).unwrap(),
            encoded,
        );
        let error = super::encode_snapshot_bounded(&projection, "test", limit - 1).unwrap_err();
        assert!(super::is_snapshot_too_large(&error));
        let mut buffer = super::SnapshotBuffer {
            bytes: Vec::new(),
            limit: limit / 2,
        };
        projection
            .write_snapshot_with(&mut buffer, "test")
            .unwrap_err();
        assert!(buffer.bytes.capacity() <= buffer.limit);
        assert!(buffer.bytes.len() < buffer.limit);
    }

    fn seed_titled(cache: &super::ProjectionCache, session: SessionId, len: usize) {
        let mut proj = Projection {
            last_seq: 1,
            ..Projection::default()
        };
        proj.session.title = Some("x".repeat(len));
        let bytes = super::projection_size::projection_bytes(&proj);
        cache.entries().insert(
            session,
            super::Entry {
                registry: cache.stateful(),
                projection: std::sync::Arc::new(proj),
                sidecar: None,
                charged_sidecar_bytes: 0,
                rendered_clean: true,
                overlay: None,
                view_bytes: bytes,
                persisted_seq: 0,
                skipped_snapshot_seq: 0,
                unpersisted: 1,
                committed_seq: Some(1),
                bytes,
            },
        );
    }

    #[test]
    fn cache_accounting_lru_eviction_and_oversized_pin_spill() {
        use hya_native_v3_wire::domain::{Envelope, EventSeq, MessageId, PartId, Role};
        use std::sync::Arc;

        // 1. Core batches charge only current projection bytes.
        {
            let cache = Arc::new(super::ProjectionCache::new());
            let session = SessionId::new();
            seed_titled(&cache, session, 4096);
            let initial_seq = cache.get(session).unwrap().projection.last_seq;
            let message = MessageId::new();
            let part = PartId::new();
            let registry = cache.stateful();
            for (i, event) in [
                Event::MessageStarted {
                    session,
                    message,
                    role: Role::Assistant,
                    agent: None,
                    model: None,
                },
                Event::TextStart {
                    session,
                    message,
                    part,
                },
                Event::TextDelta {
                    session,
                    message,
                    part,
                    delta: "x".repeat(4096),
                },
                Event::TextReplace {
                    session,
                    message,
                    part,
                    text: "short".into(),
                },
                Event::PartDeleted {
                    session,
                    message,
                    part,
                },
            ]
            .into_iter()
            .enumerate()
            {
                let event = Envelope {
                    event,
                    seq: EventSeq(initial_seq + 1 + i as u64),
                    ts_millis: 0,
                };
                let held = (i == 3).then(|| cache.get(session).unwrap());
                cache.apply_core_sessions_in_place(
                    &[(session, vec![&event])].into(),
                    &registry,
                    &mut Vec::new(),
                );
                let base = cache.get(session).unwrap();
                let measured = super::projection_size::projection_bytes(&base.projection);
                assert_eq!(base.bytes, Some(measured));
                assert_eq!(base.projection.last_seq, event.seq.0);
                drop(held);
                assert_eq!(cache.bytes(), measured);
            }
        }

        // 2. Oversized spill candidates are bounded and released with their pins.
        {
            let cache = Arc::new(super::ProjectionCache::new());
            cache.set_budget(50_000);
            let registry = cache.stateful();
            let sessions: [SessionId; 8] = std::array::from_fn(|_| SessionId::new());
            let mut pins = Vec::new();
            for session in sessions {
                pins.push(cache.pin(session));
                seed_titled(&cache, session, 4096);
            }
            for session in sessions {
                let base = cache.get(session).unwrap();
                let event = Envelope {
                    seq: EventSeq(base.projection.last_seq + 1),
                    ts_millis: 0,
                    event: Event::SessionTitled {
                        session,
                        title: "x".repeat(75_000),
                    },
                };
                drop(base);
                cache.apply_core_sessions_in_place(
                    &[(session, vec![&event])].into(),
                    &registry,
                    &mut Vec::new(),
                );
                let entries = cache.entries();
                assert_eq!(entries.oversized.len(), 1);
                assert!(entries.oversized.contains_key(&session));
            }
            let mut changes = cache.track_transcript(sessions[0]);
            cache.remove_all([sessions[0]]);
            assert!(changes.take(0, 1).is_none());
            drop(pins);
            let entries = cache.entries();
            assert!(entries.oversized.is_empty());
            assert!(entries.pins.is_empty());
            assert_eq!(entries.pinned_bytes, 0);
            assert_eq!(entries.total_bytes(), 0);
        }

        // 3. Idle LRU evicts before reference-counted pins.
        {
            let mut sample = Projection {
                last_seq: 1,
                ..Projection::default()
            };
            sample.session.title = Some("x".repeat(4096));
            let entry_bytes = super::projection_size::projection_bytes(&sample);
            let budget = entry_bytes * 3;
            let cache = Arc::new(super::ProjectionCache::new());
            cache.set_budget(budget);
            let [active, older, newer, incoming, last] = std::array::from_fn(|_| SessionId::new());
            seed_titled(&cache, active, 4096);
            let first = cache.pin(active);
            let second = cache.pin(active);
            drop(first);
            seed_titled(&cache, older, 4096);
            seed_titled(&cache, newer, 4096);
            assert!(cache.get(older).is_some(), "touch older before eviction");
            seed_titled(&cache, incoming, 4096);
            assert!(cache.get(newer).is_none());
            assert!(cache.get(older).is_some());
            assert!(cache.get(active).is_some());
            drop(second);
            // Make active the least recently used idle entry.
            assert!(cache.get(older).is_some());
            assert!(cache.get(incoming).is_some());
            seed_titled(&cache, last, 4096);
            assert!(cache.get(active).is_none());
            assert_eq!(cache.bytes(), budget);
        }
    }

    #[tokio::test]
    async fn pinned_pressure_snapshots_unheld_lru_and_releasing_waiting_pin_clears_demand() {
        // 1. Pinned pressure snapshots unheld LRU before evicting.
        {
            let store = SessionStore::connect_memory()
                .await
                .unwrap()
                .with_projection_cache_budget(std::num::NonZeroUsize::new(10_000).unwrap());
            let [first, second, incoming] = std::array::from_fn(|_| SessionId::new());
            let pins = [first, second, incoming].map(|id| store.pin_projection(id));
            titled(&store, first).await;
            let held = store.read_projection_shared(first).await.unwrap();
            titled(&store, second).await;
            assert!(store.projections.entries().pinned.contains_key(&second));
            titled(&store, incoming).await;
            assert!(store.projection_cache_under_pressure());
            assert!(store.projection_cache_bytes() <= 10_000);
            let mut conn = store.read_pool.acquire().await.unwrap();
            assert!(
                super::load_snapshot(&mut conn, second, "")
                    .await
                    .unwrap()
                    .is_some()
            );
            assert!(store.projections.get(second).is_none());
            assert!(store.projections.get(first).is_some());
            drop(conn);
            drop(held);
            assert_eq!(
                store
                    .read_projection(incoming)
                    .await
                    .unwrap()
                    .session
                    .title
                    .unwrap()
                    .len(),
                4096
            );
            drop(pins);
            assert!(!store.projection_cache_under_pressure());
        }

        // 2. Releasing a waiting pin clears stale spill demand.
        {
            let store = SessionStore::connect_memory()
                .await
                .unwrap()
                .with_projection_cache_budget(std::num::NonZeroUsize::new(6_000).unwrap());
            let active = SessionId::new();
            let waiting = SessionId::new();
            let _active = store.pin_projection(active);
            let pending = store.pin_projection(waiting);
            titled(&store, active).await;
            let held = store.read_projection_shared(active).await.unwrap();
            titled(&store, waiting).await;
            assert!(store.projections.needs_spill());
            drop(pending);
            drop(held);
            store
                .projections
                .spill_pinned(&store.writer_pool, crate::store::WRITE_TIMEOUT)
                .await;
            assert!(!store.projections.needs_spill());
            assert!(store.projections.get(active).is_some());
            let mut conn = store.read_pool.acquire().await.unwrap();
            assert!(
                super::load_snapshot(&mut conn, active, "")
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn retired_projection_versions_charge_budget_until_readers_drop() {
        let _file_store = crate::store::file_store_test_lock().await;
        let bytes = super::projection_size::projection_bytes(&Projection::default()) + 4096;
        let budget = 13 * bytes;
        let db = std::env::temp_dir().join(format!("hya-cow-{}/state.db", SessionId::new()));
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let store = SessionStore::connect(db.to_str().unwrap())
            .await
            .unwrap()
            .with_projection_cache_budget(std::num::NonZeroUsize::new(budget).unwrap());
        let session = SessionId::new();
        let _pin = store.pin_projection(session);
        titled(&store, session).await;
        let mut readers = Vec::new();
        for _ in 0..12 {
            readers.push(store.read_projection_shared(session).await.unwrap());
            store
                .append_event(
                    session,
                    &Event::SessionTitled {
                        session,
                        title: "y".repeat(4096),
                    },
                )
                .await
                .unwrap();
            assert_eq!(store.projection_cache_bytes(), bytes * (readers.len() + 1));
        }
        assert!(store.projection_cache_under_pressure());
        drop(readers);
        assert_eq!(store.projection_cache_bytes(), bytes);
        assert!(!store.projection_cache_under_pressure());
        drop(_pin);
        store.writer_pool.close().await;
        drop(store);
        std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn sole_growing_pinned_projection_checkpoints_without_a_read() {
        let _file_store = crate::store::file_store_test_lock().await;
        let db = std::env::temp_dir().join(format!("hya-spill-{}/state.db", SessionId::new()));
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let store = SessionStore::connect(db.to_str().unwrap())
            .await
            .unwrap()
            .with_projection_cache_budget(std::num::NonZeroUsize::new(6_000).unwrap());
        let session = SessionId::new();
        let _pin = store.pin_projection(session);
        titled(&store, session).await;
        store
            .append_event(
                session,
                &Event::SessionTitled {
                    session,
                    title: "z".repeat(12_000),
                },
            )
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let mut conn = store.read_pool.acquire().await.unwrap();
                if let Some(snapshot) = super::load_snapshot(&mut conn, session, "").await.unwrap()
                {
                    assert_eq!(snapshot.session.title.unwrap().len(), 12_000);
                    break;
                }
                tokio::task::yield_now().await;
            }
            while store.projection_cache_bytes() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        drop(_pin);
        store.writer_pool.close().await;
        drop(store);
        std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn read_only_fold_purges_a_deleted_cached_pin() {
        let _file_store = crate::store::file_store_test_lock().await;
        let db =
            std::env::temp_dir().join(format!("hya-cache-delete-{}/state.db", SessionId::new()));
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let writer = SessionStore::connect(db.to_str().unwrap()).await.unwrap();
        let reader = SessionStore::connect_read_only(db.to_str().unwrap())
            .await
            .unwrap()
            .with_projection_cache_budget(std::num::NonZeroUsize::new(5_000).unwrap());
        let session = SessionId::new();
        let _pin = reader.pin_projection(session);
        titled(&writer, session).await;
        assert_eq!(
            reader
                .read_projection_shared(session)
                .await
                .unwrap()
                .last_seq,
            1
        );
        assert!(reader.projection_cache_under_pressure());
        assert!(writer.delete_session(session).await.unwrap());
        assert_eq!(
            reader
                .read_projection_shared(session)
                .await
                .unwrap()
                .last_seq,
            0
        );
        assert_eq!(reader.projection_cache_bytes(), 0);
        assert!(!reader.projection_cache_under_pressure());
        drop(_pin);
        writer.writer_pool.close().await;
        drop((reader, writer));
        std::fs::remove_dir_all(db.parent().unwrap()).unwrap();
    }

    /// A fold inside a writer transaction starts from the cache and sees the
    /// transaction's own events, but a rolled-back event never reaches the
    /// cache that later reads start from.
    #[tokio::test]
    async fn transaction_fold_sees_own_events_without_poisoning_the_cache() {
        let store = SessionStore::connect_memory().await.unwrap();
        let session = SessionId::new();
        for title in ["one", "two", "three"] {
            store
                .append_event(
                    session,
                    &Event::SessionTitled {
                        session,
                        title: title.into(),
                    },
                )
                .await
                .unwrap();
        }
        let committed = store.read_projection(session).await.unwrap();
        assert!(
            store.projections.get(session).is_some(),
            "read warmed the cache"
        );

        let mut tx = store.begin_transaction().await.unwrap();
        append_event_in_transaction(
            &mut tx,
            session,
            Event::SessionTitled {
                session,
                title: "uncommitted".into(),
            },
        )
        .await
        .unwrap();
        let inside = replay_projection(&store.projections, &mut tx, session)
            .await
            .unwrap();
        assert_eq!(inside.session.title.as_deref(), Some("uncommitted"));
        tx.rollback().await.unwrap();

        assert_eq!(store.read_projection(session).await.unwrap(), committed);
        assert_eq!(
            store.read_projection(session).await.unwrap(),
            Projection::from_events(&store.replay(session).await.unwrap())
        );
    }

    #[test]
    fn mark_persisted_never_reinserts_removed_or_stale_entry() {
        let cache = super::ProjectionCache::new();
        let session = SessionId::new();
        seed_titled(&cache, session, 3);
        let last_seq = cache.get(session).unwrap().projection.last_seq;
        let epoch = cache.reducers_epoch();

        // Removing the entry (e.g. unconfirmed raw tx release) prevents mark_persisted from inserting.
        cache.remove_all([session]);
        cache.mark_persisted(session, last_seq, epoch);
        assert!(
            cache.get(session).is_none(),
            "mark_persisted must never re-insert a removed cache entry"
        );

        // Warm at last_seq: mismatching sequence leaves counters untouched; matching resets unpersisted.
        seed_titled(&cache, session, 3);
        cache.mark_persisted(session, last_seq + 1, epoch);
        assert_eq!(cache.get(session).unwrap().persisted_seq, 0);
        cache.mark_persisted(session, last_seq, epoch);
        let updated = cache.get(session).unwrap();
        assert_eq!(updated.persisted_seq, last_seq);
        assert_eq!(updated.unpersisted, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dirty_materialization_leaves_unrelated_cache_reads_available() {
        use super::{Entry, Envelope, EventSeq, ProjectionCache, projection_size};
        use std::sync::Arc;

        let cache = Arc::new(ProjectionCache::new());
        let [dirty, other] = [SessionId::new(), SessionId::new()];
        let base = Arc::new(Projection {
            last_seq: 1,
            extensions: std::collections::BTreeMap::from([(
                "shared".into(),
                serde_json::json!("old"),
            )]),
            ..Projection::default()
        });
        let bytes = projection_size::projection_bytes(&base);
        for session in [dirty, other] {
            cache.entries().insert(
                session,
                Entry {
                    registry: cache.stateful(),
                    projection: Arc::clone(&base),
                    sidecar: None,
                    charged_sidecar_bytes: 0,
                    rendered_clean: true,
                    overlay: None,
                    view_bytes: bytes,
                    persisted_seq: 0,
                    skipped_snapshot_seq: 0,
                    unpersisted: 0,
                    committed_seq: Some(1),
                    bytes,
                },
            );
        }
        let update = move |seq, title: &str| Envelope {
            seq: EventSeq(seq),
            ts_millis: 1,
            event: hya_native_v3_wire::domain::Event::SessionTitled {
                session: dirty,
                title: title.into(),
            },
        };
        cache.apply_envelope(dirty, &update(2, "dirty"), true);
        let (entered, running) = tokio::sync::oneshot::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        *cache.materialization_pause.lock().unwrap() = Some(Box::new(move || {
            entered.send(()).unwrap();
            paused.recv().unwrap();
        }));
        let read = tokio::task::spawn_blocking({
            let cache = Arc::clone(&cache);
            move || cache.verified_projection(dirty, 0).unwrap()
        });
        running.await.unwrap();
        let concurrent = tokio::task::spawn_blocking({
            let cache = Arc::clone(&cache);
            move || {
                assert_eq!(cache.verified_projection(other, 0).unwrap().last_seq, 1);
                cache.apply_envelope(dirty, &update(3, "newer"), true);
            }
        });
        let result = tokio::time::timeout(std::time::Duration::from_secs(1), concurrent).await;
        resume.send(()).unwrap();
        result
            .expect("unrelated read and write completed during materialization")
            .unwrap();
        assert_eq!(read.await.unwrap().last_seq, 2);
        assert_eq!(cache.verified_projection(dirty, 0).unwrap().last_seq, 3);
    }
}
