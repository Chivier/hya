//! Relay links (`hya[+insecure]://host[:port][/prefix]/room[?t=...]#[key].[psk]`) and room ids.

use std::{fmt, str::FromStr};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use zeroize::Zeroizing;

use crate::relay_net::keys::{OpenToken, Psk};
use LinkError as E;

pub use super::link_types::{KeyField, LinkError, ROOM_ID_LEN, RoomId};
pub const DEFAULT_SECURE_PORT: u16 = 443;
pub const DEFAULT_INSECURE_PORT: u16 = 80;

str_enum!(#[derive(Default)] Transport { #[default] Auto => "auto", Grpc => "grpc", Ws => "ws" });
str_enum!(WsRoute { Host => "host", Accept => "accept", Open => "open" });

impl FromStr for Transport {
    type Err = LinkError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "auto" => Ok(Self::Auto),
            "grpc" => Ok(Self::Grpc),
            "ws" => Ok(Self::Ws),
            o => Err(E::UnknownTransport(o.into())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RelayAddress {
    secure: bool,
    host: String,
    port: u16,
    prefix: String,
}
impl RelayAddress {
    pub fn new(
        secure: bool,
        host: &str,
        port: Option<u16>,
        prefix: &str,
    ) -> Result<Self, LinkError> {
        let port = match port {
            Some(0) => return Err(E::InvalidPort("0".into())),
            Some(p) => p,
            None => def_port(secure),
        };
        let (host, prefix) = (
            parse_host(host)?,
            parse_prefix(prefix.strip_suffix('/').unwrap_or(prefix))?,
        );
        Ok(Self {
            secure,
            host,
            port,
            prefix,
        })
    }
    pub fn parse_proxy_url(url: &str) -> Result<Self, LinkError> {
        let (s, h, p, path) = split_url(url, "https", "http", true)?;
        Self::new(s, h, p, path)
    }
    getters!(
        self;
        is_secure -> bool : self.secure,
        host -> &str : &self.host,
        port -> u16 : self.port,
        prefix -> &str : &self.prefix,
        authority -> String : if self.port == def_port(self.secure) { self.host.clone() } else { format!("{}:{}", self.host, self.port) },
        origin -> String : format!("{}://{}", if self.secure { "https" } else { "http" }, self.authority()),
        base_url -> String : format!("{}{}", self.origin(), self.prefix),
    );
    pub fn ws_url(&self, r: WsRoute) -> String {
        let s = if self.secure { "wss" } else { "ws" };
        format!(
            "{s}://{}{}/hya.relay.v1/ws/{}",
            self.authority(),
            self.prefix,
            r.as_str()
        )
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct RelayLink {
    address: RelayAddress,
    room_id: RoomId,
    transport: Transport,
    server_key: [u8; 32],
    psk: Zeroizing<[u8; 32]>,
}
impl RelayLink {
    pub fn new(
        address: RelayAddress,
        room_id: RoomId,
        transport: Transport,
        server_key: [u8; 32],
        psk: [u8; 32],
    ) -> Self {
        Self {
            address,
            room_id,
            transport,
            server_key,
            psk: Zeroizing::new(psk),
        }
    }
    pub fn from_keys(
        address: RelayAddress,
        room_id: RoomId,
        transport: Transport,
        server_key: [u8; 32],
        psk: &Psk,
    ) -> Self {
        Self {
            address,
            room_id,
            transport,
            server_key,
            psk: psk.zeroizing().clone(),
        }
    }
    pub fn with_transport(&self, transport: Transport) -> Self {
        Self {
            transport,
            ..self.clone()
        }
    }
    pub fn parse(text: &str) -> Result<Self, LinkError> {
        let (before, frag) = text
            .split_once('#')
            .map_or((text, None), |(b, f)| (b, Some(f)));
        let (address, room_id, transport) = parse_public_part(before)?;
        let frag = frag.filter(|f| !f.is_empty()).ok_or(E::MissingFragment)?;
        let (k, ps) = frag
            .split_once('.')
            .filter(|(_, r)| !r.contains('.'))
            .ok_or(E::InvalidFragment)?;
        let (server_key, psk) = (
            *decode_key(k, KeyField::ServerKey)?,
            decode_key(ps, KeyField::Psk)?,
        );
        Ok(Self {
            address,
            room_id,
            transport,
            server_key,
            psk,
        })
    }
    pub fn parse_public(text: &str) -> Result<(RelayAddress, RoomId, Transport), LinkError> {
        parse_public_part(text.split_once('#').map_or(text, |(b, _)| b))
    }
    getters!(
        self;
        address -> &RelayAddress : &self.address,
        room_id -> &RoomId : &self.room_id,
        transport -> Transport : self.transport,
        server_key -> &[u8; 32] : &self.server_key,
        psk -> &[u8; 32] : &self.psk,
        psk_key -> Psk : Psk::from_zeroizing(self.psk.clone()),
        open_token -> OpenToken : OpenToken::derive(&self.psk_key(), &self.room_id),
    );
    pub fn to_secret_string(&self) -> String {
        let q = if self.transport == Transport::Auto {
            String::new()
        } else {
            format!("?t={}", self.transport)
        };
        let (k, p) = (
            URL_SAFE_NO_PAD.encode(self.server_key),
            URL_SAFE_NO_PAD.encode(&self.psk[..]),
        );
        format!("{}{q}#{k}.{p}", self.redacted())
    }
    pub fn redacted(&self) -> String {
        let s = if self.address.secure {
            "hya"
        } else {
            "hya+insecure"
        };
        format!(
            "{s}://{}{}/{}",
            self.address.authority(),
            self.address.prefix,
            self.room_id
        )
    }
}
impl FromStr for RelayLink {
    type Err = LinkError;
    fn from_str(t: &str) -> Result<Self, Self::Err> {
        Self::parse(t)
    }
}
impl fmt::Display for RelayLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.redacted())
    }
}
impl fmt::Debug for RelayLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayLink")
            .field("address", &self.address)
            .field("room_id", &self.room_id)
            .field("transport", &self.transport)
            .field("server_key", &"<redacted>")
            .field("psk", &"<redacted>")
            .finish()
    }
}

pub fn redact_input(t: &str) -> String {
    t.split_once('#')
        .map_or_else(|| t.into(), |(b, _)| format!("{b}#<redacted>"))
}
fn def_port(secure: bool) -> u16 {
    if secure {
        DEFAULT_SECURE_PORT
    } else {
        DEFAULT_INSECURE_PORT
    }
}
fn split_url<'a>(
    text: &'a str,
    sec: &str,
    insec: &str,
    reject_qf: bool,
) -> Result<(bool, &'a str, Option<u16>, &'a str), LinkError> {
    let (scheme, rest) = text
        .split_once("://")
        .ok_or_else(|| E::UnknownScheme(text.split_once(':').map_or("", |(s, _)| s).into()))?;
    let secure = if scheme == sec {
        true
    } else if scheme == insec {
        false
    } else {
        return Err(E::UnknownScheme(scheme.into()));
    };
    if reject_qf && rest.contains(['?', '#']) {
        return Err(E::InvalidPath(redact_input(rest)));
    }
    let (auth, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let (host, port_s) = if auth.starts_with('[') {
        let end = auth
            .find(']')
            .ok_or_else(|| E::InvalidHost(redact_input(auth)))?;
        let (h, r) = auth.split_at(end + 1);
        match r {
            "" => (h, None),
            r if r.starts_with(':') => (h, Some(&r[1..])),
            _ => return Err(E::InvalidHost(redact_input(auth))),
        }
    } else {
        auth.split_once(':')
            .map_or((auth, None), |(h, p)| (h, Some(p)))
    };
    let port = match port_s {
        None => None,
        Some(t) if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) => match t.parse::<u16>()
        {
            Ok(p) if p != 0 => Some(p),
            _ => return Err(E::InvalidPort(redact_input(t))),
        },
        Some(t) => return Err(E::InvalidPort(redact_input(t))),
    };
    Ok((secure, host, port, path))
}
fn parse_public_part(text: &str) -> Result<(RelayAddress, RoomId, Transport), LinkError> {
    let (path_part, query) = text.split_once('?').unwrap_or((text, ""));
    let (secure, host, port, path) = split_url(path_part, "hya", "hya+insecure", false)?;
    let (host, path) = (parse_host(host)?, path.strip_prefix('/').unwrap_or(path));
    if path.is_empty() {
        return Err(E::MissingRoom);
    }
    let (prefix, room) = path.rsplit_once('/').unwrap_or(("", path));
    if room.is_empty() {
        return Err(E::InvalidPath(path.into()));
    }
    let mut transport = None;
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        if let ("t", val) = pair.split_once('=').unwrap_or((pair, "")) {
            if transport.is_some() {
                return Err(E::InvalidQuery("t given more than once".into()));
            }
            transport = Some(val.parse()?);
        }
    }
    let addr = RelayAddress {
        secure,
        host,
        port: port.unwrap_or(def_port(secure)),
        prefix: parse_prefix(prefix)?,
    };
    Ok((addr, RoomId::parse(room)?, transport.unwrap_or_default()))
}
fn parse_host(host: &str) -> Result<String, LinkError> {
    let ok = if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        !inner.is_empty()
            && inner.contains(':')
            && inner
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || matches!(b, b':' | b'.'))
    } else {
        !host.is_empty()
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
    };
    ok.then(|| host.to_ascii_lowercase())
        .ok_or_else(|| E::InvalidHost(redact_input(host)))
}
pub(crate) fn parse_prefix(prefix: &str) -> Result<String, LinkError> {
    let trimmed = prefix.strip_prefix('/').unwrap_or(prefix);
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let mut out = String::with_capacity(trimmed.len() + 1);
    for seg in trimmed.split('/') {
        let ok = !seg.is_empty()
            && seg != "."
            && seg != ".."
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'));
        if !ok {
            return Err(E::InvalidPath(redact_input(prefix)));
        }
        out.push('/');
        out.push_str(seg);
    }
    Ok(out)
}
fn decode_key(text: &str, field: KeyField) -> Result<Zeroizing<[u8; 32]>, LinkError> {
    let b = Zeroizing::new(
        URL_SAFE_NO_PAD
            .decode(text)
            .map_err(|_| E::InvalidBase64 { field })?,
    );
    let Ok(arr): Result<[u8; 32], _> = b.as_slice().try_into() else {
        return Err(E::InvalidKeyLength {
            field,
            len: b.len(),
        });
    };
    Ok(Zeroizing::new(arr))
}
