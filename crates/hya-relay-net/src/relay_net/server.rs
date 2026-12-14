//! Relay proxy server: gRPC and WebSocket bindings on one listener over [`ProxyCore`].

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::{
    convert::Infallible,
    future::Future,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    pin::Pin,
    str::FromStr,
    time::Duration,
};

use axum::extract::{
    Extension, State,
    ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
};
use axum::http::{HeaderMap, Request, Response, StatusCode, Uri, header};
use axum::{Router, routing::get};
use futures::{SinkExt, Stream, StreamExt};
use http_body_util::{BodyExt, combinators::UnsyncBoxBody};
use hyper::{
    body::{Bytes, Incoming},
    service::service_fn,
};
use hyper_util::{
    rt::{TokioExecutor, TokioIo, TokioTimer},
    server::conn::auto,
};
use rustls::ServerConfig;
use rustls_pki_types::{PrivateKeyDer, pem::PemObject};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::{
    net::TcpListener,
    sync::mpsc,
    time::{Instant, sleep, timeout, timeout_at},
};
use tokio_rustls::TlsAcceptor;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tonic::{Status, Streaming};
use tower::ServiceExt;

use crate::relay_net::link::{WsRoute, parse_prefix};
use crate::relay_net::proto::relay_server::{Relay, RelayServer as GrpcRelayServer};
use crate::relay_net::proto::{Chunk, HostFrame, ProxyToHost, RelayErrorCode};
use crate::relay_net::proxy::{PeerInfo, ProxyCore, ProxyLimits};
use crate::relay_net::transport::{
    BoxedTransport, ChanTransport, FinalError, TransportError, load_pem_certs,
    transport_tls_provider, ws_error_close,
};

pub use crate::relay_net::transport::{
    NOT_FOUND_BODY, WS_CLOSE_ERROR_BASE, WS_CLOSE_UNSUPPORTED_DATA,
};

pub const DEFAULT_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
const CAP: usize = 16;

str_enum!(ForwardedHeader {
    CfConnectingIp => "cf-connecting-ip",
    XRealIp => "x-real-ip",
    XForwardedFor => "x-forwarded-for",
});
impl ForwardedHeader {
    pub const ALL: [Self; 3] = [Self::CfConnectingIp, Self::XRealIp, Self::XForwardedFor];
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "unknown forwarded header {0:?} (expected cf-connecting-ip, x-real-ip, or x-forwarded-for)"
)]
pub struct UnknownForwardedHeader(pub String);
impl FromStr for ForwardedHeader {
    type Err = UnknownForwardedHeader;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|h| h.as_str().eq_ignore_ascii_case(text.trim()))
            .ok_or_else(|| UnknownForwardedHeader(text.into()))
    }
}

fn identify_peer(
    remote: IpAddr,
    headers: &HeaderMap,
    trusted: Option<ForwardedHeader>,
) -> PeerInfo {
    let ip = trusted
        .and_then(|h| {
            let v = headers
                .get_all(h.as_str())
                .iter()
                .next_back()?
                .to_str()
                .ok()?;
            let e = if h == ForwardedHeader::XForwardedFor {
                v.rsplit(',').next()?
            } else {
                v
            };
            e.trim().parse().ok()
        })
        .unwrap_or(remote);
    let label = match ip.to_canonical() {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => {
            let mut seg = v6.segments();
            seg[4..].fill(0);
            format!("{}/64", Ipv6Addr::from(seg))
        }
    };
    PeerInfo::new(label)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsFiles {
    pub cert: PathBuf,
    pub key: PathBuf,
}

#[derive(Debug, Clone)]
pub struct RelayServerConfig {
    bind: SocketAddr,
    path_prefix: String,
    tls: Option<TlsFiles>,
    trust_forwarded: Option<ForwardedHeader>,
    limits: ProxyLimits,
    drain_timeout: Duration,
}
impl RelayServerConfig {
    pub fn new(bind: SocketAddr) -> Self {
        Self {
            bind,
            path_prefix: String::new(),
            tls: None,
            trust_forwarded: None,
            limits: ProxyLimits::default(),
            drain_timeout: DEFAULT_DRAIN_TIMEOUT,
        }
    }
    pub fn path_prefix(mut self, prefix: &str) -> Result<Self, RelayServerError> {
        self.path_prefix = parse_prefix(prefix.strip_suffix('/').unwrap_or(prefix))
            .map_err(|_| RelayServerError::InvalidPathPrefix(prefix.into()))?;
        Ok(self)
    }
    setters!(
        tls: TlsFiles => tls = Some(tls),
        trust_forwarded: Option<ForwardedHeader> => trust_forwarded = trust_forwarded,
        limits: ProxyLimits => limits = limits,
        drain_timeout: Duration => drain_timeout = drain_timeout,
    );
    getters!(self; prefix -> &str : &self.path_prefix);
}

err_enum!(RelayServerError {
    InvalidPathPrefix(String) => "invalid path prefix {0:?}: use segments of A-Za-z0-9-._~ (no . or ..)",
    Bind { addr: SocketAddr, #[source] source: std::io::Error } => "cannot listen on {addr}: {source}",
    Tls(String) => "TLS setup failed: {0}",
});

pub type RelayServe = Pin<Box<dyn Future<Output = ()> + Send>>;
#[derive(Debug)]
pub struct RelayServer;

macro_rules! ws_route {
    ($m:ident, $tx:ty, $rx:ty) => {
        get(|State(s): State<WsState>, Extension(p): Extension<PeerInfo>, u: WebSocketUpgrade| async move {
            let c = s.core.clone();
            u.max_message_size(s.max_msg).max_frame_size(s.max_msg)
                .on_upgrade(move |sock| s.tasks.clone().track_future(run_ws(sock, s.hard_stop, move |t: BoxedTransport<$tx, $rx>| c.$m(t, p))))
        })
    };
}

impl RelayServer {
    pub async fn bind<F: Future<Output = ()> + Send + 'static>(
        cfg: RelayServerConfig,
        shutdown: F,
    ) -> Result<(SocketAddr, RelayServe), RelayServerError> {
        let acceptor = cfg.tls.as_ref().map(tls_acceptor).transpose()?;
        let berr = |source| RelayServerError::Bind {
            addr: cfg.bind,
            source,
        };
        let listener = TcpListener::bind(cfg.bind).await.map_err(berr)?;
        let local_addr = listener.local_addr().map_err(berr)?;
        let core = ProxyCore::new(cfg.limits.clone());
        let (hard_stop, ws_tasks) = (CancellationToken::new(), TaskTracker::new());
        let ws_state = WsState {
            core: core.clone(),
            tasks: ws_tasks.clone(),
            hard_stop: hard_stop.clone(),
            max_msg: cfg.limits.max_chunk_data.saturating_add(1024),
        };
        let p = |r: WsRoute| format!("{}/hya.relay.v1/ws/{}", cfg.path_prefix, r.as_str());
        let router = Router::new()
            .route(
                &p(WsRoute::Host),
                ws_route!(serve_host, ProxyToHost, HostFrame),
            )
            .route(&p(WsRoute::Accept), ws_route!(serve_accept, Chunk, Chunk))
            .route(&p(WsRoute::Open), ws_route!(serve_open, Chunk, Chunk))
            .with_state(ws_state)
            .fallback(|| async {
                (
                    StatusCode::NOT_FOUND,
                    [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                    NOT_FOUND_BODY,
                )
            });
        let mut builder = auto::Builder::new(TokioExecutor::new());
        builder
            .http1()
            .timer(TokioTimer::new())
            .header_read_timeout(Duration::from_secs(30));
        builder
            .http2()
            .timer(TokioTimer::new())
            .keep_alive_interval(Duration::from_secs(30))
            .keep_alive_timeout(Duration::from_secs(20));
        let shared = Arc::new(Shared {
            grpc: GrpcRelayServer::new(GrpcRelay(core.clone())),
            core,
            prefix: cfg.path_prefix,
            trust_forwarded: cfg.trust_forwarded,
            router,
            builder,
            graceful: CancellationToken::new(),
            hard_stop,
            ws_tasks,
        });
        Ok((
            local_addr,
            Box::pin(serve(
                listener,
                shared,
                acceptor,
                shutdown,
                cfg.drain_timeout,
            )),
        ))
    }
}

fn tls_acceptor(files: &TlsFiles) -> Result<TlsAcceptor, RelayServerError> {
    let certs = load_pem_certs(&files.cert, "cert").map_err(RelayServerError::Tls)?;
    let key = PrivateKeyDer::from_pem_file(&files.key)
        .map_err(|e| RelayServerError::Tls(format!("key {}: {e}", files.key.display())))?;
    let mut cfg = ServerConfig::builder_with_provider(transport_tls_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| RelayServerError::Tls(e.to_string()))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| RelayServerError::Tls(e.to_string()))?;
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(cfg)))
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type ResBody = UnsyncBoxBody<Bytes, BoxError>;
type OutStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

struct Shared {
    core: ProxyCore,
    prefix: String,
    trust_forwarded: Option<ForwardedHeader>,
    grpc: GrpcRelayServer<GrpcRelay>,
    router: Router,
    builder: auto::Builder<TokioExecutor>,
    graceful: CancellationToken,
    hard_stop: CancellationToken,
    ws_tasks: TaskTracker,
}

async fn serve<F: Future<Output = ()> + Send + 'static>(
    listener: TcpListener,
    shared: Arc<Shared>,
    acceptor: Option<TlsAcceptor>,
    shutdown: F,
    drain: Duration,
) {
    let conns = TaskTracker::new();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            biased;
            () = &mut shutdown => break,
            res = listener.accept() => match res {
                Ok((tcp, remote)) => {
                    let (sh, acc) = (shared.clone(), acceptor.clone());
                    conns.spawn(async move {
                        let _ = tcp.set_nodelay(true);
                        match acc {
                            None => drive(&sh, tcp, remote).await,
                            Some(acc) => {
                                let acc = tokio::select! {
                                    () = sh.graceful.cancelled() => return,
                                    r = timeout(Duration::from_secs(10), acc.accept(tcp)) => r,
                                };
                                if let Ok(Ok(s)) = acc { drive(&sh, s, remote).await; }
                            }
                        }
                    });
                }
                Err(_) => sleep(Duration::from_millis(50)).await,
            },
        }
    }
    drop(listener);
    let dl = Instant::now() + drain;
    let _ = timeout_at(dl, shared.core.shutdown()).await;
    shared.graceful.cancel();
    conns.close();
    shared.ws_tasks.close();
    let _ = timeout_at(dl, async {
        conns.wait().await;
        shared.ws_tasks.wait().await;
    })
    .await;
    shared.hard_stop.cancel();
    conns.wait().await;
    shared.ws_tasks.wait().await;
}

async fn drive<I: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    sh: &Arc<Shared>,
    io: I,
    remote: SocketAddr,
) {
    let s = sh.clone();
    let conn = sh.builder.serve_connection_with_upgrades(
        TokioIo::new(io),
        service_fn(move |r| handle(s.clone(), remote, r)),
    );
    tokio::pin!(conn);
    tokio::select! { biased; _ = conn.as_mut() => return, () = sh.graceful.cancelled() => {} }
    conn.as_mut().graceful_shutdown();
    tokio::select! { _ = conn => {}, () = sh.hard_stop.cancelled() => {} }
}

async fn handle(
    sh: Arc<Shared>,
    remote: SocketAddr,
    mut req: Request<Incoming>,
) -> Result<Response<ResBody>, Infallible> {
    let peer = identify_peer(remote.ip(), req.headers(), sh.trust_forwarded);
    req.extensions_mut().insert(peer);
    let grpc = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/grpc"));
    if !grpc {
        let Ok(res) = sh.router.clone().oneshot(req).await;
        return Ok(res.map(|b| b.map_err(Into::into).boxed_unsync()));
    }
    let Some(uri) = strip_prefix(req.uri(), &sh.prefix) else {
        return Ok(Status::unimplemented("not a relay path")
            .into_http::<tonic::body::Body>()
            .map(|b| b.map_err(Into::into).boxed_unsync()));
    };
    *req.uri_mut() = uri;
    let Ok(res) = sh.grpc.clone().oneshot(req).await;
    Ok(res.map(|b| b.map_err(Into::into).boxed_unsync()))
}

fn strip_prefix(uri: &Uri, prefix: &str) -> Option<Uri> {
    if prefix.is_empty() {
        return Some(uri.clone());
    }
    let rest = uri
        .path()
        .strip_prefix(prefix)
        .filter(|r| r.starts_with('/'))?;
    let pq = uri
        .query()
        .map_or_else(|| rest.into(), |q| format!("{rest}?{q}"));
    let mut parts = uri.clone().into_parts();
    parts.path_and_query = Some(pq.parse().ok()?);
    Uri::from_parts(parts).ok()
}

struct GrpcRelay(ProxyCore);
fn grpc_serve<
    Tx: FinalError + Send + 'static,
    Rx: Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
>(
    req: tonic::Request<Streaming<Rx>>,
    serve: impl FnOnce(BoxedTransport<Tx, Rx>, PeerInfo) -> Fut,
) -> tonic::Response<OutStream<Tx>> {
    let peer = req
        .extensions()
        .get::<PeerInfo>()
        .cloned()
        .unwrap_or_else(|| PeerInfo::new("unknown"));
    let inc = req
        .into_inner()
        .map(|i| i.map_err(|s| TransportError::Transport(format!("gRPC: {s}"))));
    let (tx, rx) = mpsc::channel(CAP);
    #[allow(clippy::result_large_err)]
    let out = ReceiverStream::new(rx).map(|m: Tx| m.into_result().map_err(Status::from));
    tokio::spawn(serve(
        Box::pin(ChanTransport::basic(tx, Box::pin(inc))),
        peer,
    ));
    tonic::Response::new(Box::pin(out))
}

#[tonic::async_trait]
impl Relay for GrpcRelay {
    type HostStream = OutStream<ProxyToHost>;
    type AcceptStream = OutStream<Chunk>;
    type OpenStream = OutStream<Chunk>;
    async fn host(
        &self,
        r: tonic::Request<Streaming<HostFrame>>,
    ) -> Result<tonic::Response<Self::HostStream>, Status> {
        Ok(grpc_serve(r, |t, p| self.0.serve_host(t, p)))
    }
    async fn accept(
        &self,
        r: tonic::Request<Streaming<Chunk>>,
    ) -> Result<tonic::Response<Self::AcceptStream>, Status> {
        Ok(grpc_serve(r, |t, p| self.0.serve_accept(t, p)))
    }
    async fn open(
        &self,
        r: tonic::Request<Streaming<Chunk>>,
    ) -> Result<tonic::Response<Self::OpenStream>, Status> {
        Ok(grpc_serve(r, |t, p| self.0.serve_open(t, p)))
    }
}

#[derive(Clone)]
struct WsState {
    core: ProxyCore,
    tasks: TaskTracker,
    hard_stop: CancellationToken,
    max_msg: usize,
}

async fn run_ws<Tx, Rx, Fut>(
    socket: WebSocket,
    hard_stop: CancellationToken,
    serve: impl FnOnce(BoxedTransport<Tx, Rx>) -> Fut,
) where
    Tx: prost::Message + FinalError + Send + 'static,
    Rx: prost::Message + Default + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Tx>(CAP);
    let (in_tx, in_rx) = mpsc::channel::<Result<Rx, TransportError>>(CAP);
    let text_rx = Arc::new(AtomicBool::new(false));
    let t = ChanTransport::basic(out_tx, Box::pin(ReceiverStream::new(in_rx)));
    tokio::spawn(serve(Box::pin(t)));
    let tf = text_rx.clone();
    let mut writer = tokio::spawn(async move {
        let mut close = CloseFrame {
            code: 1000,
            reason: "".into(),
        };
        while let Some(msg) = out_rx.recv().await {
            if let Some(e) = msg.final_error() {
                close = error_close(e.error_code(), &e.message);
            }
            if ws_tx
                .send(Message::Binary(msg.encode_to_vec().into()))
                .await
                .is_err()
            {
                return;
            }
        }
        if tf.load(Ordering::SeqCst) {
            close = CloseFrame {
                code: WS_CLOSE_UNSUPPORTED_DATA,
                reason: "binary frames only".into(),
            };
        }
        let _ = ws_tx.send(Message::Close(Some(close))).await;
    });
    let mut to_core = Some(in_tx);
    loop {
        tokio::select! {
            biased;
            () = hard_stop.cancelled() => { writer.abort(); return; }
            _ = &mut writer => break,
            msg = ws_rx.next(), if to_core.is_some() => {
                let item = match msg {
                    Some(Ok(Message::Binary(b))) => Rx::decode(b).map_err(TransportError::from),
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    Some(Ok(Message::Text(_))) => { text_rx.store(true, Ordering::SeqCst); Err(TransportError::Transport("text WS unsupported".into())) }
                    Some(Ok(Message::Close(_))) => { to_core = None; continue; }
                    None => Err(TransportError::Transport("WS closed".into())),
                    Some(Err(e)) => Err(TransportError::Transport(e.to_string())),
                };
                let failed = item.is_err();
                let sent = match &to_core { Some(tx) => tx.send(item).await.is_ok(), None => false };
                if failed || !sent { to_core = None; }
            }
        }
    }
    let _ = timeout(Duration::from_secs(1), async {
        tokio::select! { () = hard_stop.cancelled() => {}, () = async { while let Some(Ok(_)) = ws_rx.next().await {} } => {} }
    }).await;
}

fn error_close(code: RelayErrorCode, message: &str) -> CloseFrame {
    let (code, reason) = ws_error_close(code, message);
    CloseFrame {
        code,
        reason: reason.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    const LOCAL: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    #[test]
    fn peer_identity_prefix_and_ws_close() {
        let mk = |ps: &[(&'static str, &'static str)]| {
            let mut m = HeaderMap::new();
            for (k, v) in ps {
                m.append(*k, axum::http::HeaderValue::from_static(v));
            }
            m
        };
        let id = |r, h: &HeaderMap, t| identify_peer(r, h, t).as_str().to_owned();
        let h = mk(&[
            ("cf-connecting-ip", "203.0.113.2"),
            ("x-real-ip", "203.0.113.3"),
            ("x-forwarded-for", "10.9.9.9, 198.51.100.7"),
        ]);
        assert_eq!(id(LOCAL, &h, None), "127.0.0.1");
        assert_eq!(
            id(LOCAL, &h, Some(ForwardedHeader::CfConnectingIp)),
            "203.0.113.2"
        );
        assert_eq!(id(LOCAL, &h, Some(ForwardedHeader::XRealIp)), "203.0.113.3");
        assert_eq!(
            id(LOCAL, &h, Some(ForwardedHeader::XForwardedFor)),
            "198.51.100.7"
        );
        assert_eq!(
            id(
                LOCAL,
                &mk(&[("x-forwarded-for", "203.0.113.1, bad")]),
                Some(ForwardedHeader::XForwardedFor)
            ),
            "127.0.0.1"
        );
        let a: IpAddr = "2001:db8:1:2:aaaa::1".parse().unwrap_or(LOCAL);
        let b: IpAddr = "2001:db8:1:2::1".parse().unwrap_or(LOCAL);
        let c: IpAddr = "2001:db8:1:3::1".parse().unwrap_or(LOCAL);
        assert_eq!(id(a, &HeaderMap::new(), None), "2001:db8:1:2::/64");
        assert_eq!(
            id(a, &HeaderMap::new(), None),
            id(b, &HeaderMap::new(), None)
        );
        assert_ne!(
            id(a, &HeaderMap::new(), None),
            id(c, &HeaderMap::new(), None)
        );
        let mapped: IpAddr = "::ffff:192.0.2.1".parse().unwrap_or(LOCAL);
        assert_eq!(id(mapped, &HeaderMap::new(), None), "192.0.2.1");
        for hdr in ForwardedHeader::ALL {
            assert_eq!(hdr.as_str().parse::<ForwardedHeader>(), Ok(hdr));
        }
        assert_eq!(
            "X-Forwarded-For".parse::<ForwardedHeader>(),
            Ok(ForwardedHeader::XForwardedFor)
        );
        assert!("forwarded".parse::<ForwardedHeader>().is_err());

        let u: Uri = "/relay/hya.relay.v1.Relay/Host".parse().unwrap_or_default();
        assert_eq!(
            strip_prefix(&u, "/relay").map(|x| x.path().to_owned()),
            Some("/hya.relay.v1.Relay/Host".into())
        );
        assert_eq!(
            strip_prefix(&"/relayx/a".parse().unwrap_or_default(), "/relay"),
            None
        );
        assert_eq!(
            strip_prefix(&"/relay".parse().unwrap_or_default(), "/relay"),
            None
        );

        let cl = error_close(RelayErrorCode::NotFound, "room is offline");
        assert_eq!((cl.code, cl.reason.as_str()), (4005, "room is offline"));
        assert_eq!(error_close(RelayErrorCode::Unspecified, "").code, 4002);
        let cl2 = error_close(RelayErrorCode::Unavailable, &"é".repeat(100));
        assert!(cl2.code == 4014 && cl2.reason.len() <= 123);
    }
}
