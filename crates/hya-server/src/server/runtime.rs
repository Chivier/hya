//! Shared state and lifetime of one server. Session services borrow this state.
pub(super) mod builder;
mod drivers;
mod services;
use super::message_cache::MessageCache;
use super::{
    authority::HostPolicy,
    busy::SessionListNotice,
    frontend::{compute_tui_build_id, compute_tui_web_build_id},
    lifecycle::{ServerReloadControl, ShutdownReason, StreamShutdown},
    watchers::{EphemeralGrace, SessionWatchers},
};
use crate::app::session_reader::SessionIndex;
use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use arc_swap::ArcSwap;
use hya_app::app::runs::{BusyUpdate, RunRegistry};
use hya_domain::domain::{FinishCause, ProjectId, SessionId};
use serde_json::Value;
use tokio::sync::{RwLock, Semaphore, broadcast, mpsc};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::app::bundle_control::{BundleControl, RegistryControl};
use crate::app::config::user_settings::SettingsContext;
use crate::app::control::UpdateControl;
use crate::app::tasks::{TaskGroup, spawn_cancellable};
use crate::app::{HostControls, PersistentAgentModelControl, ProviderManager};
use crate::core_kernel::CoreError;
use crate::engine::{AgentSpec, DRAIN_DEADLINE, SessionEngine, TurnDrainReport};
#[cfg(feature = "relay")]
use crate::server::relay_host::RelayHost;
use crate::server::{ApiError, McpControl, lock};
use hya_app::app::service_storage::{ServiceStorage, SessionQueries};
use hya_session::store::{StoreError, application::with_interactive_reads};

// Background drivers share the routing state. AppState owns handler cancellation.
pub(super) type SharedState = Arc<ServerState>;

/// Resolve the current client when a child starts or a terminal exits.
/// Keeping only this slot alive does not retain the server or engine.
#[derive(Clone, Default)]
pub(super) struct DrainSlot(Arc<Mutex<Option<Arc<dyn hya_session::handoff::DrainPins>>>>);

impl DrainSlot {
    pub(super) fn client(&self) -> Option<Arc<dyn hya_session::handoff::DrainPins>> {
        lock(&self.0).clone()
    }
}

#[derive(Clone)]
pub struct AppState {
    pub(crate) handlers: Arc<TaskGroup>,
    pub(super) state: SharedState,
}
#[derive(Clone)]
pub struct ServerState {
    pub(super) storage: ServiceStorage,
    pub(super) update_control: Option<Arc<dyn UpdateControl>>,
    pub(crate) tasks: TaskTracker,
    pub(crate) stop: CancellationToken,
    pub(super) session_index: Arc<SessionIndex>,
    pub(super) message_cache: Arc<MessageCache>,
    pub engine: Arc<SessionEngine>,
    pub agent: Arc<AgentSpec>,
    pub(crate) runs: RunRegistry,
    interactive: Arc<Semaphore>,
    pub(crate) controls: Arc<HostControls>,
    pub(crate) config: Arc<RwLock<Value>>,
    pub(crate) user_settings: Arc<OnceLock<SettingsContext>>,
    /// The application's bundles and live bus policy. Unset without an application.
    pub(crate) installed: Arc<OnceLock<Arc<crate::app::InstalledBundleRefresh>>>,
    /// `config.toml` was edited through `/v2/settings` since start.
    pub(crate) settings_edited: Arc<AtomicBool>,
    pub(crate) mcp_control: Arc<dyn McpControl>,
    pub(crate) agent_model_control: Option<Arc<PersistentAgentModelControl>>,
    pub(crate) provider_control: Option<Arc<ProviderManager>>,
    pub(crate) bundle_control: Option<Arc<dyn BundleControl>>,
    pub(crate) registry_control: Option<Arc<dyn RegistryControl>>,
    pub(crate) pty: super::pty::PtyState,
    default_agent: crate::app::sessions::DefaultAgent,
    pub(crate) scratch_root: Option<PathBuf>,
    user_command_root: Option<PathBuf>,
    pub(crate) streams: StreamShutdown,
    pub(crate) pure_guidance: bool,
    pub(crate) session_list: broadcast::Sender<SessionListNotice>,
    pub(crate) busy_updates: mpsc::UnboundedSender<BusyUpdate>,
    pub(crate) busy_projects: Arc<ArcSwap<HashSet<ProjectId>>>,
    #[cfg(feature = "relay")]
    pub(crate) relay: RelayHost,
    pub(crate) hosts: Arc<HostPolicy>,
    pub(crate) ephemeral_grace: EphemeralGrace,
    pub(crate) watchers: SessionWatchers,
    pub(crate) instance_id: String,
    pub server_generation: Arc<AtomicU64>,
    pub(crate) draining: Arc<AtomicBool>,
    pub(super) drain: DrainSlot,
    pub(crate) drain_token: CancellationToken,
    pub(crate) drain_url: Arc<Mutex<Option<String>>>,
    pub(crate) replacement_url: Arc<Mutex<Option<String>>>,
    pub tui_build_id: Arc<Mutex<String>>,
    pub tui_web_build_id: Arc<Mutex<String>>,
    pub(crate) draining_peers: Arc<dyn hya_session::handoff::PeerDirectory>,
    pub(crate) server_gen_updates: broadcast::Sender<hya_api::v2::ServerGenerationAvailable>,
    pub(crate) session_gen_updates:
        broadcast::Sender<(SessionId, hya_api::v2::SessionGenerationChanged)>,
    pub(crate) session_handoffs: broadcast::Sender<SessionId>,
    pub(crate) update_progress: broadcast::Sender<hya_api::v2::UpdateProgress>,
    pub(crate) reload_control: Arc<std::sync::OnceLock<Arc<dyn ServerReloadControl>>>,
}

impl std::ops::Deref for AppState {
    type Target = ServerState;
    fn deref(&self) -> &ServerState {
        &self.state
    }
}

impl AppState {
    pub async fn stop_for_restart(&self, deadline: Duration) -> Result<TurnDrainReport, CoreError> {
        self.streams.close(ShutdownReason::Restart);
        Ok(self.drain_server(deadline).await)
    }
    pub(crate) fn begin_shutdown(&self) {
        self.streams.close(ShutdownReason::Stop);
        self.runs.begin_drain();
    }
    pub async fn shutdown(&self) {
        self.drain_server(DRAIN_DEADLINE).await;
    }
    async fn drain_server(&self, deadline: Duration) -> TurnDrainReport {
        let until = tokio::time::Instant::now() + deadline;
        self.begin_shutdown();
        self.engine.job_hub().shutdown().await;
        let report = self
            .engine
            .drain_turns(FinishCause::Shutdown, deadline)
            .await;
        if !self.runs.wait_idle(until).await {
            tracing::warn!("server runs did not settle before the drain deadline");
        }
        self.handlers.shutdown().await;
        report
    }
    pub(crate) fn server_state(&self) -> SharedState {
        self.state.clone()
    }
    pub async fn restore_saved_permissions(&self) -> Result<usize, StoreError> {
        self.controls
            .permissions()
            .restore_saved(
                self.engine.permission_plane(),
                self.controls.rules().is_some(),
            )
            .await
    }
    #[must_use]
    pub fn subscribe_catalog_updates(&self) -> broadcast::Receiver<Value> {
        self.controls.catalog().subscribe()
    }
    #[must_use]
    pub fn streams(&self) -> StreamShutdown {
        self.streams.clone()
    }
}

impl ServerState {
    pub(crate) fn default_agent(&self) -> Option<String> {
        self.default_agent.current()
    }

    /// Set the default for future sessions; existing sessions retain their stored agent.
    pub fn set_default_agent(&self, agent: Option<String>) {
        self.default_agent.set(agent);
    }

    fn forget_sessions(&self, sessions: &[SessionId]) {
        self.session_index.forget_sessions(sessions);
        self.message_cache.forget_sessions(sessions);
    }

    pub(super) fn store(&self) -> &dyn SessionQueries {
        self.storage.sessions()
    }
    pub(crate) fn is_project_busy(&self, p: ProjectId) -> bool {
        self.busy_projects.load().contains(&p)
    }
    pub(crate) fn bump_metadata_epoch(&self) {
        self.controls.catalog().invalidate();
    }
    pub(crate) async fn interactive<T>(
        &self,
        op: impl Future<Output = Result<T, ApiError>>,
    ) -> Result<T, ApiError> {
        let _p = self
            .interactive
            .try_acquire()
            .map_err(|_| ApiError::unavailable("interactive request capacity exhausted"))?;
        with_interactive_reads(op).await
    }
    pub(crate) fn spawn_background(&self, fut: impl Future<Output = ()> + Send + 'static) {
        spawn_cancellable(&self.tasks, &self.stop, fut);
    }
    pub fn notify_catalog_updated(&self) {
        self.controls
            .catalog()
            .publish(None, self.server_generation(), false);
    }
    pub(crate) fn notify_catalog_updated_with_generation(
        &self,
        project: Option<ProjectId>,
        generation: u64,
        bundles_changed: bool,
    ) {
        self.controls
            .catalog()
            .publish(project, generation, bundles_changed);
    }
    #[must_use]
    pub fn server_generation(&self) -> u64 {
        self.server_generation
            .load(Ordering::Acquire)
            .max(self.engine.current_generation_id())
    }
    pub(crate) fn set_server_generation(&self, generation: u64) {
        self.server_generation
            .fetch_max(generation, Ordering::AcqRel);
    }
    #[must_use]
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }
    pub fn mark_draining(
        &self,
        drain_url: String,
        replacement_url: String,
        client: Arc<dyn hya_session::handoff::DrainPins>,
    ) {
        *lock(&self.drain_url) = Some(drain_url);
        *lock(&self.replacement_url) = Some(replacement_url);
        *lock(&self.drain.0) = Some(client);
        self.draining.store(true, Ordering::Release);
        // Wake reload-related background work (config file watcher, SIGUSR1
        // listener) so a draining predecessor stops reloading configs.
        self.drain_token.cancel();
    }
    /// Like `spawn_background`, but the task additionally stops once this
    /// process enters draining mode, so draining predecessors do not keep
    /// running reload work (config watcher, SIGUSR1 Tier 1 reloads).
    pub fn spawn_background_until_drained(&self, fut: impl Future<Output = ()> + Send + 'static) {
        let drained = self.drain_token.clone();
        self.spawn_background(async move {
            tokio::select! {
                () = drained.cancelled() => {}
                () = fut => {}
            }
        });
    }
    #[must_use]
    pub(crate) fn drain_client(&self) -> Option<Arc<dyn hya_session::handoff::DrainPins>> {
        self.drain.client()
    }
    #[must_use]
    pub(crate) fn drain_url(&self) -> Option<String> {
        lock(&self.drain_url)
            .clone()
            .or_else(|| self.draining_peers.any_drain_url())
    }
    #[must_use]
    pub(crate) fn replacement_url(&self) -> Option<String> {
        lock(&self.replacement_url).clone()
    }
    /// The successor's URL when this server is draining and no longer owns
    /// `session`: its turns run there, and only its owner has the run.
    #[must_use]
    pub(crate) fn successor_for(&self, session: SessionId) -> Option<String> {
        if !self.is_draining() || self.drain_client()?.is_pinned(session) {
            return None;
        }
        self.replacement_url()
    }
    #[must_use]
    pub fn tui_build_id(&self) -> String {
        lock(&self.tui_build_id).clone()
    }
    pub(crate) fn refresh_tui_build_id(&self) -> String {
        let next = compute_tui_build_id();
        *lock(&self.tui_build_id) = next.clone();
        next
    }
    #[must_use]
    pub fn compute_tui_web_build_id() -> String {
        compute_tui_web_build_id()
    }
    #[must_use]
    pub fn tui_web_build_id(&self) -> String {
        lock(&self.tui_web_build_id).clone()
    }
    pub(crate) fn refresh_tui_web_build_id(&self) -> String {
        let next = compute_tui_web_build_id();
        *lock(&self.tui_web_build_id) = next.clone();
        next
    }
    pub fn notify_server_generation_available(&self, ev: hya_api::v2::ServerGenerationAvailable) {
        let _ = self.server_gen_updates.send(ev);
    }
    pub(crate) fn notify_session_generation_changed(
        &self,
        session: SessionId,
        ev: hya_api::v2::SessionGenerationChanged,
    ) {
        let _ = self.session_gen_updates.send((session, ev));
    }
    pub fn notify_session_handoff(&self, sessions: &[SessionId]) {
        for &sid in sessions {
            let _ = self.session_handoffs.send(sid);
        }
    }
    /// Return whether `session` is a root session (has no parent).
    pub async fn is_root_session(&self, session: SessionId) -> bool {
        matches!(
            self.session_index
                .parents
                .resolve_parent(self.store(), session)
                .await,
            Some(None)
        )
    }
    pub fn set_reload_control(&self, control: Arc<dyn ServerReloadControl>) {
        let _ = self.reload_control.set(control);
    }
    #[must_use]
    pub(crate) fn reload_control(&self) -> Option<Arc<dyn ServerReloadControl>> {
        self.reload_control.get().cloned()
    }
    pub(crate) fn notify_projects_updated(&self) {
        self.controls.notify_projects_updated();
    }
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }
    pub fn additional_hosts(&self) -> Vec<String> {
        self.hosts.extra_hosts()
    }
    pub fn pinned_session_count(&self) -> usize {
        self.drain_client()
            .map_or(0, |client| client.pinned_count())
    }
    /// The handoff route may outlive this application. Deliver committed
    /// envelopes only while the application is alive.
    pub fn delegated_publisher(&self) -> hya_session::handoff::EnvelopePublisher {
        let engine = Arc::downgrade(&self.engine);
        Arc::new(move |envelopes| {
            if let Some(engine) = engine.upgrade() {
                engine.publish_envelopes(envelopes.to_vec());
            }
        })
    }
    pub fn initialize_config(&self, values: &Value) {
        if let Ok(mut config) = self.config.try_write() {
            config.clone_from(values);
        }
    }
    pub async fn publish_config(
        &self,
        update: crate::engine::RuntimeConfigUpdate,
        agent: Option<String>,
        values: Value,
    ) {
        self.engine.publish_config_update(update);
        self.set_default_agent(agent);
        *self.config.write().await = values;
    }
    pub fn complete_reload(
        &self,
        before: u64,
        changed: bool,
        bundles_changed: bool,
    ) -> (u64, String) {
        let generation = self
            .engine
            .current_generation_id()
            .max(before.saturating_add(u64::from(changed)));
        if changed {
            self.set_server_generation(generation);
            self.notify_catalog_updated_with_generation(None, generation, bundles_changed);
        }
        let tui_build_id = self.refresh_tui_build_id();
        let _ = self.refresh_tui_web_build_id();
        (generation, tui_build_id)
    }
    pub async fn active_pty_ids(&self) -> Vec<String> {
        self.pty.active_ids().await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::server::admission::percent_encode;

    #[test]
    #[cfg(feature = "relay")]
    fn display_text_filters_terminal_escapes() {
        use super::super::display_text;
        assert_eq!(display_text("ok\tretry\nnext"), "ok\tretry\nnext");
        assert_eq!(display_text("\u{1b}[31mred\u{1b}[0m"), "red");
        assert_eq!(display_text("a\u{1b}]0;x\u{7}b\u{1b}]8;;u\u{1b}\\c"), "abc");
        assert_eq!(display_text("a\u{0}\u{7}\r\u{8}\u{7f}\u{9b}b"), "ab");
    }

    #[test]
    fn display_text_host_policy_watchers_and_runs() {
        let p = HostPolicy::with_hosts(["Hya.Example.Lan.", "fe80::1"]).unwrap();
        assert!(
            p.allows("localhost:3250") && p.allows("HYA.EXAMPLE.LAN") && p.allows("[fe80::1]:80")
        );
        assert!(
            !p.allows("evil.example") && !p.allows("user@localhost") && !p.allows("localhost:")
        );
        assert!(HostPolicy::with_hosts(["host:80"]).is_err());
        assert_eq!(
            percent_encode("a b%é", |b| (0x20..0x7f).contains(&b) && b != b'%'),
            "a b%25%C3%A9"
        );
        let w = SessionWatchers::default();
        let mut rx = w.claim_receiver().unwrap();
        let s = SessionId::new();
        let (a, b) = (w.try_watch(s).unwrap(), w.try_watch(s).unwrap());
        drop(a);
        assert!(rx.try_recv().is_err());
        drop(b);
        let due = rx.try_recv().unwrap();
        assert!(w.current(&due));
        let r = w.begin_reap(&due).unwrap();
        assert!(w.try_watch(s).is_none());
        drop(r);
        assert!(w.current(&due));
    }
}
