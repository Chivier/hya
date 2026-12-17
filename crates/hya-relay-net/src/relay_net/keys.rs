//! Tunnel key material: Noise static X25519 keypair, PSK, and HMAC open tokens.

use std::fmt;

use hmac::{Hmac, Mac};
use rand_core::{OsRng, RngCore, TryRngCore};
use sha2::{Digest, Sha256};
use snow::{
    params::DHChoice,
    resolvers::{CryptoResolver, DefaultResolver},
};
use zeroize::{Zeroize, Zeroizing};

use super::link_types::RoomId;

pub const KEY_LEN: usize = 32;
pub const OPEN_TOKEN_CONTEXT: &[u8] = b"hya.relay.v1/open\0";

pub(crate) fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    OsRng.unwrap_err().fill_bytes(&mut b);
    b
}
fn try_random_key() -> Result<Zeroizing<[u8; KEY_LEN]>, KeyError> {
    let mut b = Zeroizing::new([0u8; KEY_LEN]);
    OsRng
        .try_fill_bytes(b.as_mut())
        .map_err(|e| KeyError::Random(e.to_string()))?;
    Ok(b)
}

err_enum!(#[derive(Clone, PartialEq, Eq)] KeyError {
    Random(String) => "system random source failed: {0}",
    Unavailable => "x25519 is unavailable in this build",
});

#[derive(Clone)]
pub struct StaticKeypair {
    secret: Zeroizing<[u8; KEY_LEN]>,
    public: [u8; KEY_LEN],
}
impl StaticKeypair {
    pub fn generate() -> Result<Self, KeyError> {
        Self::from_secret(*try_random_key()?)
    }
    pub fn from_secret(mut secret: [u8; KEY_LEN]) -> Result<Self, KeyError> {
        let mut dh = DefaultResolver
            .resolve_dh(&DHChoice::Curve25519)
            .ok_or(KeyError::Unavailable)?;
        dh.set(&secret);
        let Ok(public): Result<[u8; KEY_LEN], _> = dh.pubkey().try_into() else {
            secret.zeroize();
            return Err(KeyError::Unavailable);
        };
        let pair = Self {
            secret: Zeroizing::new(secret),
            public,
        };
        secret.zeroize();
        Ok(pair)
    }
    getters!(self; secret -> &[u8; KEY_LEN] : &self.secret, public -> &[u8; KEY_LEN] : &self.public);
}
impl fmt::Debug for StaticKeypair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StaticKeypair")
            .field("secret", &"<redacted>")
            .field("public", &self.public)
            .finish()
    }
}

macro_rules! secret_bytes {
    ($name:ident, $redacted:literal) => {
        #[derive(Clone)]
        pub struct $name(Zeroizing<[u8; KEY_LEN]>);
        impl $name {
            pub fn as_bytes(&self) -> &[u8; KEY_LEN] {
                &self.0
            }
        }
        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str($redacted)
            }
        }
    };
}
secret_bytes!(Psk, "Psk(<redacted>)");
secret_bytes!(OpenToken, "OpenToken(<redacted>)");

impl Psk {
    pub fn generate() -> Result<Self, KeyError> {
        Ok(Self(try_random_key()?))
    }
    pub fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self(Zeroizing::new(bytes))
    }
    pub(crate) fn from_zeroizing(bytes: Zeroizing<[u8; KEY_LEN]>) -> Self {
        Self(bytes)
    }
    pub(crate) fn zeroizing(&self) -> &Zeroizing<[u8; KEY_LEN]> {
        &self.0
    }
}
impl OpenToken {
    pub fn derive(psk: &Psk, room: &RoomId) -> Self {
        let mut tok = Zeroizing::new([0u8; KEY_LEN]);
        if let Ok(mut mac) = <Hmac<Sha256> as Mac>::new_from_slice(psk.as_bytes()) {
            mac.update(OPEN_TOKEN_CONTEXT);
            mac.update(room.as_str().as_bytes());
            tok.copy_from_slice(&mac.finalize().into_bytes());
        }
        Self(tok)
    }
    pub fn hash(&self) -> [u8; KEY_LEN] {
        open_token_hash(self.as_bytes())
    }
}
pub fn open_token_hash(token: &[u8]) -> [u8; KEY_LEN] {
    Sha256::digest(token).into()
}
