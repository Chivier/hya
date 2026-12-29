//! Real-binary lifecycle integration tests for `hya bundle`.
//! Pure formatting, suffix/envelope validation, search filtering, schema rows,
//! and confirmation prompts live in the `hya_backend::bundle_tooling` `src/cli` unit tests.

use std::ffi::OsStr;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use hya_backend::bundle::{BundleSource, SourceFile};
use hya_backend::bundle_tooling::write_public_package;

use crate::common::{Scratch, TestResult, assert_success, create_db, hya_bin};

const LIST_HEADER: &str = "NAME VERSION AGENT STATE KIND SCOPE";
const BUNDLE_ID: &str = "hya/valid-public";

fn bundle_cmd(root: &Path) -> Command {
    let mut cmd = Command::new(hya_bin());
    cmd.env_remove("HYA_HOME")
        .env("XDG_DATA_HOME", root)
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("HYA_DISABLE_LOCAL_DISCOVERY", "1")
        .env("HYA_DISABLE_MODELS_FETCH", "1")
        .env("HOME", root)
        .current_dir(root);
    cmd
}

fn run(root: &Path, args: &[&str]) -> Result<Output, std::io::Error> {
    bundle_cmd(root).arg("bundle").args(args).output()
}

fn ok(label: &str, root: &Path, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let out = run(root, args)?;
    assert_success(label, &out);
    Ok(String::from_utf8(out.stdout)?)
}

fn write_pkg(
    root: &Path,
    name: &str,
    files: Vec<(&str, &[u8])>,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let src = BundleSource::new(
        name,
        files
            .into_iter()
            .map(|(p, b)| SourceFile::new(p, b.to_vec()))
            .collect(),
    );
    let path = root.join(format!("{name}.hyabundle"));
    fs::write(&path, write_public_package(&src)?)?;
    Ok(path)
}

fn write_fixture(root: &Path) -> Result<PathBuf, std::io::Error> {
    let pkg = root.join("demo.hyabundle");
    fs::write(
        &pkg,
        include_bytes!("../fixtures/bundle/packages/valid_public_bundle_copy.7z"),
    )?;
    Ok(pkg)
}

fn checked_pkg(
    root: &Path,
    name: &str,
    check: &str,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let yaml = format!(
        "schema_version: 2\nkind: Bundle\nidentity: {{ id: hya/{name}, version: 1.0.0, publisher: hya }}\ncheck: {{ command: {check}, timeout_secs: 30 }}\nagents: [{{ id: {name}, role: subagent, prompt: prompts/p.md }}]\n"
    );
    write_pkg(
        root,
        name,
        vec![
            ("bundle.yaml", yaml.as_bytes()),
            ("prompts/p.md", b"Prove yourself.\n"),
        ],
    )
}

fn with_stdin(
    root: &Path,
    args: &[&OsStr],
    answer: Option<&str>,
) -> Result<Output, Box<dyn std::error::Error>> {
    let mut child = bundle_cmd(root)
        .arg("bundle")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("child stdin missing")?;
    if let Some(ans) = answer {
        stdin.write_all(ans.as_bytes())?;
    }
    drop(stdin);
    Ok(child.wait_with_output()?)
}

struct BundleDaemon {
    root: PathBuf,
    db: String,
    url: String,
}

impl BundleDaemon {
    fn start(root: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let db = root.join("s.db");
        create_db(&db)?;
        let db = db.to_string_lossy().into_owned();
        let out = bundle_cmd(root)
            .args(["server", "start", "--json", "--db", &db])
            .output()?;
        assert_success("server start", &out);
        let disc: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        Ok(Self {
            root: root.to_path_buf(),
            db,
            url: disc["url"].as_str().ok_or("daemon URL")?.into(),
        })
    }

    fn cmd(&self, args: &[&str]) -> Result<Output, std::io::Error> {
        bundle_cmd(&self.root)
            .arg("bundle")
            .args(args)
            .args(["--db", &self.db])
            .output()
    }
}

impl Drop for BundleDaemon {
    fn drop(&mut self) {
        let _ = bundle_cmd(&self.root)
            .args(["server", "stop", "--db", &self.db])
            .output();
    }
}

#[test]
fn bundle_user_and_project_lifecycle_verify_install_list_info_search_schema_remove() -> TestResult {
    let scratch = Scratch::new("hya-bundle-lifecycle")?;
    let root = &scratch.0;
    let reg = root.join("hya/bundles/registry.sqlite3");
    let pkg = write_pkg(
        root,
        "schema-cli",
        vec![
            (
                "bundle.yaml",
                b"schema_version: 2\nkind: Bundle\nidentity: { id: hya/schema-cli, version: 1.0.0, publisher: hya }\nschemas: [{ scheme: db, tool: query, writable: false }]\nresources: { tools: [{ id: query, path: extensions/runtime.js }] }\nruntime: { kind: js, mode: managed, entry: extensions/runtime.js }\nagents: [{ id: lead, role: main, resource_view: { allow: [query, runtime] } }]\n",
            ),
            ("extensions/runtime.js", b"export default {}"),
        ],
    )?;
    let pkg_s = pkg.to_str().ok_or("pkg")?;

    // Read-only verify/list/info/schema never create a registry.
    let v = ok("verify", root, &["verify", pkg_s])?;
    assert!(
        v.contains("verified hya/schema-cli 1.0.0")
            && v.contains("action=install")
            && !reg.exists()
    );
    let list = ok("list", root, &["list"])?;
    assert_eq!(list.trim_end(), LIST_HEADER.trim_end());
    let missing = run(root, &["info", "--scope", "user", "hya/workflow"])?;
    assert!(!missing.status.success() && !reg.exists());

    // User-scope install -> info -> search -> schema -> remove.
    let inst = ok("install user", root, &["install", "-y", pkg_s])?;
    assert!(
        inst.contains("hya/schema-cli")
            && inst.contains("generation=1")
            && inst.contains("self-check: none declared")
    );
    let info = ok("info user", root, &["info", "hya/schema-cli"])?;
    for n in [
        "name=hya/schema-cli",
        "origin=installed",
        "scope=user",
        "schema=db tool=query writable=false",
    ] {
        assert!(info.contains(n), "missing {n}:\n{info}");
    }
    assert!(
        ok("search", root, &["search", "SCHEMA-CLI"])?
            .contains("hya/schema-cli 1.0.0 lead active Bundle user")
    );
    assert_eq!(
        ok("schema", root, &["schema", "hya/schema-cli"])?,
        "SCHEME TOOL WRITABLE\ndb query false\n"
    );
    assert!(ok("remove user", root, &["remove", "-y", "hya/schema-cli"])?.contains("generation=2"));
    let gone = run(root, &["schema", "hya/schema-cli"])?;
    assert!(
        !gone.status.success()
            && String::from_utf8_lossy(&gone.stderr).contains("BUNDLE_NOT_FOUND")
    );

    // Project-scope install -> list --scope project -> info -> remove --scope project.
    assert!(
        ok(
            "install project",
            root,
            &["install", "--scope", "project", "-y", pkg_s]
        )?
        .contains("scope=project")
    );
    let bundle_dir = root.join(".hya/bundles/hya__schema-cli");
    assert!(bundle_dir.join("bundle.yaml").is_file());
    let p_list = ok("list project", root, &["list", "--scope", "project"])?;
    assert!(
        p_list.lines().count() == 2
            && p_list.contains("hya/schema-cli")
            && p_list.contains(" project")
    );
    let p_list_json: serde_json::Value = serde_json::from_str(&ok(
        "list json",
        root,
        &["list", "--scope", "project", "--json"],
    )?)?;
    assert_eq!(p_list_json[0]["name"], "hya/schema-cli");
    assert!(ok("info project", root, &["info", "hya/schema-cli"])?.contains("scope=project"));
    assert!(
        !run(root, &["info", "--scope", "user", "hya/schema-cli"])?
            .status
            .success()
    );
    ok(
        "remove project",
        root,
        &["remove", "--scope", "project", "-y", "hya/schema-cli"],
    )?;
    assert!(!bundle_dir.exists());

    // Confirmation prompts (`[y/N]`) on install and remove without `-y`.
    let demo_pkg = write_fixture(root)?;
    let install_args = [OsStr::new("install"), demo_pkg.as_os_str()];
    for ans in [Some("n\n"), None] {
        let out = with_stdin(root, &install_args, ans)?;
        let err = String::from_utf8(out.stderr)?;
        assert!(
            !out.status.success()
                && err.contains(BUNDLE_ID)
                && err.contains("[y/N]")
                && err.contains("cancelled")
        );
    }
    let accepted = with_stdin(root, &install_args, Some("y\n"))?;
    assert_success("confirmed install", &accepted);
    assert!(String::from_utf8(accepted.stdout)?.contains("scope=user"));

    let declined = with_stdin(
        root,
        &[OsStr::new("remove"), OsStr::new(BUNDLE_ID)],
        Some("no\n"),
    )?;
    assert!(!declined.status.success() && String::from_utf8(declined.stderr)?.contains("[y/N]"));
    let silent = with_stdin(
        root,
        &[
            OsStr::new("remove"),
            OsStr::new("-y"),
            OsStr::new(BUNDLE_ID),
        ],
        None,
    )?;
    assert_success("remove -y", &silent);
    assert!(!String::from_utf8(silent.stderr)?.contains("[y/N]"));

    // A former preset (`hya/session-title`) installs and mutates with local trust.
    let preset = write_pkg(
        root,
        "preset",
        vec![(
            "bundle.yaml",
            b"schema_version: 2\nkind: Bundle\nidentity: { id: hya/session-title, version: 1.0.0, publisher: fixture }\ntool_plane: full\n",
        )],
    )?;
    let installed_preset = ok(
        "install preset",
        root,
        &["install", "-y", preset.to_str().ok_or("preset")?],
    )?;
    assert!(
        installed_preset.contains("trust_tier=local"),
        "{installed_preset}"
    );
    ok("disable preset", root, &["disable", "hya/session-title"])?;
    assert!(ok("info preset", root, &["info", "hya/session-title"])?.contains("state=disabled"));
    ok(
        "remove preset",
        root,
        &["remove", "-y", "hya/session-title"],
    )?;

    // User-scope content conflict hints `hya bundle remove`, not `--overwrite`.
    let make_same = |name: &str, body: &str| {
        let skill = format!("---\nname: s\ndescription: Skill.\n---\n{body}\n");
        write_pkg(
            root,
            name,
            vec![
                (
                    "bundle.yaml",
                    b"kind: Bundle\nschema_version: 2\nidentity: { id: acme/same, version: 1.0.0, publisher: acme }\nresources:\n  skills:\n    - { id: s, path: skills/s/SKILL.md }\n",
                ),
                ("skills/s/SKILL.md", skill.as_bytes()),
            ],
        )
    };
    let (same_a, same_b) = (make_same("same-a", "One.")?, make_same("same-b", "Two.")?);
    let (same_a, same_b) = (
        same_a.to_str().ok_or("same_a")?,
        same_b.to_str().ok_or("same_b")?,
    );
    ok("install same_a", root, &["install", "-y", same_a])?;
    let conflict = run(root, &["install", "-y", "--overwrite", same_b])?;
    let conflict_err = String::from_utf8_lossy(&conflict.stderr);
    assert!(
        !conflict.status.success()
            && conflict_err.contains("BUNDLE_CONTENT_CONFLICT")
            && conflict_err.contains("hya bundle remove acme/same")
            && !conflict_err.contains("--overwrite"),
        "{conflict_err}"
    );
    ok("remove same_a", root, &["remove", "-y", "acme/same"])?;
    assert!(
        ok("install same_b", root, &["install", "-y", same_b])?
            .contains("installed acme/same 1.0.0")
    );
    Ok(())
}

fn bundle_state(root: &Path, profile: &str) -> Result<String, Box<dyn std::error::Error>> {
    let out = bundle_cmd(root)
        .args(["--profile", profile, "bundle", "list", "--json"])
        .output()?;
    assert_success("list json", &out);
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let row = rows
        .as_array()
        .and_then(|r| r.iter().find(|r| r["name"] == BUNDLE_ID))
        .ok_or("bundle row")?;
    Ok(row["state"].as_str().ok_or("state")?.to_owned())
}

#[tokio::test]
async fn bundle_disable_is_per_profile_and_legacy_disables_reach_every_profile() -> TestResult {
    use sqlx::{Connection as _, SqliteConnection};
    let scratch = Scratch::new("hya-bundle-profile-disable")?;
    let root = &scratch.0;
    let profiles = root.join("config/hya/profiles");
    fs::create_dir_all(&profiles)?;
    fs::write(profiles.join("review.toml"), "")?;
    let pkg = write_fixture(root)?;
    ok(
        "install",
        root,
        &["install", "-y", pkg.to_str().ok_or("pkg")?],
    )?;

    let out = ok(
        "disable review",
        root,
        &["disable", "--profile", "review", BUNDLE_ID],
    )?;
    assert!(out.contains("in profile review"), "{out}");
    assert_eq!(bundle_state(root, "review")?, "disabled");
    assert_eq!(bundle_state(root, "default")?, "active");
    ok(
        "enable review",
        root,
        &["enable", "--profile", "review", BUNDLE_ID],
    )?;

    // A registry from before per-profile disables (0.59.2 and earlier): its one global
    // disable reaches every existing profile, with a notice printed once.
    let reg = root.join("hya/bundles/registry.sqlite3");
    let mut conn = SqliteConnection::connect(&format!("sqlite://{}", reg.display())).await?;
    for sql in [
        "DROP TABLE bundle_profile_disabled",
        "DROP TABLE bundle_notice",
        "INSERT INTO bundle_disabled VALUES ('hya/valid-public')",
    ] {
        sqlx::query(sql).execute(&mut conn).await?;
    }
    conn.close().await?;
    let first = run(root, &["list"])?;
    assert_success("migrate", &first);
    let notice = String::from_utf8(first.stderr)?;
    assert!(
        notice.contains("now applies per profile") && notice.contains("default, review"),
        "{notice}"
    );
    let again = run(root, &["list"])?;
    assert!(!String::from_utf8(again.stderr)?.contains("per profile"));
    assert_eq!(bundle_state(root, "default")?, "disabled");
    assert_eq!(bundle_state(root, "review")?, "disabled");

    // `bundle install --profile` names a registry distribution profile, not a configuration
    // one, and the configuration profile never leaks into it.
    let dist = run(root, &["install", "--profile", "missing-dist", "-y"])?;
    assert!(!dist.status.success());
    assert!(!String::from_utf8(dist.stderr)?.contains("hya profile create"));
    let pkg = pkg.to_str().ok_or("pkg")?;
    let flag = bundle_cmd(root)
        .args(["--profile", "review", "bundle", "install", "-y", pkg])
        .output()?;
    assert_success("install under --profile", &flag);
    let env = bundle_cmd(root)
        .env("HYA_PROFILE", "review")
        .args(["bundle", "install", "-y", pkg])
        .output()?;
    assert_success("install under HYA_PROFILE", &env);
    let mirror = bundle_cmd(root)
        .args([
            "--profile",
            "review",
            "bundle",
            "mirror",
            "--profile",
            "nodist",
        ])
        .args(["--target", "x", "--out", "o"])
        .output()?;
    let err = String::from_utf8(mirror.stderr)?;
    assert!(err.contains("\"nodist\" not found"), "{err}");
    Ok(())
}

#[test]
fn bundle_self_check_passes_and_failing_check_refuses_install() -> TestResult {
    let scratch = Scratch::new("hya-bundle-check")?;
    let root = &scratch.0;
    let broken = checked_pkg(
        root,
        "self-broken",
        "[sh, -c, 'echo tests-are-red >&2; exit 4']",
    )?;
    let broken_s = broken.to_str().ok_or("broken")?;
    for args in [&["verify", broken_s][..], &["install", "-y", broken_s][..]] {
        let out = run(root, args)?;
        let err = String::from_utf8(out.stderr)?;
        assert!(
            !out.status.success()
                && err.contains("tests-are-red")
                && err.contains("nothing was installed")
        );
    }
    assert!(!root.join("hya/bundles/registry.sqlite3").exists());

    let proven = checked_pkg(
        root,
        "self-proven",
        r#"[sh, -c, 'test -f prompts/p.md && test -f "$HYA_BUNDLE_ROOT/bundle.yaml" && echo proven-$HYA_BUNDLE_ID']"#,
    )?;
    let stdout = ok(
        "install self-proven",
        root,
        &["install", "-y", proven.to_str().ok_or("proven")?],
    )?;
    assert!(
        stdout.contains("self-check: passed") && stdout.contains("activation: no backend runs")
    );
    Ok(())
}

#[test]
fn bundle_install_claude_translates_and_installs_fixture() -> TestResult {
    if !Command::new("bun")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return Ok(());
    }
    let scratch = Scratch::new("hya-bundle-claude")?;
    let root = &scratch.0;
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude-plugin");
    let fix = fixture.to_str().ok_or("fixture")?;
    assert!(
        ok("claude install", root, &["install", "-y", "--claude", fix])?
            .contains("installed claude/demo 1.0.0")
    );
    assert!(
        ok(
            "claude reinstall",
            root,
            &["install", "-y", "--claude", fix]
        )?
        .contains("unchanged claude/demo")
    );
    let info = ok("claude info", root, &["info", "claude/demo"])?;
    for expected in [
        "name=claude/demo",
        "agent=reviewer",
        "skill=bundle:claude/demo/skill/audit",
        "mcp=bundle:claude/demo/mcp/vecdb",
    ] {
        assert!(
            info.lines().any(|l| l == expected),
            "missing {expected}:\n{info}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn bundle_live_daemon_activation_enable_disable_and_unreadable_isolation() -> TestResult {
    let scratch = Scratch::new("hya-bundle-live")?;
    let root = &scratch.0;
    let pkg = write_fixture(root)?;
    let pkg_s = pkg.to_str().ok_or("pkg")?;
    ok("install valid", root, &["install", "-y", pkg_s])?;
    let corrupt = Command::new("python3")
        .args([
            "-c",
            "import sqlite3,json,hashlib,sys\nwith sqlite3.connect(sys.argv[1]) as db:\n row=db.execute('SELECT prepared_bytes FROM installed_bundle WHERE bundle_id=?',(sys.argv[2],)).fetchone()\n doc=json.loads(row[0]);doc['format_version']=3\n data=json.dumps(doc).encode()\n db.execute('UPDATE installed_bundle SET prepared_bytes=?,prepared_digest=? WHERE bundle_id=?',(data,hashlib.sha256(data).hexdigest(),sys.argv[2]))",
        ])
        .arg(root.join("hya/bundles/registry.sqlite3"))
        .arg(BUNDLE_ID)
        .output()?;
    assert_success("corrupt registry row", &corrupt);

    let daemon = BundleDaemon::start(root)?;
    let refresh: hya_api::v2::RefreshBundlesResponse = reqwest::Client::new()
        .post(format!("{}/v2/bundles:refresh", daemon.url))
        .json(&serde_json::json!({}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert!(refresh.errors.len() == 1 && refresh.errors[0].bundle_id == BUNDLE_ID);

    let info = run(root, &["info", BUNDLE_ID])?;
    assert!(!info.status.success() && String::from_utf8_lossy(&info.stderr).contains("unreadable"));

    // Disable stops refresh errors; enable fails loudly; disabled reinstall stays disabled.
    assert_success("disable unreadable", &daemon.cmd(&["disable", BUNDLE_ID])?);
    let enabled = daemon.cmd(&["enable", BUNDLE_ID])?;
    assert!(
        !enabled.status.success() && String::from_utf8_lossy(&enabled.stderr).contains(BUNDLE_ID)
    );
    assert_success("re-disable", &daemon.cmd(&["disable", BUNDLE_ID])?);
    let reinstall = daemon.cmd(&["install", "-y", pkg_s])?;
    assert_success("reinstall disabled unreadable", &reinstall);
    assert!(String::from_utf8(reinstall.stdout)?.contains("installed, disabled"));
    assert_success(
        "remove disabled",
        &daemon.cmd(&["remove", "-y", BUNDLE_ID])?,
    );

    // Dead-process bundle fails activation with attribution while a healthy bundle still activates.
    let dead = write_pkg(
        root,
        "dead-process",
        vec![("bundle.yaml", b"schema_version: 2\nkind: Bundle\nidentity: { id: acme/dead-process, version: 1.0.0, publisher: acme }\nruntime: { kind: js, mode: process, command: [/nonexistent/hya-bundle-test-process] }\n")],
    )?;
    let failed = daemon.cmd(&["install", "-y", dead.to_str().ok_or("dead")?])?;
    let fail_err = String::from_utf8(failed.stderr)?;
    assert!(
        !failed.status.success()
            && fail_err.contains("installed but not activated")
            && fail_err.contains("acme/dead-process")
    );
    // The registry holds it, but the server does not run it: the list says so and why.
    let listed = daemon.cmd(&["list", "--json"])?;
    assert_success("list with a failed bundle", &listed);
    let list: serde_json::Value = serde_json::from_slice(&listed.stdout)?;
    let row = list
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["name"] == "acme/dead-process"))
        .ok_or("dead-process row")?;
    assert_eq!(row["state"], "failed", "{row}");
    assert!(
        row["error"].as_str().is_some_and(|e| !e.is_empty()),
        "{row}"
    );
    let text = String::from_utf8(daemon.cmd(&["list"])?.stdout)?;
    assert!(text.contains("acme/dead-process 1.0.0  failed ("), "{text}");

    let healthy = checked_pkg(root, "healthy-live", "[true]")?;
    let installed = daemon.cmd(&["install", "-y", healthy.to_str().ok_or("healthy")?])?;
    assert_success("healthy install", &installed);
    let activation = String::from_utf8(installed.stdout)?;
    assert!(activation.contains("activation: published in the backend"));
    assert!(activation.contains("/reload"));
    assert!(String::from_utf8(installed.stderr)?.contains("acme/dead-process"));
    Ok(())
}

#[tokio::test]
async fn bundle_list_succeeds_under_concurrent_wal_writer_when_notices_are_empty() -> TestResult {
    use sqlx::Connection as _;

    let scratch = Scratch::new("hya-bundle-list-ro")?;
    let root = &scratch.0;
    let pkg = write_fixture(root)?;
    ok(
        "install",
        root,
        &["install", "-y", pkg.to_str().ok_or("pkg")?],
    )?;

    let registry_path = root.join("hya/bundles/registry.sqlite3");
    let mut writer =
        sqlx::SqliteConnection::connect(&format!("sqlite://{}", registry_path.to_string_lossy()))
            .await?;
    sqlx::query("BEGIN IMMEDIATE").execute(&mut writer).await?;

    let started = std::time::Instant::now();
    let root_dir = root.to_path_buf();
    let list_out = tokio::task::spawn_blocking(move || run(&root_dir, &["list"])).await??;
    let elapsed = started.elapsed();

    sqlx::query("ROLLBACK").execute(&mut writer).await?;
    writer.close().await?;

    assert_success("bundle list under concurrent writer", &list_out);
    assert!(
        String::from_utf8_lossy(&list_out.stdout).contains(BUNDLE_ID),
        "expected {BUNDLE_ID} in stdout: {}",
        String::from_utf8_lossy(&list_out.stdout)
    );
    assert!(
        elapsed < std::time::Duration::from_secs(4),
        "bundle list waited on write lock ({elapsed:?})"
    );
    Ok(())
}

#[test]
fn bundle_verify_protocol_smoke_validates_js_process_providers() -> TestResult {
    let scratch = Scratch::new("hya-bundle-js-provider-smoke")?;
    let root = &scratch.0;

    let script = |providers_json: &str| {
        format!(
            r#"import json, os, sys
assert "CLAUDE_CODE_OAUTH_TOKEN" not in os.environ
for line in sys.stdin:
    req = json.loads(line)
    if req.get("method") == "initialize":
        res = {{"protocol_version": 1, "plugin": {{"id": "demo-prov", "version": "0.1.0", "kind": "bun"}}, "hooks": [], "tools": [], "providers": {providers_json}}}
        print(json.dumps({{"jsonrpc": "2.0", "id": req["id"], "result": res}}), flush=True)
    elif req.get("method") == "shutdown":
        print(json.dumps({{"jsonrpc": "2.0", "id": req["id"], "result": {{}}}}), flush=True)
        break
"#
        )
    };

    let valid_providers = r#"[{"kind":"demo-proc","description":"Demo process provider","reasoning_replay":"signed_current_turn","supports_subscription_auth":True}]"#;

    // 1. Valid JS process bundle with capabilities: [providers] passes --strict --protocol-smoke.
    let good = write_pkg(
        root,
        "good-js-prov",
        vec![
            (
                "bundle.yaml",
                b"kind: Bundle\nschema_version: 2\nidentity: { id: acme/demo-prov, version: 0.1.0, publisher: acme }\nruntime:\n  kind: js\n  mode: process\n  command: [python3, '${BUNDLE_ROOT}/main.py']\n  capabilities: [providers]\nassets:\n  - { id: main, path: main.py }\n",
            ),
            ("main.py", script(valid_providers).as_bytes()),
        ],
    )?;
    let output = bundle_cmd(root)
        .env("CLAUDE_CODE_OAUTH_TOKEN", "fixture-token")
        .args([
            "bundle",
            "verify",
            "--strict",
            "--protocol-smoke",
            good.to_str().ok_or("good")?,
        ])
        .output()?;
    assert_success("verify valid js provider", &output);
    let good_out = String::from_utf8(output.stdout)?;
    assert!(good_out.contains("strict=passed"), "{good_out}");
    assert!(good_out.contains("protocol_smoke=passed"), "{good_out}");

    // 2. capabilities: [providers] returning empty providers fails --protocol-smoke.
    let empty_prov = write_pkg(
        root,
        "empty-js-prov",
        vec![
            (
                "bundle.yaml",
                b"kind: Bundle\nschema_version: 2\nidentity: { id: acme/demo-prov, version: 0.1.0, publisher: acme }\nruntime:\n  kind: js\n  mode: process\n  command: [python3, '${BUNDLE_ROOT}/main.py']\n  capabilities: [providers]\nassets:\n  - { id: main, path: main.py }\n",
            ),
            ("main.py", script("[]").as_bytes()),
        ],
    )?;
    let empty_out = run(
        root,
        &[
            "verify",
            "--strict",
            "--protocol-smoke",
            empty_prov.to_str().ok_or("empty")?,
        ],
    )?;
    assert!(
        !empty_out.status.success()
            && String::from_utf8_lossy(&empty_out.stderr).contains("returned no providers"),
        "expected empty providers rejection: {}",
        String::from_utf8_lossy(&empty_out.stderr)
    );

    // 3. Undeclared providers (missing capabilities: [providers]) fails --protocol-smoke.
    let undeclared = write_pkg(
        root,
        "undeclared-js-prov",
        vec![
            (
                "bundle.yaml",
                b"kind: Bundle\nschema_version: 2\nidentity: { id: acme/demo-prov, version: 0.1.0, publisher: acme }\nruntime:\n  kind: js\n  mode: process\n  command: [python3, '${BUNDLE_ROOT}/main.py']\nassets:\n  - { id: main, path: main.py }\n",
            ),
            ("main.py", script(valid_providers).as_bytes()),
        ],
    )?;
    let undeclared_out = run(
        root,
        &[
            "verify",
            "--strict",
            "--protocol-smoke",
            undeclared.to_str().ok_or("undeclared")?,
        ],
    )?;
    assert!(
        !undeclared_out.status.success()
            && String::from_utf8_lossy(&undeclared_out.stderr)
                .contains("without `capabilities: [providers]`"),
        "expected undeclared providers rejection: {}",
        String::from_utf8_lossy(&undeclared_out.stderr)
    );

    // 4. Tool arrays without `items` warn under `verify` and fail under `verify --strict`.
    let arrays_pkg = write_pkg(
        root,
        "arrays",
        vec![
            (
                "bundle.yaml",
                b"kind: Bundle\nschema_version: 2\nidentity: { id: acme/arrays, version: 1.0.0, publisher: acme }\nruntime: { kind: js, mode: managed, entry: src/index.ts }\nresources:\n  tools: [{ id: search, path: tools/search.json }]\n",
            ),
            ("src/index.ts", b"export function search() { return 'ok'; }\n"),
            (
                "tools/search.json",
                br#"{"schema_version":1,"name":"search","description":"Search.","permission":"read_only","parameters":{"type":"object","properties":{"q":{"type":"string"},"tags":{"type":"array"}}},"entrypoint":{"js":"src/index.ts#search"}}"#,
            ),
        ],
    )?;
    let arrays_s = arrays_pkg.to_str().ok_or("arrays")?;
    let finding =
        "tool `tools/search.json`: `parameters.properties.tags` is an array without `items`";
    let lenient = run(root, &["verify", arrays_s])?;
    assert_success("verify warns", &lenient);
    assert!(String::from_utf8_lossy(&lenient.stderr).contains(&format!("warning: {finding}")));
    let strict = run(root, &["verify", "--strict", arrays_s])?;
    assert!(
        !strict.status.success()
            && String::from_utf8_lossy(&strict.stderr)
                .contains(&format!("strict check failed: {finding}"))
    );
    Ok(())
}

#[test]
fn bundle_profile_setup_enablement_and_cleanup() -> TestResult {
    let scratch = Scratch::new("bundle-profile-setup")?;
    let src = scratch.0.join("src");
    fs::create_dir(&src)?;
    fs::write(
        src.join("bundle.yaml"),
        r#"kind: Bundle
schema_version: 2
identity: { id: local/profile-fixture, version: 1.0.0, publisher: local }
agents: [{ id: profile-fixture, role: main }]
profile:
  name: bot
  description: Dedicated bundle profile
  default_agent: profile-fixture
  config:
    poll_secs: 30
    nested: { labels: [one, two] }
"#,
    )?;
    let pkg = scratch.0.join("profile.hyabundle");
    let pack = scratch
        .hya()
        .args(["bundle", "pack"])
        .arg(src)
        .arg(&pkg)
        .output()?;
    assert_success("pack manifest with profile", &pack);

    let install = |args: &[&str]| {
        scratch
            .hya()
            .args(["bundle", "install"])
            .args(args)
            .arg(&pkg)
            .output()
    };
    let list = |profile: &str, expected: &str| -> TestResult {
        let out = scratch
            .hya()
            .args(["--profile", profile, "bundle", "list", "--scope", "user"])
            .output()?;
        assert_success("list profile bundles", &out);
        assert!(
            String::from_utf8(out.stdout)?.lines().any(|line| {
                let columns: Vec<_> = line.split_whitespace().collect();
                columns.first() == Some(&"local/profile-fixture")
                    && columns.get(3) == Some(&expected)
            }),
            "expected local/profile-fixture to be {expected} in {profile}"
        );
        Ok(())
    };
    let path = scratch.0.join("config/hya/profiles/bot.toml");
    let first = install(&["-y"])?;
    assert_success("install without setup", &first);
    assert!(
        String::from_utf8(first.stdout)?
            .lines()
            .any(|line| line.contains("--profile-setup"))
    );
    assert!(!path.parent().ok_or("profile directory")?.exists());
    list("default", "disabled")?;

    assert_success(
        "create dedicated profile on reinstall",
        &install(&["--profile-setup", "-y"])?,
    );
    let original = fs::read_to_string(&path)?;
    let parsed: toml::Table = original.parse()?;
    let expected: toml::Table = r#"
        description = "Dedicated bundle profile"
        default_agent = "profile-fixture"
        [bundles."local/profile-fixture"]
        poll_secs = 30
        [bundles."local/profile-fixture".nested]
        labels = ["one", "two"]
    "#
    .parse()?;
    assert_eq!(parsed, expected);
    list("bot", "active")?;
    let create = scratch
        .hya()
        .args(["profile", "create", "later"])
        .output()?;
    assert_success("create another profile after installation", &create);
    list("later", "disabled")?;
    let enable = scratch
        .hya()
        .args([
            "--profile",
            "later",
            "bundle",
            "enable",
            "local/profile-fixture",
        ])
        .output()?;
    assert_success("opt in from another profile", &enable);
    list("later", "active")?;
    list("default", "disabled")?;

    let state_dir = scratch.0.join("state/hya/profiles/bot");
    fs::create_dir_all(&state_dir)?;
    let state = state_dir.join("keep");
    fs::write(&state, "profile state")?;
    let remove = || {
        scratch
            .hya()
            .args(["bundle", "remove", "-y", "local/profile-fixture"])
            .output()
    };
    assert_success("remove bundle and generated profile", &remove()?);
    assert!(!path.exists());
    assert_eq!(fs::read_to_string(&state)?, "profile state");

    let installed = with_stdin(
        &scratch.0,
        &["install".as_ref(), pkg.as_os_str()],
        Some("y\ny\n"),
    )?;
    assert_success("confirm bundle install and profile setup", &installed);
    assert_eq!(fs::read_to_string(&path)?, original);
    let modified = format!("{original}\n# User customization\n");
    fs::write(&path, &modified)?;
    assert_success(
        "reinstall preserves existing profile",
        &install(&["--profile-setup", "-y"])?,
    );
    assert_eq!(fs::read_to_string(&path)?, modified);
    let removed = remove()?;
    assert_success("remove bundle with modified profile", &removed);
    assert!(String::from_utf8(removed.stdout)?.contains("kept modified"));
    assert_eq!(fs::read_to_string(&path)?, modified);
    assert_eq!(fs::read_to_string(&state)?, "profile state");
    Ok(())
}

fn install_profile_fixture(
    scratch: &Scratch,
    name: &str,
    version: &str,
    profile: Option<&str>,
    args: &[&str],
) -> TestResult {
    let mut manifest = format!(
        "kind: Bundle\nschema_version: 2\nidentity: {{ id: local/{name}, version: {version}, publisher: local }}\nagents: [{{ id: {name}, role: main }}]\n"
    );
    if let Some(profile) = profile {
        manifest.push_str(&format!("profile: {{ name: {profile} }}\n"));
    }
    let pkg = write_pkg(&scratch.0, name, vec![("bundle.yaml", manifest.as_bytes())])?;
    let out = scratch
        .hya()
        .args(["bundle", "install", "-y"])
        .args(args)
        .arg(pkg)
        .output()?;
    assert_success("install profile fixture", &out);
    Ok(())
}

#[tokio::test]
async fn bundle_profile_defaults_and_generation_across_upgrades() -> TestResult {
    use sqlx::Connection as _;

    let scratch = Scratch::new("bundle-profile-upgrade")?;
    let name = "evolving-bot";
    let id = "local/evolving-bot";
    let mut conn = {
        install_profile_fixture(&scratch, name, "1.0.0", None, &[])?;
        let path = scratch.0.join("data/hya/bundles/registry.sqlite3");
        sqlx::SqliteConnection::connect(&format!("sqlite://{}", path.display())).await?
    };
    let toggle = |profile: &str, action: &str| -> TestResult {
        let out = scratch
            .hya()
            .args(["--profile", profile, "bundle", action, id])
            .output()?;
        assert_success(action, &out);
        Ok(())
    };
    let generation =
        || sqlx::query_scalar::<_, i64>("SELECT generation FROM bundle_registry_generation");
    let initial = generation().fetch_one(&mut conn).await?;
    toggle("default", "enable")?;
    assert_eq!(generation().fetch_one(&mut conn).await?, initial);
    toggle("default", "disable")?;
    toggle("default", "enable")?;
    assert_eq!(generation().fetch_one(&mut conn).await?, initial + 2);

    let assert_disabled_in_default = || -> TestResult {
        let out = scratch
            .hya()
            .args(["bundle", "list", "--scope", "user", "--json"])
            .output()?;
        assert_success("list bundles after upgrade", &out);
        let rows: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(rows[0]["state"], "disabled");
        Ok(())
    };
    install_profile_fixture(
        &scratch,
        name,
        "2.0.0",
        Some("old-bot"),
        &["--overwrite", "--profile-setup"],
    )?;
    assert_disabled_in_default()?;
    let installed = generation().fetch_one(&mut conn).await?;
    toggle("default", "disable")?;
    toggle("old-bot", "enable")?;
    assert_eq!(generation().fetch_one(&mut conn).await?, installed);

    let profiles = scratch.0.join("config/hya/profiles");
    let old = profiles.join("old-bot.toml");
    assert!(old.is_file());
    toggle("old-bot", "disable")?;
    toggle("old-bot", "enable")?;
    // Refresh activation while the profile selected for the command still exists.
    let config = scratch.0.join("config/hya/config.toml");
    fs::write(&config, "schema_version = 3\nprofile = \"old-bot\"\n")?;
    install_profile_fixture(
        &scratch,
        name,
        "3.0.0",
        Some("new-bot"),
        &["--overwrite", "--profile-setup"],
    )?;
    fs::remove_file(config)?;
    assert_disabled_in_default()?;
    assert!(
        !old.exists(),
        "obsolete generated profile survived a rename"
    );
    let new = profiles.join("new-bot.toml");
    assert!(new.is_file());
    fs::write(&new, "# customized\n")?;
    install_profile_fixture(&scratch, name, "4.0.0", None, &["--overwrite"])?;
    assert_eq!(fs::read_to_string(new)?, "# customized\n");
    Ok(())
}

#[test]
fn bundle_profile_files_are_managed_by_user_scope() -> TestResult {
    let scratch = Scratch::new("bundle-profile-scope")?;
    let profile = scratch.0.join("config/hya/profiles/bot.toml");
    let remove = |scope: &str, id: &str| -> TestResult {
        let out = scratch
            .hya()
            .args(["bundle", "remove", "--scope", scope, "-y", id])
            .output()?;
        assert_success("remove bundle", &out);
        Ok(())
    };
    install_profile_fixture(
        &scratch,
        "first-bot",
        "1.0.0",
        Some("bot"),
        &["--scope", "project", "--profile-setup"],
    )?;
    assert!(!profile.exists(), "project install created a user profile");
    install_profile_fixture(
        &scratch,
        "first-bot",
        "1.0.0",
        Some("bot"),
        &["--profile-setup"],
    )?;
    assert!(profile.is_file());
    remove("project", "local/first-bot")?;
    assert!(profile.is_file(), "project removal deleted a user profile");

    install_profile_fixture(&scratch, "second-bot", "1.0.0", Some("bot"), &[])?;
    remove("user", "local/first-bot")?;
    assert!(
        profile.is_file(),
        "another user bundle still declares the profile"
    );
    remove("user", "local/second-bot")?;
    assert!(
        !profile.exists(),
        "the last removal left an unmodified profile"
    );
    Ok(())
}

#[test]
fn bundle_profile_remove_reports_only_existing_files() -> TestResult {
    let scratch = Scratch::new("bundle-profile-uncreated")?;
    for name in ["first-bot", "second-bot"] {
        install_profile_fixture(&scratch, name, "1.0.0", Some("uncreated"), &[])?;
    }
    let out = scratch
        .hya()
        .args(["bundle", "remove", "-y", "local/first-bot"])
        .output()?;
    assert_success("remove the bundle without a profile file", &out);
    let stdout = String::from_utf8(out.stdout)?;
    assert!(!stdout.contains("profile: kept"), "{stdout}");
    Ok(())
}

#[test]
fn guided_login_starts_the_installed_bundles_oauth_flow() -> TestResult {
    let scratch = Scratch::new("hya-login-bundle")?;
    // Stop at oauth_start so this test can never launch a real browser.
    let script = br#"import json, sys
for line in sys.stdin:
    req = json.loads(line)
    method = req.get("method")
    reply = {"jsonrpc": "2.0", "id": req.get("id"), "result": {}}
    if method == "initialize":
        reply["result"] = {
            "protocol_version": 1, "hooks": [], "tools": [],
            "plugin": {"id": "demo", "version": "0.1.0", "kind": "bun"},
            "providers": [{"kind": "demo-proc", "description": "Demo", "oauth": {
                "oauth_type": "demo-plan", "default_base_url": "https://example.invalid/v1",
                "default_model": "demo", "supports_loopback": True,
                "authorize_origins": ["https://example.invalid"]}}]}
    elif method == "provider/oauth_start":
        assert req["params"]["oauth_type"] == "demo-plan" and req["params"]["loopback"]
        del reply["result"]
        reply["error"] = {"code": -32000, "message": "demo sign-in started"}
    print(json.dumps(reply), flush=True)
    if method == "shutdown":
        break
"#;
    let manifest = br#"kind: Bundle
schema_version: 2
identity: { id: acme/demo, version: 0.1.0, publisher: acme }
runtime:
  kind: js
  mode: process
  command: [python3, '${BUNDLE_ROOT}/main.py']
  capabilities: [providers]
assets:
  - { id: main, path: main.py }
"#;
    let pkg = write_pkg(
        &scratch.0,
        "demo",
        vec![("bundle.yaml", manifest), ("main.py", script)],
    )?;
    let installed = scratch
        .hya()
        .args(["bundle", "install", "-y"])
        .arg(pkg)
        .output()?;
    assert_success("install OAuth provider", &installed);
    let out = guided_login(&scratch, "demo-plan\n")?;
    let text = crate::common::combined_text(&out);
    assert!(
        !out.status.success() && text.contains("demo sign-in started"),
        "{text}"
    );
    assert!(
        text.contains("demo-plan") && text.contains("Custom API"),
        "{text}"
    );
    assert!(!text.contains("Protocol:") && !text.contains("API key (masked)"));
    Ok(())
}

fn guided_login(scratch: &Scratch, input: &str) -> Result<Output, Box<dyn std::error::Error>> {
    let mut child = scratch
        .hya()
        .args(["auth", "login"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("stdin")?
        .write_all(input.as_bytes())?;
    Ok(child.wait_with_output()?)
}

#[test]
fn guided_login_separates_external_sign_ins_from_http_protocols() -> TestResult {
    let scratch = Scratch::new("hya-login-external")?;
    // An older CLI integration omits endpoint. Explicit HTTP providers
    // can support subscriptions and still need a URL.
    let script = br#"import json, sys
for line in sys.stdin:
    req = json.loads(line)
    method = req.get("method")
    result = {}
    if method == "initialize":
        base = {"description": "Test", "supports_subscription_auth": True}
        result = {
            "protocol_version": 1, "hooks": [], "tools": [],
            "plugin": {"id": "local-tools", "version": "0.2.0", "kind": "bun"},
            "providers": [dict(base, kind="bridge"), dict(base, kind="web", endpoint="required"),
                          dict(base, kind="cli", aliases=["alt"], endpoint="none"),
                          dict(kind="fixed", description="Fixed endpoint", endpoint="none")]}
    elif method == "provider/models":
        assert not req["params"].get("base_url") and not req["params"].get("credential")
        auth = "unauthenticated" if req["params"]["kind"] == "cli" else "credentialed"
        result = {"auth": auth, "models": [{"id": "demo-model"}]}
    print(json.dumps({"jsonrpc": "2.0", "id": req.get("id"), "result": result}), flush=True)
    if method == "shutdown":
        break
"#;
    let manifest = br#"kind: Bundle
schema_version: 2
identity: { id: acme/local-tools, version: 0.2.0, publisher: acme }
runtime:
  kind: js
  mode: process
  command: [python3, '${BUNDLE_ROOT}/main.py']
  capabilities: [providers]
assets:
  - { id: main, path: main.py }
"#;
    let pkg = write_pkg(
        &scratch.0,
        "external",
        vec![("bundle.yaml", manifest), ("main.py", script)],
    )?;
    assert_success(
        "install external provider",
        &scratch
            .hya()
            .args(["bundle", "install", "-y"])
            .arg(pkg)
            .output()?,
    );
    let menus = crate::common::combined_text(&guided_login(&scratch, "Custom API\n")?);
    let (first, protocols) = menus.split_once("Protocol:").ok_or_else(|| menus.clone())?;
    assert!(
        first.contains(") bridge ") && first.contains(") cli ") && !first.contains(") alt "),
        "{menus}"
    );
    assert!(!first.contains(") web ") && protocols.contains(") web "));
    assert!(!protocols.contains(") bridge ") && !protocols.contains(") cli "));
    assert!(first.contains(") fixed ") && !protocols.contains(") fixed "));
    let models = scratch.0.join("config/hya/models.toml");
    let rejected = guided_login(&scratch, "Custom API\nbridge\n")?;
    let error = crate::common::combined_text(&rejected);
    assert!(
        !rejected.status.success() && !error.contains("Base URL") && !models.exists(),
        "{error}"
    );
    let public = guided_login(&scratch, "cli\n")?;
    let message = crate::common::combined_text(&public);
    assert!(
        !public.status.success() && message.contains("not signed in") && !models.exists(),
        "{message}"
    );
    for _ in 0..2 {
        let out = guided_login(&scratch, "bridge\n")?;
        assert_success("connect external provider", &out);
        let text = crate::common::combined_text(&out);
        assert!(
            !text.contains("Protocol:")
                && !text.contains("Base URL")
                && !text.contains("API key (masked)")
        );
        let config = fs::read_to_string(&models)?;
        assert!(config.contains("[providers.bridge]") && !config.contains("base_url"));
        assert!(!config.contains("bridge-2") && !scratch.0.join("data/hya/auth.json").exists());
    }
    // Only the configured alias is signed in. Probe the same route as the runtime.
    let config = format!(
        "{}\n[providers.account]\nkind = \"alt\"\nmodels = []\n",
        fs::read_to_string(&models)?
    );
    fs::write(&models, &config)?;
    let out = guided_login(&scratch, "cli\n")?;
    assert_success("connect existing alias", &out);
    assert!(crate::common::combined_text(&out).contains("Connected `account`"));
    assert_eq!(fs::read_to_string(&models)?, config);

    let fixed = guided_login(&scratch, "fixed\nsk-fixed\n")?;
    assert_success("fixed endpoint with a key", &fixed);
    let text = crate::common::combined_text(&fixed);
    assert!(text.contains("API key (masked") && !text.contains("Base URL"));
    assert!(!text.contains("sk-fixed") && !text.contains("Protocol:"));
    let config = fs::read_to_string(&models)?;
    assert!(config.contains("[providers.fixed]") && !config.contains("base_url"));
    assert!(!config.contains("sk-fixed"));
    assert!(fs::read_to_string(scratch.0.join("data/hya/auth.json"))?.contains("sk-fixed"));
    Ok(())
}

#[test]
fn offline_bus_tree_follows_the_bundle_selection() -> TestResult {
    let scratch = Scratch::new("hya-offline-bus")?;
    let root = scratch.0.as_path();
    let pkg = write_fixture(root)?;
    let pkg = pkg.to_str().ok_or("pkg")?;
    ok("install", root, &["install", "-y", pkg])?;
    let listed = |flags: &[&str]| -> Result<bool, Box<dyn std::error::Error>> {
        let mut cmd = bundle_cmd(root);
        cmd.args(flags).args(["bus", "tree", "--json"]);
        let out = cmd.output()?;
        assert_success("bus tree", &out);
        Ok(String::from_utf8(out.stdout)?.contains(BUNDLE_ID))
    };
    assert!(listed(&[])?);
    assert!(!listed(&["--bare"])?);
    let dir = root.join("config/hya");
    fs::create_dir_all(&dir)?;
    fs::write(
        dir.join("config.toml"),
        format!("schema_version = 3\n[bundles.builtin]\ndisable = [\"{BUNDLE_ID}\"]\n"),
    )?;
    assert!(!listed(&[])?);
    Ok(())
}
