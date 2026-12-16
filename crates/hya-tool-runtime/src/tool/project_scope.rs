use std::{
    collections::HashMap,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    sync::{LazyLock, PoisonError, RwLock},
    time::{Duration, Instant},
};

use crate::tool::{
    path::{absolutize, display_path, normalize},
    permission::{Action, PermissionError, PermissionPlane, Resource},
    tool::ToolCtx,
};

const ROOT_CACHE_TTL: Duration = Duration::from_millis(250);
static ROOT_CANON_CACHE: LazyLock<RwLock<HashMap<PathBuf, (Instant, PathBuf)>>> =
    LazyLock::new(RwLock::default);

fn resolve_root_cached(root: &Path) -> PathBuf {
    let now = Instant::now();
    if let Some((at, resolved)) = ROOT_CANON_CACHE
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .get(root)
        && now.saturating_duration_since(*at) < ROOT_CACHE_TTL
    {
        return resolved.clone();
    }
    let resolved = resolve_path(root).unwrap_or_else(|_| root.to_path_buf());
    let mut cache = ROOT_CANON_CACHE
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    if cache.len() >= 128 {
        cache.clear();
    }
    cache.insert(root.to_path_buf(), (now, resolved.clone()));
    resolved
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectScope {
    workdir: PathBuf,
    roots: Vec<PathBuf>,
    lexical_roots: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unresolved {
    Loop,
    Other,
}

impl ProjectScope {
    pub fn new(workdir: &Path, roots: &[PathBuf]) -> Self {
        let workdir = normalize(&absolutize(workdir));
        let slice = if roots.is_empty() {
            std::slice::from_ref(&workdir)
        } else {
            roots
        };
        let lexical_roots: Vec<_> = slice.iter().map(|r| normalize(&workdir.join(r))).collect();
        let roots = lexical_roots
            .iter()
            .map(|r| resolve_root_cached(r))
            .collect();
        Self {
            workdir,
            roots,
            lexical_roots,
        }
    }
    pub fn for_ctx(ctx: &ToolCtx) -> Self {
        Self::new(&ctx.workdir, &ctx.roots)
    }
    getters! { pub fn roots -> &[PathBuf]: |s| &s.roots; }
    pub fn contains(&self, path: &Path) -> bool {
        let c = self.workdir.join(path);
        self.contains_resolved(&c, resolve_path(&c).as_deref())
    }
    pub(crate) fn contains_resolved(&self, cand: &Path, res: Result<&Path, &Unresolved>) -> bool {
        match res {
            Ok(p) => self.roots.iter().any(|r| p.starts_with(r)),
            Err(Unresolved::Loop) => {
                let lex = normalize(cand);
                self.roots
                    .iter()
                    .chain(&self.lexical_roots)
                    .any(|r| lex.starts_with(r))
            }
            Err(Unresolved::Other) => false,
        }
    }
    fn canonical(&self, p: &Path) -> PathBuf {
        let c = self.workdir.join(p);
        resolve_path(&c).unwrap_or_else(|_| normalize(&c))
    }
    pub fn outside_dir_pattern(&self, p: &Path) -> String {
        let parent = self.canonical(p);
        display_path(&parent.parent().unwrap_or(Path::new("/")).join("*"))
    }
    pub fn outside_directory_pattern(&self, d: &Path) -> String {
        display_path(&self.canonical(d).join("*"))
    }
    pub async fn authorize(
        &self,
        perm: &PermissionPlane,
        p: &Path,
        pat: impl FnOnce(&Self) -> String,
    ) -> Result<(), PermissionError> {
        if self.contains(p) {
            return Ok(());
        }
        perm.assert(Action::ExternalDirectory, Resource::Path(pat(self)))
            .await
    }
}

pub fn resolve_path(path: &Path) -> Result<PathBuf, Unresolved> {
    resolve(path, 40)
}

fn resolve(path: &Path, hops: usize) -> Result<PathBuf, Unresolved> {
    let missing = |k| matches!(k, ErrorKind::NotFound | ErrorKind::NotADirectory);
    match std::fs::canonicalize(path) {
        Ok(c) => Ok(c),
        Err(e) if missing(e.kind()) => {
            let Some(Component::Normal(name)) = path.components().next_back() else {
                return Err(Unresolved::Other);
            };
            let parent = path.parent().ok_or(Unresolved::Other)?;
            match std::fs::symlink_metadata(path) {
                Ok(m) if m.file_type().is_symlink() => {
                    let h = hops.checked_sub(1).ok_or(Unresolved::Loop)?;
                    let t = std::fs::read_link(path).map_err(|_| Unresolved::Other)?;
                    resolve(&resolve(parent, h)?.join(t), h)
                }
                Err(e) if missing(e.kind()) => Ok(resolve(parent, hops)?.join(name)),
                _ => Err(Unresolved::Other),
            }
        }
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => Err(Unresolved::Loop),
        Err(_) => Err(Unresolved::Other),
    }
}
