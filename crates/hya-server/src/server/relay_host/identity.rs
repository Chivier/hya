//! Persistent and ephemeral identities used by relay rooms.
use crate::relay_net::{
    keys::{OpenToken, Psk, StaticKeypair},
    link::RoomId,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use ed25519_dalek::SigningKey;
use rand_core::{OsRng, TryRngCore as _};
use serde::{Deserialize, Serialize};
use std::{
    fs::OpenOptions,
    io::{ErrorKind, Read as _, Write as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

#[derive(Clone)]
pub(super) struct RelayIdentity {
    pub(super) signing: SigningKey,
    pub(super) noise: StaticKeypair,
    pub(super) psk: Psk,
}
#[derive(Serialize, Deserialize)]
struct IdentityFile {
    version: u32,
    ed25519: String,
    x25519: String,
    psk: String,
}

fn random32() -> Result<Zeroizing<[u8; 32]>, String> {
    let mut b = Zeroizing::new([0u8; 32]);
    OsRng
        .try_fill_bytes(b.as_mut())
        .map_err(|e| e.to_string())?;
    Ok(b)
}
impl RelayIdentity {
    pub(super) fn generate() -> Result<Self, String> {
        Ok(Self {
            signing: SigningKey::from_bytes(&*random32()?),
            noise: StaticKeypair::from_secret(*random32()?).map_err(|e| e.to_string())?,
            psk: Psk::from_bytes(*random32()?),
        })
    }
    pub(super) fn room_id(&self) -> RoomId {
        RoomId::from_ed25519(self.signing.verifying_key().as_bytes())
    }
    pub(super) fn open_token_hash(&self) -> [u8; 32] {
        OpenToken::derive(&self.psk, &self.room_id()).hash()
    }
    pub(super) fn rotated(&self) -> Result<Self, String> {
        Ok(Self {
            signing: self.signing.clone(),
            noise: self.noise.clone(),
            psk: Psk::from_bytes(*random32()?),
        })
    }
    pub(super) fn load_or_create(path: &Path) -> Result<Self, String> {
        if let Some(id) = Self::load(path)? {
            return Ok(id);
        }
        let id = Self::generate()?;
        id.save(path)?;
        Ok(id)
    }
    pub(super) fn load(path: &Path) -> Result<Option<Self>, String> {
        let p = path.display();
        let io_err = |e: std::io::Error| format!("{p}: {e}");
        let mut f = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
                return Err(format!("{p} is a symbolic link"));
            }
            Err(e) => return Err(io_err(e)),
        };
        let meta = f.metadata().map_err(io_err)?;
        // SAFETY: geteuid takes no arguments and cannot fail.
        let euid = unsafe { libc::geteuid() };
        if !meta.is_file() {
            return Err(format!("{p} is not a regular file"));
        }
        if meta.uid() != euid {
            return Err(format!(
                "{p} is owned by uid {}, not uid {euid}",
                meta.uid()
            ));
        }
        if meta.mode() & 0o077 != 0 {
            return Err(format!(
                "{p} is accessible by other users (run `chmod 600 {p}`)"
            ));
        }
        let mut text = Zeroizing::new(Vec::new());
        f.read_to_end(&mut text).map_err(io_err)?;
        let file: IdentityFile = serde_json::from_slice(&text)
            .map_err(|_| format!("{p} is not a relay identity file"))?;
        if file.version != 1 {
            return Err(format!("{p} has unsupported version {}", file.version));
        }
        let key = |field: &str, v: &str| -> Result<Zeroizing<[u8; 32]>, String> {
            let b = Zeroizing::new(B64.decode(v).map_err(|_| format!("{p}: bad `{field}`"))?);
            Ok(Zeroizing::new(
                b.as_slice()
                    .try_into()
                    .map_err(|_| format!("{p}: `{field}` not 32 bytes"))?,
            ))
        };
        Ok(Some(Self {
            signing: SigningKey::from_bytes(&*key("ed25519", &file.ed25519)?),
            noise: StaticKeypair::from_secret(*key("x25519", &file.x25519)?)
                .map_err(|e| e.to_string())?,
            psk: Psk::from_bytes(*key("psk", &file.psk)?),
        }))
    }
    pub(super) fn to_json(&self) -> Result<String, String> {
        let f = IdentityFile {
            version: 1,
            ed25519: B64.encode(self.signing.to_bytes()),
            x25519: B64.encode(self.noise.secret()),
            psk: B64.encode(self.psk.as_bytes()),
        };
        serde_json::to_string(&f).map_err(|e| e.to_string())
    }
    pub(super) fn from_json(text: &str) -> Result<Self, String> {
        let file: IdentityFile =
            serde_json::from_str(text).map_err(|_| "invalid relay identity JSON".to_owned())?;
        if file.version != 1 {
            return Err(format!(
                "unsupported relay identity version {}",
                file.version
            ));
        }
        let key = |field: &str, v: &str| -> Result<Zeroizing<[u8; 32]>, String> {
            let b = Zeroizing::new(B64.decode(v).map_err(|_| format!("bad `{field}`"))?);
            Ok(Zeroizing::new(
                b.as_slice()
                    .try_into()
                    .map_err(|_| format!("`{field}` not 32 bytes"))?,
            ))
        };
        Ok(Self {
            signing: SigningKey::from_bytes(&*key("ed25519", &file.ed25519)?),
            noise: StaticKeypair::from_secret(*key("x25519", &file.x25519)?)
                .map_err(|e| e.to_string())?,
            psk: Psk::from_bytes(*key("psk", &file.psk)?),
        })
    }
    pub(super) fn save(&self, path: &Path) -> Result<(), String> {
        let f = IdentityFile {
            version: 1,
            ed25519: B64.encode(self.signing.to_bytes()),
            x25519: B64.encode(self.noise.secret()),
            psk: B64.encode(self.psk.as_bytes()),
        };
        let body = Zeroizing::new(serde_json::to_vec(&f).map_err(|e| e.to_string())?);
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(format!(".{}.tmp", std::process::id()));
        let tmp = PathBuf::from(tmp);
        let _ = std::fs::remove_file(&tmp);
        (|| -> std::io::Result<()> {
            let mut out = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&tmp)?;
            out.write_all(&body)?;
            out.sync_all()?;
            std::fs::rename(&tmp, path)
        })()
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("{}: {e}", path.display())
        })
    }
}
