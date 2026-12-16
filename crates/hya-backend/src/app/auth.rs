//! Provider credentials and signed-out registrations in the Hya data directory.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs;
use std::io::{self, ErrorKind as EK};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use arc_swap::{ArcSwap, ArcSwapOption};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::app::files::{lock_for, stage_replace};
use crate::provider::OAuthError;
pub(crate) use crate::provider::{OAuthCredential, merge_account_headers};

pub(crate) mod refresh;

pub(crate) const MISSING_DATA_DIR: &str =
    "no Hya data directory (set HYA_HOME, XDG_DATA_HOME, or HOME)";

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct SignedOutCredential(String);

#[derive(Clone, PartialEq, Eq)]
pub enum AuthCredential {
    Api { token: String },
    OAuth(OAuthCredential),
    SignedOut(SignedOutAccount),
}
use AuthCredential as AC;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct SignedOutAccount {
    pub oauth_type: String,
    pub client_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedAccount {
    pub id: u32,
    pub active: bool,
    pub credential: AuthCredential,
    pub label: Option<String>,
    pub base_url: Option<String>,
    pub headers: BTreeMap<String, String>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SaveAccountMode {
    #[default]
    ReplaceOrInsert,
    InsertNew,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SaveAccountOptions {
    pub mode: SaveAccountMode,
    pub label: Option<String>,
    pub base_url: Option<String>,
    pub headers: BTreeMap<String, String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RedactedAccountMeta {
    pub account_id: String,
    pub label: Option<String>,
    pub auth_kind: String,
    pub oauth_type: Option<String>,
    pub email: Option<String>,
    pub base_url_host: Option<String>,
    pub active: bool,
    pub signed_in: bool,
    pub expired: bool,
}
#[derive(Deserialize, Serialize)]
#[serde(remote = "OAuthCredential")]
struct StoredOAuth {
    oauth_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_id: Option<String>,
    access_token: String,
    refresh_token: String,
    expires_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    account_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id_token: Option<String>,
}
#[derive(Clone)]
enum StoredAccount {
    SignedIn(StoredCred),
    SignedOut(SignedOutAccount),
}

impl StoredAccount {
    fn from_cred_with_meta<'a>(
        cred: &AC,
        label: Option<String>,
        base_url: Option<String>,
        header_entries: impl IntoIterator<Item = (&'a String, &'a String)>,
    ) -> Self {
        let headers = merge_account_headers(header_entries);
        match cred {
            AC::Api { token } => Self::SignedIn(StoredCred::Api {
                token: token.clone(),
                label,
                base_url,
                headers,
            }),
            AC::OAuth(o) => Self::SignedIn(StoredCred::OAuth {
                oauth: o.clone(),
                label,
                base_url,
                headers,
            }),
            AC::SignedOut(a) => {
                let mut out = a.clone();
                if label.is_some() {
                    out.label = label;
                }
                Self::SignedOut(out)
            }
        }
    }

    fn label(&self) -> Option<&str> {
        match self {
            Self::SignedIn(StoredCred::Api { label, .. })
            | Self::SignedIn(StoredCred::OAuth { label, .. }) => label.as_deref(),
            Self::SignedOut(a) => a.label.as_deref(),
        }
    }

    fn base_url(&self) -> Option<&str> {
        match self {
            Self::SignedIn(StoredCred::Api { base_url, .. })
            | Self::SignedIn(StoredCred::OAuth { base_url, .. }) => base_url.as_deref(),
            Self::SignedOut(_) => None,
        }
    }

    fn headers(&self) -> Option<&BTreeMap<String, String>> {
        match self {
            Self::SignedIn(StoredCred::Api { headers, .. })
            | Self::SignedIn(StoredCred::OAuth { headers, .. }) => Some(headers),
            Self::SignedOut(_) => None,
        }
    }

    fn to_parts(&self) -> io::Result<CredParts> {
        match self {
            Self::SignedIn(c) => val_cred_parts(c.clone()),
            Self::SignedOut(a) => {
                let label = a.label.clone();
                if let Some(ref l) = label {
                    validate_account_label(l)
                        .map_err(|e| io_err(EK::InvalidData, e.to_string()))?;
                }
                let cred = val_out(a.clone()).map_err(|m| io_err(EK::InvalidData, m))?;
                Ok((cred, label, None, BTreeMap::new()))
            }
        }
    }

    fn to_saved_account(&self, id: u32, active: u32) -> io::Result<SavedAccount> {
        let (credential, label, base_url, headers) = self.to_parts()?;
        Ok(SavedAccount {
            id,
            active: id == active && credential.signed_in(),
            credential,
            label,
            base_url,
            headers,
        })
    }

    fn to_cred(&self) -> io::Result<AC> {
        self.to_parts().map(|(c, _, _, _)| c)
    }

    fn signed_in(&self) -> bool {
        matches!(self, Self::SignedIn(_))
    }
}

struct Accts {
    active: u32,
    map: BTreeMap<u32, StoredAccount>,
}

impl SignedOutAccount {
    pub(crate) fn hint(&self, p: &str, id: u32) -> String {
        format!(
            "`{p}` account {id} is signed out; run `hya auth login {p} --oauth {} --account {id}`",
            self.oauth_type
        )
    }
}

impl fmt::Debug for AuthCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Api { .. } => f.debug_struct("Api").field("token", &"[REDACTED]").finish(),
            Self::OAuth(o) => f.debug_tuple("OAuth").field(o).finish(),
            Self::SignedOut(a) => f.debug_tuple("SignedOut").field(a).finish(),
        }
    }
}

impl AuthCredential {
    pub(crate) fn signed_in(&self) -> bool {
        !matches!(self, Self::SignedOut(_))
    }

    #[must_use]
    pub fn access_token(&self) -> &str {
        match self {
            Self::Api { token } => token,
            Self::OAuth(o) => &o.access_token,
            Self::SignedOut(_) => "",
        }
    }

    #[must_use]
    pub fn oauth(&self) -> Option<&OAuthCredential> {
        match self {
            Self::OAuth(o) => Some(o),
            _ => None,
        }
    }
}

fn io_err(k: EK, m: impl Into<String>) -> io::Error {
    io::Error::new(k, m.into())
}

pub(crate) fn validate_provider_id(p: &str) -> io::Result<()> {
    let mut components = Path::new(p).components();
    let ok = !p.is_empty()
        && !p.starts_with('.')
        && !p.contains("..")
        && !p.contains(['/', '\\', '\0'])
        && !p.chars().any(|c| c.is_whitespace() || c.is_control())
        && matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none();
    ok.then_some(())
        .ok_or_else(|| io_err(EK::InvalidInput, format!("invalid provider id '{p}'")))
}

pub(crate) fn validate_account_label(label: &str) -> io::Result<()> {
    let bytes = label.as_bytes();
    let ok = !bytes.is_empty()
        && bytes.len() <= 48
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        && !bytes.iter().all(|b| b.is_ascii_digit());
    ok.then_some(()).ok_or_else(|| {
        io_err(
            EK::InvalidInput,
            format!(
                "invalid account label `{label}`: use 1-48 lowercase letters, digits, `-`, or `_`, starting with a letter or digit and not all digits"
            ),
        )
    })
}

pub(crate) fn validate_base_url(url: &str) -> Result<(), String> {
    let u = reqwest::Url::parse(url).map_err(|e| format!("invalid base URL: {e}"))?;
    if !matches!(u.scheme(), "http" | "https") || u.host_str().is_none() {
        return Err("invalid base URL: use http:// or https:// with a host".into());
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err(
            "invalid base URL: credentials in the URL are not allowed (save an API key instead)"
                .into(),
        );
    }
    Ok(())
}

pub(crate) fn base_url_host(url: &str) -> Option<String> {
    let u = reqwest::Url::parse(url).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    let host = u.host_str()?;
    match u.port() {
        Some(port) => Some(format!("{}://{host}:{port}", u.scheme())),
        None => Some(format!("{}://{host}", u.scheme())),
    }
}

pub(crate) fn decode_jwt_payload(token: &str) -> Option<serde_json::Value> {
    use base64::Engine as _;
    let p = token.split('.').nth(1)?;
    let b = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(p)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(p))
        .ok()?;
    serde_json::from_slice(&b).ok()
}

pub(crate) fn id_token_email(id_token: &str) -> Option<String> {
    decode_jwt_payload(id_token)?
        .get("email")?
        .as_str()
        .map(str::to_owned)
}

pub(crate) fn parse_expires_at(
    expires_at: &str,
) -> Result<chrono::DateTime<chrono::FixedOffset>, String> {
    chrono::DateTime::parse_from_rfc3339(expires_at)
        .map_err(|e| format!("invalid expires_at '{expires_at}': {e}"))
}

pub(crate) fn account_identity(o: &OAuthCredential) -> Option<String> {
    o.account_id
        .clone()
        .or_else(|| id_token_email(o.id_token.as_deref()?))
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum StoredCred {
    Api {
        token: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_url: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, String>,
    },
    OAuth {
        #[serde(flatten, with = "StoredOAuth")]
        oauth: OAuthCredential,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_url: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, String>,
    },
}

type MetaParts = (Option<String>, Option<String>, BTreeMap<String, String>);
type CredParts = (AC, Option<String>, Option<String>, BTreeMap<String, String>);
type RefreshLocks = HashMap<(String, u32), Arc<tokio::sync::Mutex<()>>>;

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum StoredEntry {
    Accounts {
        active: u32,
        accounts: BTreeMap<String, StoredCred>,
    },
    Single(Box<StoredCred>),
}

type Regs = BTreeMap<String, BTreeMap<u32, SignedOutAccount>>;

fn nonempty(s: String) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_owned())
}

fn req(s: String, name: &str) -> Result<String, String> {
    nonempty(s).ok_or_else(|| format!("empty {name}"))
}

impl Accts {
    fn find_id(&self, pred: impl Fn(&AC) -> bool) -> Option<u32> {
        self.map
            .iter()
            .rfind(|(_, v)| v.to_cred().is_ok_and(|c| pred(&c)))
            .map(|(&i, _)| i)
    }

    fn find_by_label(&self, label: &str) -> Option<u32> {
        self.map
            .iter()
            .find(|(_, v)| v.label() == Some(label))
            .map(|(&i, _)| i)
    }

    fn resolve_ref(&self, id_or_label: &str) -> Option<u32> {
        let trimmed = id_or_label.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(id) = trimmed.parse::<u32>() {
            return self.map.contains_key(&id).then_some(id);
        }
        self.find_by_label(trimmed)
    }

    fn next_id(&self, p: &str) -> io::Result<u32> {
        self.map
            .last_key_value()
            .map_or(0, |(&i, _)| i)
            .checked_add(1)
            .ok_or_else(|| io::Error::other(format!("`{p}` has exhausted its account ids")))
    }

    fn select_active(&mut self) {
        if self
            .map
            .get(&self.active)
            .is_some_and(StoredAccount::signed_in)
        {
            return;
        }
        if let Some((&id, _)) = self
            .map
            .iter()
            .find(|(_, v)| v.signed_in())
            .or_else(|| self.map.first_key_value())
        {
            self.active = id;
        }
    }
}

fn val_meta(
    label: Option<String>,
    base_url: Option<String>,
    headers: BTreeMap<String, String>,
) -> io::Result<MetaParts> {
    let label = match label {
        Some(l) => {
            validate_account_label(&l).map_err(|e| io_err(EK::InvalidData, e.to_string()))?;
            Some(l)
        }
        None => None,
    };
    let base_url = match base_url {
        Some(u) => {
            validate_base_url(&u).map_err(|m| io_err(EK::InvalidData, m))?;
            Some(u.trim_end_matches('/').to_owned())
        }
        None => None,
    };
    Ok((label, base_url, headers))
}

fn val_cred_parts(c: StoredCred) -> io::Result<CredParts> {
    match c {
        StoredCred::Api {
            token,
            label,
            base_url,
            headers,
        } => {
            let token = req(token, "token").map_err(|m| io_err(EK::InvalidData, m))?;
            let (label, base_url, headers) = val_meta(label, base_url, headers)?;
            Ok((AC::Api { token }, label, base_url, headers))
        }
        StoredCred::OAuth {
            mut oauth,
            label,
            base_url,
            headers,
        } => {
            oauth.oauth_type =
                req(oauth.oauth_type, "oauth_type").map_err(|m| io_err(EK::InvalidData, m))?;
            oauth.access_token =
                req(oauth.access_token, "access_token").map_err(|m| io_err(EK::InvalidData, m))?;
            oauth.refresh_token = req(oauth.refresh_token, "refresh_token")
                .map_err(|m| io_err(EK::InvalidData, m))?;
            oauth.expires_at =
                req(oauth.expires_at, "expires_at").map_err(|m| io_err(EK::InvalidData, m))?;
            oauth.client_id = oauth.client_id.filter(|v| !v.is_empty());
            oauth.account_id = oauth.account_id.and_then(nonempty);
            oauth.id_token = oauth.id_token.and_then(nonempty);
            let (label, base_url, headers) = val_meta(label, base_url, headers)?;
            Ok((AC::OAuth(oauth), label, base_url, headers))
        }
    }
}

fn val_out(mut a: SignedOutAccount) -> Result<AC, String> {
    a.oauth_type = req(a.oauth_type, "oauth_type")?;
    a.client_id = req(a.client_id, "client_id")?;
    a.email = a.email.and_then(nonempty);
    a.account_id = a.account_id.and_then(nonempty);
    Ok(AC::SignedOut(a))
}

fn same_account(old: &AC, new: &AC) -> bool {
    match (old, new) {
        (AC::Api { .. }, AC::Api { .. }) => true,
        (AC::OAuth(a), AC::OAuth(b)) => {
            a.oauth_type == b.oauth_type
                && match (&a.client_id, &b.client_id) {
                    (Some(x), Some(y)) => x == y,
                    (None, None) => {
                        account_identity(a).is_some_and(|i| Some(i) == account_identity(b))
                    }
                    _ => false,
                }
        }
        (AC::SignedOut(a), AC::OAuth(b)) => {
            a.oauth_type == b.oauth_type && b.client_id.as_ref() == Some(&a.client_id)
        }
        _ => false,
    }
}

fn read_json<T: Default + DeserializeOwned>(path: &Path) -> io::Result<T> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == EK::NotFound => return Ok(T::default()),
        Err(e) => return Err(io_err(e.kind(), format!("read {}: {e}", path.display()))),
    };
    serde_json::from_slice(&bytes).map_err(|e| {
        io_err(
            EK::InvalidData,
            format!(
                "invalid credential JSON in {} at line {}, column {}",
                path.display(),
                e.line(),
                e.column()
            ),
        )
    })
}

fn stage_json(path: &Path, val: &impl Serialize) -> io::Result<tempfile::NamedTempFile> {
    let json = serde_json::to_string_pretty(val).map_err(io::Error::other)?;
    stage_replace(path, json.as_bytes(), None).map_err(io::Error::other)
}

/// Stages a sibling that rollback renames over `path`. A regular file gets a hard link that pins
/// its inode, so rollback keeps its other links; a copy is used only where hard links are
/// unsupported and the file has no other link to lose. On Unix a symlink gets a symlink to the
/// same target. `None` means `path` did not exist.
fn stage_credential_backup(path: &Path) -> io::Result<Option<tempfile::TempPath>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == EK::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if meta.is_file() {
        #[cfg_attr(not(unix), allow(unused_variables))]
        let err = match tempfile::Builder::new().make_in(dir, |link| fs::hard_link(path, link)) {
            Ok(link) => return Ok(Some(link.into_temp_path())),
            Err(e) => e,
        };
        #[cfg(unix)]
        if std::os::unix::fs::MetadataExt::nlink(&meta) > 1 {
            return Err(io_err(
                err.kind(),
                format!("back up hard-linked {}: {err}", path.display()),
            ));
        }
        return stage_replace(path, &fs::read(path)?, Some(meta.permissions()))
            .map(|file| Some(file.into_temp_path()))
            .map_err(io::Error::other);
    }
    #[cfg(unix)]
    if meta.is_symlink() {
        let target = fs::read_link(path)?;
        return tempfile::Builder::new()
            .make_in(dir, |link| std::os::unix::fs::symlink(&target, link))
            .map(|link| Some(link.into_temp_path()));
    }
    Err(io_err(
        EK::InvalidInput,
        format!("{} is not a regular file or symlink", path.display()),
    ))
}

fn restore_credential_file(path: &Path, backup: Option<tempfile::TempPath>) -> io::Result<()> {
    match backup {
        Some(file) => file.persist(path).map_err(|e| e.error),
        None => fs::remove_file(path),
    }
}

/// Publishes staged files in order. If one fails, restores the files already published and
/// returns the failed path with the error.
fn publish_staged(
    files: Vec<(PathBuf, tempfile::NamedTempFile)>,
) -> Result<(), (PathBuf, io::Error)> {
    // A failed rename leaves its target unchanged, so the last file needs no backup.
    let mut backups = Vec::with_capacity(files.len());
    for (path, _) in files.iter().take(files.len().saturating_sub(1)) {
        backups.push(stage_credential_backup(path).map_err(|e| (path.clone(), e))?);
    }
    let mut backups = backups.into_iter();
    let mut published: Vec<(PathBuf, _)> = Vec::with_capacity(files.len());
    for (path, staged) in files {
        if let Err(e) = staged.persist(&path) {
            let mut message = format!("publish {}: {}", path.display(), e.error);
            for (done, backup) in published.into_iter().rev() {
                if let Err(e) = restore_credential_file(&done, backup) {
                    message.push_str(&format!("; restore {}: {e}", done.display()));
                }
            }
            return Err((path, io_err(e.error.kind(), message)));
        }
        published.push((path, backups.next().flatten()));
    }
    Ok(())
}

pub struct JsonFileCredentialStore {
    path: PathBuf,
}

impl JsonFileCredentialStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn regs_path(&self) -> PathBuf {
        self.path.with_file_name("auth-registrations.json")
    }

    fn logout_lock_path(&self, p: &str, id: u32) -> PathBuf {
        self.path.with_extension(format!("logout-{p}-{id}.lock"))
    }

    fn lock(&self) -> io::Result<fs::File> {
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let mut b = fs::DirBuilder::new();
            b.recursive(true);
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
            b.create(parent)?;
        }
        lock_for(&self.path).map_err(io::Error::other)
    }

    fn read_raw(&self) -> io::Result<(BTreeMap<String, serde_json::Value>, Regs)> {
        let raw_creds: BTreeMap<String, serde_json::Value> = read_json(&self.path)?;
        let regs: Regs = read_json(&self.regs_path())?;
        Ok((raw_creds, regs))
    }

    fn parse_provider(
        &self,
        p: &str,
        raw_creds: &BTreeMap<String, serde_json::Value>,
        regs: &Regs,
    ) -> io::Result<Option<Accts>> {
        let mut saved = if let Some(val) = raw_creds.get(p) {
            let entry: StoredEntry = serde_json::from_value(val.clone()).map_err(|e| {
                io_err(
                    EK::InvalidData,
                    format!(
                        "invalid credential entry for `{p}` in {}: {e}",
                        self.path.display()
                    ),
                )
            })?;
            let (active, raw) = match entry {
                StoredEntry::Single(c) => (1, BTreeMap::from([(1, *c)])),
                StoredEntry::Accounts { active, accounts } => {
                    let parsed = accounts
                        .into_iter()
                        .map(|(k, v)| {
                            let id = k.parse::<u32>().map_err(|_| {
                                io_err(
                                    EK::InvalidData,
                                    format!("provider `{p}` has a non-numeric account id"),
                                )
                            })?;
                            Ok((id, v))
                        })
                        .collect::<io::Result<BTreeMap<_, _>>>()?;
                    (active, parsed)
                }
            };
            if !raw.contains_key(&active) {
                return Err(io_err(
                    EK::InvalidData,
                    format!("provider `{p}` has no active account {active}"),
                ));
            }
            let map = raw
                .into_iter()
                .map(|(id, c)| (id, StoredAccount::SignedIn(c)))
                .collect();
            Some(Accts { active, map })
        } else {
            None
        };
        if let Some(map) = regs.get(p).filter(|m| !m.is_empty()) {
            let entry = saved.get_or_insert_with(|| Accts {
                active: 0,
                map: BTreeMap::new(),
            });
            for (&id, r) in map {
                entry
                    .map
                    .entry(id)
                    .or_insert_with(|| StoredAccount::SignedOut(r.clone()));
            }
            entry.select_active();
        }
        Ok(saved)
    }

    fn write_provider(
        &self,
        p: &str,
        updated: Option<Accts>,
        raw_creds: BTreeMap<String, serde_json::Value>,
        old_regs: Regs,
        regs_first: bool,
    ) -> io::Result<()> {
        let files = self.stage_provider(p, updated, raw_creds, old_regs, regs_first)?;
        let res = publish_staged(files).map_err(|(_, e)| e);
        self.invalidate_cache();
        res
    }

    /// Stages the credential files `updated` changes, in publication order.
    fn stage_provider(
        &self,
        p: &str,
        updated: Option<Accts>,
        mut raw_creds: BTreeMap<String, serde_json::Value>,
        old_regs: Regs,
        regs_first: bool,
    ) -> io::Result<Vec<(PathBuf, tempfile::NamedTempFile)>> {
        let mut regs = old_regs.clone();
        match updated {
            Some(mut a) => {
                a.select_active();
                let (mut cm, mut rm) = (BTreeMap::new(), BTreeMap::new());
                for (id, acc) in a.map {
                    match acc {
                        StoredAccount::SignedIn(c) => {
                            cm.insert(id.to_string(), c);
                        }
                        StoredAccount::SignedOut(s) => {
                            rm.insert(id, s);
                        }
                    }
                }
                if cm.len() == 1
                    && let Some(c) = cm.remove("1")
                {
                    raw_creds.insert(
                        p.to_owned(),
                        serde_json::to_value(StoredEntry::Single(Box::new(c)))
                            .map_err(io::Error::other)?,
                    );
                } else if !cm.is_empty() {
                    raw_creds.insert(
                        p.to_owned(),
                        serde_json::to_value(StoredEntry::Accounts {
                            active: a.active,
                            accounts: cm,
                        })
                        .map_err(io::Error::other)?,
                    );
                } else {
                    raw_creds.remove(p);
                }
                if !rm.is_empty() {
                    regs.insert(p.to_owned(), rm);
                } else {
                    regs.remove(p);
                }
            }
            None => {
                raw_creds.remove(p);
                regs.remove(p);
            }
        }
        let mut files = vec![(self.path.clone(), stage_json(&self.path, &raw_creds)?)];
        if regs != old_regs {
            let regs_path = self.regs_path();
            let staged = stage_json(&regs_path, &regs)?;
            files.insert(usize::from(!regs_first), (regs_path, staged));
        }
        Ok(files)
    }

    fn invalidate_cache(&self) {
        if let Some(cache) = AUTH_CACHES.load().get(&self.path).and_then(Weak::upgrade) {
            cache.changes.invalidate();
        }
    }

    fn read_snapshot_entries(
        &self,
    ) -> io::Result<HashMap<String, Result<CachedProviderAccounts, io::Error>>> {
        let _l = self.lock()?;
        let (raw_creds, regs) = self.read_raw()?;
        let mut names = std::collections::BTreeSet::new();
        names.extend(raw_creds.keys().cloned());
        for (p, m) in &regs {
            if !m.is_empty() {
                names.insert(p.clone());
            }
        }
        let mut out = HashMap::with_capacity(names.len());
        for p in names {
            let entry = validate_provider_id(&p)
                .and_then(|()| self.parse_provider(&p, &raw_creds, &regs))
                .and_then(|opt| {
                    let Some(a) = opt else {
                        return Ok(None);
                    };
                    let mut accounts = BTreeMap::new();
                    for (id, acc) in a.map {
                        let (cred, label, base_url, headers) = acc.to_parts()?;
                        accounts.insert(
                            id,
                            Arc::new(CachedCredential::new(id, cred, label, base_url, headers)),
                        );
                    }
                    Ok(Some(CachedProviderAccounts {
                        active: a.active,
                        accounts,
                    }))
                });
            match entry {
                Ok(Some(c)) => {
                    out.insert(p, Ok(c));
                }
                Ok(None) => {}
                Err(e) => {
                    out.insert(p, Err(e));
                }
            }
        }
        Ok(out)
    }

    fn read_provider<R>(
        &self,
        p: &str,
        f: impl FnOnce(Option<Accts>) -> io::Result<R>,
    ) -> io::Result<R> {
        validate_provider_id(p)?;
        let _l = self.lock()?;
        let (raw_creds, regs) = self.read_raw()?;
        f(self.parse_provider(p, &raw_creds, &regs)?)
    }

    fn edit<R>(
        &self,
        p: &str,
        regs_first: bool,
        f: impl FnOnce(&mut Option<Accts>) -> io::Result<(bool, R)>,
    ) -> io::Result<R> {
        validate_provider_id(p)?;
        let _l = self.lock()?;
        let (raw_creds, regs) = self.read_raw()?;
        let mut cur = self.parse_provider(p, &raw_creds, &regs)?;
        let (dirty, out) = f(&mut cur)?;
        if dirty {
            self.write_provider(p, cur, raw_creds, regs, regs_first)?;
        }
        Ok(out)
    }

    fn check_logout(&self, p: &str, id: u32) -> io::Result<bool> {
        let file = match fs::File::open(self.logout_lock_path(p, id)) {
            Ok(f) => f,
            Err(e) if e.kind() == EK::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        match file.try_lock_shared() {
            Ok(()) => Ok(true),
            Err(fs::TryLockError::WouldBlock) => Err(io_err(
                EK::PermissionDenied,
                format!("`{p}` account {id} is signing out"),
            )),
            Err(fs::TryLockError::Error(e)) => Err(e),
        }
    }

    pub fn load(&self, p: &str) -> io::Result<Option<AC>> {
        self.read_provider(p, |s| s.map(|s| s.map[&s.active].to_cred()).transpose())
    }

    pub(crate) fn load_active_account(&self, p: &str) -> io::Result<Option<SavedAccount>> {
        self.read_provider(p, |s| {
            s.map(|s| s.map[&s.active].to_saved_account(s.active, s.active))
                .transpose()
        })
    }

    /// Advisory snapshot for read-only previews. Writers must recheck under the store lock.
    pub(crate) fn preview(&self, p: &str) -> io::Result<Option<AC>> {
        validate_provider_id(p)?;
        let (raw, regs) = self.read_raw()?;
        self.parse_provider(p, &raw, &regs)?
            .map(|s| s.map[&s.active].to_cred())
            .transpose()
    }

    fn save_account_into(
        cur: &mut Option<Accts>,
        p: &str,
        cred: &AC,
        stored: StoredAccount,
        opts: &SaveAccountOptions,
        account: Option<u32>,
        fallback_base_url: Option<&str>,
    ) -> io::Result<SavedAccount> {
        let s = cur.get_or_insert_with(|| Accts {
            active: 1,
            map: BTreeMap::new(),
        });
        let id = if let Some(id) = account {
            if !s.map.contains_key(&id) {
                return Err(io_err(
                    EK::NotFound,
                    format!("account {id} of `{p}` was removed during login; nothing was saved"),
                ));
            }
            if let Some(ref label) = opts.label
                && s.find_by_label(label).is_some_and(|other| other != id)
            {
                return Err(io_err(
                    EK::AlreadyExists,
                    format!("provider `{p}` already has an account labeled `{label}`"),
                ));
            }
            id
        } else {
            match opts.mode {
                SaveAccountMode::InsertNew => {
                    if let Some(ref lbl) = opts.label
                        && s.find_by_label(lbl).is_some()
                    {
                        return Err(io_err(
                            EK::AlreadyExists,
                            format!("provider `{p}` already has an account labeled `{lbl}`"),
                        ));
                    }
                    s.next_id(p)?
                }
                SaveAccountMode::ReplaceOrInsert => {
                    if let Some(ref lbl) = opts.label {
                        if let Some(existing) = s.find_by_label(lbl) {
                            existing
                        } else if matches!(cred, AC::OAuth(_)) {
                            s.map
                                .iter()
                                .rfind(|(_, v)| {
                                    v.label().is_none()
                                        && v.to_cred().is_ok_and(|o| same_account(&o, cred))
                                })
                                .map(|(&i, _)| i)
                                .map_or_else(|| s.next_id(p), Ok)?
                        } else {
                            s.next_id(p)?
                        }
                    } else {
                        let matched = match cred {
                            AC::Api { .. } => s
                                .map
                                .iter()
                                .rfind(|(_, v)| {
                                    v.label().is_none()
                                        && v.to_cred().is_ok_and(|o| same_account(&o, cred))
                                })
                                .map(|(&i, _)| i),
                            _ => s.find_id(|o| same_account(o, cred)),
                        };
                        match matched {
                            Some(id) => id,
                            None => s.next_id(p)?,
                        }
                    }
                }
            }
        };
        let old = s.map.get(&id);
        let stored = if old.is_some() || fallback_base_url.is_some() {
            let headers = old
                .and_then(StoredAccount::headers)
                .into_iter()
                .flatten()
                .chain(stored.headers().into_iter().flatten());
            StoredAccount::from_cred_with_meta(
                cred,
                stored
                    .label()
                    .or_else(|| old.and_then(StoredAccount::label))
                    .map(str::to_owned),
                // A login fallback applies only to an account without its own endpoint.
                stored
                    .base_url()
                    .or_else(|| old.and_then(StoredAccount::base_url))
                    .or(fallback_base_url)
                    .map(str::to_owned),
                headers,
            )
        } else {
            stored
        };
        let saved = stored.to_saved_account(id, id)?;
        s.map.insert(id, stored);
        s.active = id;
        Ok(saved)
    }

    pub fn save(&self, p: &str, cred: &AC) -> io::Result<u32> {
        self.save_account(p, cred, SaveAccountOptions::default())
    }

    pub fn save_account(&self, p: &str, cred: &AC, opts: SaveAccountOptions) -> io::Result<u32> {
        let stored = Self::prepare_account(cred, &opts)?;
        self.edit(p, false, |cur| {
            let saved = Self::save_account_into(cur, p, cred, stored, &opts, None, None)?;
            Ok((true, saved.id))
        })
    }

    fn prepare_account(cred: &AC, opts: &SaveAccountOptions) -> io::Result<StoredAccount> {
        if let Some(ref lbl) = opts.label {
            validate_account_label(lbl)?;
        }
        let base_url = opts
            .base_url
            .as_deref()
            .map(Self::normalize_endpoint)
            .transpose()?;
        let stored =
            StoredAccount::from_cred_with_meta(cred, opts.label.clone(), base_url, &opts.headers);
        stored.to_parts()?;
        Ok(stored)
    }

    fn normalize_endpoint(url: &str) -> io::Result<String> {
        validate_base_url(url).map_err(|m| io_err(EK::InvalidInput, m))?;
        Ok(url.trim_end_matches('/').to_owned())
    }

    pub(super) fn save_login(
        &self,
        p: &str,
        cred: &AC,
        opts: SaveAccountOptions,
        account: Option<u32>,
        fallback_base_url: Option<&str>,
        models: Option<(&Path, tempfile::NamedTempFile)>,
    ) -> Result<SavedAccount, OAuthError> {
        let stored = Self::prepare_account(cred, &opts)?;
        let fallback = fallback_base_url
            .map(Self::normalize_endpoint)
            .transpose()?;
        validate_provider_id(p)?;
        // OAuth login takes the models lock first, then keeps this lock through rollback.
        let _lock = self.lock()?;
        let (raw_creds, regs) = self.read_raw()?;
        let mut cur = self.parse_provider(p, &raw_creds, &regs)?;
        let saved = Self::save_account_into(
            &mut cur,
            p,
            cred,
            stored,
            &opts,
            account,
            fallback.as_deref(),
        )?;
        let mut files = self.stage_provider(p, cur, raw_creds, regs, false)?;
        let models_path = models.as_ref().map(|(path, _)| path.to_path_buf());
        files.extend(models.map(|(path, staged)| (path.to_path_buf(), staged)));
        let res = publish_staged(files);
        self.invalidate_cache();
        res.map_err(|(path, e)| {
            if models_path.as_ref() == Some(&path) {
                OAuthError::Config(e.to_string())
            } else {
                e.into()
            }
        })?;
        Ok(saved)
    }

    pub(crate) fn save_if(
        &self,
        p: &str,
        cred: &AC,
        accept: impl FnOnce(Option<&AC>) -> bool,
    ) -> io::Result<Option<u32>> {
        let opts = SaveAccountOptions::default();
        let stored = StoredAccount::from_cred_with_meta(cred, None, None, std::iter::empty());
        stored.to_parts()?;
        self.edit(p, false, |cur| {
            let existing = cur
                .as_ref()
                .map(|s| s.map[&s.active].to_cred())
                .transpose()?;
            if !accept(existing.as_ref()) {
                return Ok((false, None));
            }
            let saved = Self::save_account_into(cur, p, cred, stored, &opts, None, None)?;
            Ok((true, Some(saved.id)))
        })
    }

    pub fn remove(&self, p: &str) -> io::Result<bool> {
        validate_provider_id(p)?;
        let _l = self.lock()?;
        let (raw_creds, regs) = self.read_raw()?;
        let existed = raw_creds.contains_key(p) || regs.get(p).is_some_and(|m| !m.is_empty());
        if existed {
            self.write_provider(p, None, raw_creds, regs, true)?;
        }
        Ok(existed)
    }

    pub fn list(&self) -> io::Result<Vec<String>> {
        let _l = self.lock()?;
        let (raw_creds, regs) = self.read_raw()?;
        let mut names = std::collections::BTreeSet::new();
        for p in raw_creds.keys() {
            validate_provider_id(p)?;
            names.insert(p.clone());
        }
        for (p, m) in &regs {
            validate_provider_id(p)?;
            if !m.is_empty() {
                names.insert(p.clone());
            }
        }
        Ok(names.into_iter().collect())
    }

    pub(crate) fn accounts(&self, p: &str) -> io::Result<Vec<SavedAccount>> {
        self.read_provider(p, |s| {
            let Some(s) = s else { return Ok(Vec::new()) };
            s.map
                .into_iter()
                .map(|(id, r)| r.to_saved_account(id, s.active))
                .collect()
        })
    }

    pub(crate) fn save_refresh_for(
        &self,
        p: &str,
        account_id: Option<u32>,
        prev: &OAuthCredential,
        next: OAuthCredential,
    ) -> io::Result<bool> {
        self.edit(p, false, |cur| {
            let Some(s) = cur.as_mut() else {
                return Ok((false, false));
            };
            let id = match account_id {
                Some(id) => {
                    let matches = s
                        .map
                        .get(&id)
                        .and_then(|a| a.to_cred().ok())
                        .is_some_and(|c| c.oauth() == Some(prev));
                    if matches { Some(id) } else { None }
                }
                None => s.find_id(|c| c.oauth() == Some(prev)),
            };
            let Some(id) = id else {
                return Ok((false, false));
            };
            match self.check_logout(p, id) {
                Ok(_) => {}
                Err(e) if e.kind() == EK::PermissionDenied => return Ok((false, false)),
                Err(e) => return Err(e),
            }
            let (label, base_url, headers) = s
                .map
                .get(&id)
                .map(|existing| {
                    (
                        existing.label().map(str::to_owned),
                        existing.base_url().map(str::to_owned),
                        existing.headers().cloned().unwrap_or_default(),
                    )
                })
                .unwrap_or_default();
            s.map.insert(
                id,
                StoredAccount::SignedIn(StoredCred::OAuth {
                    oauth: next,
                    label,
                    base_url,
                    headers,
                }),
            );
            Ok((true, true))
        })
    }

    pub(crate) fn begin_logout(&self, p: &str, id: u32) -> io::Result<Option<AccountLogout<'_>>> {
        self.read_provider(p, |s| {
            let Some(r) = s.and_then(|mut s| s.map.remove(&id)) else {
                return Ok(None);
            };
            let mut opts = fs::OpenOptions::new();
            opts.read(true).write(true).create(true).truncate(false);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
            let lock = opts.open(self.logout_lock_path(p, id))?;
            match lock.try_lock() {
                Ok(()) => {}
                Err(fs::TryLockError::WouldBlock) => {
                    return Err(io::Error::other(format!(
                        "`{p}` account {id} is already signing out"
                    )));
                }
                Err(fs::TryLockError::Error(e)) => return Err(e),
            }
            Ok(Some(AccountLogout {
                store: self,
                provider: p.into(),
                id,
                credential: r.to_cred()?,
                _lock: lock,
            }))
        })
    }

    pub fn activate_by_ref(&self, p: &str, id_or_label: &str) -> io::Result<u32> {
        self.edit(p, false, |cur| {
            let Some(s) = cur.as_mut() else {
                return Err(io_err(
                    EK::NotFound,
                    format!("`{p}` has no account `{id_or_label}`"),
                ));
            };
            let Some(id) = s.resolve_ref(id_or_label) else {
                return Err(io_err(
                    EK::NotFound,
                    format!("`{p}` has no account `{id_or_label}`"),
                ));
            };
            match s.map.get(&id) {
                Some(StoredAccount::SignedOut(a)) => {
                    Err(io_err(EK::PermissionDenied, a.hint(p, id)))
                }
                Some(StoredAccount::SignedIn(_)) => {
                    s.active = id;
                    Ok((true, id))
                }
                None => Err(io_err(
                    EK::NotFound,
                    format!("`{p}` has no account `{id_or_label}`"),
                )),
            }
        })
    }
}

#[derive(Debug)]
pub(crate) struct CachedCredential {
    id: u32,
    credential: AC,
    label: Option<String>,
    base_url: Option<String>,
    headers: BTreeMap<String, String>,
    expiry: Option<Result<chrono::DateTime<chrono::FixedOffset>, String>>,
}

impl CachedCredential {
    fn new(
        id: u32,
        credential: AC,
        label: Option<String>,
        base_url: Option<String>,
        headers: BTreeMap<String, String>,
    ) -> Self {
        let expiry = credential.oauth().map(|o| parse_expires_at(&o.expires_at));
        Self {
            id,
            credential,
            label,
            base_url,
            headers,
            expiry,
        }
    }

    pub(crate) fn id(&self) -> u32 {
        self.id
    }

    pub(crate) fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }

    pub(crate) fn base_url(&self) -> Option<&str> {
        self.base_url.as_deref()
    }

    pub(crate) fn headers(&self) -> &BTreeMap<String, String> {
        &self.headers
    }

    pub(crate) fn expired(&self, skew: chrono::TimeDelta) -> Result<bool, OAuthError> {
        let Some(expiry) = &self.expiry else {
            return Ok(false);
        };
        expiry
            .as_ref()
            .map(|expires| chrono::Utc::now() + skew >= *expires)
            .map_err(|detail| OAuthError::Protocol(detail.clone()))
    }

    pub(crate) fn credential(&self) -> &AC {
        &self.credential
    }

    pub(crate) fn redacted_meta(&self, active: bool) -> RedactedAccountMeta {
        let (auth_kind, oauth_type, email, signed_in, expired) = match &self.credential {
            AC::Api { .. } => ("api".to_owned(), None, None, true, false),
            AC::OAuth(o) => (
                "oauth".to_owned(),
                Some(o.oauth_type.clone()),
                o.id_token.as_deref().and_then(id_token_email),
                true,
                self.expired(chrono::TimeDelta::zero()).unwrap_or(true),
            ),
            AC::SignedOut(o) => (
                "oauth".to_owned(),
                Some(o.oauth_type.clone()),
                o.email.clone(),
                false,
                false,
            ),
        };
        RedactedAccountMeta {
            account_id: self.id.to_string(),
            label: self.label.clone(),
            auth_kind,
            oauth_type,
            email,
            base_url_host: self.base_url.as_deref().and_then(base_url_host),
            active: active && signed_in,
            signed_in,
            expired,
        }
    }
}

struct CachedProviderAccounts {
    active: u32,
    accounts: BTreeMap<u32, Arc<CachedCredential>>,
}

impl CachedProviderAccounts {
    fn active_cred(&self) -> Option<Arc<CachedCredential>> {
        self.accounts.get(&self.active).cloned()
    }

    fn resolve_ref(&self, account_ref: Option<&str>) -> Option<Arc<CachedCredential>> {
        let Some(r) = account_ref else {
            return self.active_cred();
        };
        let trimmed = r.trim();
        if trimmed.is_empty() {
            return self.active_cred();
        }
        if let Ok(id) = trimmed.parse::<u32>() {
            return self.accounts.get(&id).cloned();
        }
        self.accounts
            .values()
            .find(|c| c.label() == Some(trimmed))
            .cloned()
    }

    fn redacted_meta(&self) -> Vec<RedactedAccountMeta> {
        self.accounts
            .values()
            .map(|c| c.redacted_meta(c.id == self.active))
            .collect()
    }
}

#[derive(PartialEq, Eq)]
struct FileFingerprint {
    modified: Option<std::time::SystemTime>,
    size: u64,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl FileFingerprint {
    fn read(path: &Path) -> io::Result<Option<Self>> {
        match fs::metadata(path) {
            Ok(meta) => {
                #[cfg(unix)]
                use std::os::unix::fs::MetadataExt as _;
                Ok(Some(Self {
                    modified: meta.modified().ok(),
                    size: meta.len(),
                    #[cfg(unix)]
                    identity: (meta.dev(), meta.ino(), meta.mtime(), meta.mtime_nsec()),
                }))
            }
            Err(e) if e.kind() == EK::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

struct AuthSnapshot {
    generation: Option<u64>,
    fingerprint: Option<FileFingerprint>,
    registrations_fingerprint: Option<FileFingerprint>,
    entries: HashMap<String, Result<CachedProviderAccounts, io::Error>>,
}

impl AuthSnapshot {
    fn provider_accounts(&self, provider: &str) -> io::Result<Option<&CachedProviderAccounts>> {
        self.entries
            .get(provider)
            .map(|entry| entry.as_ref().map_err(|e| io_err(e.kind(), e.to_string())))
            .transpose()
    }

    fn credential_for(
        &self,
        provider: &str,
        account_ref: Option<&str>,
    ) -> io::Result<Option<Arc<CachedCredential>>> {
        Ok(self
            .provider_accounts(provider)?
            .and_then(|a| a.resolve_ref(account_ref)))
    }

    fn accounts_meta(&self, provider: &str) -> io::Result<Vec<RedactedAccountMeta>> {
        Ok(self
            .provider_accounts(provider)?
            .map_or_else(Vec::new, CachedProviderAccounts::redacted_meta))
    }

    fn all_accounts_meta(&self) -> io::Result<BTreeMap<String, Vec<RedactedAccountMeta>>> {
        let mut out = BTreeMap::new();
        for (provider, entry) in &self.entries {
            if let Ok(accs) = entry {
                out.insert(provider.clone(), accs.redacted_meta());
            }
        }
        Ok(out)
    }
}

pub(crate) struct CachedAuth {
    store: JsonFileCredentialStore,
    changes: crate::app::file_changes::FileChanges,
    snapshot: ArcSwapOption<AuthSnapshot>,
    reload: Mutex<()>,
    #[cfg(test)]
    slow_paths: std::sync::atomic::AtomicUsize,
    refreshes: ArcSwap<RefreshLocks>,
}

static AUTH_CACHES: LazyLock<ArcSwap<HashMap<PathBuf, Weak<CachedAuth>>>> =
    LazyLock::new(ArcSwap::default);

pub(crate) fn cached_auth_file(path: PathBuf) -> Arc<CachedAuth> {
    if let Some(cache) = AUTH_CACHES.load().get(&path).and_then(Weak::upgrade) {
        return cache;
    }
    static CREATE: Mutex<()> = Mutex::new(());
    let _creation = CREATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(cache) = AUTH_CACHES.load().get(&path).and_then(Weak::upgrade) {
        return cache;
    }
    let cache = Arc::new(CachedAuth {
        store: JsonFileCredentialStore::new(path.clone()),
        changes: crate::app::file_changes::FileChanges::new(),
        snapshot: ArcSwapOption::empty(),
        reload: Mutex::new(()),
        #[cfg(test)]
        slow_paths: std::sync::atomic::AtomicUsize::new(0),
        refreshes: ArcSwap::default(),
    });
    let mut live = (**AUTH_CACHES.load()).clone();
    live.retain(|_, entry| entry.strong_count() != 0);
    live.insert(path, Arc::downgrade(&cache));
    AUTH_CACHES.store(Arc::new(live));
    cache
}

#[cfg(test)]
pub(crate) fn cached_auth(dir: &Path) -> Arc<CachedAuth> {
    cached_auth_file(auth_file_in(dir))
}

impl CachedAuth {
    #[cfg(test)]
    pub(crate) fn generation(&self) -> Option<u64> {
        self.changes.generation()
    }

    pub(crate) fn store(&self) -> &JsonFileCredentialStore {
        &self.store
    }

    pub(crate) fn refresh_lock_for(
        &self,
        provider: &str,
        account_id: u32,
    ) -> Arc<tokio::sync::Mutex<()>> {
        let key = (provider.to_owned(), account_id);
        if let Some(lock) = self.refreshes.load().get(&key) {
            return Arc::clone(lock);
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        let previous = self.refreshes.rcu(|current| {
            if current.contains_key(&key) {
                return Arc::clone(current);
            }
            let mut next = (**current).clone();
            next.insert(key.clone(), Arc::clone(&lock));
            Arc::new(next)
        });
        previous.get(&key).cloned().unwrap_or(lock)
    }

    #[cfg(test)]
    pub(crate) fn credential(
        &self,
        provider: &str,
        force: bool,
    ) -> io::Result<Option<Arc<CachedCredential>>> {
        self.credential_for(provider, None, force)
    }

    pub(crate) fn credential_for(
        &self,
        provider: &str,
        account_ref: Option<&str>,
        mut force: bool,
    ) -> io::Result<Option<Arc<CachedCredential>>> {
        validate_provider_id(provider)?;
        loop {
            let snapshot = self.snapshot(force)?;
            let Some(entry) = snapshot.credential_for(provider, account_ref)? else {
                return Ok(None);
            };
            match &entry.credential {
                AC::SignedOut(account) => {
                    return Err(io::Error::new(
                        EK::PermissionDenied,
                        SignedOutCredential(account.hint(provider, entry.id)),
                    ));
                }
                AC::OAuth(_) => {
                    if self.store.check_logout(provider, entry.id)?
                        && FileFingerprint::read(&self.store.path)? != snapshot.fingerprint
                    {
                        force = true;
                        continue;
                    }
                }
                AC::Api { .. } => {}
            }
            return Ok(Some(entry));
        }
    }

    pub(crate) fn accounts_meta(
        &self,
        provider: &str,
        force: bool,
    ) -> io::Result<Vec<RedactedAccountMeta>> {
        validate_provider_id(provider)?;
        self.snapshot(force)?.accounts_meta(provider)
    }

    pub(crate) fn all_accounts_meta(
        &self,
        force: bool,
    ) -> io::Result<BTreeMap<String, Vec<RedactedAccountMeta>>> {
        self.snapshot(force)?.all_accounts_meta()
    }

    fn snapshot(&self, force: bool) -> io::Result<Arc<AuthSnapshot>> {
        let snapshot = self.snapshot.load();
        let generation = self.changes.native_generation();
        if !force
            && generation.is_some()
            && let Some(snapshot) = snapshot.as_ref()
            && snapshot.generation == generation
        {
            return Ok(Arc::clone(snapshot));
        }
        drop(snapshot);
        #[cfg(test)]
        self.slow_paths
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let _reload = self
            .reload
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let regs_path = self.store.regs_path();
        self.changes.set_paths([
            (
                self.store.path.clone(),
                crate::app::file_changes::WatchPath::File,
            ),
            (regs_path.clone(), crate::app::file_changes::WatchPath::File),
        ]);
        let generation = self.changes.native_generation();
        let fingerprint = FileFingerprint::read(&self.store.path)?;
        let registrations_fingerprint = FileFingerprint::read(&regs_path)?;
        if !force
            && let Some(snapshot) = self.snapshot.load().as_ref()
            && snapshot.fingerprint == fingerprint
            && snapshot.registrations_fingerprint == registrations_fingerprint
            && snapshot.generation == generation
        {
            return Ok(Arc::clone(snapshot));
        }
        let snapshot = Arc::new(AuthSnapshot {
            generation,
            fingerprint,
            registrations_fingerprint,
            entries: self.store.read_snapshot_entries()?,
        });
        self.snapshot.store(Some(Arc::clone(&snapshot)));
        Ok(snapshot)
    }

    #[cfg(test)]
    pub(crate) fn is_watched(&self) -> bool {
        self.changes.native_generation().is_some()
    }

    #[cfg(test)]
    pub(crate) fn slow_paths(&self) -> usize {
        self.slow_paths.load(std::sync::atomic::Ordering::Relaxed)
    }
}

pub(crate) struct AccountLogout<'a> {
    store: &'a JsonFileCredentialStore,
    provider: String,
    id: u32,
    credential: AC,
    _lock: fs::File,
}

impl AccountLogout<'_> {
    pub(crate) fn credential(&self) -> &AC {
        &self.credential
    }

    pub(crate) fn finish(self, forget: bool) -> io::Result<()> {
        if !forget && !self.credential.signed_in() {
            return Err(io::Error::other(format!(
                "`{}` account {} is already signed out; use `hya auth logout {} {} --forget` to remove it",
                self.provider, self.id, self.provider, self.id
            )));
        }
        let changed = || {
            io::Error::other(format!(
                "`{}` account {} changed during logout",
                self.provider, self.id
            ))
        };
        self.store.edit(&self.provider, true, |cur| {
            let s = cur.as_mut().ok_or_else(changed)?;
            if s.map
                .get(&self.id)
                .map(StoredAccount::to_cred)
                .transpose()?
                .as_ref()
                != Some(&self.credential)
            {
                return Err(changed());
            }
            let existing_label = s
                .map
                .get(&self.id)
                .and_then(StoredAccount::label)
                .map(str::to_owned);
            let ret = self.credential.oauth().filter(|_| !forget).and_then(|o| {
                Some(SignedOutAccount {
                    oauth_type: o.oauth_type.clone(),
                    client_id: o.client_id.clone()?,
                    account_id: o.account_id.clone(),
                    email: o.id_token.as_deref().and_then(id_token_email),
                    label: existing_label,
                })
            });
            if let Some(a) = ret {
                s.map.insert(self.id, StoredAccount::SignedOut(a));
            } else {
                s.map.remove(&self.id);
            }
            if s.map.is_empty() {
                *cur = None;
            }
            Ok((true, ()))
        })
    }
}

fn token_of(c: Option<AC>) -> Option<String> {
    c.filter(AC::signed_in).map(|c| c.access_token().into())
}

pub(crate) fn auth_dir() -> Option<PathBuf> {
    crate::version::paths::data_dir()
}
pub(crate) fn auth_file_in(dir: &Path) -> PathBuf {
    dir.join("auth.json")
}
pub(crate) fn auth_file_path() -> Option<PathBuf> {
    auth_dir().as_deref().map(auth_file_in)
}
pub(crate) fn default_store() -> io::Result<JsonFileCredentialStore> {
    auth_file_path()
        .map(JsonFileCredentialStore::new)
        .ok_or_else(|| io::Error::other(MISSING_DATA_DIR))
}
pub(crate) fn list_tokens_in(dir: &Path) -> io::Result<Vec<String>> {
    JsonFileCredentialStore::new(auth_file_in(dir)).list()
}
pub fn load_token_in(dir: &Path, p: &str) -> io::Result<Option<String>> {
    Ok(token_of(
        JsonFileCredentialStore::new(auth_file_in(dir)).load(p)?,
    ))
}
pub(crate) fn save_token(p: &str, tok: &str) -> io::Result<u32> {
    default_store()?.save(
        p,
        &AC::Api {
            token: tok.trim().into(),
        },
    )
}
pub(crate) fn save_token_with_options(
    p: &str,
    tok: &str,
    opts: SaveAccountOptions,
) -> io::Result<u32> {
    default_store()?.save_account(
        p,
        &AC::Api {
            token: tok.trim().into(),
        },
        opts,
    )
}
pub(crate) fn list_tokens() -> io::Result<Vec<String>> {
    default_store()?.list()
}
pub fn accounts_in(dir: &Path, p: &str) -> io::Result<Vec<SavedAccount>> {
    JsonFileCredentialStore::new(auth_file_in(dir)).accounts(p)
}
pub(crate) fn remove_token(p: &str) -> io::Result<bool> {
    default_store()?.remove(p)
}
pub fn load_credential(p: &str) -> io::Result<Option<AC>> {
    auth_file_path()
        .map(|f| JsonFileCredentialStore::new(f).load(p))
        .transpose()
        .map(Option::flatten)
}
pub fn load_token(p: &str) -> io::Result<Option<String>> {
    Ok(token_of(load_credential(p)?))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn broken_or_empty_provider_entry_does_not_block_saving_unrelated_provider() {
        let dir = tempfile::tempdir().unwrap();
        let path = auth_file_in(dir.path());
        fs::write(
            &path,
            serde_json::json!({
                "empty-provider": { "type": "api", "token": "   " },
                "malformed-provider": { "type": "unknown", "garbage": 42 }
            })
            .to_string(),
        )
        .unwrap();
        let store = JsonFileCredentialStore::new(path.clone());
        let valid = AC::Api {
            token: "sk-valid-anthropic".into(),
        };
        assert_eq!(store.save("anthropic", &valid).unwrap(), 1);
        assert_eq!(
            store
                .load("anthropic")
                .unwrap()
                .as_ref()
                .map(AC::access_token),
            Some("sk-valid-anthropic")
        );
        assert_eq!(
            store.load("empty-provider").unwrap_err().kind(),
            EK::InvalidData
        );
        assert_eq!(
            store.load("malformed-provider").unwrap_err().kind(),
            EK::InvalidData
        );
        // Untouched raw entries remain preserved on disk.
        let raw: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["empty-provider"]["token"], "   ");
        assert_eq!(raw["malformed-provider"]["garbage"], 42);
        // Watcher-backed snapshot isolates broken entries per provider as well.
        let cache = cached_auth(dir.path());
        assert_eq!(
            cache
                .credential("anthropic", false)
                .unwrap()
                .as_deref()
                .map(|c| c.credential().access_token()),
            Some("sk-valid-anthropic")
        );
        assert_eq!(
            cache
                .credential("empty-provider", false)
                .unwrap_err()
                .kind(),
            EK::InvalidData
        );
        assert_eq!(
            cache
                .credential("malformed-provider", false)
                .unwrap_err()
                .kind(),
            EK::InvalidData
        );
    }

    #[test]
    fn multi_account_api_keys_labels_urls_activation_and_redaction() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonFileCredentialStore::new(auth_file_in(dir.path()));

        let api = AC::Api {
            token: "sk-secret-123".into(),
        };
        assert!(!format!("{api:?}").contains("sk-secret-123"));
        assert!(validate_provider_id("../evil").is_err());
        assert_eq!(store.save("openai", &api).unwrap(), 1);
        assert_eq!(
            load_token_in(dir.path(), "openai").unwrap().as_deref(),
            Some("sk-secret-123")
        );
        store
            .begin_logout("openai", 1)
            .unwrap()
            .unwrap()
            .finish(false)
            .unwrap();
        assert!(store.load("openai").unwrap().is_none());

        // Insert two distinct API-key accounts with labels, custom base_url, and headers.
        let mut h1 = BTreeMap::new();
        h1.insert("X-Tenant".into(), "secret-tenant-1".into());
        let id1 = store
            .save_account(
                "anthropic",
                &AC::Api {
                    token: "sk-ant-work-secret".into(),
                },
                SaveAccountOptions {
                    mode: SaveAccountMode::InsertNew,
                    label: Some("work".into()),
                    base_url: Some("https://relay-a.example.com/v1/".into()),
                    headers: h1,
                },
            )
            .unwrap();
        assert_eq!(id1, 1);

        let id2 = store
            .save_account(
                "anthropic",
                &AC::Api {
                    token: "sk-ant-backup-secret".into(),
                },
                SaveAccountOptions {
                    mode: SaveAccountMode::InsertNew,
                    label: Some("backup".into()),
                    base_url: Some("https://relay-b.example.com:8443/api".into()),
                    headers: BTreeMap::new(),
                },
            )
            .unwrap();
        assert_eq!(id2, 2);

        // Distinct label on ReplaceOrInsert allocates a third slot instead of overwriting.
        let id3 = store
            .save_account(
                "anthropic",
                &AC::Api {
                    token: "sk-ant-third-secret".into(),
                },
                SaveAccountOptions {
                    mode: SaveAccountMode::ReplaceOrInsert,
                    label: Some("team-3".into()),
                    base_url: None,
                    headers: BTreeMap::new(),
                },
            )
            .unwrap();
        assert_eq!(id3, 3);

        // Duplicate label with InsertNew is rejected.
        let dup = store.save_account(
            "anthropic",
            &AC::Api {
                token: "sk-ant-dup".into(),
            },
            SaveAccountOptions {
                mode: SaveAccountMode::InsertNew,
                label: Some("work".into()),
                base_url: None,
                headers: BTreeMap::new(),
            },
        );
        assert_eq!(dup.unwrap_err().kind(), EK::AlreadyExists);

        // Invalid / all-numeric labels are rejected.
        for bad in ["", "123", "Work", "-bad", "a/b", "a b"] {
            assert!(
                validate_account_label(bad).is_err(),
                "expected err for {bad:?}"
            );
        }
        // Invalid base URLs (credentials in URL, non-http scheme) are rejected.
        for bad_url in [
            "ftp://example.com",
            "https://user:pass@example.com/v1",
            "not-a-url",
        ] {
            let err = store
                .save_account(
                    "anthropic",
                    &AC::Api {
                        token: "sk-ant-badurl".into(),
                    },
                    SaveAccountOptions {
                        mode: SaveAccountMode::InsertNew,
                        label: Some("badurl".into()),
                        base_url: Some(bad_url.into()),
                        headers: BTreeMap::new(),
                    },
                )
                .unwrap_err();
            assert_eq!(err.kind(), EK::InvalidInput, "bad_url={bad_url}");
        }

        // Activate by label and by numeric ID; reject unknown ref.
        assert_eq!(store.activate_by_ref("anthropic", "work").unwrap(), 1);
        assert_eq!(
            store.load("anthropic").unwrap().unwrap().access_token(),
            "sk-ant-work-secret"
        );
        assert_eq!(store.activate_by_ref("anthropic", "2").unwrap(), 2);
        assert_eq!(
            store.load("anthropic").unwrap().unwrap().access_token(),
            "sk-ant-backup-secret"
        );
        assert_eq!(
            store
                .activate_by_ref("anthropic", "nonexistent")
                .unwrap_err()
                .kind(),
            EK::NotFound
        );

        // CachedAuth exposes all accounts with redacted metadata (no secrets, only host URL).
        let cache = cached_auth(dir.path());
        let meta = cache.accounts_meta("anthropic", true).unwrap();
        assert_eq!(meta.len(), 3);
        let debug_str = format!("{meta:?}");
        assert!(!debug_str.contains("sk-ant-work-secret"));
        assert!(!debug_str.contains("sk-ant-backup-secret"));
        assert!(!debug_str.contains("secret-tenant-1"));
        assert_eq!(meta[0].label.as_deref(), Some("work"));
        assert_eq!(
            meta[0].base_url_host.as_deref(),
            Some("https://relay-a.example.com")
        );
        assert_eq!(
            meta[1].base_url_host.as_deref(),
            Some("https://relay-b.example.com:8443")
        );
        assert!(meta[1].active);

        // Targeted credential_for works by numeric ID, label, and None (active).
        let by_label = cache
            .credential_for("anthropic", Some("work"), false)
            .unwrap()
            .unwrap();
        assert_eq!(by_label.id(), 1);
        assert_eq!(by_label.credential().access_token(), "sk-ant-work-secret");
        assert_eq!(by_label.base_url(), Some("https://relay-a.example.com/v1"));
        assert_eq!(
            by_label.headers().get("X-Tenant").map(String::as_str),
            Some("secret-tenant-1")
        );
        let by_active = cache
            .credential_for("anthropic", None, false)
            .unwrap()
            .unwrap();
        assert_eq!(by_active.id(), 2);

        // Refresh locks are distinct per (provider, account_id).
        let lock1 = cache.refresh_lock_for("anthropic", 1);
        let lock2 = cache.refresh_lock_for("anthropic", 2);
        assert!(!Arc::ptr_eq(&lock1, &lock2));
        assert!(Arc::ptr_eq(&lock1, &cache.refresh_lock_for("anthropic", 1)));
    }

    #[test]
    fn legacy_auth_json_deserializes_and_oauth_refresh_preserves_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = auth_file_in(dir.path());
        fs::write(
            &path,
            serde_json::json!({
                "openai": { "type": "api", "token": "sk-legacy-single" },
                "anthropic": {
                    "active": 1,
                    "accounts": {
                        "1": {
                            "type": "oauth",
                            "oauth_type": "claude-plan",
                            "access_token": "old-access",
                            "refresh_token": "old-refresh",
                            "expires_at": "2020-01-01T00:00:00Z"
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let store = JsonFileCredentialStore::new(path);
        assert_eq!(
            store.load("openai").unwrap().unwrap().access_token(),
            "sk-legacy-single"
        );
        let old_oauth = store
            .load("anthropic")
            .unwrap()
            .unwrap()
            .oauth()
            .unwrap()
            .clone();

        store
            .save_login(
                "anthropic",
                &AC::OAuth(old_oauth.clone()),
                SaveAccountOptions {
                    label: Some("pro-acct".into()),
                    base_url: Some("https://custom.anthropic.example/v1".into()),
                    ..Default::default()
                },
                Some(1),
                None,
                None,
            )
            .unwrap();
        let mut next_oauth = old_oauth.clone();
        next_oauth.access_token = "new-access".into();
        next_oauth.expires_at = "2099-01-01T00:00:00Z".into();
        assert!(
            store
                .save_refresh_for("anthropic", Some(1), &old_oauth, next_oauth)
                .unwrap()
        );

        let accounts = store.accounts("anthropic").unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].label.as_deref(), Some("pro-acct"));
        assert_eq!(
            accounts[0].base_url.as_deref(),
            Some("https://custom.anthropic.example/v1")
        );
        assert_eq!(accounts[0].credential.access_token(), "new-access");
    }

    #[test]
    fn replace_or_insert_preserves_named_accounts_metadata_and_merges_headers_case_insensitively() {
        use reqwest::header::{HeaderMap, HeaderName};

        let root = tempfile::tempdir().unwrap();
        let store_in = |sub: &str| {
            let p = root.path().join(sub);
            fs::create_dir_all(&p).unwrap();
            JsonFileCredentialStore::new(auth_file_in(&p))
        };

        // 1. Unlabeled ReplaceOrInsert preserves named API accounts and replaces only the unlabeled slot.
        {
            let store = store_in("unlabeled");
            let mut hdrs = BTreeMap::new();
            hdrs.insert("X-Tenant".into(), "acme".into());
            let named_id = store
                .save_account(
                    "openai",
                    &AC::Api {
                        token: "sk-named-work".into(),
                    },
                    SaveAccountOptions {
                        mode: SaveAccountMode::ReplaceOrInsert,
                        label: Some("work".into()),
                        base_url: Some("https://relay.example/v1".into()),
                        headers: hdrs.clone(),
                    },
                )
                .unwrap();
            assert_eq!(named_id, 1);
            assert_eq!(
                store
                    .save(
                        "openai",
                        &AC::Api {
                            token: "sk-plain-1".into(),
                        },
                    )
                    .unwrap(),
                2
            );
            assert_eq!(
                store
                    .save(
                        "openai",
                        &AC::Api {
                            token: "sk-plain-2".into(),
                        },
                    )
                    .unwrap(),
                2
            );
            let accounts = store.accounts("openai").unwrap();
            assert_eq!(accounts.len(), 2);
            let work = accounts.iter().find(|a| a.id == 1).unwrap();
            assert_eq!(work.label.as_deref(), Some("work"));
            assert_eq!(work.base_url.as_deref(), Some("https://relay.example/v1"));
            assert_eq!(work.headers, hdrs);
            assert_eq!(work.credential.access_token(), "sk-named-work");
            let plain = accounts.iter().find(|a| a.id == 2).unwrap();
            assert_eq!(plain.label, None);
            assert_eq!(plain.base_url, None);
            assert!(plain.headers.is_empty());
            assert_eq!(plain.credential.access_token(), "sk-plain-2");
            assert!(plain.active);
        }

        // 2. ReplaceOrInsert overrides account headers case-insensitively and deduplicates incoming header names.
        for (idx, (old_name, new_name)) in [
            ("x-relay-tenant", "X-Relay-Tenant"),
            ("X-Relay-Tenant", "x-relay-tenant"),
        ]
        .into_iter()
        .enumerate()
        {
            let store = store_in(&format!("override-{idx}"));
            let id = store
                .save_account(
                    "openai",
                    &AC::Api {
                        token: "old".into(),
                    },
                    SaveAccountOptions {
                        mode: SaveAccountMode::InsertNew,
                        label: Some("work".into()),
                        headers: BTreeMap::from([
                            (old_name.into(), "old".into()),
                            ("X-Other".into(), "keep".into()),
                        ]),
                        ..Default::default()
                    },
                )
                .unwrap();
            assert_eq!(
                store
                    .save_account(
                        "openai",
                        &AC::Api {
                            token: "new".into()
                        },
                        SaveAccountOptions {
                            label: Some("work".into()),
                            headers: BTreeMap::from([(new_name.into(), "new".into())]),
                            ..Default::default()
                        },
                    )
                    .unwrap(),
                id
            );

            let account = store.accounts("openai").unwrap().remove(0);
            let mut effective = HeaderMap::new();
            for (name, value) in &account.headers {
                effective.insert(
                    HeaderName::from_bytes(name.as_bytes()).unwrap(),
                    value.parse().unwrap(),
                );
            }
            assert_eq!(
                effective["x-relay-tenant"], "new",
                "{old_name} -> {new_name}"
            );
            assert_eq!(
                account.headers,
                BTreeMap::from([
                    (new_name.into(), "new".into()),
                    ("X-Other".into(), "keep".into()),
                ]),
                "{old_name} -> {new_name}"
            );
        }

        let dedup_store = store_in("dedup");
        for mode in [SaveAccountMode::InsertNew, SaveAccountMode::ReplaceOrInsert] {
            dedup_store
                .save_account(
                    "openai",
                    &AC::Api {
                        token: "key".into(),
                    },
                    SaveAccountOptions {
                        mode,
                        label: Some("work".into()),
                        headers: BTreeMap::from([
                            ("X-Relay-Tenant".into(), "first".into()),
                            ("x-relay-tenant".into(), "last".into()),
                        ]),
                        ..Default::default()
                    },
                )
                .unwrap();
            assert_eq!(
                dedup_store.accounts("openai").unwrap()[0].headers,
                BTreeMap::from([("x-relay-tenant".into(), "last".into())]),
                "{mode:?}"
            );
        }

        // 3. ReplaceOrInsert keeps matched account metadata across OAuth re-login and API key rotation.
        let oauth = |access: &str| {
            AC::OAuth(OAuthCredential {
                oauth_type: "claude-plan".into(),
                client_id: None,
                access_token: access.into(),
                refresh_token: format!("{access}-refresh"),
                expires_at: "2099-01-01T00:00:00Z".into(),
                account_id: Some("acct-42".into()),
                id_token: None,
            })
        };
        let hdrs = BTreeMap::from([("x-relay-tenant".to_owned(), "t1".to_owned())]);
        let relay = SaveAccountOptions {
            mode: SaveAccountMode::InsertNew,
            label: Some("work".into()),
            base_url: Some("https://relay.example.com/v1".into()),
            headers: hdrs.clone(),
        };

        let store = store_in("oauth-match");
        store
            .save(
                "anthropic",
                &AC::Api {
                    token: "sk-default".into(),
                },
            )
            .unwrap();
        store
            .save_account("anthropic", &oauth("tok-old"), relay.clone())
            .unwrap();
        let id = store
            .save_account(
                "anthropic",
                &oauth("tok-new"),
                SaveAccountOptions::default(),
            )
            .unwrap();
        assert_eq!(id, 2);
        let a = store.accounts("anthropic").unwrap().remove(1);
        assert_eq!(a.credential.access_token(), "tok-new");
        assert_eq!(a.label.as_deref(), Some("work"));
        assert_eq!(a.base_url.as_deref(), Some("https://relay.example.com/v1"));
        assert_eq!(a.headers, hdrs);

        let store = store_in("rotate");
        store
            .save_account(
                "openai",
                &AC::Api {
                    token: "sk-old".into(),
                },
                relay,
            )
            .unwrap();
        store
            .save_account(
                "openai",
                &AC::Api {
                    token: "sk-new".into(),
                },
                SaveAccountOptions {
                    label: Some("work".into()),
                    headers: BTreeMap::from([("x-extra".to_owned(), "1".to_owned())]),
                    ..Default::default()
                },
            )
            .unwrap();
        let a = store.accounts("openai").unwrap().remove(0);
        assert_eq!(a.credential.access_token(), "sk-new");
        assert_eq!(a.base_url.as_deref(), Some("https://relay.example.com/v1"));
        assert_eq!(
            a.headers,
            BTreeMap::from([
                ("x-extra".to_owned(), "1".to_owned()),
                ("x-relay-tenant".to_owned(), "t1".to_owned()),
            ])
        );
    }
}
