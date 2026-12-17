use hya_relay_host::profiles::Vault;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::{fs, io};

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
