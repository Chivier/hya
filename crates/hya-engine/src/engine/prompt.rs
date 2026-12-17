use std::path::{Path, PathBuf};

pub(crate) struct PromptEnv {
    pub platform: String,
    pub date: String,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContextFileEntry {
    pub path: PathBuf,
    pub scope: &'static str,
    pub bytes: u64,
}

fn canon(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}
pub(crate) fn today() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

// The session projection owns the initial context after first use. Discovery
// for a new session must observe its current roots and instruction files.
fn read_context_files(workdir: &Path, home: Option<&Path>) -> Vec<(String, String)> {
    context_file_entries_at(workdir, home)
        .into_iter()
        .filter_map(|entry| {
            let content = std::fs::read_to_string(&entry.path).ok()?;
            Some((entry.path.to_string_lossy().into_owned(), content))
        })
        .collect()
}

pub(crate) async fn discover_context_files_async(workdir: PathBuf) -> Vec<(String, String)> {
    let home = std::env::var_os("HOME");
    tokio::task::spawn_blocking(move || {
        read_context_files(&workdir, home.as_deref().map(Path::new))
    })
    .await
    .unwrap_or_default()
}

pub fn context_file_entries(workdir: &Path) -> Vec<ContextFileEntry> {
    context_file_entries_at(workdir, std::env::var_os("HOME").as_deref().map(Path::new))
}

fn context_file_entries_at(workdir: &Path, raw_home: Option<&Path>) -> Vec<ContextFileEntry> {
    let start = canon(workdir);
    let canonical_home = raw_home.map(canon);
    let homes = [raw_home, canonical_home.as_deref()];
    context_dirs(&start, homes)
        .into_iter()
        .rev()
        .filter_map(|dir| {
            let path = dir.join("AGENTS.md");
            let metadata = std::fs::metadata(&path).ok()?;
            if !metadata.is_file() {
                return None;
            }
            let scope = if homes.contains(&Some(dir)) {
                "user"
            } else if dir == start {
                "project"
            } else {
                "parent"
            };
            Some(ContextFileEntry {
                path,
                scope,
                bytes: metadata.len(),
            })
        })
        .collect()
}
fn context_dirs<'a>(start: &'a Path, homes: [Option<&Path>; 2]) -> Vec<&'a Path> {
    let mut dirs = Vec::new();
    for dir in start.ancestors() {
        dirs.push(dir);
        if homes.contains(&Some(dir)) {
            break;
        }
    }
    dirs
}
pub(crate) fn render_environment_and_context(
    env: &PromptEnv,
    files: &[(String, String)],
) -> String {
    let mut out = format!(
        "## Environment\n- platform: {}\n- date: {}\n",
        env.platform, env.date
    );
    for (name, content) in files {
        out.push_str(&format!(
            "\n## Project context: {name}\n{}\n",
            content.trim()
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn immediate_new_sessions_observe_created_and_removed_instructions() -> std::io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let file = root.join("AGENTS.md");
        let contents = || async {
            discover_context_files_async(root.clone())
                .await
                .into_iter()
                .find(|(path, _)| Path::new(path) == file)
                .map(|(_, body)| body)
        };
        assert_eq!(contents().await, None);
        std::fs::write(&file, "first")?;
        assert_eq!(contents().await.as_deref(), Some("first"));
        std::fs::write(&file, "other")?;
        assert_eq!(contents().await.as_deref(), Some("other"));
        std::fs::remove_file(&file)?;
        assert_eq!(contents().await, None);
        Ok(())
    }

    #[test]
    fn context_file_discovery_entries_and_rendering_order_parent_before_child() {
        let env = PromptEnv {
            platform: "linux".into(),
            date: "2026-06-21".into(),
        };
        let out =
            render_environment_and_context(&env, &[("AGENTS.md".into(), "Prefer spaces.".into())]);
        assert!(out.starts_with("## Environment\n- platform: linux\n- date: 2026-06-21\n"));
        assert!(
            out.contains("## Project context: AGENTS.md")
                && out.contains("Prefer spaces.")
                && !out.contains("You are hya")
        );
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let (parent, child) = (root.path().join("proj"), root.path().join("proj/nested"));
        assert!(std::fs::create_dir_all(&child).is_ok());
        assert!(std::fs::write(parent.join("AGENTS.md"), "PARENT_AGENTS_BODY").is_ok());
        assert!(std::fs::write(child.join("AGENTS.md"), "CHILD_AGENTS_BODY!").is_ok());
        let entries = context_file_entries(&child);
        let pc = canon(&parent);
        let (pe, ce) = (
            entries.iter().find(|e| e.path == pc.join("AGENTS.md")),
            entries
                .iter()
                .find(|e| e.path == pc.join("nested/AGENTS.md")),
        );
        assert_eq!(
            (
                pe.map(|e| (e.scope, e.bytes)),
                ce.map(|e| (e.scope, e.bytes))
            ),
            (Some(("parent", 18)), Some(("project", 18)))
        );
        assert!(
            entries.iter().position(|e| e.path == pc.join("AGENTS.md"))
                < entries
                    .iter()
                    .position(|e| e.path == pc.join("nested/AGENTS.md"))
        );
        let rendered = render_environment_and_context(
            &env,
            &read_context_files(&child, std::env::var_os("HOME").as_deref().map(Path::new)),
        );
        assert!(
            rendered
                .find("PARENT_AGENTS_BODY")
                .zip(rendered.find("CHILD_AGENTS_BODY!"))
                .is_some_and(|(a, b)| a < b)
                && rendered.matches("## Project context:").count() >= 2
        );
    }

    #[cfg(unix)]
    #[test]
    fn context_walk_stops_at_a_symlinked_home() {
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let (real, link) = (root.path().join("real"), root.path().join("link"));
        assert!(std::fs::create_dir_all(real.join("home/proj")).is_ok());
        assert!(std::fs::write(real.join("AGENTS.md"), "ABOVE_HOME").is_ok());
        assert!(std::fs::write(real.join("home/AGENTS.md"), "HOME_AGENTS").is_ok());
        assert!(std::os::unix::fs::symlink(real.join("home"), &link).is_ok());
        let files = read_context_files(&link.join("proj"), Some(&link));
        let bodies: Vec<_> = files.iter().map(|(_, c)| c.as_str()).collect();
        assert_eq!(bodies, ["HOME_AGENTS"]);
    }

    #[cfg(unix)]
    #[test]
    fn context_walk_stops_at_a_symlinked_home_for_a_missing_workdir() {
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
        let (real, home) = (root.path().join("real-home"), root.path().join("home"));
        assert!(std::fs::create_dir(&real).is_ok());
        assert!(std::fs::write(root.path().join("AGENTS.md"), "ABOVE_HOME").is_ok());
        assert!(std::fs::write(real.join("AGENTS.md"), "HOME_AGENTS").is_ok());
        assert!(std::os::unix::fs::symlink(real, &home).is_ok());
        let files = read_context_files(&home.join("missing"), Some(&home));
        let bodies: Vec<_> = files.iter().map(|(_, c)| c.as_str()).collect();
        assert_eq!(bodies, ["HOME_AGENTS"]);
    }
}
