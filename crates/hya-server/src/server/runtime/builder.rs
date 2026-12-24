//! Bind a host's controls, shared storage, limits and task group before starting the drivers.
use super::{AppState, DrainSlot, ServerState, drivers::spawn_background_drivers};
use crate::app::{
    HostControls, PersistentAgentModelControl, ProviderManager,
    bundle_control::{BundleControl, RegistryControl},
    config::user_settings::SettingsContext,
    control::{EmptyMcpControl, McpControl, PermissionsControl, UpdateControl},
    service_storage::ServiceStorage,
    tasks::TaskGroup,
};
use crate::engine::{AgentSpec, SessionEngine};
#[cfg(feature = "relay")]
use crate::server::relay_host::RelayHost;
use crate::server::{
    authority::HostPolicy,
    frontend::{compute_tui_build_id, compute_tui_web_build_id},
    lifecycle::StreamShutdown,
    pty::PtyState,
    watchers::{EphemeralGrace, SessionWatchers},
};
use crate::tool::{AskRequest, QuestionRequest};
use arc_swap::ArcSwap;
use hya_app::app::runs::{BusyUpdate, RunRegistry};
use serde_json::json;
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64},
    },
};
use tokio::sync::{RwLock, Semaphore, broadcast, mpsc};
use tokio_util::sync::CancellationToken;

#[must_use]
pub struct AppStateBuilder {
    handlers: Arc<TaskGroup>,
    busy_updates: mpsc::UnboundedReceiver<BusyUpdate>,
    state: ServerState,
}

impl AppState {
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
                installed: Arc::default(),
                settings_edited: Arc::new(AtomicBool::new(false)),
                mcp_control: Arc::new(EmptyMcpControl),
                agent_model_control: None,
                provider_control: None,
                bundle_control: None,
                registry_control: None,
                pty: PtyState::default(),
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
                draining_peers: Arc::new(hya_session::handoff::LocalOnly),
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
        pub fn with_draining_peers(p: Arc<dyn hya_session::handoff::PeerDirectory>) => draining_peers = p;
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
