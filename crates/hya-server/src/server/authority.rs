//! Host names accepted by the listener and by the CLI's --allow-host option.
//! This parser has no dependency on either the HTTP stack or a live server.
use std::collections::BTreeSet;

const LOOPBACK: [&str; 3] = ["localhost", "127.0.0.1", "[::1]"];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostPolicy {
    extra: BTreeSet<String>,
}
impl HostPolicy {
    #[must_use]
    pub fn loopback() -> Self {
        Self::default()
    }
    pub fn with_hosts<I: IntoIterator<Item = S>, S: AsRef<str>>(names: I) -> Result<Self, String> {
        let mut extra = BTreeSet::new();
        for name in names {
            let n = normalize_host(name.as_ref())?;
            if !LOOPBACK.contains(&n.as_str()) {
                extra.insert(n);
            }
        }
        Ok(Self { extra })
    }
    pub fn extra_hosts(&self) -> Vec<String> {
        self.extra.iter().cloned().collect()
    }
    pub(crate) fn allows(&self, auth: &str) -> bool {
        authority_host(auth)
            .is_some_and(|h| LOOPBACK.contains(&h.as_str()) || self.extra.contains(&h))
    }
    pub(super) fn describe(&self) -> String {
        LOOPBACK
            .into_iter()
            .chain(self.extra.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn normalize_host(name: &str) -> Result<String, String> {
    let t = name.trim();
    let bad = || format!("--allow-host {t:?}: expected a host name or IP address without a port");
    let bare = t
        .strip_prefix('[')
        .and_then(|r| r.strip_suffix(']'))
        .unwrap_or(t);
    if bare.is_empty() {
        return Err(bad());
    }
    if let Ok(v6) = bare.parse::<std::net::Ipv6Addr>() {
        return Ok(format!("[{v6}]"));
    }
    let low = bare.trim_end_matches('.').to_ascii_lowercase();
    let ok = !low.is_empty()
        && low.len() <= 253
        && low
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'));
    if ok { Ok(low) } else { Err(bad()) }
}

fn authority_host(auth: &str) -> Option<String> {
    let a = auth.trim();
    if a.contains('@') {
        return None;
    }
    let (host, port) = if let Some(r) = a.strip_prefix('[') {
        let (inside, after) = r.split_once(']')?;
        (
            format!("[{inside}]"),
            if after.is_empty() {
                None
            } else {
                Some(after.strip_prefix(':')?)
            },
        )
    } else {
        match a.rsplit_once(':') {
            Some((h, p)) => (h.to_owned(), Some(p)),
            None => (a.to_owned(), None),
        }
    };
    if port.is_some_and(|p| p.is_empty() || p.parse::<u16>().is_err()) {
        return None;
    }
    normalize_host(&host).ok()
}
