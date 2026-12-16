//! Encoded HTTP message responses only. Session metadata belongs to the application.
use super::{lock, with_lock};
use axum::body::Bytes;
use hashlink::LinkedHashMap;
use hya_domain::domain::{MessageId, MessageProjection, Projection, SessionId};
use std::sync::{Arc, Mutex, Weak};

#[derive(Default)]
pub(super) struct MessageCache {
    messages: Mutex<MessageCacheInner>,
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

impl MessageCache {
    pub(super) fn forget_sessions(&self, sessions: &[SessionId]) {
        if sessions.is_empty() {
            return;
        }
        let mut g = lock(&self.messages);
        g.responses.retain(|k, _| !sessions.contains(&k.session));
        g.messages.retain(|(s, _), _| !sessions.contains(s));
    }
}

with_lock!(MessageCache, |c| &c.messages => {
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
