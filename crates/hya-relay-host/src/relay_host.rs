//! Relay host connector: room registration, identity persistence, Noise tunnel, and stream serving.

mod address;
mod identity;
use crate::relay_net::device::{self, IdentityProvider};
use anyhow::{Context as _, ensure};
use futures::future::BoxFuture;
use identity::RelayIdentity;
use remote::Manager;
pub mod remote;
use std::collections::VecDeque;
use std::future::Future as _;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use futures::{SinkExt as _, StreamExt as _};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};
use tokio_util::task::TaskTracker;

use crate::relay_net::client::{
    Backoff, BindingChoice, ClientConfig, ClientError, HeartbeatConfig, ReconnectPolicy,
    RelayClient, RetryKind, register_host,
};
use crate::relay_net::link::Transport;
use crate::relay_net::link::{RelayAddress, RelayLink, RoomId};
use crate::relay_net::proto::{ProxyToHost, proxy_to_host::Frame as PFrame};
use crate::relay_net::transport::TransportError;
use crate::relay_net::tunnel::{NoiseStream, TunnelConfig};
use std::sync::Weak;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
pub(crate) const DEFAULT_REGISTER_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const DEFAULT_MAX_STREAMS: usize = 64;
pub(crate) const DEFAULT_MAX_HANDSHAKES: usize = 16;
pub(crate) const DEFAULT_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
const FLUSH_LINGER: Duration = Duration::from_millis(200);

#[derive(Clone, Debug)]
pub struct RelayHostConfig {
    pub identity_path: Option<PathBuf>,
    pub heartbeat: HeartbeatConfig,
    pub handshake_timeout: Duration,
    pub register_timeout: Duration,
    pub max_streams: usize,
    pub max_handshakes: usize,
    pub reconnect: ReconnectPolicy,
    pub shutdown_grace: Duration,
}
impl Default for RelayHostConfig {
    fn default() -> Self {
        Self {
            identity_path: None,
            heartbeat: HeartbeatConfig::default(),
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            register_timeout: DEFAULT_REGISTER_TIMEOUT,
            max_streams: DEFAULT_MAX_STREAMS,
            max_handshakes: DEFAULT_MAX_HANDSHAKES,
            reconnect: ReconnectPolicy::default(),
            shutdown_grace: DEFAULT_SHUTDOWN_GRACE,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelaySettings {
    pub proxy_url: String,
    pub transport: Transport,
    pub extra_ca: Option<PathBuf>,
    pub ephemeral: bool,
}
impl RelaySettings {
    #[must_use]
    pub fn new(proxy_url: impl Into<String>) -> Self {
        Self {
            proxy_url: proxy_url.into(),
            transport: Transport::Auto,
            extra_ca: None,
            ephemeral: false,
        }
    }
    pub(crate) fn address(&self) -> Result<RelayAddress, RelayHostError> {
        parse_proxy_url(&self.proxy_url)
    }
}

pub use address::RelayHostError;
pub use address::parse_proxy_url;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayState {
    Disconnected,
    Connecting,
    Connected,
    Backoff,
}

#[derive(Clone, Debug)]
pub struct RelayStatus {
    pub state: RelayState,
    pub proxy: Option<String>,
    pub room_id: Option<String>,
    pub redacted_link: Option<String>,
    pub transport: Option<Transport>,
    pub binding: Option<BindingChoice>,
    pub last_error: Option<String>,
    pub connected_since: Option<SystemTime>,
    pub active_streams: usize,
    pub ephemeral: bool,
}

pub type SettingsHook = Arc<dyn Fn(Option<&RelaySettings>) + Send + Sync>;

struct Shared {
    state: RelayState,
    settings: Option<RelaySettings>,
    address: Option<RelayAddress>,
    identity: Option<Arc<RelayIdentity>>,
    persisted: bool,
    last_error: Option<String>,
    connected_since: Option<SystemTime>,
    binding: Option<BindingChoice>,
    streams: CancellationToken,
}
impl Shared {
    fn reset_streams(&mut self) {
        self.streams.cancel();
        self.streams = CancellationToken::new();
    }
    fn clear(&mut self) {
        self.reset_streams();
        self.state = RelayState::Disconnected;
        (
            self.settings,
            self.address,
            self.last_error,
            self.connected_since,
            self.binding,
        ) = (None, None, None, None, None);
    }
}

struct Inner {
    remote: OnceLock<Result<Arc<remote::Manager>, String>>,
    endpoint: OnceLock<remote::Endpoint>,
    config: RelayHostConfig,
    service: Mutex<Option<Weak<dyn StreamService>>>,
    control: tokio::sync::Mutex<Option<(CancellationToken, JoinHandle<()>)>>,
    shared: Mutex<Shared>,
    hook: Mutex<Option<SettingsHook>>,
    active: Arc<AtomicUsize>,
    limit: Arc<Semaphore>,
    handshakes: Arc<Semaphore>,
    open_token: watch::Sender<[u8; 32]>,
    confirmed_token: watch::Sender<Option<[u8; 32]>>,
    graceful: CancellationToken,
    tasks: TaskTracker,
    stopped: AtomicBool,
}

#[derive(Clone)]
pub struct RelayHost {
    inner: Arc<Inner>,
}
impl std::fmt::Debug for RelayHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayHost")
            .field("state", &self.status().state)
            .finish_non_exhaustive()
    }
}
impl Default for RelayHost {
    fn default() -> Self {
        Self::new(RelayHostConfig::default())
    }
}

impl RelayHost {
    #[must_use]
    pub fn new(config: RelayHostConfig) -> Self {
        let (limit, handshakes) = (
            Arc::new(Semaphore::new(config.max_streams.max(1))),
            Arc::new(Semaphore::new(config.max_handshakes.max(1))),
        );
        let shared = Shared {
            state: RelayState::Disconnected,
            settings: None,
            address: None,
            identity: None,
            persisted: false,
            last_error: None,
            connected_since: None,
            binding: None,
            streams: CancellationToken::new(),
        };
        Self {
            inner: Arc::new(Inner {
                remote: OnceLock::new(),
                endpoint: OnceLock::new(),
                config,
                service: Mutex::new(None),
                control: tokio::sync::Mutex::new(None),
                hook: Mutex::new(None),
                shared: Mutex::new(shared),
                active: Arc::new(AtomicUsize::new(0)),
                limit,
                handshakes,
                open_token: watch::Sender::new([0; 32]),
                confirmed_token: watch::Sender::new(None),
                graceful: CancellationToken::new(),
                tasks: TaskTracker::new(),
                stopped: AtomicBool::new(false),
            }),
        }
    }
    pub fn set_settings_hook(&self, hook: SettingsHook) {
        *lock(&self.inner.hook) = Some(hook);
    }
    /// Register a weak reference so a service that owns its relay host can
    /// still be dropped. Device rooms inherit the current service.
    pub fn set_service(&self, service: impl Into<Weak<dyn StreamService>>) {
        let service = service.into();
        *lock(&self.inner.service) = Some(service);
    }

    pub async fn connect(&self, settings: RelaySettings) -> Result<RelayLink, RelayHostError> {
        self.connect_with_override_identity(settings, None).await
    }

    async fn connect_with_override_identity(
        &self,
        settings: RelaySettings,
        override_id: Option<(Arc<RelayIdentity>, bool)>,
    ) -> Result<RelayLink, RelayHostError> {
        let inner = &self.inner;
        let mut ctrl = inner.control.lock().await;
        if inner.stopped.load(Ordering::SeqCst) {
            return Err(RelayHostError::Stopping);
        }
        let addr = settings.address()?;
        if let Some(ca) = &settings.extra_ca
            && !ca.is_file()
        {
            return Err(RelayHostError::InvalidArgument(format!(
                "the relay CA file {} does not exist",
                ca.display()
            )));
        }
        let cfg = ClientConfig {
            transport: settings.transport,
            extra_ca_pem: settings.extra_ca.clone(),
            heartbeat: inner.config.heartbeat,
            ..ClientConfig::default()
        };
        let (id, persisted) = match override_id {
            Some(pair) => pair,
            None => self.identity_for(&settings)?,
        };
        let client =
            if let Some(key) = inner.endpoint.get().and_then(|ep| ep.worker_key.as_deref()) {
                RelayClient::cloudflare(addr.clone(), id.room_id(), Some(key))
            } else {
                RelayClient::new(addr.clone(), cfg)
            }
            .map_err(|e| RelayHostError::InvalidArgument(e.to_string()))?;
        if let Some(prev) = ctrl.take() {
            stop_session(prev).await;
        }
        let cancel = CancellationToken::new();
        {
            let mut s = lock(&inner.shared);
            s.clear();
            s.state = RelayState::Connecting;
            (s.settings, s.address, s.identity, s.persisted) = (
                Some(settings.clone()),
                Some(addr.clone()),
                Some(id.clone()),
                persisted,
            );
        }
        inner.open_token.send_replace(id.open_token_hash());
        *ctrl = Some((
            cancel.clone(),
            tokio::spawn(host_loop(inner.clone(), client, id.clone(), cancel)),
        ));
        drop(ctrl);
        if let Some(h) = lock(&inner.hook).clone() {
            h(Some(&settings));
        }
        Ok(link_of(&addr, &settings, &id))
    }

    /// Snapshot current relay settings (and ephemeral key material if applicable)
    /// for seamless Tier 2 binary handoff over the owner-only control socket.
    #[must_use]
    pub fn export_handoff_state(&self) -> Option<hya_session::handoff::RelayHandoffState> {
        let s = lock(&self.inner.shared);
        let settings = s.settings.as_ref()?;
        let ephemeral_identity_json = if settings.ephemeral || !s.persisted {
            s.identity.as_ref().and_then(|id| id.to_json().ok())
        } else {
            None
        };
        Some(hya_session::handoff::RelayHandoffState {
            proxy_url: settings.proxy_url.clone(),
            transport: match settings.transport {
                Transport::Auto => "auto".into(),
                Transport::Grpc => "grpc".into(),
                Transport::Ws => "ws".into(),
            },
            extra_ca: settings.extra_ca.clone(),
            ephemeral: settings.ephemeral,
            ephemeral_identity_json,
        })
    }

    /// Restore relay connection on the successor process using exported handoff state.
    pub async fn restore_handoff_state(
        &self,
        state: hya_session::handoff::RelayHandoffState,
    ) -> Result<RelayLink, RelayHostError> {
        let transport = match state.transport.as_str() {
            "grpc" => Transport::Grpc,
            "ws" => Transport::Ws,
            _ => Transport::Auto,
        };
        let settings = RelaySettings {
            proxy_url: state.proxy_url,
            transport,
            extra_ca: state.extra_ca,
            ephemeral: state.ephemeral,
        };
        let override_id = match state.ephemeral_identity_json {
            Some(json) => Some((
                Arc::new(RelayIdentity::from_json(&json).map_err(RelayHostError::Identity)?),
                false,
            )),
            None => None,
        };
        self.connect_with_override_identity(settings, override_id)
            .await
    }

    /// Stop the relay control loop so a successor process can claim the room, while
    /// keeping existing Noise streams alive for draining pinned sessions.
    pub async fn disconnect_control_keep_streams(&self) {
        let mut ctrl = self.inner.control.lock().await;
        if let Some(sess) = ctrl.take() {
            stop_session(sess).await;
        }
        let mut s = lock(&self.inner.shared);
        s.state = RelayState::Disconnected;
    }

    fn identity_for(
        &self,
        settings: &RelaySettings,
    ) -> Result<(Arc<RelayIdentity>, bool), RelayHostError> {
        let fresh = || {
            RelayIdentity::generate()
                .map(Arc::new)
                .map_err(RelayHostError::Identity)
        };
        if settings.ephemeral {
            return Ok((fresh()?, false));
        }
        if let Some(path) = &self.inner.config.identity_path {
            return Ok((
                Arc::new(RelayIdentity::load_or_create(path).map_err(RelayHostError::Identity)?),
                true,
            ));
        }
        let cur = {
            let s = lock(&self.inner.shared);
            s.identity.clone().filter(|_| !s.persisted)
        };
        Ok((
            match cur {
                Some(id) => id,
                None => fresh()?,
            },
            false,
        ))
    }

    pub(crate) async fn disconnect(&self) -> bool {
        let mut ctrl = self.inner.control.lock().await;
        let Some(sess) = ctrl.take() else {
            return false;
        };
        stop_session(sess).await;
        {
            let mut s = lock(&self.inner.shared);
            if s.settings.as_ref().is_some_and(|c| c.ephemeral) {
                s.identity = None;
            }
            s.clear();
        }
        drop(ctrl);
        if let Some(h) = lock(&self.inner.hook).clone() {
            h(None);
        }
        true
    }

    pub(crate) async fn rotate(&self) -> Result<Option<RelayLink>, RelayHostError> {
        let _ctrl = self.inner.control.lock().await;
        if self.inner.stopped.load(Ordering::SeqCst) {
            return Err(RelayHostError::Stopping);
        }
        let (cur, persisted) = {
            let s = lock(&self.inner.shared);
            (s.identity.clone(), s.persisted)
        };
        let (cur, persisted) = match (cur, &self.inner.config.identity_path) {
            (Some(id), _) => (id, persisted),
            (None, Some(path)) => (
                Arc::new(RelayIdentity::load_or_create(path).map_err(RelayHostError::Identity)?),
                true,
            ),
            (None, None) => {
                return Err(RelayHostError::FailedPrecondition(
                    "there is no relay identity to rotate: connect to a relay first".into(),
                ));
            }
        };
        let rotated = cur.rotated().map_err(RelayHostError::Identity)?;
        if persisted && let Some(path) = &self.inner.config.identity_path {
            rotated.save(path).map_err(RelayHostError::Identity)?;
        }
        let rotated = Arc::new(rotated);
        let new_hash = rotated.open_token_hash();
        let (link, reg) = {
            let mut s = lock(&self.inner.shared);
            (s.identity, s.persisted) = (Some(rotated.clone()), persisted);
            s.reset_streams();
            (
                s.address
                    .as_ref()
                    .zip(s.settings.as_ref())
                    .map(|(a, c)| link_of(a, c, &rotated)),
                s.state == RelayState::Connected,
            )
        };
        let mut confirmed = self.inner.confirmed_token.subscribe();
        self.inner.open_token.send_replace(new_hash);
        if reg {
            let _ = tokio::time::timeout(
                self.inner.config.register_timeout,
                confirmed.wait_for(|h| *h == Some(new_hash)),
            )
            .await;
        }
        Ok(link)
    }

    #[must_use]
    pub(crate) fn link(&self) -> Option<RelayLink> {
        let s = lock(&self.inner.shared);
        Some(link_of(
            s.address.as_ref()?,
            s.settings.as_ref()?,
            s.identity.as_ref()?,
        ))
    }

    #[must_use]
    pub fn status(&self) -> RelayStatus {
        let s = lock(&self.inner.shared);
        let conn = s.settings.is_some();
        let redacted_link = s
            .address
            .as_ref()
            .zip(s.settings.as_ref())
            .zip(s.identity.as_ref())
            .map(|((a, c), id)| link_of(a, c, id).redacted());
        RelayStatus {
            state: s.state,
            proxy: s.address.as_ref().map(RelayAddress::base_url),
            room_id: s
                .identity
                .as_ref()
                .filter(|_| conn)
                .map(|id| id.room_id().as_str().to_owned()),
            redacted_link,
            transport: s.settings.as_ref().map(|c| c.transport),
            binding: s.binding.clone(),
            last_error: s.last_error.clone(),
            connected_since: s.connected_since,
            active_streams: self.inner.active.load(Ordering::SeqCst),
            ephemeral: conn && !s.persisted,
        }
    }

    pub async fn shutdown(&self) {
        let inner = &self.inner;
        let mut ctrl = inner.control.lock().await;
        inner.stopped.store(true, Ordering::SeqCst);
        let serving = inner.active.load(Ordering::SeqCst) > 0;
        inner.graceful.cancel();
        inner.tasks.close();
        let _ = tokio::time::timeout(inner.config.shutdown_grace, inner.tasks.wait()).await;
        if serving {
            tokio::time::sleep(FLUSH_LINGER).await;
        }
        if let Some(sess) = ctrl.take() {
            stop_session(sess).await;
        }
        let streams = {
            let mut s = lock(&inner.shared);
            (s.state, s.connected_since) = (RelayState::Disconnected, None);
            s.streams.clone()
        };
        streams.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(1), inner.tasks.wait()).await;
        *lock(&inner.service) = None;
    }
}

impl RelayHost {
    fn load_remote(&self, provider: Arc<dyn IdentityProvider>) -> anyhow::Result<Arc<Manager>> {
        Manager::load(
            Arc::downgrade(&self.inner) as std::sync::Weak<dyn remote::RoomFactory>,
            self.inner.config.identity_path.as_deref(),
            provider,
        )
    }

    /// Install an account or custom identity verifier before the first
    /// registration. Persisted grants stay bound to one identity namespace.
    pub fn set_identity_provider(&self, provider: Arc<dyn IdentityProvider>) -> anyhow::Result<()> {
        ensure!(
            !provider.id().is_empty(),
            "identity provider requires an id"
        );
        let remote = self.load_remote(provider)?;
        self.inner
            .remote
            .set(Ok(remote))
            .map_err(|_| anyhow::anyhow!("remote access already initialized"))
    }
    pub fn remote(&self) -> anyhow::Result<Arc<Manager>> {
        self.inner
            .remote
            .get_or_init(|| {
                self.load_remote(Arc::new(device::LocalDevice))
                    .map_err(|e| e.to_string())
            })
            .clone()
            .map_err(anyhow::Error::msg)
    }
    pub async fn resume_remote(&self) -> anyhow::Result<()> {
        self.remote()?.resume().await
    }
    pub async fn stop_remote(&self) {
        if let Some(Ok(m)) = self.inner.remote.get() {
            m.stop().await;
        }
    }
}

impl remote::RoomFactory for Inner {
    fn open(
        &self,
        endpoint: remote::Endpoint,
        address: String,
        identity: RelayIdentity,
    ) -> BoxFuture<'_, anyhow::Result<(RelayLink, Arc<dyn remote::Room>)>> {
        Box::pin(async move {
            let worker = endpoint.worker_key.is_some();
            let server = lock(&self.service).clone().context("host not serving")?;
            let host = RelayHost::new(RelayHostConfig {
                identity_path: None,
                handshake_timeout: Duration::from_secs(15),
                ..self.config.clone()
            });
            host.set_service(server);
            host.inner
                .endpoint
                .set(endpoint)
                .map_err(|_| anyhow::anyhow!("endpoint already set"))?;
            let mut cfg = RelaySettings::new(address);
            if worker {
                cfg.transport = Transport::Ws
            }
            let link = host
                .connect_with_override_identity(cfg, Some((Arc::new(identity), false)))
                .await?;

            Ok((link, Arc::new(host) as Arc<dyn remote::Room>))
        })
    }
}
impl remote::Room for RelayHost {
    fn connected(&self) -> bool {
        self.status().state == RelayState::Connected
    }
    fn retire(self: Arc<Self>) {
        lock(&self.inner.shared).streams.cancel();
        tokio::spawn(async move {
            self.shutdown().await;
        });
    }
    fn wait_registered(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            let mut confirmed = self.inner.confirmed_token.subscribe();
            tokio::time::timeout(Duration::from_secs(15), confirmed.wait_for(Option::is_some))
                .await
                .context("relay registration timed out")??;
            Ok(())
        })
    }
}
fn link_of(addr: &RelayAddress, cfg: &RelaySettings, id: &RelayIdentity) -> RelayLink {
    RelayLink::from_keys(
        addr.clone(),
        id.room_id(),
        cfg.transport,
        *id.noise.public(),
        &id.psk,
    )
}
async fn stop_session((cancel, mut task): (CancellationToken, JoinHandle<()>)) {
    cancel.cancel();
    if tokio::time::timeout(Duration::from_secs(3), &mut task)
        .await
        .is_err()
    {
        task.abort();
    }
}

async fn host_loop(
    inner: Arc<Inner>,
    client: RelayClient,
    id: Arc<RelayIdentity>,
    cancel: CancellationToken,
) {
    let mut backoff = Backoff::new(inner.config.reconnect);
    loop {
        lock(&inner.shared).state = RelayState::Connecting;
        let res = run_session(&inner, &client, &id, &mut backoff, &cancel).await;
        inner.confirmed_token.send_replace(None);
        let (kind, err) = match res {
            Ok(Some(e)) => e,
            Ok(None) => return,
            Err(e) => (RetryKind::of_client_error(&e), e.to_string()),
        };
        if cancel.is_cancelled() {
            return;
        }
        let (delay, clean) = (backoff.next_delay(kind), crate::display::display_text(&err));
        tracing::warn!(error = %clean, "relay host connection ended");
        {
            let mut s = lock(&inner.shared);
            (s.state, s.last_error, s.connected_since) = (RelayState::Backoff, Some(clean), None);
        }
        tokio::select! { () = cancel.cancelled() => return, () = tokio::time::sleep(delay) => {} }
    }
}

async fn run_session(
    inner: &Arc<Inner>,
    client: &RelayClient,
    id: &Arc<RelayIdentity>,
    backoff: &mut Backoff,
    cancel: &CancellationToken,
) -> Result<Option<(RetryKind, String)>, ClientError> {
    let mut tokens = inner.open_token.subscribe();
    let hash = *tokens.borrow_and_update();
    let reg = async {
        let mut c = client.host().await?;
        let r = register_host(&mut c, &id.signing, &hash, inner.config.register_timeout).await?;
        Ok::<_, ClientError>((c, r))
    };
    let (mut ctrl, reg) =
        tokio::select! { () = cancel.cancelled() => return Ok(None), r = reg => r? };
    let (room, mut unconfirmed) = (reg.room().clone(), VecDeque::new());
    inner.confirmed_token.send_replace(Some(hash));
    backoff.connected();
    let binding = client.binding().await.ok();
    {
        let mut s = lock(&inner.shared);
        (s.state, s.last_error, s.connected_since, s.binding) = (
            RelayState::Connected,
            None,
            Some(SystemTime::now()),
            binding,
        );
    }
    loop {
        tokio::select! {
            () = cancel.cancelled() => {
                let _ = tokio::time::timeout(Duration::from_secs(2), ctrl.close()).await;
                return Ok(None);
            }
            Ok(()) = tokens.changed() => {
                let h = *tokens.borrow_and_update();
                if let Err(e) = ctrl.send(reg.update_open_token_frame(&id.signing, &h)).await {
                    return Ok(Some((RetryKind::of_transport_error(&e), e.to_string())));
                }
                unconfirmed.push_back(h);
            }
            item = ctrl.next() => match item {
                Some(Ok(ProxyToHost { frame: Some(PFrame::Incoming(inc)) })) => spawn_stream(inner, client, &room, inc.stream_id),
                Some(Ok(ProxyToHost { frame: Some(PFrame::OpenTokenUpdated(_)) })) => {
                    if let Some(h) = unconfirmed.pop_front() { inner.confirmed_token.send_replace(Some(h)); }
                }
                Some(Ok(ProxyToHost { frame: Some(PFrame::Error(e)) })) => {
                    let f = TransportError::Status { code: e.error_code(), message: e.message };
                    return Ok(Some((RetryKind::of_transport_error(&f), f.to_string())));
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => return Ok(Some((RetryKind::of_transport_error(&e), e.to_string()))),
                None => return Ok(Some((RetryKind::Normal, "the relay ended the control stream".into()))),
            }
        }
    }
}

fn spawn_stream(inner: &Arc<Inner>, client: &RelayClient, room: &RoomId, stream_id: String) {
    if inner.stopped.load(Ordering::SeqCst) || inner.limit.available_permits() == 0 {
        return;
    }
    let Ok(hs_slot) = inner.handshakes.clone().try_acquire_owned() else {
        return;
    };
    let Some(server) = lock(&inner.service).as_ref().and_then(Weak::upgrade) else {
        return;
    };
    let (inner, client, room) = (inner.clone(), client.clone(), room.clone());
    inner.tasks.clone().spawn(async move {
        let Ok(leg) = client.accept(&stream_id).await else {
            return;
        };
        let (id, streams) = {
            let s = lock(&inner.shared);
            (s.identity.clone(), s.streams.clone())
        };
        let Some(id) = id else { return };
        let hs = NoiseStream::respond(leg, &room, &id.noise, &id.psk, TunnelConfig::default());
        let Ok(Ok(tunnel)) = tokio::time::timeout(inner.config.handshake_timeout, hs).await else {
            return;
        };
        let mut principal = None;
        let tunnel: Pin<Box<dyn TunnelIo>> = if let Some(ep) = inner.endpoint.get() {
            let accepted = tokio::select! {
                () = streams.cancelled() => return,
                r = tokio::time::timeout(Duration::from_secs(620), ep.accept(tunnel, streams.clone())) => r,
            };
            let Ok(Ok(Some((secured, peer)))) = accepted else { return; };
            principal = Some(peer);
            Box::pin(secured)
        } else {
            Box::pin(tunnel)
        };
        drop(hs_slot);
        let Ok(_permit) = inner.limit.clone().try_acquire_owned() else {
            return;
        };
        inner.active.fetch_add(1, Ordering::SeqCst);
        // Authorization, tools and SSE use the original cancellation token.
        // Only the transport delivering a self-revocation receipt gets a
        // bounded flush. The guard follows upgrades and dies with the I/O.
        let finish_reply = principal.as_ref().map(|p| p.finish_reply.clone());
        let (streams, watcher) = if let Some(receipt) = finish_reply.clone() {
            let transport = CancellationToken::new();
            let kill = transport.clone();
            let task = tokio::spawn(async move {
                streams.cancelled().await;
                if receipt.load(Ordering::Acquire) {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                kill.cancel();
            });
            (transport, Some(tokio_util::task::AbortOnDropHandle::new(task)))
        } else {
            (streams, None)
        };
        let io = Killable {
            finish_reply,
            _watcher: watcher,
            inner: tunnel,
            rc: Box::pin(streams.clone().cancelled_owned()),
            wc: Box::pin(streams.clone().cancelled_owned()),
            active: inner.active.clone(),
            _permit,
        };
        server
            .serve(
                Box::new(io),
                principal,
                inner.graceful.clone(),
                (streams, inner.config.shutdown_grace),
            )
            .await;
    });
}

/// The owner of the stream service controls its lifetime independently of
/// the host, including any additional per-device rooms.
///
/// A peer is present only for a verified device connection. A legacy
/// connection is still remote and must never be treated as a local peer.
pub trait StreamService: Send + Sync {
    fn serve(
        self: Arc<Self>,
        io: Box<dyn TunnelIo>,
        principal: Option<remote::Principal>,
        graceful: CancellationToken,
        kill: (CancellationToken, Duration),
    ) -> BoxFuture<'static, ()>;
}
pub trait TunnelIo: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> TunnelIo for T {}
struct Killable<T> {
    finish_reply: Option<Arc<AtomicBool>>,
    _watcher: Option<tokio_util::task::AbortOnDropHandle<()>>,
    inner: T,
    rc: Pin<Box<WaitForCancellationFutureOwned>>,
    wc: Pin<Box<WaitForCancellationFutureOwned>>,
    active: Arc<AtomicUsize>,
    _permit: OwnedSemaphorePermit,
}
impl<T> Drop for Killable<T> {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
    }
}
macro_rules! kpoll {
    ($self:ident, $f:ident, $cx:ident, $call:expr) => {{
        if $self.$f.as_mut().poll($cx).is_ready() {
            return Poll::Ready(Err(std::io::Error::new(
                ErrorKind::ConnectionAborted,
                "relay stream closed",
            )));
        }
        $call
    }};
}
impl<T: AsyncRead + Unpin> AsyncRead for Killable<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        kpoll!(self, rc, cx, Pin::new(&mut self.inner).poll_read(cx, buf))
    }
}
impl<T: AsyncRead + AsyncWrite + Unpin> AsyncWrite for Killable<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        kpoll!(self, wc, cx, Pin::new(&mut self.inner).poll_write(cx, buf))
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        kpoll!(self, wc, cx, Pin::new(&mut self.inner).poll_flush(cx))
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        std::task::ready!(kpoll!(
            self,
            wc,
            cx,
            Pin::new(&mut self.inner).poll_shutdown(cx)
        ))?;
        if self
            .finish_reply
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
        {
            // A relay flush can just enqueue frames. Keep the tracked room alive
            // through the peer's half-close, bounded by the transport watcher.
            // Discard pipelined bytes without dispatching another request.
            let mut bytes = [0; 1024];
            let mut buf = ReadBuf::new(&mut bytes);
            std::task::ready!(Pin::new(&mut self.inner).poll_read(cx, &mut buf))?;
            if !buf.filled().is_empty() {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
        }
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn test_stream(
        receipt: bool,
        cancel: CancellationToken,
    ) -> (Killable<tokio::io::DuplexStream>, tokio::io::DuplexStream) {
        let (host, peer) = tokio::io::duplex(64);
        let io = Killable {
            finish_reply: Some(Arc::new(AtomicBool::new(receipt))),
            _watcher: None,
            inner: host,
            rc: Box::pin(cancel.clone().cancelled_owned()),
            wc: Box::pin(cancel.cancelled_owned()),
            active: Arc::new(AtomicUsize::new(1)),
            _permit: Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap(),
        };
        (io, peer)
    }

    #[tokio::test]
    async fn self_revocation_keeps_room_alive_until_peer_finishes() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let (mut io, mut peer) = test_stream(true, CancellationToken::new());
        let active = io.active.clone();
        let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}";
        io.write_all(reply).await.unwrap();
        io.flush().await.unwrap();
        let shutdown = async move { io.shutdown().await };
        tokio::pin!(shutdown);
        // The write fits in the queue. No peer has read it yet.
        assert!(futures::poll!(&mut shutdown).is_pending());
        assert_eq!(active.load(Ordering::SeqCst), 1);
        let mut received = Vec::new();
        peer.read_to_end(&mut received).await.unwrap();
        assert_eq!(received, reply);
        peer.write_all(b"pipelined").await.unwrap();
        assert!(futures::poll!(&mut shutdown).is_pending());
        peer.shutdown().await.unwrap();
        assert!(matches!(futures::poll!(&mut shutdown), Poll::Ready(Ok(()))));
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn only_receipts_wait_for_the_peer_and_transport_cancellation_ends_the_wait() {
        use tokio::io::AsyncWriteExt as _;

        let cancel = CancellationToken::new();
        let (mut other, _peer) = test_stream(false, cancel.clone());
        assert!(matches!(
            futures::poll!(std::pin::pin!(other.shutdown())),
            Poll::Ready(Ok(()))
        ));

        let (mut receipt, _silent_peer) = test_stream(true, cancel.clone());
        let shutdown = receipt.shutdown();
        tokio::pin!(shutdown);
        assert!(futures::poll!(&mut shutdown).is_pending());
        cancel.cancel();
        assert_eq!(
            shutdown.await.unwrap_err().kind(),
            ErrorKind::ConnectionAborted
        );
    }

    #[test]
    fn relay_url_redaction_and_identity_file_permissions() {
        let err = parse_proxy_url("ftp://relay.example.com/x#S3CR3T")
            .unwrap_err()
            .to_string();
        assert!(
            !err.contains("S3CR3T") && parse_proxy_url("https://relay.example.com/hya").is_ok()
        );
        let dir = std::env::temp_dir().join(format!("hya-id-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("id.json");
        let _ = std::fs::remove_file(&p);
        let first = RelayIdentity::load_or_create(&p).unwrap();
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            first.room_id(),
            RelayIdentity::load_or_create(&p).unwrap().room_id()
        );
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(RelayIdentity::load(&p), Err(e) if e.contains("chmod 600")));
        let _ = std::fs::remove_dir_all(dir);
    }
}
