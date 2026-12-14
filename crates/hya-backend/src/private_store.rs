//! Per-profile authenticated credential storage. Secret files are separate
//! from the session DB and its backups. Never follow a key-file symlink.
use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305,
    aead::{Aead, Payload},
};
use rand_core::{OsRng, TryRngCore};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

pub(crate) fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut b = [0; N];
    OsRng.try_fill_bytes(&mut b).map_err(io::Error::other)?;
    Ok(b)
}

fn checked(path: &Path) -> io::Result<fs::File> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = f.metadata()?;
    // SAFETY: geteuid has no preconditions.
    if !m.is_file()
        || m.nlink() != 1
        || m.uid() != unsafe { libc::geteuid() }
        || m.mode() & 0o077 != 0
        || m.len() > 16 * 1024 * 1024
    {
        return Err(io::Error::other(
            "unsafe remote credential file (expected private regular file)",
        ));
    }
    Ok(f)
}

pub(crate) struct Vault(PathBuf);
impl Vault {
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }
    fn cipher(&self, create: bool) -> io::Result<XChaCha20Poly1305> {
        let mut p = self.0.as_os_str().to_owned();
        p.push(".key");
        let path = PathBuf::from(p);
        if create && !path.try_exists()? {
            let mut key = tempfile::NamedTempFile::new_in(
                path.parent()
                    .ok_or_else(|| io::Error::other("missing key directory"))?,
            )?;
            key.write_all(&*Zeroizing::new(random::<32>()?))?;
            key.as_file().sync_all()?;
            if let Err(e) = key.persist_noclobber(&path)
                && e.error.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(e.error);
            }
        }
        let mut buf = Zeroizing::new([0u8; 32]);
        checked(&path)?.read_exact(&mut *buf)?;
        Ok(XChaCha20Poly1305::new((&*buf).into()))
    }
    pub fn load<T: DeserializeOwned>(&self) -> io::Result<Option<T>> {
        let mut f = match checked(&self.0) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut raw = vec![];
        f.read_to_end(&mut raw)?;
        let (nonce, ciphertext) = raw
            .split_first_chunk::<24>()
            .ok_or_else(|| io::Error::other("invalid credential store"))?;
        let bytes = Zeroizing::new(
            self.cipher(false)?
                .decrypt(
                    nonce.into(),
                    Payload {
                        msg: ciphertext,
                        aad: b"hya-remote/v2",
                    },
                )
                .map_err(|_| io::Error::other("credential authentication failed"))?,
        );
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| io::Error::other("invalid remote credential data"))
    }
    pub fn save<T: Serialize>(&self, data: &T) -> io::Result<()> {
        let dir = self
            .0
            .parent()
            .ok_or_else(|| io::Error::other("missing credential directory"))?;
        fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        let nonce = random::<24>()?;
        let plain = Zeroizing::new(serde_json::to_vec(data)?);
        let encrypted = self
            .cipher(true)?
            .encrypt(
                (&nonce).into(),
                Payload {
                    msg: &plain,
                    aad: b"hya-remote/v2",
                },
            )
            .map_err(|_| io::Error::other("credential encryption failed"))?;
        tmp.write_all(&nonce)?;
        tmp.write_all(&encrypted)?;
        tmp.as_file().sync_all()?;
        tmp.persist(&self.0).map_err(|e| e.error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    #[test]
    fn credential_files_require_private_unlinked_regular_files() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("vault");
        let vault = Vault::new(path.clone());
        let value = "test device material";
        vault.save(&value)?;
        let mut bytes = fs::read(&path)?;
        assert!(!bytes.windows(value.len()).any(|w| w == value.as_bytes()));
        assert_eq!(vault.load::<String>()?.as_deref(), Some(value));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        assert!(vault.load::<String>().is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let other = dir.path().join("secret");
        fs::hard_link(&path, &other)?;
        assert!(vault.load::<String>().is_err());
        fs::remove_file(&other)?;
        bytes[1] ^= 1;
        fs::write(&path, bytes)?;
        assert!(vault.load::<String>().is_err());
        fs::rename(&path, &other)?;
        symlink(other, path)?;
        assert!(vault.load::<String>().is_err());
        Ok(())
    }
}
