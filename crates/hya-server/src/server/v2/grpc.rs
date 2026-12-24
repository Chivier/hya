//! gRPC codecs and streams. The host supplies a dispatcher for table-driven unary calls.

#![allow(clippy::result_large_err)]

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::Bytes;
use axum::extract::ConnectInfo;
use axum::http;
use futures::{FutureExt as _, Stream, StreamExt};
use hya_api::binding::{ROUTES, Route};
use hya_api::protobuf::Value as PbValue;
use hya_api::v2 as pb;
use hya_domain::domain::SessionId;
use prost::bytes::{Buf as _, BufMut as _};
use serde_json::{Map, Value};
use tonic::codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder, ProstCodec};
use tonic::server::Grpc;
use tonic::{Request as GrpcRequest, Response as GrpcResponse, Status};

use super::V2Error;
use super::convert::{StreamScope, frame_stream, to_pb_value};
use super::extra;
use crate::engine::{ApiMethod, BundleApiCall, BundleApiError};
use crate::server::admission::{
    GrpcAuthority, REMOVED_DIRECTORY_HEADER, admit, removed_directory_header,
};
use crate::server::pty::PtyEvent;
use crate::server::watchers::WatchGuard;
use crate::server::{HostPolicy, Origin, SharedState};

/// `hya.v2` gRPC service over shared application state.
#[derive(Clone)]
pub struct V2Grpc(Arc<Binding>);
struct Binding {
    state: SharedState,
    hosts: HostPolicy,
    dispatch: Box<UnaryDispatch>,
}
pub(super) type Fields = Map<String, Value>;
// Limit injection to the v2 assembly. Both local and remote clients must use
// the same policy layers on the production path.
pub(super) type UnaryDispatch = dyn Fn(Call, &'static Route, Fields) -> futures::future::BoxFuture<'static, Result<Bytes, Status>>
    + Send
    + Sync;

type BoxStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;
impl V2Grpc {
    pub(super) fn bind(
        state: SharedState,
        hosts: HostPolicy,
        dispatch: Box<UnaryDispatch>,
    ) -> Self {
        Self(Arc::new(Binding {
            state,
            hosts,
            dispatch,
        }))
    }
}

impl<B> tower::Service<http::Request<B>> for V2Grpc
where
    B: axum::body::HttpBody<Data = Bytes> + Send + 'static,
    B::Error: Into<axum::BoxError> + Send,
{
    type Response = http::Response<tonic::body::Body>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Infallible>> + Send>>;
    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }
    fn call(&mut self, req: http::Request<B>) -> Self::Future {
        Box::pin(self.0.clone().serve(req).map(Ok))
    }
}

fn rpc<Req, Resp, F, Fut>(
    b: &Arc<Binding>,
    h: F,
) -> impl tower::Service<GrpcRequest<Req>, Response = GrpcResponse<Resp>, Error = Status, Future = Fut>
where
    F: Fn(Arc<Binding>, GrpcRequest<Req>) -> Fut,
    Fut: Future<Output = Result<GrpcResponse<Resp>, Status>>,
{
    let b = b.clone();
    tower::service_fn(move |req| h(b.clone(), req))
}

impl Binding {
    async fn serve<B>(self: Arc<Self>, req: http::Request<B>) -> http::Response<tonic::body::Body>
    where
        B: axum::body::HttpBody<Data = Bytes> + Send + 'static,
        B::Error: Into<axum::BoxError> + Send,
    {
        if !cfg!(feature = "relay") && Origin::of(req.extensions()) == Origin::Relay {
            return Status::permission_denied("relay transport is disabled").into_http();
        }
        let path = req.uri().path();
        #[cfg(feature = "relay")]
        if let Some(p) = req.extensions().get::<super::remote::Principal>()
            && !p.valid()
        {
            return Status::permission_denied("remote scope denied").into_http();
        }
        let limit = path
            .starts_with("/hya.v2.Turn/")
            .then_some(crate::server::MAX_TURN_GRPC_MESSAGE_BYTES);
        fn mk<C: Codec>(codec: C, lim: Option<usize>) -> Grpc<C> {
            Grpc::new(codec).apply_max_message_size_config(lim, None)
        }
        #[cfg(feature = "relay")]
        // The visitor unary path intentionally skips the local fast paths:
        // re-use the typed HTTP scope checks and response projection.
        if super::remote::visiting_peer(req.extensions()).is_some()
            && !matches!(
                path,
                "/hya.v2.Events/StreamSessionEvents"
                    | "/hya.v2.Events/StreamGlobalEvents"
                    | "/hya.v2.Pty/StreamPty"
                    | "/hya.v2.Turn/WaitTurn"
            )
        {
            return match ROUTES.iter().find(|r| r.grpc == path) {
                Some(r) => {
                    mk(RawCodec, limit)
                        .unary(rpc(&self, move |b, req| b.unary(r, req)), req)
                        .await
                }
                None => Status::permission_denied("remote access denied").into_http(),
            };
        }
        macro_rules! dispatch {
            ($($p:literal => $m:ident $h:ident;)*) => { match path {
                $($p => mk(ProstCodec::default(), limit).$m(rpc(&self, Self::$h), req).await,)*
                p => match ROUTES.iter().find(|r| r.grpc == p) {
                    Some(r) => mk(RawCodec, limit).unary(rpc(&self, move |b, req| b.unary(r, req)), req).await,
                    None => Status::unimplemented("").into_http(),
                }
            }};
        }
        dispatch! {
            "/hya.v2.Events/StreamSessionEvents" => server_streaming stream_session_events;
            "/hya.v2.Events/StreamGlobalEvents" => server_streaming stream_global_events;
            "/hya.v2.Events/ListEvents" => unary list_events;
            "/hya.v2.Messages/ListMessages" => unary list_messages;
            "/hya.v2.Session/GetSession" => unary get_session;
            "/hya.v2.Session/ListSessions" => unary list_sessions;
            "/hya.v2.Mcp/OpenMcpSession" => server_streaming open_mcp_session;
            "/hya.v2.Pty/StreamPty" => streaming stream_pty;
            "/hya.v2.BundleApi/InvokeSessionBundleApi" => unary invoke_session_bundle_api;
            "/hya.v2.BundleApi/InvokeGlobalBundleApi" => unary invoke_global_bundle_api;
            "/hya.v2.Bus/InvokeGlobalLogicalApi" => unary invoke_global_logical_api;
            "/hya.v2.Bus/InvokeSessionLogicalApi" => unary invoke_session_logical_api;
            "/hya.v2.Turn/WaitTurn" => unary wait_turn;
        }
    }

    async fn unary(
        self: Arc<Self>,
        route: &'static Route,
        req: GrpcRequest<Bytes>,
    ) -> Result<GrpcResponse<Bytes>, Status> {
        dispatch_unary(self.dispatch.as_ref(), route, req).await
    }

    fn admit_call(&self, ctx: &Call) -> Result<(), Status> {
        let mut ext = http::Extensions::new();
        if ctx.relay {
            ext.insert(Origin::Relay);
        }
        if let Some(p) = ctx.peer {
            ext.insert(ConnectInfo(p));
        }
        admit(
            &self.hosts,
            &ctx.headers,
            &http::Uri::from_static("/v2/bundle-api"),
            &ext,
        )
        .map_err(|e| e.grpc_status())?;
        removed_directory_header(&ctx.headers).map_err(|e| e.grpc_status())
    }

    async fn wait_turn(
        self: Arc<Self>,
        req: GrpcRequest<pb::WaitTurnRequest>,
    ) -> Result<GrpcResponse<pb::TurnInfo>, Status> {
        self.admit_call(&Call::of(&req))?;
        #[cfg(feature = "relay")]
        if let Some(p) = super::remote::visiting_peer(req.extensions()) {
            super::remote::visitor::authorize_session(&self.state, p, &req.get_ref().session)
                .await
                .map_err(|e| e.grpc_status())?;
        }
        super::core::wait_turn_info(&self.state, req.into_inner(), false)
            .await
            .map(GrpcResponse::new)
            .map_err(|e| e.grpc_status())
    }
    async fn get_session(
        self: Arc<Self>,
        req: GrpcRequest<pb::GetSessionRequest>,
    ) -> Result<GrpcResponse<pb::SessionInfo>, Status> {
        self.admit_call(&Call::of(&req))?;
        super::core::get_session_info(&self.state, &req.into_inner().session)
            .await
            .map(GrpcResponse::new)
            .map_err(|e| e.grpc_status())
    }
    async fn list_sessions(
        self: Arc<Self>,
        req: GrpcRequest<pb::ListSessionsRequest>,
    ) -> Result<GrpcResponse<pb::ListSessionsResponse>, Status> {
        self.admit_call(&Call::of(&req))?;
        super::core::list_sessions_resp(&self.state, req.into_inner())
            .await
            .map(GrpcResponse::new)
            .map_err(|e| e.grpc_status())
    }
    async fn list_messages(
        self: Arc<Self>,
        req: GrpcRequest<pb::ListMessagesRequest>,
    ) -> Result<GrpcResponse<pb::ListMessagesResponse>, Status> {
        self.admit_call(&Call::of(&req))?;
        super::extra::list_messages_resp(&self.state, req.into_inner())
            .await
            .map(GrpcResponse::new)
            .map_err(|e| e.grpc_status())
    }
    async fn list_events(
        self: Arc<Self>,
        req: GrpcRequest<pb::ListEventsRequest>,
    ) -> Result<GrpcResponse<pb::ListEventsResponse>, Status> {
        self.admit_call(&Call::of(&req))?;
        super::convert::list_events_resp(&self.state, req.into_inner())
            .await
            .map(GrpcResponse::new)
            .map_err(|e| e.grpc_status())
    }
    async fn invoke_session_bundle_api(
        self: Arc<Self>,
        req: GrpcRequest<pb::InvokeSessionBundleApiRequest>,
    ) -> Result<GrpcResponse<pb::BundleApiResponse>, Status> {
        self.admit_call(&Call::of(&req))?;
        let r = req.into_inner();
        self.invoke_bundle(bundle_call(
            r.bundle,
            Some(&r.session),
            &r.method,
            r.path,
            r.query,
            r.body,
            r.body_json,
        ))
        .await
    }
    async fn invoke_global_bundle_api(
        self: Arc<Self>,
        req: GrpcRequest<pb::InvokeGlobalBundleApiRequest>,
    ) -> Result<GrpcResponse<pb::BundleApiResponse>, Status> {
        self.admit_call(&Call::of(&req))?;
        let r = req.into_inner();
        self.invoke_bundle(bundle_call(
            r.bundle,
            None,
            &r.method,
            r.path,
            r.query,
            r.body,
            r.body_json,
        ))
        .await
    }
    async fn invoke_bundle(
        &self,
        call: Result<BundleApiCall, V2Error>,
    ) -> Result<GrpcResponse<pb::BundleApiResponse>, Status> {
        let mut call = call.map_err(|e| e.grpc_status())?;
        call.bundle = super::bus::resolve_bundle_api_target(
            &self.state,
            &call.bundle,
            call.session,
            &mut call.query,
        )
        .await
        .map_err(|e| e.grpc_status())?;
        let bundle = call.bundle.clone();
        let out = self
            .state
            .engine
            .invoke_bundle_api(call)
            .await
            .map_err(|e| V2Error::from(e).grpc_status())?;
        let (content_type, body, body_json) = if out.body.is_null() {
            (String::new(), None, None)
        } else {
            let exact = serde_json::to_vec(&out.body)
                .map_err(|e| V2Error::internal(format!("encode body: {e}")).grpc_status())?;
            (
                "application/json".into(),
                Some(to_pb_value(out.body)),
                Some(exact),
            )
        };
        Ok(GrpcResponse::new(pb::BundleApiResponse {
            bundle,
            api: out.api,
            status: u32::from(out.status),
            content_type,
            body,
            body_json,
        }))
    }
    async fn invoke_global_logical_api(
        self: Arc<Self>,
        req: GrpcRequest<pb::InvokeGlobalLogicalApiRequest>,
    ) -> Result<GrpcResponse<pb::BundleApiResponse>, Status> {
        self.admit_call(&Call::of(&req))?;
        let r = req.into_inner();
        super::bus::invoke_logical_api_grpc(
            &self.state,
            r.service,
            None,
            (!r.directory.is_empty()).then_some(r.directory.as_str()),
            (!r.provider.is_empty()).then_some(r.provider.as_str()),
            &r.method,
            r.path,
            r.query,
            r.body,
            r.body_json,
        )
        .await
        .map(GrpcResponse::new)
        .map_err(|e| e.grpc_status())
    }
    async fn invoke_session_logical_api(
        self: Arc<Self>,
        req: GrpcRequest<pb::InvokeSessionLogicalApiRequest>,
    ) -> Result<GrpcResponse<pb::BundleApiResponse>, Status> {
        self.admit_call(&Call::of(&req))?;
        let r = req.into_inner();
        super::bus::invoke_logical_api_grpc(
            &self.state,
            r.service,
            Some(&r.session),
            None,
            (!r.provider.is_empty()).then_some(r.provider.as_str()),
            &r.method,
            r.path,
            r.query,
            r.body,
            r.body_json,
        )
        .await
        .map(GrpcResponse::new)
        .map_err(|e| e.grpc_status())
    }
    async fn open_mcp_session(
        self: Arc<Self>,
        req: GrpcRequest<pb::OpenMcpSessionRequest>,
    ) -> Result<GrpcResponse<BoxStream<pb::OpenMcpSessionResponse>>, Status> {
        let (ctx, r) = (Call::of(&req), req.into_inner());
        super::access::check_loopback(ctx.relay, ctx.peer, None)
            .map_err(Status::permission_denied)?;
        if ctx.headers.contains_key("origin") || ctx.headers.contains_key("sec-fetch-site") {
            return Err(Status::permission_denied(
                "local editor connection required",
            ));
        }
        let s = super::mcp::open_mcp_session(self.state.clone(), r)
            .await
            .map_err(|e| Status::new(e.code.grpc_code(), e.message))?;
        Ok(GrpcResponse::new(Box::pin(s.map(Ok))))
    }
    fn boxed_frames(
        &self,
        scope: StreamScope,
        since: u64,
        watch: Option<WatchGuard>,
    ) -> GrpcResponse<BoxStream<pb::StreamFrame>> {
        GrpcResponse::new(Box::pin(
            frame_stream(self.state.clone(), scope, since, watch).map(|(frame, _)| Ok(frame)),
        ))
    }
    async fn stream_session_events(
        self: Arc<Self>,
        req: GrpcRequest<pb::StreamSessionEventsRequest>,
    ) -> Result<GrpcResponse<BoxStream<pb::StreamFrame>>, Status> {
        #[cfg(feature = "relay")]
        if let Some(p) = super::remote::visiting_peer(req.extensions()).cloned() {
            let r = req.into_inner();
            if r.include_descendants {
                return Err(Status::permission_denied("remote access denied"));
            }
            let stream = super::remote::visitor::frames(
                self.state.clone(),
                p,
                Some(r.session),
                r.since_seq,
                false,
            )
            .await
            .map_err(|e| e.grpc_status())?;
            return Ok(GrpcResponse::new(Box::pin(stream.map(Ok))));
        }
        let r = req.into_inner();
        let session = r
            .session
            .parse::<SessionId>()
            .map_err(|_| Status::invalid_argument("invalid session id"))?;
        let watch = self
            .state
            .watchers
            .try_watch(session)
            .ok_or_else(|| Status::not_found(format!("session not found: {session}")))?;
        if let Some(peer) = self.state.draining_peers.peer_for_session(session) {
            let mut client = pb::events_client::EventsClient::connect(peer.drain_url().to_owned())
                .await
                .map_err(|e| Status::unavailable(format!("connect to draining server: {e}")))?;
            let stream = client.stream_session_events(r).await?.into_inner();
            let closed = self.state.streams.closed();
            let stream = stream.take_until(async move {
                let _watch = watch;
                closed.await;
            });
            return Ok(GrpcResponse::new(Box::pin(stream)));
        }
        match self.state.engine.session_exists(session).await {
            Ok(true) => Ok(self.boxed_frames(
                StreamScope::Session {
                    session,
                    descendants: r.include_descendants,
                },
                r.since_seq,
                Some(watch),
            )),
            Ok(false) => Err(Status::not_found(format!("session not found: {session}"))),
            Err(e) => Err(Status::internal(e.to_string())),
        }
    }
    async fn stream_global_events(
        self: Arc<Self>,
        req: GrpcRequest<pb::StreamGlobalEventsRequest>,
    ) -> Result<GrpcResponse<BoxStream<pb::StreamFrame>>, Status> {
        #[cfg(feature = "relay")]
        if let Some(p) = super::remote::visiting_peer(req.extensions()).cloned() {
            let r = req.into_inner();
            let stream = super::remote::visitor::frames(
                self.state.clone(),
                p,
                None,
                r.since_seq,
                r.interactions_only,
            )
            .await
            .map_err(|e| e.grpc_status())?;
            return Ok(GrpcResponse::new(Box::pin(stream.map(Ok))));
        }
        let r = req.into_inner();
        Ok(self.boxed_frames(
            StreamScope::Global {
                interactions_only: r.interactions_only,
            },
            r.since_seq,
            None,
        ))
    }
    async fn stream_pty(
        self: Arc<Self>,
        req: GrpcRequest<tonic::Streaming<pb::PtyClientFrame>>,
    ) -> Result<GrpcResponse<BoxStream<pb::PtyServerFrame>>, Status> {
        use {pb::pty_client_frame::Frame as F, pb::pty_server_frame::Frame as Out};
        #[cfg(feature = "relay")]
        let visitor = super::remote::visiting_peer(req.extensions()).cloned();
        let mut client = req.into_inner();
        let first = tokio::select! {
            biased;
            () = self.state.streams.closed() => {
                return Err(Status::unavailable("the server is shutting down"));
            }
            frame = client.next() => frame,
        };
        let id = match first {
            Some(Ok(pb::PtyClientFrame {
                frame: Some(F::Attach(a)),
            })) => {
                #[cfg(feature = "relay")]
                if let Some(p) = &visitor {
                    super::remote::visitor::authorize_pty(&self.state, p, &a.id, Some(&a.token))
                        .await
                        .map_err(|e| e.grpc_status())?;
                }
                a.id
            }
            Some(Ok(_)) => return Err(Status::invalid_argument("first frame must attach")),
            _ => return Err(Status::cancelled("stream closed before attach")),
        };
        let Some((replay, mut evs)) = self.state.pty.attach(&id, None).await else {
            return Err(Status::not_found(format!("pty session not found: {id}")));
        };
        let (st, (tx, rx)) = (self.state.clone(), tokio::sync::mpsc::channel(64));
        let mk = |f| Ok(pb::PtyServerFrame { frame: Some(f) });
        let closed = st.streams.closed();
        tokio::spawn(async move {
            let pump = async {
                if !replay.is_empty()
                    && tx.send(mk(Out::Output(replay.into_bytes()))).await.is_err()
                {
                    return;
                }
                loop {
                    tokio::select! {
                        frame = client.next() => {
                            let Some(Ok(frame)) = frame else { break };
                            if let Some(f) = frame.frame
                                && let Some(reply) = extra::pty_handle_frame(&st, &id, f).await
                                && tx.send(mk(reply)).await.is_err() { break; }
                        }
                        ev = evs.recv() => match ev {
                            Ok(PtyEvent::Data(c)) => if tx.send(mk(Out::Output(c.into_bytes()))).await.is_err() { break; },
                            Ok(PtyEvent::End) => { let _ = tx.send(mk(Out::Exit(0))).await; break; }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        }
                    }
                }
            };
            tokio::select! {
                biased;
                () = closed => {}
                () = pump => {}
            }
        });
        Ok(GrpcResponse::new(Box::pin(
            tokio_stream::wrappers::ReceiverStream::new(rx),
        )))
    }
}

async fn dispatch_unary(
    dispatch: &UnaryDispatch,
    route: &'static Route,
    req: GrpcRequest<Bytes>,
) -> Result<GrpcResponse<Bytes>, Status> {
    let (ctx, msg) = (Call::of(&req), req.into_inner());
    if route.grpc.starts_with("/hya.v2.RelayControl/") {
        super::access::check_loopback(ctx.relay, ctx.peer, None)
            .map_err(Status::permission_denied)?;
    }
    let ans = dispatch(ctx, route, (route.request)(&msg)?).await?;
    (route.response)(&ans).map(GrpcResponse::new)
}

#[derive(Clone, Copy, Default)]
struct RawCodec;
impl Codec for RawCodec {
    type Encode = Bytes;
    type Decode = Bytes;
    type Encoder = Self;
    type Decoder = Self;
    fn encoder(&mut self) -> Self {
        Self
    }
    fn decoder(&mut self) -> Self {
        Self
    }
}
impl Encoder for RawCodec {
    type Item = Bytes;
    type Error = Status;
    fn encode(&mut self, item: Bytes, buf: &mut EncodeBuf<'_>) -> Result<(), Status> {
        buf.put_slice(&item);
        Ok(())
    }
}
impl Decoder for RawCodec {
    type Item = Bytes;
    type Error = Status;
    fn decode(&mut self, buf: &mut DecodeBuf<'_>) -> Result<Option<Bytes>, Status> {
        Ok(Some(buf.copy_to_bytes(buf.remaining())))
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Call {
    #[cfg(feature = "relay")]
    principal: Option<super::remote::Principal>,
    relay: bool,
    peer: Option<SocketAddr>,
    headers: http::HeaderMap,
}
impl Call {
    fn of<T>(req: &GrpcRequest<T>) -> Self {
        let (ext, md, mut headers) = (
            req.extensions(),
            req.metadata().clone().into_headers(),
            http::HeaderMap::new(),
        );
        if let Some(a) = ext.get::<GrpcAuthority>() {
            headers.append(http::header::HOST, a.0.clone());
        } else {
            for h in md.get_all(http::header::HOST) {
                headers.append(http::header::HOST, h.clone());
            }
        }
        for name in [
            "origin",
            "sec-fetch-site",
            "sec-fetch-mode",
            "sec-fetch-dest",
            REMOVED_DIRECTORY_HEADER,
            "x-hya-remote-unlock",
        ] {
            if let Some(v) = md.get(name) {
                headers.insert(name, v.clone());
            }
        }
        Self {
            #[cfg(feature = "relay")]
            principal: ext.get::<super::remote::Principal>().cloned(),
            relay: Origin::of(ext) == Origin::Relay,
            peer: ext.get::<ConnectInfo<SocketAddr>>().map(|c| c.0),
            headers,
        }
    }
    pub(super) fn apply<B>(&self, req: &mut http::Request<B>) {
        for (k, v) in &self.headers {
            req.headers_mut().insert(k, v.clone());
        }
        #[cfg(feature = "relay")]
        if let Some(p) = &self.principal {
            req.extensions_mut().insert(p.clone());
        }
        if self.relay {
            req.extensions_mut().insert(Origin::Relay);
        }
        if let Some(p) = self.peer {
            req.extensions_mut().insert(super::access::GrpcPeer(p));
        }
    }
}

fn bundle_call(
    bundle: String,
    session: Option<&str>,
    method: &str,
    path: String,
    query: HashMap<String, String>,
    body: Option<PbValue>,
    body_json: Option<Vec<u8>>,
) -> Result<BundleApiCall, V2Error> {
    let session = session.map(super::parse_session).transpose()?;
    let method = ApiMethod::parse(method).ok_or_else(|| {
        BundleApiError::BadRequest(format!(
            "method `{method}` must be GET, POST, PUT, PATCH, or DELETE"
        ))
    })?;
    let body = match (body, body_json) {
        (Some(_), Some(_)) => {
            return Err(
                BundleApiError::BadRequest("set only one of body and body_json".into()).into(),
            );
        }
        (None, Some(b)) => extra::decode_bundle_body(&b)?,
        (Some(v), None) => {
            serde_json::to_value(v).map_err(|e| V2Error::internal(format!("decode body: {e}")))?
        }
        (None, None) => Value::Null,
    };
    Ok(BundleApiCall {
        bundle,
        method,
        session,
        path,
        query: query.into_iter().collect(),
        body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message as _;

    #[tokio::test]
    async fn unary_uses_the_injected_dispatcher_without_an_http_router() -> anyhow::Result<()> {
        let route = ROUTES
            .iter()
            .find(|r| r.grpc == "/hya.v2.Catalog/GetProvider")
            .ok_or_else(|| anyhow::anyhow!("missing GetProvider route"))?;
        let message = pb::GetProviderRequest {
            provider_id: "example".into(),
            ..Default::default()
        };
        let mut request = GrpcRequest::new(Bytes::from(message.encode_to_vec()));
        request
            .metadata_mut()
            .insert("origin", "https://local.example".parse()?);
        let dispatch: Box<UnaryDispatch> = Box::new(|call, route, fields| {
            async move {
                assert_eq!(call.headers["origin"], "https://local.example");
                assert_eq!(route.grpc, "/hya.v2.Catalog/GetProvider");
                assert_eq!(fields["providerId"], "example");
                Ok(Bytes::from_static(br#"{"supportsApiKey":true}"#))
            }
            .boxed()
        });
        let reply = dispatch_unary(dispatch.as_ref(), route, request).await?;
        assert!(pb::ProviderInfo::decode(reply.into_inner())?.supports_api_key);
        Ok(())
    }
}
