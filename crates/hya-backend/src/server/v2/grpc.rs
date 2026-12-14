//! `hya.v2` gRPC binding: dispatches unary table RPCs (`grpc_generated.rs`) through the HTTP router and handles streaming/passthrough RPCs directly.

#![allow(clippy::result_large_err)]

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::body::{Body, Bytes};
use axum::extract::ConnectInfo;
use axum::http::{self, HeaderValue};
use futures::{FutureExt as _, Stream, StreamExt};
use hya_api::error::Code;
use hya_api::protobuf::Value as PbValue;
use hya_api::v2 as pb;
use hya_native_v3_wire::domain::SessionId;
use prost::Message;
use prost::bytes::{Buf as _, BufMut as _};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use tonic::codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder, ProstCodec};
use tonic::server::Grpc;
use tonic::{Request as GrpcRequest, Response as GrpcResponse, Status};
use tower::ServiceExt as _;

use super::V2Error;
use super::convert::{StreamScope, frame_stream, to_pb_value};
use super::extra::{self, PtyEvent};
use crate::engine::{ApiMethod, BundleApiCall, BundleApiError};
use crate::server::runtime::{GrpcAuthority, WatchGuard, admit, percent_encode};
use crate::server::{AppState, HostPolicy, Origin, ServerState};

macro_rules! routes {
    ($($grpc:literal $method:ident $path:literal $request:ident $response:ident;)*) => {
        const ROUTES: &[Route] = &[$(Route {
            grpc: $grpc, method: stringify!($method), path: $path,
            request: request_fields::<pb::$request>, response: response_message::<pb::$response>,
        },)*];
    };
}
include!("grpc_generated.rs");

/// `hya.v2` gRPC service over shared application state.
#[derive(Clone)]
pub struct V2Grpc(Arc<Binding>);
struct Binding {
    state: ServerState,
    hosts: HostPolicy,
    router: axum::Router,
}
type Fields = Map<String, Value>;
type BoxStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;
struct Route {
    grpc: &'static str,
    method: &'static str,
    path: &'static str,
    request: fn(&[u8]) -> Result<Fields, Status>,
    response: fn(&[u8]) -> Result<Bytes, Status>,
}

impl V2Grpc {
    #[must_use]
    pub fn new(app: AppState) -> Self {
        Self(Arc::new(Binding {
            hosts: (*app.hosts).clone(),
            state: app.server_state(),
            router: crate::server::router(app),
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
        let path = req.uri().path();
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
        // The visitor unary path intentionally skips the local fast paths:
        // re-use the typed HTTP scope checks and response projection.
        if req
            .extensions()
            .get::<super::remote::Principal>()
            .is_some_and(|p| !p.owner())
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
            "/hya.v2.Turn/WaitTurn" => unary wait_turn;
        }
    }

    async fn unary(
        self: Arc<Self>,
        route: &'static Route,
        req: GrpcRequest<Bytes>,
    ) -> Result<GrpcResponse<Bytes>, Status> {
        let (ctx, msg) = (Call::of(&req), req.into_inner());
        if route.grpc.starts_with("/hya.v2.RelayControl/") {
            extra::check_loopback(ctx.relay, ctx.peer, None).map_err(Status::permission_denied)?;
        }
        let ans = self.dispatch(&ctx, route, (route.request)(&msg)?).await?;
        (route.response)(&ans).map(GrpcResponse::new)
    }

    async fn dispatch(&self, ctx: &Call, route: &Route, fields: Fields) -> Result<Bytes, Status> {
        let enc = |s: &str| {
            percent_encode(s, |b| {
                b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~')
            })
        };
        let mut path_fields = Vec::new();
        let segs: Vec<_> = route
            .path
            .split('/')
            .map(
                |seg| match seg.strip_prefix('{').and_then(|r| r.strip_suffix('}')) {
                    Some(name) => {
                        path_fields.push(name);
                        let val = match fields.get(name) {
                            Some(Value::String(s)) => s.clone(),
                            Some(Value::Number(n)) => n.to_string(),
                            _ => String::new(),
                        };
                        enc(&val)
                    }
                    None => seg.to_owned(),
                },
            )
            .collect();
        let mut uri = segs.join("/");
        if matches!(route.method, "GET" | "DELETE") {
            let qs = query_of(&fields);
            for (i, (k, v)) in qs
                .iter()
                .filter(|(k, _)| !path_fields.contains(&k.as_str()))
                .enumerate()
            {
                uri.push(if i == 0 { '?' } else { '&' });
                uri.push_str(&format!("{}={}", enc(k), enc(v)));
            }
        }
        let body = serde_json::to_vec(&fields).map_err(|e| {
            V2Error::grpc_status_from_code(
                Code::InvalidArgument,
                format!("invalid request fields: {e}"),
            )
        })?;
        let mut hreq = http::Request::builder()
            .method(route.method)
            .uri(uri)
            .header("content-type", "application/json")
            .header("content-length", HeaderValue::from(body.len()))
            .body(Body::from(body))
            .map_err(|e| Status::internal(format!("build request: {e}")))?;
        ctx.apply(&mut hreq);
        let Ok(resp) = self.router.clone().oneshot(hreq).await;
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024 * 1024)
            .await
            .map_err(|e| Status::internal(format!("read body: {e}")))?;
        if !status.is_success() {
            return Err(status_from_error_body(&bytes));
        }
        Ok(bytes)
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
        super::removed_directory_header(&ctx.headers).map_err(|e| e.grpc_status())
    }

    async fn wait_turn(
        self: Arc<Self>,
        req: GrpcRequest<pb::WaitTurnRequest>,
    ) -> Result<GrpcResponse<pb::TurnInfo>, Status> {
        self.admit_call(&Call::of(&req))?;
        if let Some(p) = req
            .extensions()
            .get::<super::remote::Principal>()
            .filter(|p| !p.owner())
        {
            super::remote::visitor::authorize_session(&self.state, p, &req.get_ref().session)
                .await
                .map_err(|e| e.grpc_status())?;
        }
        super::core::wait_turn_info(&self.state, req.into_inner())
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
        let call = call.map_err(|e| e.grpc_status())?;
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
    async fn open_mcp_session(
        self: Arc<Self>,
        req: GrpcRequest<pb::OpenMcpSessionRequest>,
    ) -> Result<GrpcResponse<BoxStream<pb::OpenMcpSessionResponse>>, Status> {
        let (ctx, r) = (Call::of(&req), req.into_inner());
        extra::check_loopback(ctx.relay, ctx.peer, None).map_err(Status::permission_denied)?;
        if ctx.headers.contains_key("origin") || ctx.headers.contains_key("sec-fetch-site") {
            return Err(Status::permission_denied(
                "local editor connection required",
            ));
        }
        let s = extra::open_mcp_session(self.state.clone(), r)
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
            frame_stream(self.state.clone(), scope, since, watch).map(Ok),
        ))
    }
    async fn stream_session_events(
        self: Arc<Self>,
        req: GrpcRequest<pb::StreamSessionEventsRequest>,
    ) -> Result<GrpcResponse<BoxStream<pb::StreamFrame>>, Status> {
        let visitor = req
            .extensions()
            .get::<super::remote::Principal>()
            .filter(|p| !p.owner())
            .cloned();
        let r = req.into_inner();
        if let Some(p) = visitor {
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
        let session = r
            .session
            .parse::<SessionId>()
            .map_err(|_| Status::invalid_argument("invalid session id"))?;
        let watch = self
            .state
            .watchers
            .try_watch(session)
            .ok_or_else(|| Status::not_found(format!("session not found: {session}")))?;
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
        let visitor = req
            .extensions()
            .get::<super::remote::Principal>()
            .filter(|p| !p.owner())
            .cloned();
        let r = req.into_inner();
        if let Some(p) = visitor {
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
        let visitor = req
            .extensions()
            .get::<super::remote::Principal>()
            .filter(|p| !p.owner())
            .cloned();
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

fn request_fields<T: Message + Default + Serialize>(bytes: &[u8]) -> Result<Fields, Status> {
    let msg = T::decode(bytes).map_err(|e| Status::internal(e.to_string()))?;
    match serde_json::to_value(msg) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Ok(Fields::new()),
        Err(e) => Err(V2Error::grpc_status_from_code(
            Code::InvalidArgument,
            format!("invalid request fields: {e}"),
        )),
    }
}
fn response_message<T: Message + DeserializeOwned>(json: &[u8]) -> Result<Bytes, Status> {
    serde_json::from_slice::<T>(json)
        .map(|m| m.encode_to_vec().into())
        .map_err(|e| Status::internal(format!("decode response: {e}")))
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

fn status_from_error_body(body: &[u8]) -> Status {
    let v = serde_json::from_slice::<Value>(body).ok();
    let e = v.as_ref().and_then(|v| v.get("error"));
    let code = e
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .and_then(Code::from_wire)
        .unwrap_or(Code::Internal);
    let msg = e
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .map_or_else(|| String::from_utf8_lossy(body).into_owned(), str::to_owned);
    V2Error::grpc_status_from_code(code, msg)
}

#[derive(Clone, Debug, Default)]
struct Call {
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
            super::REMOVED_DIRECTORY_HEADER,
            "x-hya-remote-unlock",
        ] {
            if let Some(v) = md.get(name) {
                headers.insert(name, v.clone());
            }
        }
        Self {
            principal: ext.get::<super::remote::Principal>().cloned(),
            relay: Origin::of(ext) == Origin::Relay,
            peer: ext.get::<ConnectInfo<SocketAddr>>().map(|c| c.0),
            headers,
        }
    }
    fn apply(&self, req: &mut http::Request<Body>) {
        for (k, v) in &self.headers {
            req.headers_mut().insert(k, v.clone());
        }
        if let Some(p) = &self.principal {
            req.extensions_mut().insert(p.clone());
        }
        if self.relay {
            req.extensions_mut().insert(Origin::Relay);
        }
        if let Some(p) = self.peer {
            req.extensions_mut().insert(extra::GrpcPeer(p));
        }
    }
}

fn query_of(fields: &Fields) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (k, v) in fields {
        match v {
            Value::String(s) if !s.is_empty() => out.push((k.clone(), s.clone())),
            Value::Number(n) if n.as_u64() != Some(0) => out.push((k.clone(), n.to_string())),
            Value::Bool(true) => out.push((k.clone(), "true".into())),
            Value::Array(a) => out.extend(a.iter().filter_map(|x| {
                x.as_str()
                    .filter(|s| !s.is_empty())
                    .map(|s| (k.clone(), s.into()))
            })),
            Value::Object(m) => out.extend(
                query_of(m)
                    .into_iter()
                    .map(|(nk, nv)| (format!("{k}.{nk}"), nv)),
            ),
            _ => {}
        }
    }
    out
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
