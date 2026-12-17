//! Shared database identity for local writers, discovery and upgrade clients.

use std::fs;
use std::path::{Component, Path, PathBuf};

/// Validate only the lexical database argument form (`""`, `":memory:"`, or a
/// plain filesystem path) without performing any filesystem syscalls.
///
/// # Errors
/// Returns [`std::io::ErrorKind::InvalidInput`] for `file:` or `sqlite:` URIs.
pub fn validate_database_arg(db: &str) -> std::io::Result<()> {
    if db.starts_with("file:") || db.starts_with("sqlite:") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "database URIs are not supported; use a plain filesystem path or :memory:",
        ));
    }
    Ok(())
}

/// Canonical database identity and its adjacent ownership/discovery files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatabasePaths {
    /// SQLite file, resolving symlinks even when their target does not exist yet.
    pub database: PathBuf,
    /// Sole exclusive runtime-owner lock; its content is the owner's PID.
    pub lock: PathBuf,
    /// Published daemon URL and PID.
    pub discovery: PathBuf,
    /// Detached daemon output.
    pub log: PathBuf,
    /// Stop/restart notice addressed to the current owner.
    pub stop: PathBuf,
    /// Persistent relay identity.
    pub relay_identity: PathBuf,
    /// Private Unix control socket for live Tier 2 upgrade handoff.
    pub control_socket: PathBuf,
}

/// Resolve a plain database filename and all sidecars using one identity.
/// Only `""` and `":memory:"` select memory. All database URIs are rejected:
/// runtime writers must use a plain path with a canonical lock identity.
/// Canonical filesystem paths for `db`, or `None` for in-memory spellings
/// (`""` and `":memory:"`).
pub fn database_paths(db: &str) -> std::io::Result<Option<DatabasePaths>> {
    validate_database_arg(db)?;
    if db.is_empty() || db == ":memory:" {
        return Ok(None);
    }
    let database = resolve_database_path(Path::new(db), &mut 40)?;
    let with = |suffix: &str| {
        let mut path = database.as_os_str().to_owned();
        path.push(suffix);
        PathBuf::from(path)
    };
    Ok(Some(DatabasePaths {
        lock: with(".runtime-owner.lock"),
        discovery: with(".server.json"),
        log: with(".server.log"),
        stop: with(".server.stop"),
        relay_identity: with(".relay-identity.json"),
        control_socket: control_socket_path(&database, with(".server.ctl.sock")),
        database,
    }))
}

/// Keep the original cutoff for database-adjacent sockets so newer clients
/// resolve the same address as an already running daemon.
fn control_socket_path(database: &Path, beside_db: PathBuf) -> PathBuf {
    use sha2::{Digest as _, Sha256};

    const MAX_BASE_BYTES: usize = 84;
    if beside_db.as_os_str().len() <= MAX_BASE_BYTES {
        return beside_db;
    }
    #[cfg(unix)]
    let uid = {
        // SAFETY: geteuid has no side effects and never fails.
        unsafe { libc::geteuid() }
    };
    #[cfg(not(unix))]
    let uid = 0u32;

    let runtime_root = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.as_os_str().len() <= 40)
        .unwrap_or_else(std::env::temp_dir);
    let mut hasher = Sha256::new();
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        hasher.update(database.as_os_str().as_bytes());
    }
    #[cfg(not(unix))]
    {
        hasher.update(database.to_string_lossy().as_bytes());
    }
    let digest = hex::encode(hasher.finalize());
    let relative = PathBuf::from(format!("hya-ctl-{uid}")).join(format!("{}.sock", &digest[..16]));
    let socket = runtime_root.join(&relative);
    // TMPDIR itself may be too long. Existing hashed addresses can exceed
    // the conservative cutoff above, so check the platform's actual limit.
    #[cfg(unix)]
    if std::os::unix::net::SocketAddr::from_pathname(&socket).is_err() {
        return Path::new("/tmp").join(relative);
    }
    socket
}

fn resolve_database_path(path: &Path, links_left: &mut usize) -> std::io::Result<PathBuf> {
    let mut resolved = if path.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir()?
    };
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::RootDir | Component::Prefix(_) => resolved.push(component.as_os_str()),
            Component::Normal(name) => {
                resolved.push(name);
                match fs::symlink_metadata(&resolved) {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        if *links_left == 0 {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                "too many database symlinks",
                            ));
                        }
                        *links_left -= 1;
                        let target = fs::read_link(&resolved)?;
                        resolved.pop();
                        resolved = resolve_database_path(&resolved.join(target), links_left)?;
                    }
                    Ok(_) => resolved = fs::canonicalize(&resolved)?,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
        }
    }
    Ok(resolved)
}
