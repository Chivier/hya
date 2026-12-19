use hashlink::LinkedHashMap;
use hya_domain::domain::ProjectId;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CatalogScope {
    Global,
    Directory(PathBuf),
    Project { id: ProjectId, roots: Vec<PathBuf> },
}
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ScopeKey {
    Global,
    Directory(PathBuf),
    Project(ProjectId),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CatalogScopeCacheConfig {
    pub max_directory_scopes: usize,
    pub max_project_scopes: usize,
    pub idle_ttl: Duration,
}
type Tier = (HashMap<ScopeKey, usize>, LinkedHashMap<ScopeKey, Instant>);
#[derive(Default)]
pub struct ScopeCache {
    admission: RwLock<()>,
    state: Mutex<(CatalogScopeCacheConfig, [Tier; 2])>,
}
#[derive(Clone)]
pub struct ScopePin(Arc<ScopeLease>);
struct ScopeLease(Arc<ScopeCache>, ScopeKey);

impl CatalogScope {
    pub fn key(&self) -> ScopeKey {
        match self {
            Self::Global => ScopeKey::Global,
            Self::Directory(p) => ScopeKey::Directory(p.clone()),
            Self::Project { id, .. } => ScopeKey::Project(*id),
        }
    }
    /// A caller-supplied pin must never select a different scope's overlay.
    pub(crate) fn matches_key(&self, key: &ScopeKey) -> bool {
        match (self, key) {
            (Self::Global, ScopeKey::Global) => true,
            (Self::Directory(dir), ScopeKey::Directory(path)) => dir == path,
            (Self::Project { id, .. }, ScopeKey::Project(project)) => id == project,
            _ => false,
        }
    }
    pub fn project_id(&self) -> Option<ProjectId> {
        match self {
            Self::Project { id, .. } => Some(*id),
            _ => None,
        }
    }
    pub fn roots(&self) -> &[PathBuf] {
        match self {
            Self::Global => &[],
            Self::Directory(p) => std::slice::from_ref(p),
            Self::Project { roots, .. } => roots,
        }
    }
    pub fn project_roots(&self) -> &[PathBuf] {
        match self {
            Self::Project { roots, .. } => roots,
            _ => &[],
        }
    }
}
impl std::fmt::Display for ScopeKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Global => f.write_str("global"),
            Self::Directory(p) => write!(f, "directory:{}", p.display()),
            Self::Project(id) => write!(f, "project:{id}"),
        }
    }
}
impl Default for CatalogScopeCacheConfig {
    fn default() -> Self {
        Self {
            max_directory_scopes: 1024,
            max_project_scopes: 32,
            idle_ttl: Duration::from_secs(1800),
        }
    }
}
impl Drop for ScopeLease {
    fn drop(&mut self) {
        let mut s = mlock(&self.0.state);
        let t = &mut s.1[tier_idx(&self.1).unwrap_or_else(|| unreachable!("global"))];
        let n =
            t.0.get_mut(&self.1)
                .unwrap_or_else(|| unreachable!("pinned"));
        *n -= 1;
        if *n == 0 {
            t.0.remove(&self.1);
            // An equivalent map key can use a different spelling of a directory.
            // Preserve the last lease's original path in the idle queue.
            let key = std::mem::replace(&mut self.1, ScopeKey::Global);
            t.1.insert(key, Instant::now());
        }
    }
}
impl ScopePin {
    pub fn key(&self) -> &ScopeKey {
        &self.0.1
    }
}
impl ScopeCache {
    pub fn admit(&self) -> RwLockReadGuard<'_, ()> {
        self.admission
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }
    pub fn set_config(&self, cfg: CatalogScopeCacheConfig) {
        mlock(&self.state).0 = cfg;
    }
    pub fn pin(self: &Arc<Self>, k: ScopeKey, _: &RwLockReadGuard<'_, ()>) -> Option<ScopePin> {
        let idx = tier_idx(&k)?;
        let mut s = mlock(&self.state);
        let t = &mut s.1[idx];
        if let Some(count) = t.0.get_mut(&k) {
            *count += 1;
        } else {
            t.1.remove(&k);
            t.0.insert(k.clone(), 1);
        }
        Some(ScopePin(Arc::new(ScopeLease(Arc::clone(self), k))))
    }
    pub fn evict<T>(&self, f: impl FnOnce(Vec<ScopeKey>, &RwLockWriteGuard<'_, ()>) -> T) -> T {
        let g = self
            .admission
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let victims = {
            let mut s = mlock(&self.state);
            let (mut out, now, cfg) = (Vec::new(), Instant::now(), s.0);
            for (t, max) in
                s.1.iter_mut()
                    .zip([cfg.max_directory_scopes, cfg.max_project_scopes])
            {
                while t.1.front().is_some_and(|(_, idle)| {
                    t.0.len() + t.1.len() > max || now - *idle >= cfg.idle_ttl
                }) {
                    if let Some((k, _)) = t.1.pop_front() {
                        out.push(k);
                    }
                }
            }
            out
        };
        f(victims, &g)
    }
}
fn mlock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
fn tier_idx(k: &ScopeKey) -> Option<usize> {
    match k {
        ScopeKey::Global => None,
        ScopeKey::Directory(_) => Some(0),
        ScopeKey::Project(_) => Some(1),
    }
}
pub fn inert_catalog_dirs<'a>(w: Option<&'a Path>, rs: &'a [PathBuf]) -> Vec<&'a Path> {
    let mut seen = HashSet::new();
    w.into_iter()
        .chain(rs.iter().map(PathBuf::as_path))
        .filter(|d| seen.insert(*d))
        .collect()
}
pub fn trusted_workdir(w: &Path, rs: &[PathBuf], tr: &[PathBuf]) -> bool {
    let Ok(dir) = w.canonicalize() else {
        return false;
    };
    if tr.is_empty() {
        return false;
    }
    rs.iter()
        .filter_map(|r| {
            r.canonicalize()
                .ok()
                .filter(|c| dir.starts_with(c))
                .map(|c| (r, c))
        })
        .max_by_key(|(_, c)| c.components().count())
        .is_some_and(|(r, _)| tr.contains(r))
}
pub fn canonical_project_path(path: &Path) -> std::io::Result<PathBuf> {
    let (abs, mut missing) = (std::path::absolute(path)?, Vec::new());
    for p in abs.ancestors() {
        match p.canonicalize() {
            Ok(mut r) => {
                missing.into_iter().rev().for_each(|c| r.push(c));
                return Ok(r);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing.push(p.file_name().ok_or(e)?)
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!("an absolute path has a root")
}
#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    #[test]
    fn scope_cache_respects_pins_and_capacity_lru() {
        let c = Arc::new(ScopeCache::default());
        c.set_config(CatalogScopeCacheConfig {
            max_directory_scopes: 1,
            max_project_scopes: 1,
            idle_ttl: Duration::from_secs(60),
        });
        let (a, b) = (
            ScopeKey::Directory("/a".into()),
            ScopeKey::Directory("/b".into()),
        );
        let pa = {
            let g = c.admit();
            assert!(c.pin(ScopeKey::Global, &g).is_none());
            c.pin(a.clone(), &g).unwrap()
        };
        let pb = {
            let g = c.admit();
            c.pin(b.clone(), &g).unwrap()
        };
        assert!(c.evict(|v, _| v).is_empty());
        drop(pa);
        assert_eq!(c.evict(|v, _| v), vec![a]);
        drop(pb);
        assert!(c.evict(|v, _| v).is_empty());
    }
    #[test]
    fn repeated_pins_keep_a_scope_live_until_its_last_lease_drops() {
        let cache = Arc::new(ScopeCache::default());
        cache.set_config(CatalogScopeCacheConfig {
            max_directory_scopes: 0,
            ..Default::default()
        });
        let key = ScopeKey::Directory("/work".into());
        let pin = || cache.pin(key.clone(), &cache.admit()).unwrap();
        let (first, second) = (pin(), pin());
        let retained = second.clone();
        drop((first, second));
        assert!(cache.evict(|keys, _| keys).is_empty());
        drop(retained);
        let again = pin();
        assert!(cache.evict(|keys, _| keys).is_empty());
        drop(again);
        assert_eq!(cache.evict(|keys, _| keys), [key]);
    }

    #[test]
    fn equivalent_directories_keep_the_last_released_path_spelling() {
        let cache = Arc::new(ScopeCache::default());
        cache.set_config(CatalogScopeCacheConfig {
            max_directory_scopes: 0,
            ..Default::default()
        });
        let pin = |dir: &str| {
            cache
                .pin(ScopeKey::Directory(dir.into()), &cache.admit())
                .unwrap()
        };
        let (first, last) = (pin("/work"), pin("/work/"));
        drop(first);
        assert!(cache.evict(|keys, _| keys).is_empty());
        drop(last);
        let keys = cache.evict(|keys, _| keys);
        let [ScopeKey::Directory(dir)] = keys.as_slice() else {
            panic!("expected one directory")
        };
        assert_eq!(dir.as_os_str(), "/work/");
    }

    #[test]
    fn trusted_workdir_prefers_most_specific_root() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path().join("outer");
        let inner = outer.join("inner");
        let work = inner.join("pkg");
        std::fs::create_dir_all(&work).unwrap();
        assert!(!trusted_workdir(
            &work,
            &[outer.clone(), inner.clone()],
            std::slice::from_ref(&outer)
        ));
        assert!(trusted_workdir(&work, &[outer, inner.clone()], &[inner]));
    }
}
