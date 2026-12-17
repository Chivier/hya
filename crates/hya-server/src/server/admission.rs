//! Apply the same host checks before dispatching HTTP requests and gRPC streams.
use super::{authority::HostPolicy, error::ApiError};
use axum::extract::ConnectInfo;
use axum::http::{Extensions, HeaderMap, HeaderValue, Uri, header};
use hya_api::error::Code;
use std::{
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Local,
    Relay,
}
impl Origin {
    #[must_use]
    pub(crate) fn of(ext: &Extensions) -> Self {
        ext.get::<Self>().copied().unwrap_or(Self::Local)
    }
}

fn is_browser(h: &HeaderMap, relay: bool) -> bool {
    // Browsers send Sec-Fetch-Site with Sec-Fetch-Mode. Node fetch sends mode alone.
    h.contains_key(header::ORIGIN)
        || h.contains_key("sec-fetch-site")
        || (relay && (h.contains_key("sec-fetch-mode") || h.contains_key("sec-fetch-dest")))
}

fn check_host(
    policy: &HostPolicy,
    h: &HeaderMap,
    uri: &Uri,
    ext: &Extensions,
    grpc: bool,
) -> Result<Option<String>, String> {
    let relay = Origin::of(ext) == Origin::Relay;
    if relay && !cfg!(feature = "relay") {
        return Err("relay transport is disabled".into());
    }
    // No browser may drive the daemon (no CORS, no token): any web page can reach loopback.
    if !grpc && is_browser(h, relay) {
        return Err("request refused: browser requests are not accepted".into());
    }
    let mut names = h
        .get_all(header::HOST)
        .iter()
        .map(|v| v.to_str().map(str::to_owned))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "request refused: the Host header is not valid text".to_owned())?;
    if let Some(a) = uri.authority() {
        names.push(a.as_str().to_owned());
    }
    if names.is_empty() {
        return if grpc {
            Err("request refused: it names no :authority / Host".into())
        } else if relay || ext.get::<ConnectInfo<SocketAddr>>().is_some() {
            Err("request refused: it names no Host".into())
        } else {
            Ok(None)
        };
    }
    // Reject browser metadata before dispatching any gRPC handler, including streams.
    if grpc && is_browser(h, relay) {
        return Err(if relay {
            "browser requests are not accepted over the relay".into()
        } else {
            "request refused: browser requests are not accepted".into()
        });
    }
    if let Some(bad) = names.iter().find(|n| !policy.allows(n)) {
        let shown: String = bad.chars().filter(|c| !c.is_control()).take(64).collect();
        let (lbl, tail) = if grpc {
            (":authority", "")
        } else {
            ("Host", " for this server")
        };
        return Err(format!(
            "request refused: {lbl} {shown:?} is not an allowed name{tail} (allowed: {}); start with --allow-host <name>",
            policy.describe()
        ));
    }
    Ok(names.into_iter().next())
}

pub(crate) fn admit(
    policy: &HostPolicy,
    h: &HeaderMap,
    uri: &Uri,
    ext: &Extensions,
) -> Result<(), ApiError> {
    check_host(policy, h, uri, ext, false)
        .map(|_| ())
        .map_err(|m| ApiError::new(Code::PermissionDenied, m))
}
pub(crate) fn percent_encode(text: &str, keep: impl Fn(u8) -> bool) -> String {
    text.bytes()
        .map(|b| {
            if keep(b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

pub(crate) const REMOVED_DIRECTORY_HEADER: &str = "x-hya-directory";
pub(crate) const REMOVED_DIRECTORY_HEADER_MESSAGE: &str =
    "the x-hya-directory header is no longer supported; set the request's directory field";

pub(crate) fn removed_directory_header(headers: &HeaderMap) -> Result<(), ApiError> {
    if headers.contains_key(REMOVED_DIRECTORY_HEADER) {
        return Err(ApiError::invalid_argument(REMOVED_DIRECTORY_HEADER_MESSAGE));
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub(super) struct GrpcHostGuard<S> {
    pub(super) inner: S,
    pub(super) policy: Arc<HostPolicy>,
}
#[derive(Clone, Debug)]
pub(crate) struct GrpcAuthority(pub(crate) HeaderValue);

impl<S, B, RB> tower::Service<axum::http::Request<B>> for GrpcHostGuard<S>
where
    S: tower::Service<axum::http::Request<B>, Response = axum::http::Response<RB>>,
    S::Future: Send + 'static,
    S::Error: Send + 'static,
    RB: Default + Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }
    fn call(&mut self, mut req: axum::http::Request<B>) -> Self::Future {
        let res = check_host(
            &self.policy,
            req.headers(),
            req.uri(),
            req.extensions(),
            true,
        )
        .map_err(|m| ApiError::new(Code::PermissionDenied, m))
        .and_then(|first| removed_directory_header(req.headers()).map(|()| first));
        match res {
            Err(err) => Box::pin(async move { Ok(err.grpc_status().into_http()) }),
            Ok(first) => {
                if let Some(v) = first.and_then(|n| HeaderValue::from_str(&n).ok()) {
                    req.extensions_mut().insert(GrpcAuthority(v));
                }
                Box::pin(self.inner.call(req))
            }
        }
    }
}
