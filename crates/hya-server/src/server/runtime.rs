//! Routing state and background drivers assembled for one server.
use super::message_cache::MessageCache;
use super::{
    authority::HostPolicy,
    busy::{BusyIndex, SessionListNotice},
    frontend::{compute_tui_build_id, compute_tui_web_build_id},
    lifecycle::{ServerReloadControl, ShutdownReason, StreamShutdown},
    watchers::{Check, EphemeralGrace, SessionWatchers, Wait},
};
use crate::app::session_reader::{SessionIndex, SessionReader};
use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use arc_swap::ArcSwap;
use hya_app::app::runs::{BusyUpdate, RunRegistry};
use hya_domain::domain::{FinishCause, ProjectId, Projection, SessionId};
use serde_json::{Value, json};
use tokio::sync::{RwLock, Semaphore, broadcast, mpsc};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::app::bundle_control::{BundleControl, RegistryControl};
use crate::app::config::user_settings::SettingsContext;
use crate::app::control::UpdateControl;
use crate::app::tasks::{TaskGroup, spawn_cancellable};
use crate::app::{HostControls, PersistentAgentModelControl, ProviderManager};
use crate::core_kernel::CoreError;
use crate::engine::{
    AgentSpec, DRAIN_DEADLINE, SessionActivityObserver, SessionEngine, TurnDrainReport,
};
#[cfg(feature = "relay")]
use crate::server::relay_host::RelayHost;
use crate::server::{ApiError, EmptyMcpControl, McpControl, PermissionsControl, lock};
use crate::tool::{AskRequest, QuestionRequest};
use hya_app::app::{
    projects::Projects,
    service_storage::{ServiceStorage, SessionQueries},
};
use hya_session::store::{
    SessionPlacementChange, SessionPlacementObserver, StoreError,
    application::with_interactive_reads,
};

use crate::app::sessions::retention::ReapPlan;
// Background drivers share the routing state. AppState owns handler cancellation.
pub(super) type SharedState = Arc<ServerState>;

fn spawn_reaper(state: SharedState) {
    let Some(mut checks) = state.watchers.claim_receiver() else {
        return;
    };
    let st = state.clone();
    state.spawn_background(async move {
        let scan = async {
            st.sessions()
                .scan_unwatched(|session| st.watchers.schedule(session, Wait::Startup))
                .await;
        };
        let drive = async {
            while let Some(c) = checks.recv().await {
                let s = st.clone();
                st.spawn_background(async move {
                    let g = s.ephemeral_grace;
                    let d = match c.wait {
                        Wait::Unwatched => g.unwatched,
                        Wait::Unclaimed => g.unclaimed,
                        Wait::Startup => g.startup,
                    };
                    tokio::time::sleep(d).await;
                    reap(&s, c).await;
                });
            }
        };
        tokio::join!(scan, drive);
    });
}

async fn reap(st: &ServerState, c: Check) {
    if !st.watchers.current(&c) {
        return;
    }
    let pending_leaf = match st.sessions().prepare_reap(c.session).await {
        Ok(ReapPlan::Keep) => {
            st.watchers.forget(&c);
            return;
        }
        Ok(ReapPlan::Retry) => {
            st.watchers.schedule(c.session, Wait::Unwatched);
            return;
        }
        Ok(ReapPlan::TemporaryChat) => None,
        Ok(ReapPlan::Ephemeral(leaf)) => Some(leaf),
        Err(error) => {
            tracing::warn!(session = %c.session, %error, "ephemeral reap retries after an eligibility check failure");
            st.watchers.schedule(c.session, Wait::Unwatched);
            return;
        }
    };
    // Recheck after awaiting the log. A viewer may have joined during preparation.
    let Some(mut guard) = st.watchers.begin_reap(&c) else {
        return;
    };
    let removed = match pending_leaf {
        None => st.delete_session(c.session).await.is_ok(),
        Some(leaf) => match leaf.commit(|| st.forget_sessions(&[c.session])).await {
            Ok(done) => done,
            Err(error) => {
                tracing::warn!(session = %c.session, %error, "ephemeral reap retries after a delete failure");
                false
            }
        },
    };
    if removed {
        guard.mark_removed();
    } else {
        drop(guard);
        st.watchers.schedule(c.session, Wait::Unwatched);
    }
}

fn spawn_busy_tracker(state: &SharedState, mut updates: mpsc::UnboundedReceiver<BusyUpdate>) {
    let tx = state.busy_updates.clone();
    let parents = state.session_index.parents.clone();
    let placement: Arc<SessionPlacementObserver> = Arc::new(move |c| {
        match c {
            SessionPlacementChange::Created(s, par, _) => parents.record_parent(s, par),
            SessionPlacementChange::Deleted(s) => parents.forget_session(s),
            SessionPlacementChange::Archived(_, _, _) => {}
        }
        let _ = tx.send(BusyUpdate::Placement(c));
    });
    state.store().observe_session_placements(&placement);
    let tx = state.busy_updates.clone();
    let activity: Arc<SessionActivityObserver> = Arc::new(move |a| {
        let _ = tx.send(BusyUpdate::Engine(a));
    });
    state.engine.observe_session_activity(&activity);
    state.runs.observe_busy(state.busy_updates.clone());
    let st = state.clone();
    state.spawn_background(async move {
        let _keep = (placement, activity);
        let Ok(rows) = st.store().session_placements().await else {
            return;
        };
        let mut index = BusyIndex::new(rows);
        while let Some(update) = updates.recv().await {
            let change = index.observe(update);
            if let Some(projects) = change.projects {
                st.busy_projects.store(Arc::new(projects));
            }
            if change.refresh {
                st.notify_projects_updated();
            }
            if let Some(notice) = change.session {
                let _ = st.session_list.send(notice);
            }
        }
    });
}

fn spawn_background_drivers(
    state: &SharedState,
    busy_updates: mpsc::UnboundedReceiver<BusyUpdate>,
) {
    spawn_busy_tracker(state, busy_updates);
    let mut inv = state.engine.subscribe_catalog_scope_invalidations();
    let catalog = state.controls.catalog().clone();
    state.spawn_background(async move {
        use tokio::sync::broadcast::error::RecvError;
        loop {
            let project = match inv.recv().await {
                Ok(crate::engine::ScopeKey::Project(p)) => Some(p),
                Ok(_) | Err(RecvError::Lagged(_)) => None,
                Err(RecvError::Closed) => break,
            };
            catalog.publish(project, 0, false);
        }
    });
    spawn_reaper(state.clone());
}

/// Resolve the current client when a child starts or a terminal exits.
/// Keeping only this slot alive does not retain the server or engine.
#[derive(Clone, Default)]
pub(super) struct DrainSlot(Arc<Mutex<Option<Arc<dyn hya_handoff::DrainPins>>>>);

impl DrainSlot {
    pub(super) fn client(&self) -> Option<Arc<dyn hya_handoff::DrainPins>> {
        lock(&self.0).clone()
    }
}

// --- AppState, AppStateBuilder, ServerState ---

#[derive(Clone)]
pub struct AppState {
    pub(crate) handlers: Arc<TaskGroup>,
    pub(super) state: SharedState,
}
#[must_use]
pub struct AppStateBuilder {
    handlers: Arc<TaskGroup>,
    busy_updates: mpsc::UnboundedReceiver<BusyUpdate>,
    state: ServerState,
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
    pub(crate) draining_peers: Arc<dyn hya_handoff::PeerDirectory>,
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
    pub fn builder(
        store: impl Into<ServiceStorage>,
        engine: Arc<SessionEngine>,
        agent: Arc<AgentSpec>,
    ) -> AppStateBuilder {
        let handlers = Arc::<TaskGroup>::default();
        let store = store.into();
        let (busy_updates, busy_rx) = mpsc::unbounded_channel();
        let drain = DrainSlot::default();
        let child_drain = drain.clone();
        AppStateBuilder {
            state: ServerState {
                storage: store.clone(),
                update_control: None,
                tasks: handlers.tracker(),
                stop: handlers.stop_token(),
                session_index: Arc::default(),
                message_cache: Arc::default(),
                runs: RunRegistry::default(),
                controls: Arc::new(
                    HostControls::new(store).with_child_session_pin(move |child| {
                        let client = child_drain.client();
                        async move {
                            if let Some(client) = client {
                                client.pin_sessions(vec![child]).await;
                            }
                        }
                    }),
                ),
                drain,
                interactive: Arc::new(Semaphore::new(128)),
                config: Arc::new(RwLock::new(json!({}))),
                user_settings: Arc::default(),
                settings_edited: Arc::new(AtomicBool::new(false)),
                mcp_control: Arc::new(EmptyMcpControl),
                agent_model_control: None,
                provider_control: None,
                bundle_control: None,
                registry_control: None,
                pty: super::pty::PtyState::default(),
                default_agent: Default::default(),
                user_command_root: crate::version::paths::config_dir(),
                scratch_root: crate::version::paths::cache_dir().map(|d| d.join("scratch")),
                streams: StreamShutdown::default(),
                pure_guidance: false,
                session_list: broadcast::channel(4096).0,
                busy_updates,
                busy_projects: Arc::new(ArcSwap::from_pointee(HashSet::new())),
                #[cfg(feature = "relay")]
                relay: RelayHost::default(),
                hosts: Arc::new(HostPolicy::loopback()),
                ephemeral_grace: EphemeralGrace::default(),
                watchers: SessionWatchers::default(),
                instance_id: uuid::Uuid::now_v7().to_string(),
                server_generation: Arc::new(AtomicU64::new(1)),
                draining: Arc::new(AtomicBool::new(false)),
                drain_token: CancellationToken::new(),
                drain_url: Arc::new(Mutex::new(None)),
                replacement_url: Arc::new(Mutex::new(None)),
                tui_build_id: Arc::new(Mutex::new(compute_tui_build_id())),
                tui_web_build_id: Arc::new(Mutex::new(compute_tui_web_build_id())),
                draining_peers: Arc::new(hya_handoff::LocalOnly),
                server_gen_updates: broadcast::channel(16).0,
                session_gen_updates: broadcast::channel(256).0,
                session_handoffs: broadcast::channel(256).0,
                update_progress: broadcast::channel(64).0,
                reload_control: Arc::new(std::sync::OnceLock::new()),
                engine,
                agent,
            },
            handlers,
            busy_updates: busy_rx,
        }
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

macro_rules! builder_with {
    ($($vis:vis fn $name:ident($arg:ident: $ty:ty) => $field:ident = $val:expr;)*) => {$(
        $vis fn $name(mut self, $arg: $ty) -> Self { self.state.$field = $val; self }
    )*};
}
impl AppStateBuilder {
    pub fn build(self) -> AppState {
        let state = Arc::new(self.state);
        spawn_background_drivers(&state, self.busy_updates);
        AppState {
            handlers: self.handlers,
            state,
        }
    }
    /// Override the user-level directory shared by command discovery and
    /// execution. Pass None to read only project and bundled commands.
    pub fn with_user_command_root(mut self, root: Option<PathBuf>) -> Self {
        self.state.user_command_root = root;
        self
    }
    #[cfg(feature = "relay")]
    builder_with! {
        pub fn with_relay_host(r: RelayHost) => relay = r;
    }
    builder_with! {
        pub fn with_update_control(c: Arc<dyn UpdateControl>) => update_control = Some(c);
        pub fn with_allowed_hosts(h: HostPolicy) => hosts = Arc::new(h);
        pub fn with_scratch_root(r: impl Into<PathBuf>) => scratch_root = Some(r.into());
        pub fn with_ephemeral_grace(g: EphemeralGrace) => ephemeral_grace = g;
        pub fn with_user_settings(ctx: SettingsContext) => user_settings = Arc::new(OnceLock::from(ctx));
        pub(crate) fn with_pure_guidance(p: bool) => pure_guidance = p;
        pub(crate) fn with_default_agent(a: Option<String>) => default_agent = crate::app::sessions::DefaultAgent::new(a);
        pub fn with_mcp_control(c: Arc<dyn McpControl>) => mcp_control = c;
        pub fn with_agent_model_control(c: PersistentAgentModelControl) => agent_model_control = Some(Arc::new(c));
        pub fn with_provider_control(c: Arc<ProviderManager>) => provider_control = Some(c);
        pub fn with_bundle_control(c: Arc<dyn BundleControl>) => bundle_control = Some(c);
        pub fn with_registry_control(c: Arc<dyn RegistryControl>) => registry_control = Some(c);
        pub fn with_instance_id(id: String) => instance_id = id;
        pub fn with_server_generation(g: u64) => server_generation = Arc::new(AtomicU64::new(g));
        pub fn with_draining_peers(p: Arc<dyn hya_handoff::PeerDirectory>) => draining_peers = p;
    }
    pub fn with_permission_requests(mut self, rx: mpsc::UnboundedReceiver<AskRequest>) -> Self {
        let s = &mut self.state;
        Arc::make_mut(&mut s.controls).bind_permissions(rx, &s.engine, &self.handlers);
        self
    }
    pub fn with_question_requests(mut self, rx: mpsc::UnboundedReceiver<QuestionRequest>) -> Self {
        Arc::make_mut(&mut self.state.controls).bind_questions(rx, &self.handlers);
        self
    }
    pub fn with_version_control(mut self, vcs: Arc<dyn crate::app::vcs::VersionControl>) -> Self {
        Arc::make_mut(&mut self.state.controls).set_version_control(vcs);
        self
    }
    pub fn with_permissions_control(mut self, control: Arc<dyn PermissionsControl>) -> Self {
        Arc::make_mut(&mut self.state.controls).set_rules(control);
        self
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
    pub(super) fn command_catalog(&self) -> crate::app::commands::CommandCatalog<'_> {
        crate::app::commands::CommandCatalog {
            engine: &self.engine,
            trust_configured: self.controls.rules().is_some(),
            user_root: self.user_command_root.as_deref(),
        }
    }
    pub(super) fn turns(&self) -> crate::app::turns::Turns<'_> {
        crate::app::turns::Turns {
            catalog: self.command_catalog(),
            agent: &self.agent,
            queries: self.storage.sessions(),
            runs: &self.runs,
        }
    }
    pub(super) fn sessions(&self) -> crate::app::sessions::Sessions<'_> {
        crate::app::sessions::Sessions {
            engine: &self.engine,
            storage: &self.storage,
            controls: &self.controls,
            runs: &self.runs,
        }
    }
    pub(super) fn session_defaults(&self) -> crate::app::sessions::SessionDefaults<'_> {
        crate::app::sessions::SessionDefaults {
            fallback: &self.agent,
            preferred: &self.default_agent,
            models: self.agent_model_control.as_deref(),
            scratch_root: self.scratch_root.as_deref(),
        }
    }
    pub(super) fn projects(&self) -> Projects<'_> {
        Projects::new(&self.storage, &self.controls, &self.engine)
    }
    pub(crate) async fn proj(&self, s: SessionId) -> Result<Arc<Projection>, ApiError> {
        Ok(self.engine.read_projection_shared(s).await?)
    }
    pub(crate) async fn proj_core(&self, s: SessionId) -> Result<Arc<Projection>, ApiError> {
        Ok(self.store().read_projection_core(s).await?)
    }
    pub(crate) async fn require_session(&self, s: SessionId) -> Result<(), ApiError> {
        Ok(self.sessions().require(s).await?)
    }
    pub(crate) async fn require_proj_core(
        &self,
        s: SessionId,
    ) -> Result<Arc<Projection>, ApiError> {
        let p = self.proj_core(s).await?;
        if p.session.id.is_none() {
            return Err(ApiError::session_not_found(&s.to_string()));
        }
        Ok(p)
    }
    pub(crate) fn is_project_busy(&self, p: ProjectId) -> bool {
        self.busy_projects.load().contains(&p)
    }
    pub(super) fn reader(&self) -> SessionReader<'_> {
        SessionReader::new(&self.sessions(), &self.session_index).with_owner(self)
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
        client: Arc<dyn hya_handoff::DrainPins>,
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
    pub(crate) fn drain_client(&self) -> Option<Arc<dyn hya_handoff::DrainPins>> {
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
    pub fn delegated_publisher(&self) -> hya_handoff::EnvelopePublisher {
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

    pub fn session_runs(&self) -> hya_app::app::runs::SessionRuns<'_> {
        self.runs.for_engine(&self.engine)
    }
    pub(crate) async fn delete_session(&self, session: SessionId) -> Result<bool, ApiError> {
        if let Some(peer) = self.draining_peers.peer_for_session(session) {
            let _ = peer.unpin_and_reload_session(session, true).await;
        }
        let Some(removed) = self.session_runs().delete_session(session).await? else {
            return Ok(false);
        };
        self.forget_sessions(&removed);
        Ok(true)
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
