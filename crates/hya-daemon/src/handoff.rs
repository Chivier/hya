//! Cross-binary Tier 2 server hot-reload IPC: Unix control socket, `SCM_RIGHTS` FD
//! handoff, delegated SQLite write transport, and zero-overhead draining peer routing.
//!
//! In steady state (when no predecessor server is draining), [`DrainingPeers`] checks a
//! single `AtomicBool::load(Ordering::Relaxed)` and returns `None` with zero lock or
//! allocation overhead.

mod protocol;
mod transport;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Result, bail};
use arc_swap::ArcSwap;
use futures::future::BoxFuture;
use hya_domain::domain::{Envelope, Event, FinishCause, SessionId};
use hya_store::store::{
    BundleClaim, BundleStateEntry, DelegatedWriteTransport, GuardedAppend, SavedPermission,
    SessionStore, StoreError,
};
use tokio::io::AsyncReadExt as _;
use tokio::net::UnixStream;
use tokio::sync::{Notify, mpsc, oneshot};

pub use protocol::*;
pub use transport::*;

// Keep existing host log filters valid across the crate boundary.
const LOG_TARGET: &str = "hya_backend::daemon_handoff";

// --- DrainingPeers Registry (on $G_{new}$) ---

/// Callback executed on $G_{new}$ whenever $G_{old}$ commits delegated events so $G_{new}$'s
/// `EventBus` and SSE/gRPC subscribers receive live updates seamlessly.
pub type EnvelopePublisher = Arc<dyn Fn(&[Envelope]) + Send + Sync>;

/// Handle to one live draining predecessor server process ($G_{old}$) connected to $G_{new}$.
pub struct DrainingPeerHandle {
    pub instance_id: String,
    pub drain_url: String,
    tx: mpsc::UnboundedSender<PeerCommand>,
    cleanly_drained: AtomicBool,
    task: Mutex<Option<tokio::task::JoinHandle<Option<UnixStream>>>>,
}

fn clean_drain_fallback(req: &NewToOldReq) -> NewToOldResp {
    match req {
        NewToOldReq::CancelSession { .. } => NewToOldResp::Bool(false),
        NewToOldReq::UnpinAndReloadSession { session, .. } => {
            NewToOldResp::ReloadUnpin(ReloadUnpinResult {
                unpinned: true,
                busy: false,
                unpinned_sessions: vec![*session],
            })
        }
        NewToOldReq::Ping => NewToOldResp::Unit,
    }
}

enum PeerCommand {
    Call(NewToOldReq, oneshot::Sender<NewToOldResp>),
    Suspend,
}

pub type SuspendedPeers = Vec<(InheritedDrainPeer, UnixStream)>;

impl std::fmt::Debug for DrainingPeerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DrainingPeerHandle")
            .field("instance_id", &self.instance_id)
            .field("drain_url", &self.drain_url)
            .finish_non_exhaustive()
    }
}

impl DrainingPeerHandle {
    async fn call(&self, req: NewToOldReq) -> Result<NewToOldResp> {
        let fallback = clean_drain_fallback(&req);
        let (tx, rx) = oneshot::channel();
        if self.tx.send(PeerCommand::Call(req, tx)).is_err() {
            if self.cleanly_drained.load(Ordering::Acquire) {
                return Ok(fallback);
            }
            bail!("draining peer {} disconnected", self.instance_id);
        }
        match rx.await {
            Ok(resp) => Ok(resp),
            Err(_) if self.cleanly_drained.load(Ordering::Acquire) => Ok(fallback),
            Err(_) => bail!("draining peer {} closed before answering", self.instance_id),
        }
    }

    pub async fn cancel_session(&self, session: SessionId) -> Result<bool> {
        match self.call(NewToOldReq::CancelSession { session }).await? {
            NewToOldResp::Bool(v) => Ok(v),
            NewToOldResp::Err(msg) => bail!("{msg}"),
            other => bail!("unexpected CancelSession response: {other:?}"),
        }
    }

    pub async fn unpin_and_reload_session(
        &self,
        session: SessionId,
        force_cancel: bool,
    ) -> Result<ReloadUnpinResult> {
        match self
            .call(NewToOldReq::UnpinAndReloadSession {
                session,
                force_cancel,
            })
            .await?
        {
            NewToOldResp::ReloadUnpin(v) => Ok(v),
            NewToOldResp::Err(msg) => bail!("{msg}"),
            other => bail!("unexpected UnpinAndReloadSession response: {other:?}"),
        }
    }
}

#[derive(Clone, Default)]
struct DrainingRoutingTable {
    sessions: HashMap<SessionId, Arc<DrainingPeerHandle>>,
    ptys: HashMap<String, Arc<DrainingPeerHandle>>,
    peers: HashMap<String, Arc<DrainingPeerHandle>>,
}

/// Zero-overhead registry of draining predecessor server processes held on $G_{new}$'s `ServerState`.
pub struct DrainingPeers {
    has_peers: AtomicBool,
    table: ArcSwap<DrainingRoutingTable>,
    mutate: Mutex<()>,
}

impl Default for DrainingPeers {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for DrainingPeers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DrainingPeers")
            .field("has_peers", &self.has_peers.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl DrainingPeers {
    #[must_use]
    pub fn new() -> Self {
        Self {
            has_peers: AtomicBool::new(false),
            table: ArcSwap::from_pointee(DrainingRoutingTable::default()),
            mutate: Mutex::new(()),
        }
    }

    /// Fast-path lookup: single `AtomicBool::load(Relaxed)` when no predecessor is draining.
    #[inline]
    pub fn peer_for_session(&self, session: SessionId) -> Option<Arc<DrainingPeerHandle>> {
        if !self.has_peers.load(Ordering::Relaxed) {
            return None;
        }
        self.table.load().sessions.get(&session).cloned()
    }

    /// Return the first active draining peer's `drain_url`, if any.
    #[must_use]
    pub fn any_drain_url(&self) -> Option<String> {
        if !self.has_peers.load(Ordering::Relaxed) {
            return None;
        }
        self.table
            .load()
            .peers
            .values()
            .next()
            .map(|p| p.drain_url.clone())
    }

    /// Return all active draining peers' `drain_url`s (empty with one atomic load in steady state).
    #[must_use]
    pub fn all_drain_urls(&self) -> Vec<String> {
        if !self.has_peers.load(Ordering::Relaxed) {
            return Vec::new();
        }
        self.table
            .load()
            .peers
            .values()
            .map(|p| p.drain_url.clone())
            .collect()
    }

    /// Count distinct sessions for the pre-quiesce migration check.
    #[must_use]
    pub fn pinned_session_count(&self) -> usize {
        if !self.has_peers.load(Ordering::Relaxed) {
            return 0;
        }
        self.table.load().sessions.len()
    }

    fn update_table(&self, f: impl FnOnce(&mut DrainingRoutingTable)) {
        let _guard = self.mutate.lock().unwrap_or_else(PoisonError::into_inner);
        let cur = self.table.load();
        let mut next = cur.as_ref().clone();
        f(&mut next);
        let empty = next.peers.is_empty();
        self.table.store(Arc::new(next));
        self.has_peers.store(!empty, Ordering::Release);
    }

    fn register_peer(
        &self,
        peer: Arc<DrainingPeerHandle>,
        sessions: &[SessionId],
        ptys: &[String],
    ) {
        self.update_table(|t| {
            t.peers.insert(peer.instance_id.clone(), Arc::clone(&peer));
            for &sid in sessions {
                t.sessions.insert(sid, Arc::clone(&peer));
            }
            for pty in ptys {
                t.ptys.insert(pty.clone(), Arc::clone(&peer));
            }
        });
    }

    fn pin_sessions(&self, peer: &Arc<DrainingPeerHandle>, sessions: &[SessionId]) {
        self.update_table(|t| {
            for &sid in sessions {
                t.sessions.insert(sid, Arc::clone(peer));
            }
        });
    }

    fn unpin_sessions(&self, instance_id: &str, sessions: &[SessionId]) {
        self.update_table(|t| {
            for sid in sessions {
                if t.sessions
                    .get(sid)
                    .is_some_and(|p| p.instance_id == instance_id)
                {
                    t.sessions.remove(sid);
                }
            }
        });
    }

    fn unpin_pty(&self, instance_id: &str, pty_id: &str) {
        self.update_table(|t| {
            if t.ptys
                .get(pty_id)
                .is_some_and(|p| p.instance_id == instance_id)
            {
                t.ptys.remove(pty_id);
            }
        });
    }

    /// Remove a peer and return all session IDs that were still pinned to it (for crash cleanup).
    fn remove_peer(&self, instance_id: &str) -> Vec<SessionId> {
        let mut orphaned = Vec::new();
        self.update_table(|t| {
            t.peers.remove(instance_id);
            t.sessions.retain(|sid, p| {
                if p.instance_id == instance_id {
                    orphaned.push(*sid);
                    false
                } else {
                    true
                }
            });
            t.ptys.retain(|_, p| p.instance_id != instance_id);
        });
        orphaned
    }

    pub async fn suspend_for_handoff(&self) -> SuspendedPeers {
        let peers = self.table.load_full();
        let mut suspended = Vec::new();
        for peer in peers.peers.values() {
            let _ = peer.tx.send(PeerCommand::Suspend);
            let task = peer
                .task
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(task) = task
                && let Ok(Some(stream)) = task.await
            {
                // Snapshot only after the final pin/unpin dispatch has returned.
                let table = self.table.load();
                suspended.push((
                    InheritedDrainPeer {
                        instance_id: peer.instance_id.clone(),
                        drain_url: peer.drain_url.clone(),
                        pinned_sessions: table
                            .sessions
                            .iter()
                            .filter_map(|(id, p)| Arc::ptr_eq(p, peer).then_some(*id))
                            .collect(),
                        pinned_ptys: table
                            .ptys
                            .iter()
                            .filter(|(_, p)| Arc::ptr_eq(p, peer))
                            .map(|(id, _)| id.clone())
                            .collect(),
                    },
                    stream,
                ));
            }
        }
        suspended
    }

    pub fn attach_inherited(
        self: &Arc<Self>,
        peers: SuspendedPeers,
        store: &SessionStore,
        publish: &EnvelopePublisher,
    ) {
        for (meta, stream) in peers {
            self.attach_peer(
                stream,
                meta.instance_id,
                meta.drain_url,
                meta.pinned_sessions,
                meta.pinned_ptys,
                store.clone(),
                Arc::clone(publish),
            );
        }
    }

    pub fn commit_handoff_drop(&self, peers: SuspendedPeers) {
        for (meta, _) in peers {
            self.remove_peer(&meta.instance_id);
        }
    }

    pub async fn shutdown(&self) {
        let peers = self.table.load_full();
        for peer in peers.peers.values() {
            let task = peer
                .task
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(task) = task {
                task.abort();
                let _ = task.await;
            }
            self.remove_peer(&peer.instance_id);
        }
    }

    /// Attach a committed handoff UDS stream on $G_{new}$ and spawn its background
    /// delegated-write & crash-recovery service tasks.
    #[allow(clippy::too_many_arguments)]
    pub fn attach_peer(
        self: &Arc<Self>,
        stream: UnixStream,
        instance_id: String,
        drain_url: String,
        initial_sessions: Vec<SessionId>,
        initial_ptys: Vec<String>,
        store: SessionStore,
        publish_envelopes: EnvelopePublisher,
    ) -> Arc<DrainingPeerHandle> {
        let (mut reader, mut writer) = stream.into_split();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let handle = Arc::new(DrainingPeerHandle {
            instance_id: instance_id.clone(),
            drain_url,
            tx,
            cleanly_drained: AtomicBool::new(false),
            task: Mutex::new(None),
        });
        self.register_peer(Arc::clone(&handle), &initial_sessions, &initial_ptys);
        let registry = Arc::clone(self);
        let peer = Arc::clone(&handle);
        // One ordered pump owns both halves. A suspend is a FIFO barrier: finish
        // dispatches and writes inline, and keep reading until prior control RPCs
        // have replied (they may themselves require delegated writes).
        let task = tokio::spawn(async move {
            let mut pending: HashMap<u64, (NewToOldReq, oneshot::Sender<NewToOldResp>)> =
                HashMap::new();
            let mut next_id = 1;
            let mut suspending = false;
            let mut clean_complete = false;
            loop {
                if suspending && pending.is_empty() {
                    return reader.reunite(writer).ok();
                }
                // Only the first byte is cancellation safe; never select away
                // from a partially consumed length prefix or frame body.
                let first = tokio::select! {
                    cmd = rx.recv(), if !suspending => match cmd {
                        Some(PeerCommand::Call(req, reply)) => {
                            let id = next_id;
                            next_id += 1;
                            pending.insert(id, (req.clone(), reply));
                            if write_frame(&mut writer, &DrainFrame::NewReq { id, req }).await.is_err() { break; }
                            continue;
                        }
                        Some(PeerCommand::Suspend) | None => {
                            rx.close();
                            suspending = true;
                            continue;
                        }
                    },
                    byte = reader.read_u8() => match byte { Ok(b) => b, Err(_) => break },
                };
                let Ok(frame) = read_frame_tail(&mut reader, first).await else {
                    break;
                };
                match frame {
                    DrainFrame::OldReq { id, req } => {
                        clean_complete = matches!(req, OldToNewReq::DrainComplete);
                        if clean_complete {
                            peer.cleanly_drained.store(true, Ordering::Release);
                        }
                        let resp = if clean_complete {
                            OldToNewResp::Unit
                        } else {
                            dispatch_old_to_new(&registry, &peer, &store, &publish_envelopes, req)
                                .await
                                .unwrap_or_else(|err| OldToNewResp::StoreErr(err.into()))
                        };
                        if write_frame(&mut writer, &DrainFrame::OldResp { id, resp })
                            .await
                            .is_err()
                            || clean_complete
                        {
                            break;
                        }
                    }
                    DrainFrame::NewResp { id, resp } => {
                        if let Some((_, waiter)) = pending.remove(&id) {
                            let _ = waiter.send(resp);
                        }
                    }
                    DrainFrame::OldResp { .. } | DrainFrame::NewReq { .. } => {
                        tracing::warn!(target: LOG_TARGET, instance = %instance_id, "unexpected drain frame direction on server");
                    }
                }
            }
            if clean_complete {
                peer.cleanly_drained.store(true, Ordering::Release);
                for (_, (req, waiter)) in pending.drain() {
                    let _ = waiter.send(clean_drain_fallback(&req));
                }
                rx.close();
                while let Ok(cmd) = rx.try_recv() {
                    if let PeerCommand::Call(req, waiter) = cmd {
                        let _ = waiter.send(clean_drain_fallback(&req));
                    }
                }
            }
            drop(pending);
            drop(rx);
            drop(writer);
            if clean_complete {
                store.try_checkpoint_wal().await;
                schedule_post_drain_release_gc();
            }
            let orphaned: Vec<_> = registry
                .table
                .load()
                .sessions
                .iter()
                .filter_map(|(id, p)| Arc::ptr_eq(p, &peer).then_some(*id))
                .collect();
            if !clean_complete && !orphaned.is_empty() {
                tracing::warn!(target: LOG_TARGET,
                    instance = %instance_id,
                    orphaned = orphaned.len(),
                    "draining predecessor exited before DrainComplete; closing open turns"
                );
                for sid in orphaned {
                    match store
                        .close_open_turns(
                            sid,
                            FinishCause::Interrupted,
                            "draining predecessor server exited unexpectedly",
                        )
                        .await
                    {
                        Ok(envs) if !envs.is_empty() => publish_envelopes(&envs),
                        Ok(_) => {}
                        Err(err) => {
                            tracing::warn!(target: LOG_TARGET, %sid, %err, "failed to close orphaned turn after drain peer crash");
                        }
                    }
                }
            }
            registry.remove_peer(&instance_id);
            None
        });
        *handle.task.lock().unwrap_or_else(PoisonError::into_inner) = Some(task);
        handle
    }
}

/// Delay before running lease-gated release GC after a predecessor reports `DrainComplete`.
const POST_DRAIN_GC_DELAY: Duration = Duration::from_secs(5);

/// Schedule a background lease-gated release GC 5 seconds after `OldToNewReq::DrainComplete`
/// so the retiring predecessor process has exited and released its `.lease` `flock`.
fn schedule_post_drain_release_gc() {
    let Ok(exe) = std::env::current_exe().and_then(|p| p.canonicalize()) else {
        return;
    };
    let Ok(prefix) = crate::install_layout::resolve_install_prefix(&exe) else {
        return;
    };
    if !crate::install_layout::releases_dir(&prefix).is_dir() {
        return;
    }
    tokio::spawn(async move {
        tokio::time::sleep(POST_DRAIN_GC_DELAY).await;
        match tokio::task::spawn_blocking(move || crate::install_layout::gc_releases(&prefix)).await
        {
            Ok(Ok(report)) => {
                if !report.removed_releases.is_empty() || !report.removed_runtimes.is_empty() {
                    tracing::info!(target: LOG_TARGET,
                        removed_releases = ?report.removed_releases,
                        removed_runtimes = ?report.removed_runtimes,
                        "post-drain release GC completed"
                    );
                }
            }
            Ok(Err(err)) => {
                tracing::debug!(target: LOG_TARGET, %err, "post-drain release GC skipped");
            }
            Err(err) => {
                tracing::debug!(target: LOG_TARGET, %err, "post-drain release GC join failed");
            }
        }
    });
}

async fn dispatch_old_to_new(
    registry: &DrainingPeers,
    peer: &Arc<DrainingPeerHandle>,
    store: &SessionStore,
    publish_envelopes: &EnvelopePublisher,
    req: OldToNewReq,
) -> Result<OldToNewResp, StoreError> {
    Ok(match req {
        OldToNewReq::AppendEvents {
            blobs,
            events,
            interactive,
        } => {
            let envelopes = if interactive && blobs.is_empty() && events.len() == 1 {
                match events.into_iter().next() {
                    Some((sid, event)) => store.append_interactive_event(sid, event).await?,
                    None => Vec::new(),
                }
            } else {
                store.append_batch_with_blobs(blobs, events).await?
            };
            publish_envelopes(&envelopes);
            OldToNewResp::Envelopes(envelopes)
        }
        OldToNewReq::AppendGuarded { batch } => {
            let (envelopes, claims) = store.append_guarded(batch).await?;
            publish_envelopes(&envelopes);
            OldToNewResp::Guarded { envelopes, claims }
        }
        OldToNewReq::PutBundleState {
            bundle,
            scope,
            key,
            value,
            expected_version,
        } => OldToNewResp::BundleState(
            store
                .put_scoped_bundle_state(&bundle, &scope, &key, &value, expected_version)
                .await?,
        ),
        OldToNewReq::DeleteBundleState { bundle, scope, key } => OldToNewResp::Deleted(
            store
                .delete_scoped_bundle_state(&bundle, &scope, &key)
                .await?,
        ),
        OldToNewReq::AcquireBundleClaim {
            bundle,
            claim_key,
            owner,
            ttl_ms,
            metadata,
            now_ms,
        } => OldToNewResp::BundleClaim(
            store
                .acquire_bundle_claim_at(
                    &bundle,
                    &claim_key,
                    &owner,
                    ttl_ms,
                    metadata.as_ref(),
                    now_ms,
                )
                .await?,
        ),
        OldToNewReq::RenewBundleClaim {
            claim,
            ttl_ms,
            metadata,
            now_ms,
        } => OldToNewResp::BundleClaim(
            store
                .renew_bundle_claim_at(&claim, ttl_ms, metadata.as_ref(), now_ms)
                .await?,
        ),
        OldToNewReq::ReleaseBundleClaim { claim, now_ms } => {
            store.release_bundle_claim_at(&claim, now_ms).await?;
            OldToNewResp::Unit
        }
        OldToNewReq::SavePermission { entry } => {
            store.save_permission(&entry).await?;
            OldToNewResp::Unit
        }
        OldToNewReq::RemoveSavedPermission { id } => {
            store.remove_saved_permission(&id).await?;
            OldToNewResp::Unit
        }
        OldToNewReq::CloseOpenTurns {
            session,
            cause,
            reason,
        } => {
            let envelopes = store.close_open_turns(session, cause, &reason).await?;
            publish_envelopes(&envelopes);
            OldToNewResp::Envelopes(envelopes)
        }
        OldToNewReq::PinSessions { sessions } => {
            registry.pin_sessions(peer, &sessions);
            OldToNewResp::Unit
        }
        OldToNewReq::UnpinSessions { sessions } => {
            registry.unpin_sessions(&peer.instance_id, &sessions);
            OldToNewResp::Unit
        }
        OldToNewReq::UnpinPty { pty_id } => {
            registry.unpin_pty(&peer.instance_id, &pty_id);
            OldToNewResp::Unit
        }
        OldToNewReq::DrainComplete => OldToNewResp::Unit,
    })
}

// --- DrainClient (on draining $G_{old}$) ---

/// Handler on draining $G_{old}$ answering control RPCs sent by $G_{new}$.
pub trait DrainControlHandler: Send + Sync {
    fn cancel_session(&self, session: SessionId) -> BoxFuture<'_, bool>;
    fn unpin_and_reload_session(
        &self,
        session: SessionId,
        force_cancel: bool,
    ) -> BoxFuture<'_, ReloadUnpinResult>;
}

struct DrainPinState {
    sessions: HashSet<SessionId>,
    ptys: HashSet<String>,
}

/// Client side of the drain UDS held by a draining predecessor server ($G_{old}$).
///
/// Implements [`DelegatedWriteTransport`] so $G_{old}$'s `SessionStore` forwards all
/// durable mutations through $G_{new}$'s sole SQLite writer.
pub struct DrainClient {
    tx: mpsc::UnboundedSender<DrainFrame>,
    next_id: AtomicU64,
    pending_old_reqs: Mutex<HashMap<u64, oneshot::Sender<OldToNewResp>>>,
    pins: Mutex<DrainPinState>,
    drained: Notify,
    in_flight_new_reqs: AtomicUsize,
    completed: AtomicBool,
    disconnected: AtomicBool,
}

struct InFlightControlRpcGuard(Arc<DrainClient>);

impl Drop for InFlightControlRpcGuard {
    fn drop(&mut self) {
        if self.0.in_flight_new_reqs.fetch_sub(1, Ordering::SeqCst) == 1
            && self.0.completed.load(Ordering::SeqCst)
        {
            self.0.drained.notify_waiters();
        }
    }
}

impl DrainClient {
    /// Start the drain client over the committed handoff UDS stream.
    pub fn start(
        stream: UnixStream,
        initial_sessions: HashSet<SessionId>,
        initial_ptys: HashSet<String>,
        handler: Arc<dyn DrainControlHandler>,
    ) -> Arc<Self> {
        let (mut reader, mut writer) = stream.into_split();
        let (tx, mut rx) = mpsc::unbounded_channel::<DrainFrame>();
        let already_empty = initial_sessions.is_empty() && initial_ptys.is_empty();
        let client = Arc::new(Self {
            tx: tx.clone(),
            next_id: AtomicU64::new(1),
            pending_old_reqs: Mutex::new(HashMap::new()),
            pins: Mutex::new(DrainPinState {
                sessions: initial_sessions,
                ptys: initial_ptys,
            }),
            drained: Notify::new(),
            in_flight_new_reqs: AtomicUsize::new(0),
            disconnected: AtomicBool::new(false),
            completed: AtomicBool::new(already_empty),
        });

        tokio::spawn(async move {
            while let Some(frame) = rx.recv().await {
                if let Err(err) = write_frame(&mut writer, &frame).await {
                    tracing::debug!(target: LOG_TARGET, %err, "drain client writer closed");
                    break;
                }
            }
        });

        let weak_client = Arc::downgrade(&client);
        tokio::spawn(async move {
            loop {
                let frame: DrainFrame = match read_frame(&mut reader).await {
                    Ok(f) => f,
                    Err(err) => {
                        tracing::debug!(target: LOG_TARGET, %err, "drain client reader closed");
                        break;
                    }
                };
                let Some(c) = weak_client.upgrade() else {
                    break;
                };
                match frame {
                    DrainFrame::OldResp { id, resp } => {
                        let waiter = c
                            .pending_old_reqs
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .remove(&id);
                        if let Some(waiter) = waiter {
                            let _ = waiter.send(resp);
                        }
                    }
                    DrainFrame::NewReq { id, req } => {
                        c.in_flight_new_reqs.fetch_add(1, Ordering::SeqCst);
                        let guard = InFlightControlRpcGuard(Arc::clone(&c));
                        let h = Arc::clone(&handler);
                        let tx_resp = c.tx.clone();
                        tokio::spawn(async move {
                            let resp = match req {
                                NewToOldReq::CancelSession { session } => {
                                    NewToOldResp::Bool(h.cancel_session(session).await)
                                }
                                NewToOldReq::UnpinAndReloadSession {
                                    session,
                                    force_cancel,
                                } => NewToOldResp::ReloadUnpin(
                                    h.unpin_and_reload_session(session, force_cancel).await,
                                ),
                                NewToOldReq::Ping => NewToOldResp::Unit,
                            };
                            let _ = tx_resp.send(DrainFrame::NewResp { id, resp });
                            drop(guard);
                        });
                    }
                    DrainFrame::OldReq { .. } | DrainFrame::NewResp { .. } => {
                        tracing::warn!(target: LOG_TARGET, "unexpected drain frame direction on client");
                    }
                }
            }
            // Peer closed; fail all pending waiters.
            if let Some(c) = weak_client.upgrade() {
                c.disconnected.store(true, Ordering::Release);
                c.drained.notify_waiters();
                let pending = std::mem::take(
                    &mut *c
                        .pending_old_reqs
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner),
                );
                drop(pending);
            }
        });

        if already_empty {
            client.drained.notify_waiters();
        }
        client
    }

    async fn call_old_to_new(&self, req: OldToNewReq) -> Result<OldToNewResp, StoreError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending_old_reqs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, tx);
        if self.disconnected.load(Ordering::Acquire)
            || self.tx.send(DrainFrame::OldReq { id, req }).is_err()
        {
            self.pending_old_reqs
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id);
            return Err(StoreError::StoreDegraded {
                reason: "drain successor write transport disconnected".into(),
            });
        }
        rx.await.map_err(|_| StoreError::StoreDegraded {
            reason: "drain successor write transport closed before reply".into(),
        })
    }

    /// Pin newly spawned subagent session(s) to this draining predecessor and notify $G_{new}$.
    pub async fn pin_sessions(&self, sessions: Vec<SessionId>) {
        if sessions.is_empty() {
            return;
        }
        {
            let mut pins = self.pins.lock().unwrap_or_else(PoisonError::into_inner);
            for &sid in &sessions {
                pins.sessions.insert(sid);
            }
            self.completed.store(false, Ordering::Release);
        }
        let _ = self
            .call_old_to_new(OldToNewReq::PinSessions { sessions })
            .await;
    }

    /// Unpin finished/reloaded session(s) and wake [`Self::wait_until_drained`] if empty.
    pub async fn unpin_sessions(&self, sessions: Vec<SessionId>) {
        if sessions.is_empty() {
            return;
        }
        {
            let mut pins = self.pins.lock().unwrap_or_else(PoisonError::into_inner);
            for sid in &sessions {
                pins.sessions.remove(sid);
            }
        }
        let _ = self
            .call_old_to_new(OldToNewReq::UnpinSessions { sessions })
            .await;
        let pins = self.pins.lock().unwrap_or_else(PoisonError::into_inner);
        if pins.sessions.is_empty() && pins.ptys.is_empty() {
            self.completed.store(true, Ordering::SeqCst);
            self.drained.notify_waiters();
        }
    }

    /// Unpin a closed PTY and wake [`Self::wait_until_drained`] if empty.
    pub async fn unpin_pty(&self, pty_id: String) {
        {
            let mut pins = self.pins.lock().unwrap_or_else(PoisonError::into_inner);
            pins.ptys.remove(&pty_id);
        }
        let _ = self.call_old_to_new(OldToNewReq::UnpinPty { pty_id }).await;
        let pins = self.pins.lock().unwrap_or_else(PoisonError::into_inner);
        if pins.sessions.is_empty() && pins.ptys.is_empty() {
            self.completed.store(true, Ordering::SeqCst);
            self.drained.notify_waiters();
        }
    }

    /// Whether this predecessor still owns `session`. Any other session belongs
    /// to the successor, including one handed off after the upgrade.
    #[must_use]
    pub fn is_pinned(&self, session: SessionId) -> bool {
        self.pins
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sessions
            .contains(&session)
    }

    /// Current count of pinned sessions + PTYs keeping this predecessor alive.
    #[must_use]
    pub fn pinned_count(&self) -> usize {
        let pins = self.pins.lock().unwrap_or_else(PoisonError::into_inner);
        pins.sessions.len() + pins.ptys.len()
    }

    /// Wait until all pinned sessions and PTYs have unpinned and any in-flight
    /// successor control RPC replies have been queued, then send `DrainComplete`.
    pub async fn wait_until_drained(&self) {
        loop {
            let notified = self.drained.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.disconnected.load(Ordering::Acquire) {
                return;
            }
            if self.completed.load(Ordering::SeqCst)
                && self.in_flight_new_reqs.load(Ordering::SeqCst) == 0
            {
                break;
            }
            notified.await;
        }
        let _ = self.call_old_to_new(OldToNewReq::DrainComplete).await;
    }
}

// Keep every request paired with its expected response. The request is built
// inside the future, so creating a future has no effect on the IPC stream.
macro_rules! delegate_write {
    ($client:ident, $request:ident { $($field:ident),+ }, $reply:pat => $value:expr) => {
        Box::pin(async move {
            let request = OldToNewReq::$request { $($field),+ };
            match $client.call_old_to_new(request).await? {
                $reply => Ok($value),
                OldToNewResp::StoreErr(err) => Err(err.into()),
                other => Err(StoreError::StoreDegraded {
                    reason: format!("unexpected {} reply: {other:?}", stringify!($request)),
                }),
            }
        })
    };
}

impl DelegatedWriteTransport for DrainClient {
    fn append_events(
        &self,
        blobs: Vec<(SessionId, String, Vec<u8>)>,
        events: Vec<(SessionId, Event)>,
        interactive: bool,
    ) -> BoxFuture<'_, Result<Vec<Envelope>, StoreError>> {
        delegate_write!(
            self,
            AppendEvents { blobs, events, interactive },
            OldToNewResp::Envelopes(envs) => envs
        )
    }

    fn append_guarded(
        &self,
        batch: GuardedAppend,
    ) -> BoxFuture<'_, Result<(Vec<Envelope>, Vec<BundleClaim>), StoreError>> {
        delegate_write!(
            self,
            AppendGuarded { batch },
            OldToNewResp::Guarded { envelopes, claims } => (envelopes, claims)
        )
    }

    fn put_scoped_bundle_state(
        &self,
        bundle: String,
        scope: String,
        key: String,
        value: Vec<u8>,
        expected_version: Option<u64>,
    ) -> BoxFuture<'_, Result<BundleStateEntry, StoreError>> {
        delegate_write!(
            self,
            PutBundleState { bundle, scope, key, value, expected_version },
            OldToNewResp::BundleState(entry) => entry
        )
    }

    fn delete_scoped_bundle_state(
        &self,
        bundle: String,
        scope: String,
        key: String,
    ) -> BoxFuture<'_, Result<bool, StoreError>> {
        delegate_write!(
            self,
            DeleteBundleState { bundle, scope, key },
            OldToNewResp::Deleted(v) => v
        )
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
        delegate_write!(
            self,
            AcquireBundleClaim { bundle, claim_key, owner, ttl_ms, metadata, now_ms },
            OldToNewResp::BundleClaim(c) => c
        )
    }

    fn renew_bundle_claim_at(
        &self,
        claim: BundleClaim,
        ttl_ms: Option<u64>,
        metadata: Option<serde_json::Value>,
        now_ms: i64,
    ) -> BoxFuture<'_, Result<BundleClaim, StoreError>> {
        delegate_write!(
            self,
            RenewBundleClaim { claim, ttl_ms, metadata, now_ms },
            OldToNewResp::BundleClaim(c) => c
        )
    }

    fn release_bundle_claim_at(
        &self,
        claim: BundleClaim,
        now_ms: i64,
    ) -> BoxFuture<'_, Result<(), StoreError>> {
        delegate_write!(
            self,
            ReleaseBundleClaim { claim, now_ms },
            OldToNewResp::Unit => ()
        )
    }

    fn save_permission(&self, entry: SavedPermission) -> BoxFuture<'_, Result<(), StoreError>> {
        delegate_write!(
            self,
            SavePermission { entry },
            OldToNewResp::Unit => ()
        )
    }

    fn remove_saved_permission(&self, id: String) -> BoxFuture<'_, Result<(), StoreError>> {
        delegate_write!(
            self,
            RemoveSavedPermission { id },
            OldToNewResp::Unit => ()
        )
    }

    fn close_open_turns(
        &self,
        session: SessionId,
        cause: FinishCause,
        reason: String,
    ) -> BoxFuture<'_, Result<Vec<Envelope>, StoreError>> {
        delegate_write!(
            self,
            CloseOpenTurns { session, cause, reason },
            OldToNewResp::Envelopes(envs) => envs
        )
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
