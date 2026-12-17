use std::{
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

use crate::tool::path::{absolutize, display_path, normalize};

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
            .map(|r| resolve_path(r).unwrap_or_else(|_| r.clone()))
            .collect();
        Self {
            workdir,
            roots,
            lexical_roots,
        }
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

#[cfg(all(test, unix))]
mod tests {
    use super::ProjectScope;
    use std::os::unix::fs::symlink;

    #[test]
    fn each_scope_resolves_its_own_roots_even_after_an_immediate_retarget() -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let first = root.join("first");
        let second = root.join("second");
        let link = root.join("project");
        std::fs::create_dir(&first)?;
        std::fs::create_dir(&second)?;
        symlink(&first, &link)?;
        let scope = || ProjectScope::new(&root, std::slice::from_ref(&link));
        let previous = scope();
        std::fs::remove_file(&link)?;
        symlink(&second, &link)?;
        let current = scope();
        assert!(previous.contains(&first));
        assert!(!previous.contains(&second));
        assert!(current.contains(&second));
        assert!(!current.contains(&first));
        Ok(())
    }
}
