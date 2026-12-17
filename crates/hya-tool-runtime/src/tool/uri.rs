//! Handle values, scheme registration and file-backed artifacts.
//! Reading or writing through a router is implemented in the dispatch module.
mod dispatch;

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
use std::{
    collections::BTreeMap,
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read as _, Write as _},
    path::{Path, PathBuf},
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use futures::future::BoxFuture;
use hya_domain::domain::{ActorClaim, SessionId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::tool::{
    SkillPlane,
    path::{MAX_FILE_URI_BODY, open_regular_file},
};

static NEXT_ARTIFACT_SEQ: AtomicU64 = AtomicU64::new(0);

str_enum! { #[derive(Clone, Copy, Debug, Eq, PartialEq)] pub enum HandleScheme { Artifact => "artifact", Skill => "skill", Local => "local" } }

#[derive(Debug, Error)]
pub enum HandleError {
    #[error("not an internal handle: {0}")]
    NotAHandle(String),
    #[error("unknown handle scheme: {0}://")]
    UnknownScheme(String),
    #[error("malformed handle path: {0}")]
    MalformedPath(String),
    #[error("malformed handle query: {0}")]
    MalformedQuery(String),
    #[error("unknown handle query key: {0}")]
    UnknownQueryKey(String),
    #[error("no resolver registered for {0}://")]
    NoResolver(HandleScheme),
    #[error("handle not found: {0}")]
    NotFound(String),
    #[error("{0}:// is read-only")]
    NotWritable(HandleScheme),
    #[error("{0}:// is read-only")]
    SchemeNotWritable(String),
    #[error("handle io: {0}")]
    Io(#[from] std::io::Error),
    #[error("handle permission denied: {0}")]
    PermissionDenied(String),
    #[error("handle error: {0}")]
    Handler(String),
}
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum SchemeRegistryError {
    #[error("scheme `{0}` is reserved for internal handles and cannot be registered")]
    ProtectedScheme(String),
    #[error("scheme `{scheme}` is already owned by `{owner}`")]
    AlreadyOwned { scheme: String, owner: String },
}
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum Projection {
    #[default]
    Whole,
    Lines {
        start: usize,
        end: Option<usize>,
    },
    Head {
        lines: usize,
    },
    Tail {
        lines: usize,
    },
    Search {
        query: String,
    },
    Grep {
        pattern: String,
    },
    Query {
        path: String,
    },
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WriteHandleOutcome {
    LocalPath(PathBuf),
    Handled(Value),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ArtifactMeta {
    pub id: ArtifactId,
    pub tool: String,
    pub media_type: String,
    pub bytes: u64,
    pub created_ms: u64,
}
#[derive(Clone, Debug, Default)]
pub struct ArtifactStore {
    root: PathBuf,
}
#[derive(Clone, Default)]
pub struct UriSchemaPlane {
    uri_handlers: Arc<BTreeMap<String, Arc<dyn DynamicUriHandler>>>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HandleRef {
    scheme: HandleScheme,
    path: String,
    projection: Projection,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SchemeBinding {
    owner: String,
    canonical_tool: String,
    writable: bool,
}
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SchemeRegistry {
    bindings: BTreeMap<String, SchemeBinding>,
}
pub struct DynamicUriCtx<'a> {
    pub session: Option<SessionId>,
    pub actor_claim: Option<ActorClaim>,
    pub workdir: &'a Path,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DynamicUriContent {
    pub body: String,
    pub media_type: String,
    pub metadata: Option<Value>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedHandle {
    pub body: String,
    pub scheme: String,
    pub media_type: String,
    pub metadata: Option<Value>,
    pub internal: Option<HandleScheme>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HandleContent {
    pub body: String,
    pub scheme: HandleScheme,
    pub media_type: String,
}
#[derive(Clone, Default)]
pub struct HandleRouter {
    artifacts: ArtifactStore,
    local_root: PathBuf,
    workdir: PathBuf,
    skills: SkillPlane,
    actor_claim: Option<ActorClaim>,
    dynamic_handlers: Arc<BTreeMap<String, Arc<dyn DynamicUriHandler>>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct ArtifactId(String);
impl ArtifactId {
    pub fn parse(t: &str) -> Result<Self, HandleError> {
        Self::try_from(t.to_owned())
    }
    getters! { pub fn as_str -> &str: |s| &s.0; }
}
impl TryFrom<String> for ArtifactId {
    type Error = HandleError;

    fn try_from(t: String) -> Result<Self, HandleError> {
        // Foreground Bash already persists large captures under this exact
        // basename. Reuse that file, its normal expiry and root checks.
        let bash = t
            .strip_prefix("tool_")
            .and_then(|s| s.strip_suffix(".txt"))
            .is_some_and(|s| {
                let mut fields = s.split('_');
                (0..3).all(|_| {
                    fields
                        .next()
                        .is_some_and(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()))
                }) && fields.next().is_none()
            });
        if !bash
            && (t.is_empty()
                || !t
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')))
        {
            return Err(HandleError::MalformedPath(t));
        }
        Ok(Self(t))
    }
}
impl fmt::Display for ArtifactId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl ArtifactMeta {
    getters! { pub fn handle -> String: |s| format!("artifact://{}", s.id); }
}

impl ArtifactStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
    getters! { pub fn root -> &Path: |s| &s.root; }
    pub fn store(
        &self,
        tool: &str,
        media_type: &str,
        body: &[u8],
    ) -> Result<ArtifactMeta, HandleError> {
        self.validate_root()?;
        let created_ms = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis()),
        )
        .unwrap_or(u64::MAX);
        let id = ArtifactId(format!(
            "{created_ms}-{}-{}",
            std::process::id(),
            NEXT_ARTIFACT_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let meta = ArtifactMeta {
            id: id.clone(),
            tool: tool.into(),
            media_type: media_type.into(),
            bytes: u64::try_from(body.len()).unwrap_or(u64::MAX),
            created_ms,
        };
        write_atomic(&self.root.join(id.as_str()), body)?;
        let enc = serde_json::to_vec(&meta)
            .map_err(|e| HandleError::MalformedPath(format!("encode artifact metadata: {e}")))?;
        write_atomic(&self.root.join(format!("{id}.meta.json")), &enc)?;
        Ok(meta)
    }
    fn validate_root(&self) -> Result<(), HandleError> {
        let hya = self
            .root
            .parent()
            .filter(|p| p.file_name().is_some_and(|name| name == ".hya"));
        for dir in hya.into_iter().chain(std::iter::once(self.root.as_path())) {
            match fs::symlink_metadata(dir) {
                Ok(meta) if meta.is_symlink() => {
                    return Err(HandleError::MalformedPath(dir.display().to_string()));
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    pub fn open_body(&self, id: &ArtifactId) -> Result<File, HandleError> {
        self.validate_root()?;
        let path = self.root.join(id.as_str());
        match fs::symlink_metadata(&path).and_then(|meta| open_regular_file(&path, &meta, false)) {
            Ok(file) => Ok(file),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Err(HandleError::NotFound(format!("artifact://{id}")))
            }
            Err(e) => Err(e.into()),
        }
    }
    pub fn load(&self, id: &ArtifactId) -> Result<(ArtifactMeta, String), HandleError> {
        let body = read_uri_body(
            self.open_body(id)?,
            format_args!("artifact://{id}"),
            "artifact URI body",
        )?;
        let body =
            String::from_utf8(body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let path = self.root.join(format!("{id}.meta.json"));
        let meta = match fs::symlink_metadata(&path)
            .and_then(|meta| open_regular_file(&path, &meta, false))
        {
            Ok(file) => {
                let bytes =
                    read_uri_body(file, format_args!("artifact://{id}"), "artifact metadata")?;
                serde_json::from_slice(&bytes).ok()
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let meta = meta.unwrap_or_else(|| ArtifactMeta {
            id: id.clone(),
            tool: String::new(),
            media_type: "text/plain".into(),
            bytes: body.len() as u64,
            created_ms: 0,
        });
        Ok((meta, body))
    }
    pub fn resolve(&self, id: &ArtifactId) -> Result<String, HandleError> {
        Ok(self.load(id)?.1)
    }
}

fn read_uri_body(file: File, uri: impl fmt::Display, kind: &str) -> Result<Vec<u8>, HandleError> {
    let too_large = || {
        HandleError::Handler(format!(
            "{uri} is larger than the {MAX_FILE_URI_BODY} byte {kind} limit"
        ))
    };
    if file.metadata()?.len() > MAX_FILE_URI_BODY {
        return Err(too_large());
    }
    let mut body = Vec::new();
    file.take(MAX_FILE_URI_BODY + 1).read_to_end(&mut body)?;
    if body.len() as u64 > MAX_FILE_URI_BODY {
        return Err(too_large());
    }
    Ok(body)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), HandleError> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let staged = dir.join(format!(
        ".{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("artifact")
    ));
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(true).write(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut f = opts.open(&staged)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&staged, path)?;
    Ok(())
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ArtifactPlane;
impl ArtifactPlane {
    pub fn store(&self, wd: &Path) -> ArtifactStore {
        ArtifactStore::new(wd.join(".hya/tool-output"))
    }
}

fn insert_uri_handler(
    hs: &mut Arc<BTreeMap<String, Arc<dyn DynamicUriHandler>>>,
    h: Arc<dyn DynamicUriHandler>,
) -> Result<(), SchemeRegistryError> {
    let s = h.scheme().to_string();
    if SchemeRegistry::is_internal_scheme(&s) {
        return Err(SchemeRegistryError::ProtectedScheme(s));
    }
    let m = Arc::make_mut(hs);
    if m.contains_key(&s) {
        return Err(SchemeRegistryError::AlreadyOwned {
            owner: format!("uri-handler:{s}"),
            scheme: s,
        });
    }
    m.insert(s, h);
    Ok(())
}

impl fmt::Debug for UriSchemaPlane {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UriSchemaPlane")
            .field("uri_schemes", &self.uri_handlers.keys().collect::<Vec<_>>())
            .finish()
    }
}
impl UriSchemaPlane {
    pub fn with_uri_handler(
        mut self,
        h: Arc<dyn DynamicUriHandler>,
    ) -> Result<Self, SchemeRegistryError> {
        insert_uri_handler(&mut self.uri_handlers, h)?;
        Ok(self)
    }
    getters! {
        pub fn is_empty -> bool: |s| s.uri_handlers.is_empty();
        pub fn uri_handlers -> &Arc<BTreeMap<String, Arc<dyn DynamicUriHandler>>>: |s| &s.uri_handlers;
    }
}

impl fmt::Display for HandleScheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Projection {
    fn parse(q: &str) -> Result<Self, HandleError> {
        let (k, v) = q
            .split_once('=')
            .filter(|(_, v)| !v.is_empty())
            .ok_or_else(|| HandleError::MalformedQuery(q.into()))?;
        let cnt = |s: &str| {
            s.parse::<usize>()
                .ok()
                .filter(|&n| n > 0)
                .ok_or_else(|| HandleError::MalformedQuery(s.into()))
        };
        match k {
            "lines" => match v.split_once('-') {
                None => Ok(Self::Lines {
                    start: cnt(v)?,
                    end: None,
                }),
                Some((s, e)) => {
                    let (start, end) = (cnt(s)?, cnt(e)?);
                    if end < start {
                        return Err(HandleError::MalformedQuery(format!("lines={v}")));
                    }
                    Ok(Self::Lines {
                        start,
                        end: Some(end),
                    })
                }
            },
            "head" => Ok(Self::Head { lines: cnt(v)? }),
            "tail" => Ok(Self::Tail { lines: cnt(v)? }),
            "search" if v.len() <= 1024 && v.chars().any(char::is_alphanumeric) => {
                Ok(Self::Search {
                    query: v.replace("%20", " "),
                })
            }
            "search" => Err(HandleError::MalformedQuery(
                "search needs words (up to 1024 bytes)".into(),
            )),
            "grep" => Ok(Self::Grep { pattern: v.into() }),
            "q" => Ok(Self::Query { path: v.into() }),
            o => Err(HandleError::UnknownQueryKey(o.into())),
        }
    }
    fn query(&self) -> String {
        match self {
            Self::Whole => String::new(),
            Self::Lines {
                start,
                end: Some(e),
            } => format!("?lines={start}-{e}"),
            Self::Lines { start, end: None } => format!("?lines={start}"),
            Self::Head { lines } => format!("?head={lines}"),
            Self::Tail { lines } => format!("?tail={lines}"),
            Self::Search { query } => format!("?search={query}"),
            Self::Grep { pattern } => format!("?grep={pattern}"),
            Self::Query { path } => format!("?q={path}"),
        }
    }
}

impl HandleRef {
    pub fn new(scheme: HandleScheme, path: impl Into<String>) -> Result<Self, HandleError> {
        let path = path.into();
        validate_path(&path)?;
        Ok(Self {
            scheme,
            path,
            projection: Projection::Whole,
        })
    }
    pub const fn scheme(&self) -> HandleScheme {
        self.scheme
    }
    pub const fn projection(&self) -> &Projection {
        &self.projection
    }
    getters! { pub fn path -> &str: |s| &s.path; }
    withers! { with_projection(p: Projection) => projection; }
    pub fn looks_like_handle(t: &str) -> bool {
        t.split_once("://")
            .is_some_and(|(s, _)| HandleScheme::parse(s).is_some())
    }
}
fn validate_path(p: &str) -> Result<(), HandleError> {
    if p.is_empty() || p.starts_with(['/', '\\']) || p.split(['/', '\\']).any(|x| x == "..") {
        return Err(HandleError::MalformedPath(p.into()));
    }
    Ok(())
}
impl FromStr for HandleRef {
    type Err = HandleError;
    fn from_str(t: &str) -> Result<Self, Self::Err> {
        let (s, rest) = t
            .split_once("://")
            .ok_or_else(|| HandleError::NotAHandle(t.into()))?;
        let scheme = HandleScheme::parse(s).ok_or_else(|| HandleError::UnknownScheme(s.into()))?;
        let (path, projection) = match rest.split_once('?') {
            Some((p, q)) => (p, Projection::parse(q)?),
            None => (rest, Projection::Whole),
        };
        validate_path(path)?;
        if matches!(projection, Projection::Search { .. }) && scheme != HandleScheme::Artifact {
            return Err(HandleError::MalformedQuery(
                "search requires artifact://".into(),
            ));
        }
        Ok(Self {
            scheme,
            path: path.into(),
            projection,
        })
    }
}
impl fmt::Display for HandleRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}://{}{}",
            self.scheme,
            self.path,
            self.projection.query()
        )
    }
}

impl SchemeBinding {
    pub fn new(
        owner: impl Into<String>,
        canonical_tool: impl Into<String>,
        writable: bool,
    ) -> Self {
        Self {
            owner: owner.into(),
            canonical_tool: canonical_tool.into(),
            writable,
        }
    }
    pub const fn writable(&self) -> bool {
        self.writable
    }
    getters! { pub fn owner -> &str: |s| &s.owner; pub fn canonical_tool -> &str: |s| &s.canonical_tool; }
}

impl SchemeRegistry {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn is_internal_scheme(s: &str) -> bool {
        matches!(s, "artifact" | "skill" | "local")
    }
    pub fn is_valid_scheme_token(s: &str) -> bool {
        s.len() >= 2
            && !s.contains("__")
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    }
    pub fn register(
        &mut self,
        s: impl Into<String>,
        b: SchemeBinding,
    ) -> Result<(), SchemeRegistryError> {
        let s = s.into();
        if Self::is_internal_scheme(&s) {
            return Err(SchemeRegistryError::ProtectedScheme(s));
        }
        if let Some(i) = self.bindings.get(&s) {
            return Err(SchemeRegistryError::AlreadyOwned {
                scheme: s,
                owner: i.owner.clone(),
            });
        }
        self.bindings.insert(s, b);
        Ok(())
    }
    pub fn resolve(&self, s: &str) -> Option<&SchemeBinding> {
        self.bindings.get(s)
    }
    getters! { pub fn bindings -> &BTreeMap<String, SchemeBinding>: |s| &s.bindings; }
}

pub trait DynamicUriHandler: Send + Sync {
    fn scheme(&self) -> &str;
    fn writable(&self) -> bool {
        false
    }
    fn read<'a>(
        &'a self,
        ctx: DynamicUriCtx<'a>,
        uri: &'a str,
    ) -> BoxFuture<'a, Result<DynamicUriContent, HandleError>>;
    fn write<'a>(
        &'a self,
        _: DynamicUriCtx<'a>,
        _: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, Result<Value, HandleError>> {
        Box::pin(async move { Err(HandleError::SchemeNotWritable(self.scheme().into())) })
    }
}

impl fmt::Debug for HandleRouter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HandleRouter")
            .field("artifacts", &self.artifacts)
            .field("local_root", &self.local_root)
            .field("workdir", &self.workdir)
            .field(
                "dynamic_schemes",
                &self.dynamic_handlers.keys().collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

impl HandleRouter {
    pub fn new(wd: impl Into<PathBuf>) -> Self {
        let workdir = wd.into();
        Self {
            artifacts: ArtifactStore::new(workdir.join(".hya/tool-output")),
            local_root: workdir.join(".hya/local"),
            workdir,
            skills: SkillPlane::default(),
            actor_claim: None,
            dynamic_handlers: Arc::default(),
        }
    }
    pub const fn with_actor_claim(mut self, c: Option<ActorClaim>) -> Self {
        self.actor_claim = c;
        self
    }
    withers! {
        with_artifacts(a: ArtifactStore) => artifacts;
        with_skills(s: SkillPlane) => skills;
        with_uri_handlers(h: Arc<BTreeMap<String, Arc<dyn DynamicUriHandler>>>) => dynamic_handlers;
    }
    getters! { pub fn artifacts -> &ArtifactStore: |s| &s.artifacts; }
    pub fn with_uri_handler(
        mut self,
        h: Arc<dyn DynamicUriHandler>,
    ) -> Result<Self, SchemeRegistryError> {
        insert_uri_handler(&mut self.dynamic_handlers, h)?;
        Ok(self)
    }
    pub fn has_uri_handler(&self, s: &str) -> bool {
        self.dynamic_handlers.contains_key(s)
    }
    pub fn uri_handler(&self, s: &str) -> Option<&Arc<dyn DynamicUriHandler>> {
        self.dynamic_handlers.get(s)
    }
}
