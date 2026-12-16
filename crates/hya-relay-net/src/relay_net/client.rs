//! Relay client: gRPC & WebSocket bindings, TLS, auto negotiation, heartbeats, and backoff.

use std::collections::HashMap;
use std::error::Error as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::{fmt, future::Future, marker::PhantomData, time::Duration};

use ed25519_dalek::{Signer, SigningKey};
use futures::{Sink, SinkExt, Stream, StreamExt};
use hyper::body::{Body as HttpBody, Bytes, Frame, SizeHint};
use hyper_util::rt::TokioIo;
use rand_core::{OsRng, TryRngCore};
use rustls::RootCertStore;
use rustls_pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout};
use tokio_rustls::TlsConnector;
use tokio_stream::wrappers::ReceiverStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error as WsError, Message, client::IntoClientRequest};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};
use tonic::{Response, Status, Streaming, codegen::http, transport::Endpoint};
use tower::{ServiceBuilder, util::BoxCloneService};

use crate::relay_net::keys::{OpenToken, random_bytes};
use crate::relay_net::link::{RelayAddress, RelayLink, RoomId, Transport, WsRoute};
use crate::relay_net::proto::relay_client::RelayClient as GenClient;
use crate::relay_net::proto::{
    Accept, Chunk, HostFrame, Open, ProxyToHost, Register, RelayErrorCode, UpdateOpenToken, chunk,
    host_frame, proxy_to_host, register_signing_message, relay_error_code_from_grpc,
    update_open_token_signing_message,
};
use crate::relay_net::transport::{
    BoxedTransport, ChanTransport, ChunkTransport, FinalError, HostControlTransport,
    IncomingStream, NOT_FOUND_BODY, TransportError, load_pem_certs, transport_tls_provider,
    ws_close_to_err, ws_err,
};
use ClientError as CE;
use ProbeFailureKind as K;

pub use heartbeat::{DEFAULT_HEARTBEAT_INTERVAL, HeartbeatConfig, with_heartbeat};

pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_OPEN_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_CLIENT_MESSAGE_SIZE: usize = crate::relay_net::tunnel::MAX_NOISE_MESSAGE + 1024;
const ALPN_H2: &[u8] = b"h2";
const ALPN_HTTP1: &[u8] = b"http/1.1";

pub mod heartbeat {
    use futures::{SinkExt as _, StreamExt as _};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use tokio::time::sleep_until;

    use crate::relay_net::proto::{
        Chunk, Heartbeat, HostFrame, ProxyToHost, chunk, host_frame, proxy_to_host,
    };
    use crate::relay_net::transport::{BoxedTransport, ChanTransport, TransportError};
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };
    use tokio::{sync::mpsc, time::Instant};
    use tokio_stream::wrappers::ReceiverStream;
    use tokio_util::sync::CancellationToken;

    pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct HeartbeatConfig {
        pub interval: Duration,
        pub dead_peer_after: Duration,
    }
    impl HeartbeatConfig {
        pub fn every(interval: Duration) -> Self {
            Self {
                interval,
                dead_peer_after: interval.saturating_mul(3),
            }
        }
        pub fn disabled() -> Self {
            Self {
                interval: Duration::ZERO,
                dead_peer_after: Duration::ZERO,
            }
        }
        setters!(dead_peer_after: Duration => dead_peer_after = dead_peer_after);
    }
    impl Default for HeartbeatConfig {
        fn default() -> Self {
            Self::every(DEFAULT_HEARTBEAT_INTERVAL)
        }
    }

    pub trait OutgoingFrame: Send + 'static {
        fn probe(seq: u64) -> Self;
        fn pong(seq: u64) -> Self;
        fn ends_direction(&self) -> bool;
    }
    pub trait IncomingFrame: Send + 'static {
        fn heartbeat(&self) -> Option<Heartbeat>;
        fn ends_direction(&self) -> bool;
    }

    macro_rules! hb_frames {
        ($tx:ty, $txf:path, $rx:ty, $rxf:path, $cl:expr) => {
            impl OutgoingFrame for $tx {
                fn probe(seq: u64) -> Self {
                    Self {
                        frame: Some($txf(Heartbeat { seq, pong: false })),
                    }
                }
                fn pong(seq: u64) -> Self {
                    Self {
                        frame: Some($txf(Heartbeat { seq, pong: true })),
                    }
                }
                fn ends_direction(&self) -> bool {
                    $cl(self)
                }
            }
            impl IncomingFrame for $rx {
                fn heartbeat(&self) -> Option<Heartbeat> {
                    match self.frame {
                        Some($rxf(h)) => Some(h),
                        _ => None,
                    }
                }
                fn ends_direction(&self) -> bool {
                    $cl(self)
                }
            }
        };
    }
    hb_frames!(
        Chunk,
        chunk::Frame::Heartbeat,
        Chunk,
        chunk::Frame::Heartbeat,
        |c: &Chunk| matches!(c.frame, Some(chunk::Frame::Close(_)))
    );
    hb_frames!(
        HostFrame,
        host_frame::Frame::Heartbeat,
        ProxyToHost,
        proxy_to_host::Frame::Heartbeat,
        |_| false
    );

    #[derive(Default)]
    struct HbState {
        local: AtomicBool,
        remote: AtomicBool,
        last_rx_ns: AtomicU64,
    }
    impl HbState {
        fn quiet(&self) -> bool {
            self.local.load(Ordering::SeqCst) || self.remote.load(Ordering::SeqCst)
        }
    }

    pub fn with_heartbeat<Tx: OutgoingFrame, Rx: IncomingFrame>(
        inner: BoxedTransport<Tx, Rx>,
        cfg: HeartbeatConfig,
    ) -> BoxedTransport<Tx, Rx> {
        let (mut sink, mut stream) = inner.split();
        let st = Arc::new(HbState::default());
        let (u_closed, err) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(None)));
        let (out_tx, mut out_rx) = mpsc::channel::<Tx>(16);
        let (in_tx, in_rx) = mpsc::channel::<Result<Rx, TransportError>>(16);
        let (pong_tx, mut pong_rx) = mpsc::channel::<u64>(4);
        let (stop, abort, start) = (
            CancellationToken::new(),
            CancellationToken::new(),
            Instant::now(),
        );

        let (sw, uw, ew, ab) = (st.clone(), u_closed.clone(), err.clone(), abort.clone());
        tokio::spawn(async move {
            let (mut last_tx, mut last_p, mut seq, mut p_open) = (start, start, 0u64, true);
            let due = |lt: Instant, lp: Instant| {
                let lr = start + Duration::from_nanos(sw.last_rx_ns.load(Ordering::SeqCst));
                (lt.min(lr) + cfg.interval).max(lp + cfg.interval)
            };
            loop {
                let p_at = (!cfg.interval.is_zero() && !sw.quiet()).then(|| due(last_tx, last_p));
                tokio::select! {
                    biased;
                    () = ab.cancelled() => {
                        if let Ok(mut e) = ew.lock() { e.get_or_insert(TransportError::Transport("peer dead".into())); }
                        return;
                    }
                    p = pong_rx.recv(), if p_open => match p {
                        Some(s) if !sw.local.load(Ordering::SeqCst) => { let _ = sink.send(Tx::pong(s)).await; last_tx = Instant::now(); }
                        Some(_) => {}
                        None => p_open = false,
                    },
                    f = out_rx.recv() => match f {
                        Some(frame) => {
                            if frame.ends_direction() { sw.local.store(true, Ordering::SeqCst); }
                            if let Err(e) = sink.send(frame).await {
                                if let Ok(mut s) = ew.lock() { s.get_or_insert(e); }
                                return;
                            }
                            last_tx = Instant::now();
                        }
                        None => {
                            if uw.load(Ordering::SeqCst) || sw.local.load(Ordering::SeqCst) {
                                sw.local.store(true, Ordering::SeqCst);
                                let _ = sink.close().await;
                            }
                            return;
                        }
                    },
                    () = sleep_until(p_at.unwrap_or_else(Instant::now)), if p_at.is_some() => {
                        if sw.quiet() || Instant::now() < due(last_tx, last_p) { continue; }
                        seq = seq.wrapping_add(1);
                        let _ = sink.send(Tx::probe(seq)).await;
                        last_tx = Instant::now();
                        last_p = last_tx;
                    }
                }
            }
        });

        let stop_r = stop.clone();
        tokio::spawn(async move {
            loop {
                let permit = tokio::select! {
                    biased;
                    () = stop_r.cancelled() => return,
                    p = in_tx.reserve() => match p { Ok(p) => p, Err(_) => return },
                };
                let dead = (!cfg.dead_peer_after.is_zero() && !st.quiet())
                    .then(|| Instant::now() + cfg.dead_peer_after);
                let next = tokio::select! {
                    biased;
                    () = stop_r.cancelled() => return,
                    () = sleep_until(dead.unwrap_or_else(Instant::now)), if dead.is_some() => {
                        permit.send(Err(TransportError::Transport(format!("no frame for {:?}; dead", cfg.dead_peer_after))));
                        abort.cancel();
                        return;
                    }
                    n = stream.next() => n,
                };
                let ns = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
                st.last_rx_ns.store(ns, Ordering::SeqCst);
                match next {
                    None => return,
                    Some(Err(e)) => {
                        permit.send(Err(e));
                        return;
                    }
                    Some(Ok(f)) => match f.heartbeat() {
                        Some(Heartbeat { seq, pong: false }) => {
                            let _ = pong_tx.try_send(seq);
                        }
                        Some(Heartbeat { pong: true, .. }) => {}
                        None => {
                            if f.ends_direction() {
                                st.remote.store(true, Ordering::SeqCst);
                            }
                            permit.send(Ok(f));
                        }
                    },
                }
            }
        });

        let stop_hook = Box::new(move |_, _| stop.cancel());
        Box::pin(ChanTransport::new(
            out_tx,
            Box::pin(ReceiverStream::new(in_rx)),
            true,
            false,
            Some(u_closed),
            Some(err),
            Some(stop_hook),
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectPolicy {
    pub initial: Duration,
    pub max: Duration,
    pub conflict_initial: Duration,
    pub conflict_max: Duration,
    pub stable_after: Duration,
}
impl Default for ReconnectPolicy {
    fn default() -> Self {
        let s = Duration::from_secs;
        Self {
            initial: s(1),
            max: s(60),
            conflict_initial: s(30),
            conflict_max: s(600),
            stable_after: s(60),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryKind {
    Normal,
    Conflict,
}
impl RetryKind {
    pub fn of_client_error(e: &ClientError) -> Self {
        if e.code() == Some(RelayErrorCode::AlreadyExists) {
            Self::Conflict
        } else {
            Self::Normal
        }
    }
    pub fn of_transport_error(e: &TransportError) -> Self {
        if matches!(
            e,
            TransportError::Status {
                code: RelayErrorCode::AlreadyExists,
                ..
            }
        ) {
            Self::Conflict
        } else {
            Self::Normal
        }
    }
}

#[derive(Debug, Clone)]
pub struct Backoff {
    policy: ReconnectPolicy,
    attempts: u32,
    conflicts: u32,
    connected_at: Option<Instant>,
    rng: u64,
}
impl Backoff {
    pub fn new(p: ReconnectPolicy) -> Self {
        Self::with_seed(p, OsRng.try_next_u64().unwrap_or(0x9e37_79b9_7f4a_7c15))
    }
    pub fn with_seed(policy: ReconnectPolicy, rng: u64) -> Self {
        Self {
            policy,
            attempts: 0,
            conflicts: 0,
            connected_at: None,
            rng,
        }
    }
    getters!(self; policy -> &ReconnectPolicy : &self.policy);
    pub fn connected(&mut self) {
        self.connected_at = Some(Instant::now());
    }
    pub fn reset(&mut self) {
        (self.attempts, self.conflicts, self.connected_at) = (0, 0, None);
    }
    pub fn next_delay(&mut self, kind: RetryKind) -> Duration {
        if let Some(at) = self.connected_at.take()
            && at.elapsed() >= self.policy.stable_after
        {
            (self.attempts, self.conflicts) = (0, 0);
        }
        let p = &self.policy;
        let (init, cap, cnt) = match kind {
            RetryKind::Normal => (p.initial, p.max, &mut self.attempts),
            RetryKind::Conflict => (p.conflict_initial, p.conflict_max, &mut self.conflicts),
        };
        let exp = (*cnt).min(30);
        *cnt = cnt.saturating_add(1);
        let half = init.saturating_mul(1u32 << exp).min(cap) / 2;
        let spread = u64::try_from(half.as_nanos()).unwrap_or(u64::MAX);
        self.rng = self.rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let z = (self.rng ^ (self.rng >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        let r = if spread == 0 {
            0
        } else {
            (z ^ (z >> 31)) % spread.saturating_add(1)
        };
        half + Duration::from_nanos(r)
    }
}

#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub transport: Transport,
    pub extra_ca_pem: Option<PathBuf>,
    pub heartbeat: HeartbeatConfig,
    pub connect_timeout: Duration,
    pub probe_timeout: Duration,
    pub open_timeout: Duration,
}
impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            transport: Transport::Auto,
            extra_ca_pem: None,
            heartbeat: HeartbeatConfig::default(),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
            open_timeout: DEFAULT_OPEN_TIMEOUT,
        }
    }
}

str_enum!(Binding { Grpc => "grpc", Ws => "ws" });

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeFailureKind {
    Connect,
    Tls,
    NoHttp2,
    HopRejected,
    TrailersStripped,
    Timeout,
    WrongPath,
    Unexpected,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeFailure {
    pub kind: ProbeFailureKind,
    pub detail: String,
}
impl fmt::Display for ProbeFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChoiceReason {
    Pinned,
    GrpcWorks,
    GrpcFailed(ProbeFailure),
}
impl fmt::Display for ChoiceReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pinned => f.write_str("pinned by configuration"),
            Self::GrpcWorks => f.write_str("gRPC works on this path"),
            Self::GrpcFailed(fail) => write!(f, "gRPC failed ({fail}); using WebSocket"),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingChoice {
    pub binding: Binding,
    pub reason: ChoiceReason,
}

err_enum!(ClientError {
    RoomOffline(String) => "relay room is offline: {0}",
    Unavailable(String) => "relay unavailable: {0}",
    Relay { code: RelayErrorCode, message: String } => "relay error {code:?}: {message}",
    Connect { binding: Binding, failure: ProbeFailure } => "cannot reach the relay over {binding}: {failure}",
    NoBinding { grpc: ProbeFailure, ws: ProbeFailure } => "no relay binding works: gRPC: {grpc}; WebSocket: {ws}",
    Transport(String) => "relay transport failed: {0}",
    Timeout(String) => "relay timeout: {0}",
    Protocol(String) => "relay protocol violation: {0}",
    Config(String) => "relay client configuration: {0}",
});
impl ClientError {
    pub fn code(&self) -> Option<RelayErrorCode> {
        match self {
            Self::RoomOffline(_) => Some(RelayErrorCode::NotFound),
            Self::Unavailable(_) => Some(RelayErrorCode::Unavailable),
            Self::Relay { code, .. } => Some(*code),
            _ => None,
        }
    }
    fn from_status(code: RelayErrorCode, message: String) -> Self {
        match code {
            RelayErrorCode::NotFound => Self::RoomOffline(message),
            RelayErrorCode::Unavailable => Self::Unavailable(message),
            code => Self::Relay { code, message },
        }
    }
    fn from_tx(e: TransportError) -> Self {
        match e {
            TransportError::Status { code, message } => Self::from_status(code, message),
            TransportError::Closed => Self::Transport("stream closed".into()),
            TransportError::Decode(e) => Self::Protocol(e.to_string()),
            TransportError::Transport(m) => Self::Transport(m),
        }
    }
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

#[derive(Clone)]
struct Tls {
    h2: Arc<rustls::ClientConfig>,
    http1: Arc<rustls::ClientConfig>,
}
impl Tls {
    fn new(extra_ca: Option<&Path>) -> Result<Self, ClientError> {
        static ROOTS: OnceLock<RootCertStore> = OnceLock::new();
        let mut roots = ROOTS
            .get_or_init(|| {
                let mut r = RootCertStore::empty();
                r.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                let _ = r.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
                r
            })
            .clone();
        if let Some(p) = extra_ca {
            for c in load_pem_certs(p, "CA").map_err(CE::Config)? {
                roots
                    .add(c)
                    .map_err(|e| CE::Config(format!("CA {}: {e}", p.display())))?;
            }
        }
        let mk = |alpn: &[&[u8]]| -> Result<Arc<rustls::ClientConfig>, ClientError> {
            let mut c = rustls::ClientConfig::builder_with_provider(transport_tls_provider())
                .with_safe_default_protocol_versions()
                .map_err(|e| CE::Config(e.to_string()))?
                .with_root_certificates(roots.clone())
                .with_no_client_auth();
            c.alpn_protocols = alpn.iter().map(|a| a.to_vec()).collect();
            Ok(Arc::new(c))
        };
        Ok(Self {
            h2: mk(&[ALPN_H2, ALPN_HTTP1])?,
            http1: mk(&[ALPN_HTTP1])?,
        })
    }
}

fn pfail(kind: K, detail: impl Into<String>) -> ProbeFailure {
    ProbeFailure {
        kind,
        detail: detail.into(),
    }
}
fn bc(binding: Binding, reason: ChoiceReason) -> BindingChoice {
    BindingChoice { binding, reason }
}

async fn timed<T, E: fmt::Display>(
    dur: Duration,
    kind: K,
    what: &str,
    f: impl Future<Output = Result<T, E>>,
) -> Result<T, ProbeFailure> {
    match timeout(dur, f).await {
        Err(_) => Err(pfail(kind, format!("{what} timed out"))),
        Ok(Err(e)) => Err(pfail(kind, format!("{what}: {e}"))),
        Ok(Ok(v)) => Ok(v),
    }
}

async fn connect_io(
    addr: &RelayAddress,
    tls: Option<&Tls>,
    alpn: &'static [u8],
    dur: Duration,
) -> Result<Box<dyn Io>, ProbeFailure> {
    let bare = addr
        .host()
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(addr.host());
    let target = format!("{}:{}", addr.host(), addr.port());
    let tcp = timed(
        dur,
        K::Connect,
        &format!("connect {target}"),
        TcpStream::connect((bare, addr.port())),
    )
    .await?;
    let _ = tcp.set_nodelay(true);
    let Some(tls) = tls.filter(|_| addr.is_secure()) else {
        return Ok(Box::new(tcp));
    };
    let name = ServerName::try_from(bare.to_owned()).map_err(|e| pfail(K::Tls, e.to_string()))?;
    let cfg = if alpn == ALPN_H2 {
        tls.h2.clone()
    } else {
        tls.http1.clone()
    };
    let s = timed(
        dur,
        K::Tls,
        &format!("TLS {target}"),
        TlsConnector::from(cfg).connect(name, tcp),
    )
    .await?;
    if alpn == ALPN_H2 && s.get_ref().1.alpn_protocol() != Some(ALPN_H2) {
        return Err(pfail(K::NoHttp2, format!("{target} did not negotiate h2")));
    }
    Ok(Box::new(s))
}

#[derive(Debug)]
struct ConnectFailed(ProbeFailure);
impl fmt::Display for ConnectFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for ConnectFailed {}

type GrpcSvc = BoxCloneService<
    http::Request<tonic::body::Body>,
    http::Response<tonic::body::Body>,
    tonic::transport::Error,
>;
#[derive(Clone)]
struct CallAbort(CancellationToken);

fn append_chain(mut text: String, mut src: Option<&(dyn std::error::Error + 'static)>) -> String {
    while let Some(c) = src {
        let s = c.to_string();
        if !text.contains(&s) {
            text.push_str(": ");
            text.push_str(&s);
        }
        src = c.source();
    }
    text
}
fn hop_http_status(msg: &str) -> Option<String> {
    [
        "grpc-status header missing, mapped from HTTP status code ",
        "while receiving response with status: ",
    ]
    .into_iter()
    .find_map(|m| msg.split_once(m).map(|(_, r)| r.trim().into()))
}
fn status_to_tx(s: &Status) -> TransportError {
    if s.source().is_none() && hop_http_status(s.message()).is_none() {
        TransportError::Status {
            code: relay_error_code_from_grpc(s.code()),
            message: s.message().into(),
        }
    } else {
        TransportError::Transport(format!(
            "gRPC: {}",
            append_chain(format!("{:?}: {}", s.code(), s.message()), s.source())
        ))
    }
}

async fn connect_grpc(
    addr: &RelayAddress,
    tls: Option<Tls>,
    cfg: &ClientConfig,
) -> Result<GrpcSvc, ProbeFailure> {
    let mut ep = Endpoint::from_shared(addr.origin())
        .map_err(|e| pfail(K::Connect, e.to_string()))?
        .connect_timeout(cfg.connect_timeout);
    if !cfg.heartbeat.interval.is_zero() {
        let ack = if cfg.heartbeat.dead_peer_after.is_zero() {
            Duration::from_secs(20)
        } else {
            cfg.heartbeat.dead_peer_after
        };
        ep = ep
            .http2_keep_alive_interval(cfg.heartbeat.interval)
            .keep_alive_timeout(ack)
            .keep_alive_while_idle(true);
    }
    let (target, dur) = (addr.clone(), cfg.connect_timeout);
    let conn = tower::service_fn(move |_: http::Uri| {
        let (t, tls) = (target.clone(), tls.clone());
        async move {
            connect_io(&t, tls.as_ref(), ALPN_H2, dur)
                .await
                .map(TokioIo::new)
                .map_err(ConnectFailed)
        }
    });
    let transport = ep.connect_with_connector(conn).await.map_err(|e| {
        let mut src: Option<&(dyn std::error::Error + 'static)> = Some(&e);
        while let Some(c) = src {
            if let Some(ConnectFailed(f)) = c.downcast_ref::<ConnectFailed>() {
                return f.clone();
            }
            src = c.source();
        }
        pfail(K::Connect, append_chain(e.to_string(), e.source()))
    })?;
    let prefix = addr.prefix().to_owned();
    let svc = ServiceBuilder::new()
        .map_request(move |mut req: http::Request<tonic::body::Body>| {
            if !prefix.is_empty() {
                let mut parts = req.uri().clone().into_parts();
                if let Ok(pq) = format!("{prefix}{}", req.uri().path()).parse() {
                    parts.path_and_query = Some(pq);
                    if let Ok(uri) = http::Uri::from_parts(parts) {
                        *req.uri_mut() = uri;
                    }
                }
            }
            match req.extensions().get::<CallAbort>().cloned() {
                Some(CallAbort(t)) => req.map(|inner| {
                    tonic::body::Body::new(AbortBody {
                        inner,
                        abort: Box::pin(t.cancelled_owned()),
                        aborted: false,
                    })
                }),
                None => req,
            }
        })
        .service(transport);
    Ok(BoxCloneService::new(svc))
}

struct AbortBody {
    inner: tonic::body::Body,
    abort: Pin<Box<WaitForCancellationFutureOwned>>,
    aborted: bool,
}
impl HttpBody for AbortBody {
    type Data = Bytes;
    type Error = Status;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Status>>> {
        if self.aborted {
            return Poll::Ready(None);
        }
        if self.abort.as_mut().poll(cx).is_ready() {
            self.aborted = true;
            return Poll::Ready(Some(Err(Status::cancelled("relay stream aborted"))));
        }
        Pin::new(&mut self.inner).poll_frame(cx)
    }
    fn is_end_stream(&self) -> bool {
        self.aborted || self.inner.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

async fn start_grpc<
    Tx: Send + 'static,
    Rx: Send + 'static,
    Fut: Future<Output = Result<Response<Streaming<Rx>>, Status>>,
>(
    svc: GrpcSvc,
    first: Option<Tx>,
    call: impl FnOnce(GenClient<GrpcSvc>, tonic::Request<ReceiverStream<Tx>>) -> Fut,
) -> Result<BoxedTransport<Tx, Rx>, TransportError> {
    let (tx, rx) = mpsc::channel(16);
    if let Some(f) = first {
        let _ = tx.try_send(f);
    }
    let abort = CancellationToken::new();
    let mut req = tonic::Request::new(ReceiverStream::new(rx));
    req.extensions_mut().insert(CallAbort(abort.clone()));
    let guard = abort.clone().drop_guard();
    let res = call(
        GenClient::new(svc).max_decoding_message_size(MAX_CLIENT_MESSAGE_SIZE),
        req,
    )
    .await
    .map_err(|s| status_to_tx(&s))?;
    let _ = guard.disarm();
    let inc = res.into_inner().map(|i| i.map_err(|s| status_to_tx(&s)));
    let on_drop = Box::new(move |closed: bool, inc: Option<IncomingStream<Rx>>| {
        if !closed {
            abort.cancel();
        } else if let Some(mut s) = inc
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            rt.spawn(async move {
                let _ = timeout(Duration::from_secs(10), async {
                    while let Some(Ok(_)) = s.next().await {}
                })
                .await;
            });
        }
    });
    Ok(Box::pin(ChanTransport::new(
        tx,
        Box::pin(inc),
        true,
        true,
        None,
        None,
        Some(on_drop),
    )))
}

mod worker;

async fn connect_ws(
    worker: Option<&worker::Route>,
    addr: &RelayAddress,
    tls: Option<&Tls>,
    route: WsRoute,
    cfg: &ClientConfig,
) -> Result<WebSocketStream<Box<dyn Io>>, ProbeFailure> {
    let io = connect_io(addr, tls, ALPN_HTTP1, cfg.connect_timeout).await?;
    let mut url = addr.ws_url(route);
    if let Some(w) = worker {
        url.push_str("?r=");
        url.push_str(w.room.as_str());
    }
    let mut req = url
        .as_str()
        .into_client_request()
        .map_err(|e| pfail(K::Connect, e.to_string()))?;
    if let Some(w) = worker {
        req.headers_mut().insert(
            http::header::SEC_WEBSOCKET_PROTOCOL,
            http::HeaderValue::from_static(worker::PROTOCOL),
        );
        if route == WsRoute::Host
            && let Some(key) = &w.authorization
        {
            req.headers_mut()
                .insert(http::header::AUTHORIZATION, key.clone());
        }
    }
    let lim = WebSocketConfig::default()
        .max_message_size(Some(MAX_CLIENT_MESSAGE_SIZE))
        .max_frame_size(Some(MAX_CLIENT_MESSAGE_SIZE));
    match timeout(
        cfg.connect_timeout,
        tokio_tungstenite::client_async_with_config(req, io, Some(lim)),
    )
    .await
    {
        Err(_) => Err(pfail(K::Timeout, format!("WS upgrade timed out: {url}"))),
        Ok(Ok((_, response)))
            if worker.is_some()
                && response
                    .headers()
                    .get(http::header::SEC_WEBSOCKET_PROTOCOL)
                    .and_then(|v| v.to_str().ok())
                    != Some(worker::PROTOCOL) =>
        {
            Err(pfail(K::Unexpected, "missing Worker subprotocol"))
        }
        Ok(Ok((sock, _))) => Ok(sock),
        Ok(Err(WsError::Http(r))) => {
            let body = r
                .body()
                .as_deref()
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default();
            if r.status().as_u16() == 404 && body.trim() == NOT_FOUND_BODY {
                Err(pfail(
                    K::WrongPath,
                    format!("404 for {url}: path prefix mismatch"),
                ))
            } else {
                Err(pfail(
                    K::HopRejected,
                    format!("WS upgrade HTTP {}", r.status()),
                ))
            }
        }
        Ok(Err(e)) => Err(pfail(K::Unexpected, format!("WS upgrade: {e}"))),
    }
}

struct WsTransport<Tx, Rx> {
    sock: WebSocketStream<Box<dyn Io>>,
    done: bool,
    _t: PhantomData<fn(Tx) -> Rx>,
}
impl<Tx: prost::Message, Rx> Sink<Tx> for WsTransport<Tx, Rx> {
    type Error = TransportError;
    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.sock)
            .poll_ready(cx)
            .map_err(|e| ws_err(&e))
    }
    fn start_send(mut self: Pin<&mut Self>, item: Tx) -> Result<(), Self::Error> {
        Pin::new(&mut self.sock)
            .start_send(Message::Binary(item.encode_to_vec().into()))
            .map_err(|e| ws_err(&e))
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.sock)
            .poll_flush(cx)
            .map_err(|e| ws_err(&e))
    }
    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        match Pin::new(&mut self.sock).poll_close(cx) {
            Poll::Ready(Err(WsError::ConnectionClosed | WsError::AlreadyClosed)) => {
                Poll::Ready(Ok(()))
            }
            other => other.map_err(|e| ws_err(&e)),
        }
    }
}
impl<Tx, Rx: prost::Message + Default + FinalError> Stream for WsTransport<Tx, Rx> {
    type Item = Result<Rx, TransportError>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            if self.done {
                return Poll::Ready(None);
            }
            let item = match std::task::ready!(Pin::new(&mut self.sock).poll_next(cx)) {
                Some(Ok(Message::Binary(b))) => match Rx::decode(b) {
                    Ok(f) => f.into_result().map_err(|e| {
                        self.done = true;
                        TransportError::from(e)
                    }),
                    Err(e) => {
                        self.done = true;
                        Err(TransportError::Decode(e))
                    }
                },
                Some(Ok(Message::Close(f))) => {
                    self.done = true;
                    match f
                        .as_ref()
                        .and_then(|c| ws_close_to_err(u16::from(c.code), &c.reason))
                    {
                        Some(e) => Err(e),
                        None => return Poll::Ready(None),
                    }
                }
                Some(Ok(Message::Text(_))) => {
                    self.done = true;
                    Err(TransportError::Transport("text WS frame".into()))
                }
                Some(Ok(_)) => continue,
                Some(Err(WsError::ConnectionClosed | WsError::AlreadyClosed)) => {
                    self.done = true;
                    return Poll::Ready(None);
                }
                Some(Err(e)) => {
                    self.done = true;
                    Err(TransportError::Transport(format!("WS lost: {e}")))
                }
                None => {
                    self.done = true;
                    Err(TransportError::Transport("WS lost".into()))
                }
            };
            return Poll::Ready(Some(item));
        }
    }
}

static REMEMBERED: LazyLock<Mutex<HashMap<RelayAddress, BindingChoice>>> =
    LazyLock::new(Default::default);

#[derive(Clone)]
pub struct RelayClient {
    inner: Arc<ClientInner>,
}
struct ClientInner {
    worker: Option<worker::Route>,
    address: RelayAddress,
    link_token: Option<(RoomId, OpenToken)>,
    config: ClientConfig,
    tls: Option<Tls>,
    grpc: tokio::sync::Mutex<Option<GrpcSvc>>,
    probing: tokio::sync::Mutex<()>,
}
impl fmt::Debug for RelayClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayClient")
            .field("address", &self.inner.address)
            .field("config", &self.inner.config)
            .finish_non_exhaustive()
    }
}

impl RelayClient {
    pub fn cloudflare(
        address: RelayAddress,
        room: RoomId,
        registration: Option<&str>,
    ) -> Result<Self, ClientError> {
        if !address.is_secure() {
            return Err(CE::Config("Cloudflare requires HTTPS".into()));
        }
        let authorization = registration
            .map(|key| {
                let mut h = http::HeaderValue::from_str(&format!("Bearer {key}"))
                    .map_err(|_| CE::Config("invalid Worker credential".into()))?;
                h.set_sensitive(true);
                Ok::<_, CE>(h)
            })
            .transpose()?;
        let mut client = Self::new(
            address,
            ClientConfig {
                transport: Transport::Ws,
                ..Default::default()
            },
        )?;
        let inner =
            Arc::get_mut(&mut client.inner).ok_or_else(|| CE::Config("shared client".into()))?;
        inner.worker = Some(worker::Route {
            room,
            authorization,
        });
        Ok(client)
    }
}

impl RelayClient {
    pub fn new(address: RelayAddress, config: ClientConfig) -> Result<Self, ClientError> {
        let tls = address
            .is_secure()
            .then(|| Tls::new(config.extra_ca_pem.as_deref()))
            .transpose()?;
        Ok(Self {
            inner: Arc::new(ClientInner {
                worker: None,
                address,
                link_token: None,
                config,
                tls,
                grpc: tokio::sync::Mutex::new(None),
                probing: tokio::sync::Mutex::new(()),
            }),
        })
    }
    pub fn from_link(link: &RelayLink, mut config: ClientConfig) -> Result<Self, ClientError> {
        if config.transport == Transport::Auto {
            config.transport = link.transport();
        }
        let mut c = Self::new(link.address().clone(), config)?;
        if let Some(i) = Arc::get_mut(&mut c.inner) {
            i.link_token = Some((link.room_id().clone(), link.open_token()));
        }
        Ok(c)
    }
    getters!(self; address -> &RelayAddress : &self.inner.address, config -> &ClientConfig : &self.inner.config);
    pub fn remembered_binding(&self) -> Option<BindingChoice> {
        REMEMBERED
            .lock()
            .ok()
            .and_then(|m| m.get(&self.inner.address).cloned())
    }
    pub fn forget_binding(&self) {
        if let Ok(mut m) = REMEMBERED.lock() {
            m.remove(&self.inner.address);
        }
    }
    pub async fn binding(&self) -> Result<BindingChoice, ClientError> {
        match self.inner.config.transport {
            Transport::Grpc => return Ok(bc(Binding::Grpc, ChoiceReason::Pinned)),
            Transport::Ws => return Ok(bc(Binding::Ws, ChoiceReason::Pinned)),
            Transport::Auto => {}
        }
        if let Some(c) = self.remembered_binding() {
            return Ok(c);
        }
        let _lock = self.inner.probing.lock().await;
        if let Some(c) = self.remembered_binding() {
            return Ok(c);
        }
        let choice = match self.probe(Binding::Grpc).await {
            Ok(()) => bc(Binding::Grpc, ChoiceReason::GrpcWorks),
            Err(grpc) => match self.probe(Binding::Ws).await {
                Ok(()) => bc(Binding::Ws, ChoiceReason::GrpcFailed(grpc)),
                Err(ws) => return Err(CE::NoBinding { grpc, ws }),
            },
        };
        if let Ok(mut m) = REMEMBERED.lock() {
            m.insert(self.inner.address.clone(), choice.clone());
        }
        Ok(choice)
    }
    async fn grpc_service(&self) -> Result<GrpcSvc, ProbeFailure> {
        let mut slot = self.inner.grpc.lock().await;
        if let Some(svc) = slot.as_ref() {
            return Ok(svc.clone());
        }
        let svc = connect_grpc(
            &self.inner.address,
            self.inner.tls.clone(),
            &self.inner.config,
        )
        .await?;
        *slot = Some(svc.clone());
        Ok(svc)
    }
    async fn raw_stream<Tx, Rx, Fut>(
        &self,
        binding: Binding,
        route: WsRoute,
        first: Option<Tx>,
        call: impl FnOnce(GenClient<GrpcSvc>, tonic::Request<ReceiverStream<Tx>>) -> Fut,
    ) -> Result<Result<BoxedTransport<Tx, Rx>, TransportError>, ProbeFailure>
    where
        Tx: prost::Message + Send + 'static,
        Rx: prost::Message + Default + FinalError + Send + 'static,
        Fut: Future<Output = Result<Response<Streaming<Rx>>, Status>>,
    {
        match binding {
            Binding::Grpc => Ok(start_grpc(self.grpc_service().await?, first, call).await),
            Binding::Ws => {
                let sock = connect_ws(
                    self.inner.worker.as_ref(),
                    &self.inner.address,
                    self.inner.tls.as_ref(),
                    route,
                    &self.inner.config,
                )
                .await?;
                let mut t: BoxedTransport<Tx, Rx> =
                    if self.inner.worker.is_some() && route != WsRoute::Host {
                        worker::data(sock)
                    } else {
                        Box::pin(WsTransport {
                            sock,
                            done: false,
                            _t: PhantomData,
                        })
                    };
                if let Some(f) = first
                    && let Err(e) = t.send(f).await
                {
                    return Ok(Err(e));
                }
                Ok(Ok(t))
            }
        }
    }
    pub async fn probe(&self, binding: Binding) -> Result<(), ProbeFailure> {
        let dl = self.inner.config.probe_timeout;
        let run = async {
            let open = open_frame(&RoomId::from_ed25519(&random_bytes::<32>()), None);
            let res = self
                .raw_stream(binding, WsRoute::Open, Some(open), |mut c, r| async move {
                    c.open(r).await
                })
                .await?;
            let first = match res {
                Ok(mut t) => t.next().await,
                Err(e) => Some(Err(e)),
            };
            classify_probe(binding, first)
        };
        timeout(dl, run).await.unwrap_or_else(|_| {
            Err(pfail(
                K::Timeout,
                format!("no {binding} answer within {dl:?}"),
            ))
        })
    }
    async fn stream<Tx, Rx, Fut>(
        &self,
        route: WsRoute,
        first: Option<Tx>,
        call: impl FnOnce(GenClient<GrpcSvc>, tonic::Request<ReceiverStream<Tx>>) -> Fut,
    ) -> Result<BoxedTransport<Tx, Rx>, ClientError>
    where
        Tx: heartbeat::OutgoingFrame + prost::Message,
        Rx: heartbeat::IncomingFrame + prost::Message + Default + FinalError,
        Fut: Future<Output = Result<Response<Streaming<Rx>>, Status>>,
    {
        let binding = self.binding().await?.binding;
        let dur = self.inner.config.connect_timeout;
        let raw = timeout(dur, self.raw_stream(binding, route, first, call))
            .await
            .map_err(|_| CE::Timeout(format!("{binding} timeout {dur:?}")))?
            .map_err(|failure| CE::Connect { binding, failure })?
            .map_err(CE::from_tx)?;
        Ok(with_heartbeat(raw, self.inner.config.heartbeat))
    }
    pub async fn open(&self, room: &RoomId) -> Result<ChunkTransport, ClientError> {
        let tok = self
            .inner
            .link_token
            .as_ref()
            .filter(|(r, _)| r == room)
            .map(|(_, t)| t);
        self.open_stream(room, tok).await
    }
    pub async fn open_with_token(
        &self,
        room: &RoomId,
        token: &OpenToken,
    ) -> Result<ChunkTransport, ClientError> {
        self.open_stream(room, Some(token)).await
    }
    async fn open_stream(
        &self,
        room: &RoomId,
        tok: Option<&OpenToken>,
    ) -> Result<ChunkTransport, ClientError> {
        let dur = self.inner.config.open_timeout;
        let run = async {
            let mut t = self
                .stream(
                    WsRoute::Open,
                    Some(open_frame(room, tok)),
                    |mut c, r| async move { c.open(r).await },
                )
                .await?;
            match t.next().await {
                Some(Ok(Chunk {
                    frame: Some(chunk::Frame::Opened(_)),
                })) => Ok(t),
                Some(Ok(o)) => Err(CE::Protocol(format!("expected `opened`, got {o:?}"))),
                Some(Err(e)) => Err(CE::from_tx(e)),
                None => Err(CE::Transport("stream ended before `opened`".into())),
            }
        };
        timeout(dur, run)
            .await
            .map_err(|_| CE::Timeout(format!("open timeout {dur:?}")))?
    }
    pub async fn accept(&self, stream_id: &str) -> Result<ChunkTransport, ClientError> {
        let f = Chunk {
            frame: Some(chunk::Frame::Accept(Accept {
                stream_id: stream_id.into(),
            })),
        };
        self.stream(WsRoute::Accept, Some(f), |mut c, r| async move {
            c.accept(r).await
        })
        .await
    }
    pub async fn host(&self) -> Result<HostControlTransport, ClientError> {
        self.stream::<HostFrame, ProxyToHost, _>(WsRoute::Host, None, |mut c, r| async move {
            c.host(r).await
        })
        .await
    }
}

fn open_frame(room: &RoomId, tok: Option<&OpenToken>) -> Chunk {
    let open_token = tok.map(|t| t.as_bytes().to_vec()).unwrap_or_default();
    Chunk {
        frame: Some(chunk::Frame::Open(Open {
            room_id: room.as_str().into(),
            open_token,
        })),
    }
}

fn classify_probe(
    b: Binding,
    first: Option<Result<Chunk, TransportError>>,
) -> Result<(), ProbeFailure> {
    match first {
        Some(Err(TransportError::Status {
            code: RelayErrorCode::NotFound,
            ..
        })) => Ok(()),
        Some(Err(TransportError::Status { code, message })) => {
            let k = if message == "not a relay path" {
                K::WrongPath
            } else {
                K::Unexpected
            };
            Err(pfail(k, format!("{b} {code:?}: {message}")))
        }
        Some(Err(TransportError::Transport(d))) => match hop_http_status(&d) {
            Some(http) => Err(pfail(K::HopRejected, format!("hop HTTP {http}"))),
            None => Err(pfail(
                if b == Binding::Grpc {
                    K::NoHttp2
                } else {
                    K::Unexpected
                },
                format!("{b}: {d}"),
            )),
        },
        Some(Err(e)) => Err(pfail(K::Unexpected, format!("{b}: {e}"))),
        Some(Ok(f)) => Err(pfail(K::Unexpected, format!("unexpected {b} probe: {f:?}"))),
        None => Err(if b == Binding::Grpc {
            pfail(K::TrailersStripped, "gRPC ended without status")
        } else {
            pfail(K::Unexpected, "WS closed without answer")
        }),
    }
}

#[derive(Debug, Clone)]
pub struct HostRegistration {
    room: RoomId,
    nonce: Vec<u8>,
}
impl HostRegistration {
    getters!(self; room -> &RoomId : &self.room);
    pub fn update_open_token_frame(&self, key: &SigningKey, hash: &[u8; 32]) -> HostFrame {
        let signature = key
            .sign(&update_open_token_signing_message(&self.nonce, hash))
            .to_bytes()
            .to_vec();
        HostFrame {
            frame: Some(host_frame::Frame::UpdateOpenToken(UpdateOpenToken {
                open_token_hash: hash.to_vec(),
                signature,
            })),
        }
    }
}

pub async fn register_host(
    transport: &mut HostControlTransport,
    key: &SigningKey,
    open_token_hash: &[u8; 32],
    deadline: Duration,
) -> Result<HostRegistration, ClientError> {
    let run = async {
        let nonce = match next_control(transport).await? {
            proxy_to_host::Frame::Challenge(c) => c.nonce,
            o => return Err(CE::Protocol(format!("expected challenge, got {o:?}"))),
        };
        let reg = Register {
            ed25519_pubkey: key.verifying_key().as_bytes().to_vec(),
            signature: key
                .sign(&register_signing_message(&nonce, open_token_hash))
                .to_bytes()
                .to_vec(),
            open_token_hash: open_token_hash.to_vec(),
        };
        transport
            .send(HostFrame {
                frame: Some(host_frame::Frame::Register(reg)),
            })
            .await
            .map_err(CE::from_tx)?;
        match next_control(transport).await? {
            proxy_to_host::Frame::Registered(r) => RoomId::parse(&r.room_id)
                .map(|room| HostRegistration { room, nonce })
                .map_err(|_| CE::Protocol("malformed room id".into())),
            o => Err(CE::Protocol(format!("expected registered, got {o:?}"))),
        }
    };
    timeout(deadline, run)
        .await
        .map_err(|_| CE::Timeout(format!("register timeout {deadline:?}")))?
}

async fn next_control(t: &mut HostControlTransport) -> Result<proxy_to_host::Frame, ClientError> {
    loop {
        match t.next().await {
            Some(Ok(ProxyToHost {
                frame: Some(proxy_to_host::Frame::Error(e)),
            })) => return Err(CE::from_status(e.error_code(), e.message)),
            Some(Ok(ProxyToHost {
                frame: Some(proxy_to_host::Frame::Heartbeat(_)) | None,
            })) => {}
            Some(Ok(ProxyToHost { frame: Some(f) })) => return Ok(f),
            Some(Err(e)) => return Err(CE::from_tx(e)),
            None => return Err(CE::Transport("control stream ended".into())),
        }
    }
}
