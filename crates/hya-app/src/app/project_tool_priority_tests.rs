#![allow(clippy::unwrap_used)]
use super::*;

/// A project below a directory with the user's config.
struct Host {
    _dir: tempfile::TempDir,
    config: PathBuf,
    root: PathBuf,
}

impl Host {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("project");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(base.join("config")).unwrap();
        Self {
            config: base.join("config/config.toml"),
            root,
            _dir: dir,
        }
    }
    fn file(&self) -> PathBuf {
        project_tool_priority_path(&self.root)
    }
    fn text(&self) -> String {
        std::fs::read_to_string(self.file()).unwrap()
    }
    fn write(&self, text: &str) {
        std::fs::create_dir_all(self.root.join(".hya")).unwrap();
        std::fs::write(self.file(), text).unwrap();
    }
    fn apply(
        &self,
        tool: &str,
        providers: Option<&[&str]>,
        trusted: &[PathBuf],
    ) -> anyhow::Result<()> {
        let providers = providers.map(|p| p.iter().map(ToString::to_string).collect::<Vec<_>>());
        let edit = ProjectPriorityEdit {
            roots: std::slice::from_ref(&self.root),
            root: &self.root,
            tool,
            known: tool != "nope",
            providers: providers.as_deref(),
        };
        edit.apply(&self.config, || Ok(trusted.to_vec()))
    }
    fn set(&self, tool: &str, providers: &[&str]) -> anyhow::Result<()> {
        self.apply(tool, Some(providers), std::slice::from_ref(&self.root))
    }
    fn remove(&self, tool: &str) -> anyhow::Result<()> {
        self.apply(tool, None, std::slice::from_ref(&self.root))
    }
    #[track_caller]
    fn refused(&self, result: anyhow::Result<()>, reason: &str) {
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains(reason), "{error}");
    }
    fn files(&self) -> Vec<String> {
        let dir = std::fs::read_dir(self.root.join(".hya")).unwrap();
        let mut names: Vec<_> = dir
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort_unstable();
        names
    }
}

#[test]
fn the_file_holds_only_what_the_user_set() {
    let h = Host::new();
    h.remove("grep").unwrap();
    assert!(!h.root.join(".hya").exists(), "nothing to remove");
    h.set("grep", &["acme/a"]).unwrap();
    assert_eq!(
        h.text(),
        format!("{HEADER}\n[grep]\nproviders = [\"acme/a\"]\n")
    );
    // No lock and no record stay behind in the repository.
    assert_eq!(h.files(), [FILE]);
    h.set("glob", &["builtin", "plugin:x"]).unwrap();
    h.set("grep", &["builtin", "acme/a"]).unwrap();
    let order = read_project_priority(&h.root).unwrap();
    assert_eq!(order["grep"], ["builtin", "acme/a"]);
    assert_eq!(order["glob"], ["builtin", "plugin:x"]);
    h.remove("grep").unwrap();
    h.remove("read").unwrap();
    assert_eq!(
        h.text(),
        format!("{HEADER}\n[glob]\nproviders = [\"builtin\", \"plugin:x\"]\n")
    );
    h.remove("glob").unwrap();
    assert!(!h.file().exists(), "an empty file goes away");
}

#[test]
fn comments_of_the_user_stay() {
    let h = Host::new();
    h.write("# ours\n[grep]\n# why\nproviders = [\n  \"acme/a\", # fast\n  \"builtin\",\n]\n");
    h.set("grep", &["builtin", "acme/a"]).unwrap();
    let text = h.text();
    for comment in ["# ours\n", "# why\n", "# fast\n"] {
        assert!(text.contains(comment), "{text}");
    }
    h.remove("grep").unwrap();
    assert!(h.text().contains("# ours\n"));
    assert!(read_project_priority(&h.root).unwrap().is_empty());
}

#[test]
fn a_change_needs_full_trust_and_a_known_tool() {
    let h = Host::new();
    h.refused(h.apply("grep", Some(&["acme/a"]), &[]), "hya trust all '");
    h.refused(h.set("nope", &["acme/a"]), "unknown tool \"nope\"");
    h.refused(
        h.set("grep", &["Bad id"]),
        "grep.providers lists \"Bad id\"",
    );
    h.refused(h.set("grep", &["acme/a", "acme/a"]), "twice");
    assert!(!h.root.join(".hya").exists(), "nothing is written");
    h.set("grep", &["acme/a"]).unwrap();
    let text = h.text();
    h.refused(h.apply("grep", None, &[]), "hya trust all '");
    assert_eq!(h.text(), text);
    // An entry of a tool that is gone can still be removed.
    h.write("[nope]\nproviders = [\"acme/a\"]\n");
    h.remove("nope").unwrap();
}

#[test]
fn an_invalid_file_is_reported_with_its_key_and_never_written() {
    let h = Host::new();
    for (text, reason) in [
        ("[grep]\nproviders = 1\n", "grep.providers must be a list"),
        ("[grep]\n", "grep.providers is missing"),
        ("[grep]\nproviders = []\nextra = 1\n", "grep.extra"),
        ("[grep\n", "parse "),
        (
            "[grep]\nproviders = [\"builtin\"]\nset_by = \"auto\"\n",
            "grep.set_by does not belong in a project",
        ),
    ] {
        h.write(text);
        for result in [
            read_project_priority(&h.root).map(drop),
            h.set("grep", &["acme/a"]),
            h.remove("grep"),
        ] {
            let error = format!("{:#}", result.unwrap_err());
            assert!(error.contains(reason), "{error}");
            assert!(error.contains(&h.file().display().to_string()), "{error}");
        }
        assert_eq!(h.text(), text);
    }
}

#[cfg(unix)]
#[test]
fn a_link_cannot_lead_outside_the_project() {
    use std::os::unix::fs::symlink;
    let h = Host::new();
    let outside = h.root.with_file_name("outside");
    std::fs::create_dir(&outside).unwrap();
    let target = outside.join(FILE);
    let text = "[grep]\nproviders = [\"builtin\"]\n";
    std::fs::write(&target, text).unwrap();
    let check = |reason: &str| {
        h.refused(read_project_priority(&h.root).map(drop), reason);
        h.refused(h.set("grep", &["acme/a"]), reason);
        h.refused(h.remove("grep"), reason);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), text);
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
    };
    symlink(&outside, h.root.join(".hya")).unwrap();
    check("leads outside the project");
    std::fs::remove_file(h.root.join(".hya")).unwrap();
    std::fs::create_dir(h.root.join(".hya")).unwrap();
    symlink(&target, h.file()).unwrap();
    check("leads outside the project");
    std::fs::remove_file(h.file()).unwrap();

    // An edit through a link inside the project keeps the link.
    let config = h.root.join("order.toml");
    std::fs::write(&config, text).unwrap();
    symlink("../order.toml", h.file()).unwrap();
    h.set("grep", &["acme/a"]).unwrap();
    assert_eq!(read_project_priority(&h.root).unwrap()["grep"], ["acme/a"]);
    assert!(std::fs::read_to_string(&config).unwrap().contains("acme/a"));
    h.remove("grep").unwrap();
    assert!(h.file().is_symlink() && config.is_file());
    assert!(read_project_priority(&h.root).unwrap().is_empty());
    std::fs::remove_file(h.file()).unwrap();

    // A dangling link is not followed either.
    std::fs::remove_dir(h.root.join(".hya")).unwrap();
    symlink(outside.join("new"), h.root.join(".hya")).unwrap();
    h.refused(h.set("grep", &["acme/a"]), "create ");
    assert!(!outside.join("new").exists());
    std::fs::remove_file(h.root.join(".hya")).unwrap();

    // A link inside the project is fine, and so is a link to the project.
    std::fs::create_dir(h.root.join("shared")).unwrap();
    symlink("shared", h.root.join(".hya")).unwrap();
    h.set("grep", &["acme/a"]).unwrap();
    assert!(h.root.join("shared").join(FILE).is_file());
    let alias = h.root.with_file_name("alias");
    symlink(&h.root, &alias).unwrap();
    assert_eq!(read_project_priority(&alias).unwrap()["grep"], ["acme/a"]);
    let found = containing_root(std::slice::from_ref(&h.root), &alias.join("sub")).unwrap();
    assert_eq!(found, h.root);
}

#[test]
fn the_first_root_decides_and_the_innermost_is_edited() {
    let h = Host::new();
    let second = h.root.join("nested");
    std::fs::create_dir(&second).unwrap();
    let roots = [h.root.clone(), second.clone()];
    assert_eq!(
        containing_root(&roots, &second.join("src")).unwrap(),
        second
    );
    assert_eq!(
        containing_root(&roots, &h.root.join("src")).unwrap(),
        h.root
    );
    let error = containing_root(&roots, h.config.parent().unwrap()).unwrap_err();
    assert!(error.to_string().contains("in no project that hya knows"));

    h.set("grep", &["acme/a"]).unwrap();
    let providers = ["builtin".to_owned()];
    let edit = |tool, trusted: &[PathBuf]| {
        let edit = ProjectPriorityEdit {
            roots: &roots,
            root: &second,
            tool,
            known: true,
            providers: Some(&providers),
        };
        edit.apply(&h.config, || Ok(trusted.to_vec()))
    };
    h.refused(edit("grep", &roots), "already sets the order of grep");
    assert!(!second.join(".hya").exists());
    edit("glob", &roots).unwrap();
    // A root without full trust does not count.
    edit("grep", &roots[1..]).unwrap();
    let files = roots.map(|root| read_project_priority(&root).unwrap());
    let merged = merge_project_priorities(&files);
    assert_eq!(merged["grep"], ["acme/a"]);
    assert_eq!(merged["glob"], ["builtin"]);
}

#[test]
fn an_invalid_file_of_another_root_refuses_a_change_before_writing() {
    let h = Host::new();
    let second = h.root.join("nested");
    std::fs::create_dir_all(second.join(".hya")).unwrap();
    let file = project_tool_priority_path(&second);
    std::fs::write(&file, "[grep]\nproviders = [\"acme/a\"]\n").unwrap();
    h.write("[grep\n");
    let roots = [h.root.clone(), second.clone()];
    let edit = ProjectPriorityEdit {
        roots: &roots,
        root: &second,
        tool: "grep",
        known: true,
        providers: None,
    };
    h.refused(
        edit.apply(&h.config, || Ok(roots.to_vec())),
        &h.file().display().to_string(),
    );
    assert!(file.exists(), "nothing was removed");
}
