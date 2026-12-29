#![allow(clippy::unwrap_used)]
use std::sync::Arc;

use super::*;
use crate::bundle::installed::UnreadableBundleRegistryRecord;
use crate::bundle::{BundleSource, PreparedCatalog, SourceFile, prepare::prepare_package};
use crate::engine::{RuntimeSource, RuntimeSourceExport, RuntimeSourceId};
use crate::tool::{Tool, ToolCtx, ToolError, ToolPermission, ToolRegistry};
use futures::future::BoxFuture;
use hya_domain::domain::ToolSchema;

struct Named(&'static str);

impl Tool for Named {
    fn name(&self) -> &str {
        self.0
    }
    fn schema(&self) -> ToolSchema {
        crate::tool::tool::obj_schema(self.0, self.0, serde_json::json!({}), &[])
    }
    fn execute<'a>(
        &'a self,
        _: &'a ToolCtx,
        _: serde_json::Value,
    ) -> BoxFuture<'a, Result<serde_json::Value, ToolError>> {
        Box::pin(async { Ok(serde_json::Value::Null) })
    }
}

/// A config directory, and a hya with the builtins `glob`, `grep` and `read`.
struct Host {
    dir: tempfile::TempDir,
    runtime: RuntimeRegistry,
    installed: VerifiedRegistrySnapshot,
    file: ToolPriorityFile,
}

impl Host {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "schema_version = 3\n").unwrap();
        let file = open(dir.path());
        Self {
            dir,
            runtime: runtime(),
            installed: VerifiedRegistrySnapshot {
                generation: 1,
                bundles: Vec::new(),
                installed_at: BTreeMap::new(),
                unreadable: Vec::new(),
                profile_overrides: Default::default(),
            },
            file,
        }
    }
    fn path(&self) -> PathBuf {
        self.dir.path().join("tool-priority.toml")
    }
    fn install(&mut self, id: &str, time: i64, aliases: &str) {
        self.installed
            .bundles
            .push(Arc::new(bundle(id, aliases, "")));
        self.installed.installed_at.insert(id.to_owned(), time);
    }
    fn remove(&mut self, id: &str) {
        let bundles = &mut self.installed.bundles;
        bundles.retain(|c| c.bundle().identity().id != id);
        self.installed.installed_at.remove(id);
    }
    fn refresh(&self) -> bool {
        let installed = Some(&self.installed);
        self.file.refresh(&self.runtime, installed, 1, true)
    }
    /// The look that follows a first one at an empty file.
    fn confirm(&self) {
        std::thread::sleep(std::time::Duration::from_millis(1100));
        self.refresh();
    }
    /// The next process, which knows only what is on disk.
    fn restart(&mut self) {
        self.file = open(self.dir.path());
        self.runtime = runtime();
        self.refresh();
    }
    fn text(&self) -> String {
        std::fs::read_to_string(self.path()).unwrap()
    }
    fn edit(&self, from: &str, to: &str) {
        let text = self.text();
        assert!(text.contains(from), "{from} is not in\n{text}");
        std::fs::write(self.path(), text.replacen(from, to, 1)).unwrap();
    }
    /// The file, as `tool: provider provider (set_by)`.
    #[track_caller]
    fn expect(&self, entries: &[&str]) {
        let table: toml::Table = self.text().parse().unwrap();
        let found: Vec<_> = table
            .iter()
            .map(|(tool, e)| {
                let providers = e["providers"].as_array().unwrap().iter();
                let providers: Vec<_> = providers.map(|p| p.as_str().unwrap()).collect();
                let set_by = e["set_by"].as_str().unwrap();
                format!("{tool}: {} ({set_by})", providers.join(" "))
            })
            .collect();
        let mut entries = entries.to_vec();
        entries.sort_unstable();
        assert_eq!(found, entries, "{}", self.text());
    }
    /// The order that the runtime uses for `grep` when all of these run.
    fn in_use(&self) -> Vec<String> {
        let sources = ["acme/a", "acme/b", "acme/c"].map(node).into();
        self.runtime
            .refresh(|c| {
                c.replace_sources_of_kind(crate::engine::RuntimeSourceKind::Bundle, sources)
            })
            .unwrap();
        let table = self.runtime.mount_table();
        let stack = table.exclusive("hya.tool/grep").unwrap();
        stack.stack.iter().map(|n| n.provider_id.clone()).collect()
    }
}

fn open(dir: &Path) -> ToolPriorityFile {
    ToolPriorityFile::new(&dir.join("config.toml")).maintained(true)
}

fn runtime() -> RuntimeRegistry {
    let tools = ToolRegistry::default();
    for name in ["glob", "grep", "read"] {
        tools.register(Arc::new(Named(name))).unwrap();
    }
    // Bundles without agents, so that every session sees their tools.
    let bundles = ["acme/a", "acme/b", "acme/c"].map(|id| bundle(id, "grep", ""));
    let bundles: Vec<_> = bundles.iter().collect();
    let catalog = crate::app::defaults::catalog_from_prepared(&bundles).unwrap();
    RuntimeRegistry::new(tools, catalog)
}

fn source(id: RuntimeSourceId, name: &'static str) -> RuntimeSource {
    struct Owner;
    impl crate::engine::RuntimeSourceOwner for Owner {}
    let export = RuntimeSourceExport::tool(
        "run",
        name,
        vec!["grep".to_owned()],
        Arc::new(Named(name)),
        ToolPermission::Tool,
    );
    RuntimeSource::new(id, [1; 32], Arc::new(Owner), vec![export])
}

fn node(id: &str) -> RuntimeSource {
    let name = match id {
        "acme/a" => "a__run",
        "acme/b" => "b__run",
        _ => "c__run",
    };
    source(RuntimeSourceId::bundle(id), name)
}

fn bundle(id: &str, aliases: &str, extra: &str) -> PreparedCatalog {
    let manifest = format!(
        "kind: Bundle\nschema_version: 2\nidentity: {{ id: {id}, version: 1.0.0, publisher: acme }}\nruntime: {{ kind: js, mode: process, command: [python3, '${{BUNDLE_ROOT}}/run.py'] }}\nassets: [{{ id: run, path: run.py }}]\nresources:\n  tools: [{{ id: run, path: tool.json, aliases: [{aliases}] }}]\n{extra}"
    );
    prepare_package(BundleSource::new(
        id,
        vec![
            SourceFile::new("bundle.yaml", manifest),
            SourceFile::new("run.py", "raise SystemExit"),
            SourceFile::new("tool.json", "{}"),
        ],
    ))
    .unwrap()
}

#[test]
fn hya_keeps_its_entries_equal_to_the_default_order() {
    let mut h = Host::new();
    assert!(!h.refresh());
    assert!(!h.path().exists(), "nothing to list");
    h.install("acme/a", 1, "grep, glob");
    h.refresh();
    let one = ["glob: acme/a builtin (auto)", "grep: acme/a builtin (auto)"];
    h.expect(&one);
    assert!(h.text().starts_with(HEADER), "{}", h.text());
    assert!(
        h.text()
            .ends_with("\n[grep]\nproviders = [\"acme/a\", \"builtin\"]\nset_by = \"auto\"\n"),
        "{}",
        h.text()
    );

    h.install("acme/b", 2, "grep");
    h.refresh();
    h.expect(&[one[0], "grep: acme/b acme/a builtin (auto)"]);

    // Installed again while no hya ran: a new default order, not a reorder.
    h.remove("acme/a");
    h.install("acme/a", 3, "grep, glob");
    h.restart();
    h.expect(&[one[0], "grep: acme/a acme/b builtin (auto)"]);

    h.remove("acme/a");
    h.remove("acme/b");
    h.refresh();
    h.expect(&[]);
    assert_eq!(h.text(), HEADER);
    h.install("acme/a", 4, "glob");
    h.refresh();
    h.expect(&one[..1]);
    assert_eq!(h.text().matches("# hya keeps").count(), 1);
}

#[test]
fn a_reordered_entry_belongs_to_the_user() {
    let mut h = Host::new();
    h.install("acme/a", 1, "grep, glob");
    h.refresh();
    let glob = "glob: acme/a builtin (auto)";
    let grep = "[grep]\nproviders = [\"acme/a\", \"builtin\"]";
    // It equals no default order, and the default changes at the same time.
    h.edit(grep, "[grep]\nproviders = [\"builtin\", \"acme/a\"]");
    h.install("acme/b", 2, "grep");
    h.restart();
    h.expect(&[glob, "grep: builtin acme/a acme/b (user)"]);
    assert_eq!(h.in_use(), ["builtin", "acme/a", "acme/b", "acme/c"]);

    // A later provider goes last; an absent one keeps its place.
    h.remove("acme/a");
    h.install("acme/c", 3, "grep");
    h.refresh();
    h.expect(&["grep: builtin acme/a acme/b acme/c (user)"]);
    h.install("acme/a", 4, "grep");
    h.restart();
    h.expect(&["grep: builtin acme/a acme/b acme/c (user)"]);

    // The entry stays without a conflict.
    for id in ["acme/a", "acme/b", "acme/c"] {
        h.remove(id);
    }
    h.refresh();
    h.expect(&["grep: builtin acme/a acme/b acme/c (user)"]);
}

#[test]
fn auto_or_a_deleted_entry_returns_the_tool() {
    let mut h = Host::new();
    h.install("acme/a", 1, "grep");
    h.install("acme/b", 2, "grep");
    h.refresh();
    let auto = ["grep: acme/b acme/a builtin (auto)"];
    let user = ["grep: builtin acme/b acme/a (user)"];
    let list = r#"["acme/b", "acme/a", "builtin"]"#;
    let mine = r#"["builtin", "acme/b", "acme/a"]"#;
    for delete in [false, true] {
        h.edit(list, mine);
        assert!(h.refresh());
        h.expect(&user);
        if delete {
            let text = h.text();
            let entry = text.find("[grep]").unwrap();
            std::fs::write(h.path(), &text[..entry]).unwrap();
        } else {
            h.edit("\"user\"\n", "\"auto\"\n");
        }
        assert!(h.refresh(), "the order in use follows");
        h.expect(&auto);
        assert_eq!(h.in_use().last().unwrap(), "builtin");
    }
    // The whole file, too.
    h.edit(list, mine);
    h.refresh();
    std::fs::remove_file(h.path()).unwrap();
    h.refresh();
    h.confirm();
    h.expect(&auto);
    assert_eq!(h.in_use().last().unwrap(), "builtin");
}

#[test]
fn a_file_that_an_editor_just_emptied_is_not_written() {
    use std::io::Write as _;
    let mut h = Host::new();
    h.install("acme/a", 1, "grep");
    h.refresh();
    let (auto, list) = (h.text(), r#"["acme/a", "builtin"]"#);
    let mine = auto.replace(list, r#"["builtin", "acme/a"]"#);
    // The first edit, and one of an entry that belongs to the user.
    let next = mine.replace("\"auto\"\n", "\"user\"\n# mine\n");
    for text in [mine, next] {
        let mut editor = std::fs::File::create(h.path()).unwrap();
        for _ in 0..2 {
            assert!(!h.refresh(), "the order in use stays");
            assert_eq!(h.text(), "");
        }
        editor.write_all(text.as_bytes()).unwrap();
        drop(editor);
        h.confirm();
        h.expect(&["grep: builtin acme/a (user)"]);
        assert_eq!(h.in_use()[0], "builtin");
    }
    assert!(h.text().ends_with("# mine\n"));
    // It stays empty, so the user returned the tools.
    std::fs::write(h.path(), "").unwrap();
    h.refresh();
    h.confirm();
    h.expect(&["grep: acme/a builtin (auto)"]);
}

#[cfg(unix)]
#[test]
fn a_linked_file_is_written_at_its_target() {
    let mut h = Host::new();
    let dotfiles = h.dir.path().join("dotfiles");
    std::fs::create_dir(&dotfiles).unwrap();
    // The target does not exist yet.
    std::os::unix::fs::symlink("dotfiles/order.toml", h.path()).unwrap();
    for id in ["acme/a", "acme/b"] {
        h.install(id, 1, "grep");
        h.refresh();
        assert!(h.path().is_symlink());
        let target = std::fs::read_to_string(dotfiles.join("order.toml")).unwrap();
        assert!(target.contains(id), "{target}");
    }
    h.set("grep", &["builtin"]).unwrap();
    let link = std::fs::read_link(h.path()).unwrap();
    assert_eq!(link, Path::new("dotfiles/order.toml"));
    // Only the file itself is there, and none that hya keeps for itself.
    assert_eq!(std::fs::read_dir(&dotfiles).unwrap().count(), 1);
}

#[test]
fn an_entry_added_by_hand_belongs_to_the_user() {
    for set_by in ["", "set_by = \"auto\"\n", "set_by = \"user\"\n"] {
        let mut h = Host::new();
        h.install("acme/a", 1, "grep");
        h.refresh();
        let entry = format!("\n[glob]\nproviders = [\"acme/later\", \"builtin\"]\n{set_by}");
        std::fs::write(h.path(), h.text() + &entry).unwrap();
        h.refresh();
        let grep = "grep: acme/a builtin (auto)";
        h.expect(&[grep, "glob: acme/later builtin (user)"]);
        h.install("acme/b", 2, "glob");
        h.restart();
        h.expect(&[grep, "glob: acme/later builtin acme/b (user)"]);
    }
}

#[test]
fn an_interrupted_write_is_not_taken_for_an_edit() {
    let mut h = Host::new();
    h.install("acme/a", 1, "grep");
    h.refresh();
    let old = h.text();
    h.install("acme/b", 2, "grep");
    h.refresh();
    let new = h.text();
    let version = |providers: &[&str]| Entry {
        providers: providers.iter().map(|p| (*p).to_owned()).collect(),
        set_by: SetBy::Auto,
    };
    let both = [
        version(&["acme/a", "builtin"]),
        version(&["acme/b", "acme/a", "builtin"]),
    ];
    // Stopped before and after the file was replaced.
    for text in [&old, &new] {
        std::fs::write(h.path(), text).unwrap();
        let record = Record::from([("grep".to_owned(), both.to_vec())]);
        h.file.write_record(&record).unwrap();
        h.restart();
        assert_eq!(h.text(), new);
        assert_eq!(h.file.record().unwrap()["grep"], both[1..]);
    }
    // A file that came without its record, as in a copied config directory.
    std::fs::write(h.path(), &old).unwrap();
    std::fs::remove_file(h.file.record_path()).unwrap();
    h.restart();
    assert_eq!(h.text(), new);
}

#[test]
fn comments_and_layout_stay() {
    let mut h = Host::new();
    h.install("acme/a", 1, "grep, glob");
    h.refresh();
    h.edit("# Tools that", "# mine: top\n# Tools that");
    h.edit("[glob]", "# mine: glob\n[glob] # mine: glob table");
    h.edit(
        "[\"acme/a\", \"builtin\"]",
        "[\"acme/a\", \"builtin\"] # mine: list",
    );
    h.edit(
        "[grep]\nproviders = [\"acme/a\", \"builtin\"]",
        "[grep]\nproviders = [\n    # mine: below\n    \"acme/a\",\n    \"builtin\", # mine: last\n]",
    );
    h.edit("[grep]", "# mine: grep\n[grep]");
    let before = h.text();
    h.refresh();
    assert_eq!(h.text(), before, "comments alone change nothing");
    let notes = |text: &str| text.matches("# mine:").count();
    assert_eq!(notes(&before), 7);

    h.install("acme/b", 2, "grep");
    h.refresh();
    let text = h.text();
    assert_eq!(notes(&text), 7, "{text}");
    assert!(
        text.contains(
            "[\n    \"acme/b\",\n    # mine: below\n    \"acme/a\",\n    \"builtin\", # mine: last\n]"
        ),
        "{text}"
    );
    // The first entry goes, and with it the table that has the header.
    h.remove("acme/a");
    h.refresh();
    h.expect(&["grep: acme/b builtin (auto)"]);
    assert_eq!(notes(&h.text()), 7, "{}", h.text());
    h.remove("acme/b");
    h.refresh();
    h.expect(&[]);
    assert_eq!(notes(&h.text()), 7, "{}", h.text());
    h.install("acme/c", 3, "grep");
    h.refresh();
    h.expect(&["grep: acme/c builtin (auto)"]);
    assert_eq!(notes(&h.text()), 7, "{}", h.text());
}

#[test]
fn an_invalid_file_is_reported_and_left_alone() {
    let mut h = Host::new();
    h.install("acme/a", 1, "grep");
    h.refresh();
    h.edit(r#"["acme/a", "builtin"]"#, r#"["builtin", "acme/a"]"#);
    h.refresh();
    let valid = h.text();
    for (text, key) in [
        ("[grep]\nproviders = \"acme/a\"\n", "grep.providers"),
        ("[grep]\nproviders = [\"a\"]\n", "grep.providers"),
        ("[grep]\nproviders = [\"plugin:\"]\n", "grep.providers"),
        (
            "[grep]\nproviders = [\"builtin\", \"builtin\"]\n",
            "grep.providers",
        ),
        ("[grep]\nset_by = \"auto\"\n", "grep.providers"),
        ("[grep]\nproviders = []\nset_by = \"me\"\n", "grep.set_by"),
        ("[grep]\nproviders = []\norder = 1\n", "grep.order"),
        ("grep = 1\n", "grep"),
        ("[grep]\nproviders = [\n", "line 3"),
    ] {
        std::fs::write(h.path(), text).unwrap();
        h.install("acme/b", 2, "grep");
        assert!(!h.refresh());
        let error = h.file.error().unwrap();
        assert!(error.contains(h.path().to_str().unwrap()), "{error}");
        assert!(error.contains(key), "{key}: {error}");
        assert_eq!(h.text(), text);
        assert_eq!(h.in_use()[0], "builtin", "the last valid order stays");
        assert!(validate_tool_priority_file(&h.path()).is_err());

        h.restart();
        assert!(h.file.error().is_some());
        assert_eq!(h.text(), text);
        assert_eq!(h.in_use().last().unwrap(), "builtin", "the default order");

        h.remove("acme/b");
        std::fs::write(h.path(), &valid).unwrap();
        assert!(h.refresh());
        assert_eq!(h.file.error(), None);
        assert_eq!(h.text(), valid);
        validate_tool_priority_file(&h.path()).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn a_read_only_directory_still_applies_the_file() {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let mut h = Host::new();
    h.install("acme/a", 1, "grep");
    h.refresh();
    let saved = std::fs::metadata(h.path()).unwrap().permissions().mode();
    assert_eq!(saved & 0o777, 0o600);
    mode(&h.path(), 0o640);
    h.edit(r#"["acme/a", "builtin"]"#, r#"["builtin", "acme/a"]"#);
    let edited = h.text();
    mode(h.dir.path(), 0o500);
    let changed = h.refresh();
    let error = h.file.error();
    mode(h.dir.path(), 0o700);
    assert!(changed);
    assert_eq!(error, None);
    assert_eq!(h.text(), edited);
    assert_eq!(h.in_use()[0], "builtin");
    h.refresh();
    h.expect(&["grep: builtin acme/a (user)"]);
    let kept = std::fs::metadata(h.path()).unwrap().permissions().mode();
    assert_eq!(kept & 0o777, 0o640);
}

#[test]
fn a_reduced_run_only_reads() {
    let mut h = Host::new();
    h.install("acme/a", 1, "grep, glob");
    h.refresh();
    h.edit(
        "[grep]\nproviders = [\"acme/a\", \"builtin\"]",
        "[grep]\nproviders = [\"builtin\", \"acme/a\"]",
    );
    let files = || {
        let dir = std::fs::read_dir(h.dir.path()).unwrap();
        let read = |e: std::fs::DirEntry| (e.path(), std::fs::read(e.path()).unwrap());
        dir.map(|e| read(e.unwrap())).collect::<BTreeMap<_, _>>()
    };
    let before = files();
    let reduced = ToolPriorityFile::new(&h.dir.path().join("config.toml"));
    let other = runtime();
    assert!(reduced.refresh(&other, Some(&h.installed), 1, true));
    // One without a registry, such as a run with --bare.
    let bare = open(h.dir.path());
    assert!(bare.refresh(&runtime(), None, 0, true));
    assert_eq!(files(), before);
}

#[cfg(unix)]
#[test]
fn only_a_change_is_written() {
    use std::os::unix::fs::MetadataExt as _;
    let mut h = Host::new();
    h.install("acme/a", 1, "grep");
    h.refresh();
    let stamp = |h: &Host| std::fs::metadata(h.path()).unwrap().ino();
    let first = stamp(&h);
    h.refresh();
    h.restart();
    assert_eq!(stamp(&h), first);

    // Another hya that sees more adds it once; the two do not take turns.
    let mut more = Host::new();
    more.installed.bundles = h.installed.bundles.clone();
    more.installed.installed_at = h.installed.installed_at.clone();
    more.install("acme/b", 2, "grep");
    more.file = open(h.dir.path());
    more.refresh();
    let second = stamp(&h);
    assert_ne!(second, first);
    for _ in 0..3 {
        h.refresh();
        more.refresh();
    }
    assert_eq!(stamp(&h), second);
    // Both still take an edit.
    h.edit(
        r#"["acme/b", "acme/a", "builtin"]"#,
        r#"["builtin", "acme/a", "acme/b"]"#,
    );
    h.refresh();
    more.refresh();
    h.expect(&["grep: builtin acme/a acme/b (user)"]);
    assert_eq!(h.in_use()[0], "builtin");
    let third = stamp(&h);
    h.refresh();
    more.refresh();
    assert_eq!(stamp(&h), third);
}

#[test]
fn a_provider_that_is_installed_but_not_running_keeps_its_place() {
    let mut h = Host::new();
    let config = h.dir.path().join("config.toml");
    let plugin = |c: &mut crate::engine::RuntimeCandidate| {
        c.upsert_sources(vec![source(RuntimeSourceId::plugin("local"), "local__run")])
    };
    h.runtime.refresh(plugin).unwrap();
    h.install("acme/a", 1, "grep");
    h.refresh();
    let all = ["grep: acme/a plugin:local builtin (auto)"];
    h.expect(&all);

    // The plugin belongs to another profile, and the bundle cannot be read.
    std::fs::create_dir(h.dir.path().join("profiles")).unwrap();
    let profile = h.dir.path().join("profiles/work.toml");
    std::fs::write(&profile, "[plugins.local]\nenabled = false\n").unwrap();
    let a = h.installed.bundles.pop().unwrap();
    let a = a.bundle().identity();
    h.installed.unreadable.push(UnreadableBundleRegistryRecord {
        bundle_id: a.id.clone(),
        version: a.version.clone(),
        publisher: a.publisher.clone(),
        error: "damaged".into(),
    });
    h.restart();
    h.expect(&all);

    std::fs::remove_file(profile).unwrap();
    h.restart();
    h.expect(&["grep: acme/a builtin (auto)"]);
    std::fs::write(config, "[plugins.local]\n").unwrap();
    h.restart();
    h.expect(&["grep: acme/a builtin (auto)"]);
    h.runtime.refresh(plugin).unwrap();
    h.refresh();
    h.expect(&all);
}

#[test]
fn protected_and_private_tools_are_not_listed() {
    let mut h = Host::new();
    // A native bundle declaring canonical `read` without `overrides: hya/bare` is ignored by
    // `default_tool_order`, while aliasing `read` is rejected statically at preparation time.
    let native_read = prepare_package(BundleSource::new(
        "acme/a",
        vec![
            SourceFile::new(
                "bundle.yaml",
                "kind: Bundle\nschema_version: 2\nidentity: { id: acme/a, version: 1.0.0, publisher: acme }\nruntime: { kind: native, abi_version: 3, crate_dir: native, capabilities: [tools] }\nresources:\n  tools: [{ id: read, path: tools/read.json }]\n",
            ),
            SourceFile::new(
                "tools/read.json",
                r#"{"schema_version":1,"name":"read","description":"Unoverridden read"}"#,
            ),
        ],
    ))
    .unwrap();
    h.installed.bundles.push(Arc::new(native_read));
    h.installed.installed_at.insert("acme/a".into(), 1);
    let private = "agents: [{ id: lead, role: main, prompt: tool.json }]\n";
    let private = bundle("acme/b", "grep", private);
    h.installed.bundles.push(Arc::new(private));
    h.refresh();
    assert!(!h.path().exists());
}

impl Host {
    fn set(&self, tool: &str, providers: &[&str]) -> anyhow::Result<()> {
        let providers: Vec<_> = providers.iter().map(ToString::to_string).collect();
        let (runtime, installed) = (&self.runtime, &self.installed);
        self.file.set_order(runtime, installed, tool, &providers)
    }
    fn reset(&self, tool: &str) -> anyhow::Result<()> {
        let (runtime, installed) = (&self.runtime, &self.installed);
        self.file.reset_order(runtime, installed, tool)
    }
}

#[test]
fn an_order_is_set_and_returned_to_hya() {
    let mut h = Host::new();
    h.install("acme/a", 1, "grep");
    h.install("acme/b", 2, "grep, glob");
    // Without a file, only the entry of this tool is written.
    h.set("grep", &["acme/a"]).unwrap();
    h.expect(&["grep: acme/a acme/b builtin (user)"]);
    h.refresh();
    let glob = "glob: acme/b builtin (auto)";
    h.expect(&["grep: acme/a acme/b builtin (user)", glob]);
    assert_eq!(h.in_use(), ["acme/a", "acme/b", "builtin", "acme/c"]);

    // A tool with one provider can be ordered in advance.
    h.set("read", &["acme/later"]).unwrap();
    h.set("grep", &["builtin", "acme/b"]).unwrap();
    let read = "read: acme/later builtin (user)";
    h.expect(&["grep: builtin acme/b acme/a (user)", glob, read]);
    let orders = h.file.read().unwrap();
    assert!(orders["grep"].by_user && !orders["glob"].by_user);

    h.reset("grep").unwrap();
    h.reset("read").unwrap();
    h.expect(&["grep: acme/b acme/a builtin (auto)", glob]);
    // Hya goes on with the entry as with its own.
    h.install("acme/c", 3, "grep");
    h.restart();
    h.expect(&["grep: acme/c acme/b acme/a builtin (auto)", glob]);
}

#[test]
fn setting_one_order_keeps_the_edits_of_others() {
    let mut h = Host::new();
    h.install("acme/a", 1, "grep, glob");
    h.refresh();
    // Not seen by hya yet.
    let glob = "[glob]\nproviders = [\"acme/a\", \"builtin\"]";
    h.edit(
        glob,
        "# mine\n[glob]\nproviders = [\"builtin\", \"acme/a\"]",
    );
    h.set("grep", &["builtin"]).unwrap();
    assert!(h.text().contains("# mine\n[glob]"), "{}", h.text());
    assert!(h.file.read().unwrap()["glob"].by_user);
    h.refresh();
    let glob = "glob: builtin acme/a (user)";
    h.expect(&["grep: builtin acme/a (user)", glob]);
}

#[test]
fn a_refused_order_writes_nothing() {
    let mut h = Host::new();
    h.install("acme/a", 1, "grep");
    h.refresh();
    let text = h.text();
    let error = |r: anyhow::Result<()>| format!("{:#}", r.unwrap_err());
    let twice = ["builtin", "builtin"];
    assert!(error(h.set("nope", &["acme/a"])).contains("unknown tool \"nope\""));
    assert!(error(h.reset("nope")).contains("unknown tool \"nope\""));
    assert!(error(h.set("grep", &["Bad id"])).contains("lists \"Bad id\""));
    assert!(error(h.set("grep", &twice)).contains("twice"));
    assert!(h.set("grep", &[]).is_err());
    assert_eq!(h.text(), text);

    let broken = "[grep]\nproviders = 1\n";
    std::fs::write(h.path(), broken).unwrap();
    for result in [h.set("grep", &["acme/a"]), h.reset("grep")] {
        assert!(error(result).contains("grep.providers must be a list"));
    }
    assert_eq!(h.text(), broken);
}
