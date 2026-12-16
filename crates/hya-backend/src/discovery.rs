//! Inspect the database lock and probe the recorded server without starting one.

use std::fs::OpenOptions;
use std::io::Read as _;
use std::time::Duration;

use hya_daemon::discovery::{Discovery, read_discovery};
use serde_json::Value;

use crate::store::DatabasePaths;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Busy {
    pub(crate) db: String,
    pub(crate) paths: DatabasePaths,
    pub(crate) holder_pid: Option<u32>,
    pub(crate) discovery: Option<Discovery>,
}

pub(crate) fn holder(db: &str) -> std::io::Result<Option<Busy>> {
    use std::fs::TryLockError;
    let Some(paths) = crate::store::database_paths(db)? else {
        return Ok(None);
    };
    let mut opts = OpenOptions::new();
    opts.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = match opts.open(&paths.lock) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let locked = |f: &std::fs::File| match f.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e),
    };
    if !locked(&file)? {
        return Ok(None);
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    let holder_pid = text.trim().parse().ok().filter(|p| *p > 0);
    let discovery = read_discovery(&paths.discovery).filter(|d| Some(d.pid) == holder_pid);
    if !locked(&file)? {
        return Ok(None);
    }
    Ok(Some(Busy {
        db: db.into(),
        paths,
        holder_pid,
        discovery,
    }))
}

pub(crate) async fn probe(url: &str, timeout: Duration) -> bool {
    if !url.starts_with("http://") {
        return false;
    }
    let Ok(c) = reqwest::Client::builder()
        .no_proxy()
        .timeout(timeout)
        .build()
    else {
        return false;
    };
    let Ok(r) = c
        .get(format!("{}/v2/health", url.trim_end_matches('/')))
        .send()
        .await
    else {
        return false;
    };
    r.status() == 200 && r.json::<Value>().await.is_ok_and(|v| v["ok"] == true)
}

pub(crate) async fn running(db: &str) -> Option<Discovery> {
    let f = holder(db).ok()??.discovery?;
    probe(&f.url, Duration::from_secs(2)).await.then_some(f)
}
