//! Local owner checks and delegated session access for HTTP, gRPC and event streams.
use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::ConnectInfo;
use axum::http::{Extensions, HeaderMap};
use hya_api::{error::Code, v2::remote_scope::Resource};

use crate::server::relay_host::remote::{Manager, Principal};
use crate::server::{Origin, ServerState};

use super::{V2Error, parse_project, parse_session};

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

pub(super) fn denied() -> V2Error {
    V2Error::new(Code::PermissionDenied, "remote access denied")
}
pub(super) fn failure(err: anyhow::Error) -> V2Error {
    V2Error::failed_precondition(err.to_string())
}
pub(super) fn manager(st: &ServerState) -> Result<Arc<Manager>, V2Error> {
    st.relay.remote().map_err(failure)
}
pub(super) fn missing() -> V2Error {
    V2Error::not_found("resource not found")
}

pub(super) enum Scope {
    Sessions(HashSet<String>),
    Project(String),
}
impl Scope {
    pub(super) async fn load(st: &ServerState, p: &Principal) -> Result<Self, V2Error> {
        if !p.valid() || p.owner() {
            return Err(denied());
        }
        let resource = p
            .grant()
            .scope
            .as_ref()
            .and_then(|s| s.resource.as_ref())
            .ok_or_else(denied)?;
        match resource {
            Resource::ProjectId(id) => Ok(Self::Project(id.clone())),
            Resource::SessionId(id) => {
                let mut ids: HashSet<_> = manager(st)?
                    .forks(p)
                    .await
                    .map_err(|_| denied())?
                    .into_iter()
                    .collect();
                ids.insert(id.clone());
                Ok(Self::Sessions(ids))
            }
        }
    }
    pub(super) async fn check(&self, st: &ServerState, id: &str) -> Result<(), V2Error> {
        let sid = parse_session(id).map_err(|_| missing())?;
        if sid.to_string() != id {
            return Err(missing());
        }
        match self {
            Self::Sessions(ids) => {
                if !ids.contains(id) {
                    return Err(missing());
                }
                st.require_session(sid).await.map_err(|_| missing())?;
            }
            Self::Project(project) => {
                let proj = st.require_proj_core(sid).await.map_err(|_| missing())?;
                if proj.session.project != Some(parse_project(project)?) {
                    return Err(missing());
                }
            }
        }
        Ok(())
    }
}
