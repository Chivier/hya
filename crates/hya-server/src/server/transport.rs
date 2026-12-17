//! Route ownership and connection handling for TCP, handoff and relay streams.
use super::{AppState, V2Grpc, admission::GrpcHostGuard};
#[cfg(feature = "relay")]
use super::{
    Origin,
    relay_host::{StreamService, TunnelIo, remote::Principal},
};
use crate::app::tasks::cancel_and_join;
use axum::{
    Router,
    body::Body,
    extract::ConnectInfo,
    http::{Extensions, HeaderValue, header},
    response::Response,
};
#[cfg(feature = "relay")]
use futures::future::BoxFuture;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto;
use std::{convert::Infallible, future::Future, net::SocketAddr, sync::Arc, time::Duration};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tower::ServiceExt as _;

/// Active connection set returned when [`Server::serve_with_handoff`] yields its listener FD
/// without closing active client connections.
pub struct ActiveServerConns {
    graceful: CancellationToken,
    conns: TaskTracker,
}

impl ActiveServerConns {
    /// Stop accepting new polls while existing requests finish.
    pub fn begin_shutdown(&self) {
        self.graceful.cancel();
    }
    pub async fn shutdown(self) {
        cancel_and_join(&self.graceful, &self.conns).await;
    }
}

/// Outcome of [`Server::serve_with_handoff`].
pub enum ServeOutcome {
    Stopped,
    HandedOff {
        listener: TcpListener,
        conns: ActiveServerConns,
    },
}

/// Share the route table with the gRPC binding for unary HTTP-backed calls.
#[must_use]
pub fn build(app: AppState) -> Server {
    let policy = app.hosts.clone();
    let draining_peers = app.draining_peers.clone();
    let (router, inner) = super::v2::http_unary::endpoints(app);
    Server(Arc::new(Routes {
        router,
        grpc: GrpcHostGuard { inner, policy },
        draining_peers,
    }))
}

#[derive(Clone)]
pub struct Server(Arc<Routes>);

struct Routes {
    router: Router,
    grpc: GrpcHostGuard<V2Grpc>,
    draining_peers: Arc<dyn hya_session::handoff::PeerDirectory>,
}

impl Server {
    async fn handle(&self, req: hyper::Request<Incoming>) -> Response<Body> {
        let grpc = req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("application/grpc"));
        if grpc {
            let Ok(r) = self.0.grpc.clone().oneshot(req).await;
            return r.map(Body::new);
        }
        let close = self.is_local_pinned_poll(&req);
        let Ok(mut r) = self.0.router.clone().oneshot(req).await;
        if close {
            r.headers_mut()
                .insert(header::CONNECTION, HeaderValue::from_static("close"));
        }
        r
    }

    // Older ACP processes cancel the turn on a single lost poll. When a
    // session spans two upgrades, don't let them race the intermediate
    // server's FIN by reusing an idle HTTP/1 connection for the next poll.
    fn is_local_pinned_poll(&self, req: &hyper::Request<Incoming>) -> bool {
        if self.0.draining_peers.pinned_session_count() == 0
            || req.version() != hyper::Version::HTTP_11
            || !req
                .extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .is_some_and(|addr| addr.0.ip().is_loopback())
        {
            return false;
        }
        let path = req.uri().path();
        // Interaction polling includes descendants across all generations.
        if req.method() == hyper::Method::GET && path == "/v2/interactions" {
            return true;
        }
        let Some((id, route)) = path
            .strip_prefix("/v2/sessions/")
            .and_then(|p| p.split_once('/'))
        else {
            return false;
        };
        let poll = match *req.method() {
            hyper::Method::GET => route == "events",
            hyper::Method::POST => route.starts_with("turns/") && route.ends_with("/wait"),
            _ => false,
        };
        poll && id
            .parse()
            .is_ok_and(|id| self.0.draining_peers.peer_for_session(id).is_some())
    }

    async fn serve_io<I: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
        &self,
        io: I,
        ext: Extensions,
        graceful: CancellationToken,
        kill: Option<(CancellationToken, Duration)>,
    ) {
        let srv = self.clone();
        let svc = service_fn(move |mut req: hyper::Request<Incoming>| {
            req.extensions_mut().extend(ext.clone());
            let srv = srv.clone();
            async move { Ok::<_, Infallible>(srv.handle(req).await) }
        });
        let builder = auto::Builder::new(TokioExecutor::new());
        let conn = builder.serve_connection_with_upgrades(TokioIo::new(io), svc);
        tokio::pin!(conn);
        let killed = async {
            match &kill {
                Some((k, _)) => k.cancelled().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = killed => return,
            _ = conn.as_mut() => return,
            () = graceful.cancelled() => {}
        }
        conn.as_mut().graceful_shutdown();
        match kill {
            Some((k, grace)) => {
                tokio::select! { _ = conn => {}, () = k.cancelled() => {}, () = tokio::time::sleep(grace) => {} }
            }
            None => {
                let _ = conn.await;
            }
        }
    }
    pub async fn serve(
        &self,
        listener: TcpListener,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) {
        let _ = self
            .serve_with_handoff(listener, shutdown, std::future::pending())
            .await;
    }

    /// Serve `listener` until either `shutdown` fires (dropping the listener and draining
    /// connections) or `handoff_pause` fires (returning the live `TcpListener` and active
    /// connection tracker so the FD can be handed off via `SCM_RIGHTS` without dropping
    /// active HTTP/SSE/gRPC/WS connections).
    pub async fn serve_with_handoff(
        &self,
        listener: TcpListener,
        shutdown: impl Future<Output = ()> + Send + 'static,
        handoff_pause: impl Future<Output = ()> + Send,
    ) -> ServeOutcome {
        let (graceful, conns) = (CancellationToken::new(), TaskTracker::new());
        tokio::pin!(shutdown);
        tokio::pin!(handoff_pause);
        let handed_off = loop {
            tokio::select! {
                biased;
                () = &mut shutdown => break false,
                () = &mut handoff_pause => break true,
                res = listener.accept() => match res {
                    Ok((tcp, remote)) => {
                        let _ = tcp.set_nodelay(true);
                        let (srv, g) = (self.clone(), graceful.clone());
                        conns.spawn(async move {
                            let mut ext = Extensions::new();
                            ext.insert(ConnectInfo(remote));
                            srv.serve_io(tcp, ext, g, None).await;
                        });
                    }
                    Err(error) => {
                        tracing::warn!(%error, "accepting a connection failed");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                },
            }
        };
        if handed_off {
            return ServeOutcome::HandedOff {
                listener,
                conns: ActiveServerConns { graceful, conns },
            };
        }
        drop(listener);
        cancel_and_join(&graceful, &conns).await;
        ServeOutcome::Stopped
    }
}

#[cfg(feature = "relay")]
impl From<&Server> for std::sync::Weak<dyn StreamService> {
    fn from(server: &Server) -> Self {
        let service: Arc<dyn StreamService> = server.0.clone();
        Arc::downgrade(&service)
    }
}

#[cfg(feature = "relay")]
impl StreamService for Routes {
    fn serve(
        self: Arc<Self>,
        io: Box<dyn TunnelIo>,
        principal: Option<Principal>,
        graceful: CancellationToken,
        kill: (CancellationToken, Duration),
    ) -> BoxFuture<'static, ()> {
        let mut ext = Extensions::new();
        ext.insert(Origin::Relay);
        if let Some(peer) = principal {
            ext.insert(peer);
        }
        Box::pin(async move { Server(self).serve_io(io, ext, graceful, Some(kill)).await })
    }
}
