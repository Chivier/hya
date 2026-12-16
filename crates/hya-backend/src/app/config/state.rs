//! State directories and database selection for configured profiles.

use std::path::PathBuf;

use anyhow::{Context as _, Result};

pub(crate) fn state_dir_path() -> PathBuf {
    crate::version::paths::state_dir().unwrap_or_else(|| PathBuf::from(".local/state/hya"))
}

/// Creates `dir` owner-only and narrows existing directories owned by this user.
/// State directories hold session databases, logs and unauthenticated server URLs.
fn create_private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let metadata = std::fs::metadata(dir)?;
    // SAFETY: geteuid only reads process attributes.
    if metadata.mode() & 0o077 != 0 && metadata.uid() == unsafe { libc::geteuid() } {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// `default` keeps its state in the state directory itself; other profiles in `profiles/<name>`.
pub(crate) fn profile_state_dir(state: &std::path::Path, profile: &str) -> PathBuf {
    if profile == "default" {
        state.to_path_buf()
    } else {
        state.join("profiles").join(profile)
    }
}

/// `default` and every `profiles/*.toml` profile with its default database path. Creates nothing.
pub(crate) fn profile_dbs() -> Result<Vec<(String, String)>> {
    let state = crate::version::paths::state_dir().context("resolve the hya state directory")?;
    let names = super::profile_names(&super::active_config_path())?;
    Ok(std::iter::once("default".to_owned())
        .chain(names.into_iter().filter(|n| n != "default"))
        .map(|n| {
            let db = profile_state_dir(&state, &n).join("sessions.db");
            (n, db.to_string_lossy().into_owned())
        })
        .collect())
}

/// The active profile's state directory, created on demand.
pub(crate) fn active_state_dir() -> Result<PathBuf> {
    let state = state_dir_path();
    let _ = create_private_dir(&state);
    let dir = profile_state_dir(&state, &super::state_profile()?);
    create_private_dir(&dir).with_context(|| format!("create {}", dir.display()))?;
    Ok(dir)
}

/// `--db`, else the active profile's `sessions.db`; its server sidecars sit beside it.
pub(crate) fn resolve_default_db(cli_db: Option<&str>) -> Result<String> {
    match cli_db {
        Some(db) => Ok(db.to_owned()),
        None => Ok(active_state_dir()?
            .join("sessions.db")
            .to_string_lossy()
            .into_owned()),
    }
}

pub(crate) fn absolute_db(db: String) -> String {
    if db.is_empty() || db == ":memory:" || db.starts_with("file:") || db.starts_with("sqlite:") {
        return db;
    }
    std::path::absolute(&db).map_or(db, |p| p.to_string_lossy().into_owned())
}
