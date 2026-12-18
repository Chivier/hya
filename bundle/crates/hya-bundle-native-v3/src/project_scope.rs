//! Project-root path boundary shared by the builtin file tools (ADR-0026).
//!
//! A session may touch files inside any of its Project's roots without an
//! `ExternalDirectory` ask. [`ProjectScope`] answers "is this path inside?"
//! after resolving symlinks, so a link inside a root that points elsewhere is
//! judged by where it lands, and a link elsewhere that points into a root is
//! inside.

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use crate::path::{absolutize, display_path};

/// Maximum number of dangling symlinks followed while judging one path.
const MAX_SYMLINK_HOPS: usize = 40;

/// The set of directories a session may touch without asking.
///
/// Built from a call's workspace roots, or its workdir when it has no roots.
/// Roots are canonicalized once at construction;
/// a root that cannot be resolved keeps its lexical absolute form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectScope {
    workdir: PathBuf,
    roots: Vec<PathBuf>,
    lexical_roots: Vec<PathBuf>,
}

impl ProjectScope {
    /// Build a scope from a workdir and ordered roots.
    ///
    /// # Parameters
    /// - `workdir`: Directory relative paths resolve against; a relative
    ///   workdir resolves against the process working directory.
    /// - `roots`: Workspace roots; when empty, the workdir is the only root.
    ///
    /// # Returns
    /// A scope whose roots are canonical where they exist.
    #[must_use]
    pub fn new(workdir: &Path, roots: &[PathBuf]) -> Self {
        let workdir = lexical_absolute(&absolutize(workdir));
        let roots = if roots.is_empty() {
            std::slice::from_ref(&workdir)
        } else {
            roots
        };
        let lexical_roots: Vec<PathBuf> = roots
            .iter()
            .map(|root| lexical_absolute(&workdir.join(root)))
            .collect();
        let roots = lexical_roots
            .iter()
            .map(|root| resolve_path(root).unwrap_or_else(|_| root.clone()))
            .collect();
        Self {
            workdir,
            roots,
            lexical_roots,
        }
    }

    /// Whether `path` lies inside any root once symlinks are resolved.
    ///
    /// A relative `path` resolves against the workdir. A path that does not
    /// exist yet is judged by its nearest existing ancestor with the missing
    /// remainder re-appended. A `..` in that remainder or an unreadable
    /// ancestor makes the path outside. A symlink loop names no file at all,
    /// so it is judged lexically and left to the tool to report.
    #[must_use]
    pub fn contains(&self, path: &Path) -> bool {
        let candidate = self.workdir.join(path);
        match resolve_path(&candidate) {
            Ok(resolved) => self.roots.iter().any(|root| resolved.starts_with(root)),
            Err(Unresolved::Loop) => {
                let lexical = lexical_absolute(&candidate);
                self.roots
                    .iter()
                    .chain(&self.lexical_roots)
                    .any(|root| lexical.starts_with(root))
            }
            Err(Unresolved::Other) => false,
        }
    }

    /// The `ExternalDirectory` resource for a file path: the canonical
    /// directory the file lives in, followed by `/*`.
    ///
    /// The path is resolved like [`Self::contains`] (symlinks followed, a
    /// missing tail re-appended to its nearest existing ancestor) before its
    /// parent is taken, so a file reached through a symlinked directory, or a
    /// file that is itself a symlink, names the directory it really lives in.
    /// A path that cannot be resolved falls back to its lexical form.
    #[must_use]
    pub fn outside_dir_pattern(&self, path: &Path) -> String {
        let resolved = self.canonical(path);
        let parent = resolved
            .parent()
            .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
        display_path(&parent.join("*"))
    }

    /// The `ExternalDirectory` resource for a directory path: the canonical
    /// directory itself followed by `/*`.
    #[must_use]
    pub fn outside_directory_pattern(&self, directory: &Path) -> String {
        display_path(&self.canonical(directory).join("*"))
    }

    /// `path` resolved against the workdir with symlinks followed, or its
    /// lexical absolute form when it cannot be resolved.
    fn canonical(&self, path: &Path) -> PathBuf {
        let candidate = self.workdir.join(path);
        resolve_path(&candidate).unwrap_or_else(|_| lexical_absolute(&candidate))
    }
}

enum Unresolved {
    Loop,
    Other,
}

fn resolve_path(path: &Path) -> Result<PathBuf, Unresolved> {
    resolve(path, MAX_SYMLINK_HOPS)
}

fn resolve(path: &Path, hops: usize) -> Result<PathBuf, Unresolved> {
    match std::fs::canonicalize(path) {
        Ok(canonical) => Ok(canonical),
        Err(error) if is_missing(error.kind()) => resolve_missing(path, hops),
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => Err(Unresolved::Loop),
        Err(_) => Err(Unresolved::Other),
    }
}

/// Resolve a path whose canonicalization reported a missing component.
fn resolve_missing(path: &Path, hops: usize) -> Result<PathBuf, Unresolved> {
    let Some(Component::Normal(name)) = path.components().next_back() else {
        return Err(Unresolved::Other);
    };
    let parent = path.parent().ok_or(Unresolved::Other)?;
    match std::fs::symlink_metadata(path) {
        // A dangling symlink: judge where it would land, not where it sits.
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let hops = hops.checked_sub(1).ok_or(Unresolved::Loop)?;
            let target = std::fs::read_link(path).map_err(|_| Unresolved::Other)?;
            let base = resolve(parent, hops)?;
            resolve(&base.join(target), hops)
        }
        Ok(_) => Err(Unresolved::Other),
        Err(error) if is_missing(error.kind()) => Ok(resolve(parent, hops)?.join(name)),
        Err(_) => Err(Unresolved::Other),
    }
}

fn is_missing(kind: ErrorKind) -> bool {
    matches!(kind, ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// Lexically drop `.` and fold `..`, never above the root.
fn lexical_absolute(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn scope_follows_dangling_links_and_names_the_destination_directory() -> std::io::Result<()> {
        let tree = tempfile::tempdir()?;
        let root = tree.path().canonicalize()?.join("root");
        let outside = root.with_file_name("outside");
        std::fs::create_dir(&root)?;
        std::fs::create_dir(&outside)?;
        symlink(outside.join("missing"), root.join("link"))?;
        symlink(root.join("missing"), outside.join("link"))?;

        let scope = ProjectScope::new(&root, &[]);
        assert!(scope.contains(Path::new("new/file")));
        assert!(scope.contains(&outside.join("link")));
        assert!(!scope.contains(Path::new("link")));
        assert_eq!(
            scope.outside_dir_pattern(Path::new("link")),
            display_path(&outside.join("*")),
        );
        Ok(())
    }
}
