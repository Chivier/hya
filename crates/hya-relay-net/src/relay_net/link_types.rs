//! Shared room identity and validation types used by token derivation and link parsing.
use std::{fmt, str::FromStr};

use sha2::{Digest, Sha256};

pub const ROOM_ID_LEN: usize = 26;
const BASE32: &[u8] = b"abcdefghijklmnopqrstuvwxyz234567";

err_enum!(#[derive(Clone, PartialEq, Eq)] LinkError {
    UnknownScheme(String) => "unknown relay scheme {0:?}",
    InvalidHost(String) => "invalid relay host {0:?}",
    InvalidPort(String) => "invalid relay port {0:?}",
    InvalidPath(String) => "invalid relay path {0:?}",
    MissingRoom => "relay link has no room id",
    InvalidRoomId(String) => "invalid relay room id {0:?}",
    UnknownTransport(String) => "unknown relay transport {0:?} (expected auto, grpc, or ws)",
    InvalidQuery(String) => "invalid relay link query: {0}",
    MissingFragment => "relay link has no key fragment",
    InvalidFragment => "relay link key fragment must be <server key>.<psk>",
    InvalidBase64 { field: KeyField } => "relay link {field} is not unpadded base64url",
    InvalidKeyLength { field: KeyField, len: usize } => "relay link {field} must be 32 bytes, got {len}",
});

str_enum!(KeyField { ServerKey => "server key", Psk => "psk" });
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RoomId(String);
impl RoomId {
    pub fn from_ed25519(pubkey: &[u8; 32]) -> Self {
        let mut s = data_encoding::BASE32_NOPAD.encode(&Sha256::digest(pubkey));
        s.make_ascii_lowercase();
        s.truncate(ROOM_ID_LEN);
        Self(s)
    }
    pub fn parse(t: &str) -> Result<Self, LinkError> {
        let ok = t.len() == ROOM_ID_LEN && t.bytes().all(|b| BASE32.contains(&b));
        ok.then(|| Self(t.into()))
            .ok_or_else(|| LinkError::InvalidRoomId(t.into()))
    }
    getters!(self; as_str -> &str : &self.0);
}
impl fmt::Display for RoomId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl FromStr for RoomId {
    type Err = LinkError;
    fn from_str(t: &str) -> Result<Self, Self::Err> {
        Self::parse(t)
    }
}
