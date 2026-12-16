//! Derived HTTP responses and session ancestry. Projection replay remains the source of truth.
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak};

use axum::body::Bytes;
use hashlink::LinkedHashMap;
use hya_api::v2 as pb;
use hya_native_v3_wire::domain::{MessageId, MessageProjection, ProjectId, Projection, SessionId};

use super::{lock, with_lock};
use crate::engine::TurnBinding;
use crate::provider::ReasoningEffort;
use hya_app::app::service_storage::SessionQueries;
use hya_session::store::SessionInfo;

fn rlock<T>(m: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(PoisonError::into_inner)
}
fn wlock<T>(m: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Default)]
pub(super) struct SessionParents {
    parents: Arc<RwLock<HashMap<SessionId, Option<SessionId>>>>,
}
impl SessionParents {
    pub(super) fn record_parent(&self, s: SessionId, p: Option<SessionId>) {
        if rlock(&self.parents).contains_key(&s) {
            return;
        }
        wlock(&self.parents).entry(s).or_insert(p);
    }
    pub(super) fn forget_session(&self, s: SessionId) {
        self.forget_sessions(&[s]);
    }
    pub(super) fn forget_sessions(&self, sessions: &[SessionId]) {
        let mut p = wlock(&self.parents);
        for s in sessions {
            p.remove(s);
        }
    }
    pub(super) fn fast_parent(
        &self,
        store: &dyn SessionQueries,
        session: SessionId,
    ) -> Option<Option<SessionId>> {
        if let Some(&p) = rlock(&self.parents).get(&session) {
            return Some(p);
        }
        store.cached_parent_fast(session)
    }
    pub(super) fn fast_root(
        &self,
        store: &dyn SessionQueries,
        session: SessionId,
    ) -> Option<SessionId> {
        let mut cur = session;
        for _ in 0..32 {
            match self.fast_parent(store, cur)? {
                Some(parent) => cur = parent,
                None => return Some(cur),
            }
        }
        None
    }
    pub(super) async fn resolve_parent(
        &self,
        store: &dyn SessionQueries,
        session: SessionId,
    ) -> Option<Option<SessionId>> {
        if let Some(p) = self.fast_parent(store, session) {
            return Some(p);
        }
        let proj = store.read_projection_core(session).await.ok()?;
        proj.session.id?;
        let p = proj.session.parent;
        wlock(&self.parents).entry(session).or_insert(p);
        Some(p)
    }
}

pub(super) type ScannedRow = (SessionInfo, Arc<Projection>);

const MAX_CACHED_SESSIONS: usize = 512;
const MAX_CACHED_ROOT_META: usize = 256;

pub(super) type MetadataEpoch = (u64, u64);

#[derive(Default)]
pub(super) struct EffortPrefs {
    pub(super) agent: BTreeMap<String, ReasoningEffort>,
    pub(super) model: BTreeMap<(String, String), ReasoningEffort>,
}

#[derive(Clone)]
pub(super) struct CachedRootMeta {
    pub(super) epoch: MetadataEpoch,
    pub(super) outdated: bool,
    pub(super) binding: TurnBinding,
    pub(super) perm_mode: Option<String>,
}

type SessionTimes = (i64, i64);
type RootKey = (SessionId, Option<ProjectId>, String);

pub(super) struct SessionEntry {
    proj: Weak<Projection>,
    last_seq: u64,
    times: SessionTimes,
    info: pb::SessionInfo,
}

impl SessionEntry {
    pub(super) fn new(proj: &Arc<Projection>, times: SessionTimes, info: pb::SessionInfo) -> Self {
        Self {
            proj: Arc::downgrade(proj),
            last_seq: proj.last_seq,
            times,
            info,
        }
    }
}

#[derive(Default)]
struct SessionMetadataCacheInner {
    effort_prefs: Option<(MetadataEpoch, Arc<EffortPrefs>)>,
    root_meta: LinkedHashMap<RootKey, CachedRootMeta>,
    sessions: LinkedHashMap<SessionId, (MetadataEpoch, SessionEntry)>,
}

/// These caches cover the same sessions, but use independent locks. Never
/// hold a message lock while calling into the metadata cache or vice versa.
#[derive(Default)]
pub(super) struct SessionCache {
    messages: Mutex<MessageCacheInner>,
    metadata: Mutex<SessionMetadataCacheInner>,
}

// A Weak keeps the old allocation reserved even when its strong references
// are gone. Compare allocation identity without creating a second Weak.
fn same_snapshot(saved: &Weak<Projection>, current: &Arc<Projection>) -> bool {
    std::ptr::eq(saved.as_ptr(), Arc::as_ptr(current))
}

fn trim<K: Eq + std::hash::Hash, V>(entries: &mut LinkedHashMap<K, V>, limit: usize) {
    while entries.len() > limit {
        entries.pop_front();
    }
}

with_lock!(SessionCache, |c| &c.metadata => {
    pub(super) fn get_effort_prefs(&self, epoch: MetadataEpoch) -> Option<Arc<EffortPrefs>> |g| {
        g.effort_prefs.as_ref().filter(|(e, _)| *e == epoch).map(|(_, p)| Arc::clone(p))
    }
    pub(super) fn put_effort_prefs(&self, epoch: MetadataEpoch, prefs: Arc<EffortPrefs>) |g| {
        g.effort_prefs = Some((epoch, prefs));
    }
    pub(super) fn get_root_meta(&self, epoch: MetadataEpoch, key: &RootKey) -> Option<CachedRootMeta> |g| {
        let entry = g.root_meta.to_back(key)?;
        (entry.epoch == epoch).then(|| entry.clone())
    }
    pub(super) fn put_root_meta(&self, key: RootKey, meta: CachedRootMeta) |g| {
        g.root_meta.insert(key, meta);
        trim(&mut g.root_meta, MAX_CACHED_ROOT_META);
    }
    pub(super) fn set_root_perm_mode(&self, epoch: MetadataEpoch, key: &RootKey, mode: String) |g| {
        if let Some(entry) = g.root_meta.get_mut(key)
            && entry.epoch == epoch
        {
            entry.perm_mode = Some(mode);
        }
    }

    pub(super) fn get_session(&self, epoch: MetadataEpoch, session: SessionId,
        proj: &Arc<Projection>, times: SessionTimes, busy: bool) -> Option<pb::SessionInfo> |g| {
        g.lookup(epoch, session, proj, times, || busy)
    }
    pub(super) fn get_sessions_batch(&self, epoch: MetadataEpoch, rows: &[&ScannedRow],
        is_busy: impl Fn(SessionId) -> bool) -> Vec<Option<pb::SessionInfo>> |g| {
        rows.iter().map(|(r, p)| {
            let times = (r.started_millis, r.updated_millis);
            g.lookup(epoch, r.session, p, times, || is_busy(r.session))
        }).collect()
    }
    pub(super) fn put_session(&self, epoch: MetadataEpoch, session: SessionId,
        proj: &Arc<Projection>, times: SessionTimes, info: pb::SessionInfo) |g| {
        g.sessions.insert(session, (epoch, SessionEntry::new(proj, times, info)));
        trim(&mut g.sessions, MAX_CACHED_SESSIONS);
    }
});

impl SessionMetadataCacheInner {
    fn lookup(
        &mut self,
        epoch: MetadataEpoch,
        session: SessionId,
        proj: &Arc<Projection>,
        times: SessionTimes,
        busy: impl FnOnce() -> bool,
    ) -> Option<pb::SessionInfo> {
        let (cached_epoch, entry) = self.sessions.to_back(&session)?;
        if *cached_epoch != epoch
            || entry.last_seq != proj.last_seq
            || entry.times != times
            || !same_snapshot(&entry.proj, proj)
        {
            return None;
        }
        let mut info = entry.info.clone();
        info.busy = busy();
        Some(info)
    }
}

const MAX_CACHED_MESSAGE_RESPONSES: usize = 64;
const MAX_CACHED_MESSAGE_JSONS: usize = 1024;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct MessagesQueryKey {
    pub(super) session: SessionId,
    pub(super) tail: u32,
    pub(super) before: String,
    pub(super) cursor: String,
    pub(super) limit: u32,
}

struct CachedResponse {
    proj: Weak<Projection>,
    last_seq: u64,
    etag: String,
    body: Bytes,
}

struct CachedMessage {
    /// Exact projected message snapshot used to produce `json`. Comparing the
    /// full `MessageProjection` prevents stale HTTP cache hits on same-ms
    /// equal-length `TextReplace` or any other in-place part/metadata mutation.
    message: MessageProjection,
    json: Bytes,
}

#[derive(Default)]
struct MessageCacheInner {
    responses: LinkedHashMap<MessagesQueryKey, CachedResponse>,
    messages: LinkedHashMap<(SessionId, MessageId), CachedMessage>,
}

impl SessionCache {
    pub(super) fn put_sessions_batch(
        &self,
        epoch: MetadataEpoch,
        entries: Vec<(SessionId, SessionEntry)>,
    ) {
        if entries.is_empty() {
            return;
        }
        let mut g = lock(&self.metadata);
        for (session, entry) in entries {
            g.sessions.insert(session, (epoch, entry));
        }
        trim(&mut g.sessions, MAX_CACHED_SESSIONS);
    }

    pub(super) fn forget_sessions(&self, sessions: &[SessionId]) {
        if sessions.is_empty() {
            return;
        }
        {
            let mut g = lock(&self.messages);
            g.responses.retain(|k, _| !sessions.contains(&k.session));
            g.messages.retain(|(s, _), _| !sessions.contains(s));
        }
        let mut g = lock(&self.metadata);
        for s in sessions {
            g.sessions.remove(s);
        }
        g.root_meta
            .retain(|(root, _, _), _| !sessions.contains(root));
    }
}

with_lock!(SessionCache, |c| &c.messages => {
    pub(super) fn get_response(&self, key: &MessagesQueryKey, proj: &Arc<Projection>)
        -> Option<(Bytes, String)> |g| {
        let entry = g.responses.to_back(key)?;
        (entry.last_seq == proj.last_seq && same_snapshot(&entry.proj, proj))
            .then(|| (entry.body.clone(), entry.etag.clone()))
    }

    pub(super) fn get_messages_batch(&self, session: SessionId, slice: &[MessageProjection],
        cacheable: &[bool]) -> Vec<Option<Bytes>> |g| {
        slice.iter().zip(cacheable).map(|(m, &can_cache)| {
            if !can_cache {
                return None;
            }
            let entry = g.messages.to_back(&(session, m.id))?;
            (entry.message == *m).then(|| entry.json.clone())
        }).collect()
    }

    pub(super) fn put_response_and_messages(&self, session: SessionId,
        new_messages: Vec<(MessageId, MessageProjection, Bytes)>, key: MessagesQueryKey,
        proj: &Arc<Projection>, etag: String, body: Bytes) |g| {
        for (id, message, json) in new_messages {
            g.messages.insert((session, id), CachedMessage { message, json });
        }
        trim(&mut g.messages, MAX_CACHED_MESSAGE_JSONS);
        g.responses.insert(key, CachedResponse {
            proj: Arc::downgrade(proj),
            last_seq: proj.last_seq,
            etag,
            body,
        });
        trim(&mut g.responses, MAX_CACHED_MESSAGE_RESPONSES);
    }
});
