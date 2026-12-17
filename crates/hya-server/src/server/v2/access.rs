//! Local owner checks for HTTP and gRPC, including hosts without a relay.
use std::net::SocketAddr;

use axum::extract::ConnectInfo;
use axum::http::{Extensions, HeaderMap};
use hya_api::error::Code;

use crate::server::Origin;

use super::V2Error;

#[derive(Clone, Copy, Debug)]
pub(crate) struct GrpcPeer(pub(crate) SocketAddr);
pub(super) fn check_loopback(
    relay: bool,
    peer: Option<SocketAddr>,
    headers: Option<&HeaderMap>,
) -> Result<(), &'static str> {
    if relay {
        Err("relay control is loopback-only: refused for relay request")
    } else if peer.is_none() {
        Err("relay control is loopback-only: unknown client address")
    } else if !peer.is_some_and(|p| p.ip().is_loopback()) {
        Err("relay control is loopback-only: non-loopback client")
    } else if headers.is_some_and(|h| h.contains_key("origin") || h.contains_key("sec-fetch-site"))
    {
        Err("relay control is refused for browser requests")
    } else {
        Ok(())
    }
}
pub(super) fn require_local_owner(ext: &Extensions, h: &HeaderMap) -> Result<(), V2Error> {
    let peer = ext
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0)
        .or_else(|| ext.get::<GrpcPeer>().map(|p| p.0));
    check_loopback(Origin::of(ext) == Origin::Relay, peer, Some(h))
        .map_err(|m| V2Error::new(Code::PermissionDenied, m))
}
