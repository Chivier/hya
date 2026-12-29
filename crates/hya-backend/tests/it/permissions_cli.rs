use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

fn run(home: &Path, args: &[&str]) -> anyhow::Result<Output> {
    Ok(Command::new(crate::common::hya_bin())
        .current_dir(home)
        .env_clear()
        .env("HYA_HOME", home)
        .env("HYA_DISABLE_LOCAL_DISCOVERY", "1")
        .env("HYA_DISABLE_MODELS_FETCH", "1")
        .args(args)
        .output()?)
}

fn success(home: &Path, args: &[&str]) -> anyhow::Result<Output> {
    let output = run(home, args)?;
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn json(home: &Path, args: &[&str]) -> anyhow::Result<Value> {
    Ok(serde_json::from_slice(&success(home, args)?.stdout)?)
}

#[test]
fn trust_and_rule_edits_preserve_comments() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let home = home.path();
    std::fs::create_dir(home.join("config"))?;
    let file = home.join("config/permissions.toml");
    std::fs::write(&file, "# my comment\nschema_version = 1\n")?;

    success(home, &["trust", "set", "all", "."])?;
    assert_eq!(json(home, &["trust", "list", "--json"])?[0]["trust"], "all");
    success(home, &["trust", "limited"])?;
    assert!(String::from_utf8(success(home, &["trust", "show"])?.stdout)?.contains("limited"));
    success(home, &["trust", ".", "none"])?;
    assert_eq!(
        json(home, &["trust", "list", "--json"])?[0]["trust"],
        "none"
    );

    success(home, &["permissions", "add", "allow", "Bash(git status)"])?;
    success(
        home,
        &["permissions", "add", "deny", "Read(.env)", "--project", "."],
    )?;
    let shown = json(home, &["permissions", "show", "--dir", ".", "--json"])?;
    assert_eq!(shown["allow"][0], "Bash(git status)");
    assert_eq!(shown["deny"][0], "Read(.env)");
    assert_eq!(shown["trust"], "none");
    let rows = json(home, &["permissions", "list", "--json"])?;
    let id = rows[0]["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing rule ID"))?;
    success(home, &["permissions", "revoke", id])?;
    success(
        home,
        &["permissions", "revoke", "Read(.env)", "--project", "."],
    )?;
    assert_eq!(
        json(home, &["permissions", "list", "--json"])?,
        serde_json::json!([])
    );
    assert!(std::fs::read_to_string(file)?.starts_with("# my comment"));
    Ok(())
}

#[test]
fn trust_edits_work_with_an_unresolvable_recorded_project() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let home = home.path().canonicalize()?;
    std::fs::create_dir(home.join("config"))?;
    std::fs::write(home.join("was-a-dir"), "")?;
    let stale = home.join("was-a-dir/project");
    std::fs::write(
        home.join("config/permissions.toml"),
        format!(
            "schema_version = 1\n[projects.\"{}\"]\ntrust = 'none'\n",
            stale.display()
        ),
    )?;

    success(&home, &["trust", "set", "all", "."])?;
    let listed = json(&home, &["trust", "list", "--json"])?;
    assert!(
        listed
            .as_array()
            .is_some_and(|rows| rows.len() == 2 && rows.iter().any(|r| r["trust"] == "all")),
        "{listed}"
    );
    Ok(())
}

#[test]
fn trust_set_updates_the_active_project_alias() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let home = home.path().canonicalize()?;
    std::fs::create_dir(home.join("config"))?;
    let project = home.join("project");
    std::fs::create_dir(&project)?;
    let first = home.join("a-link");
    let second = home.join("b-link");
    std::os::unix::fs::symlink(&project, &first)?;
    std::os::unix::fs::symlink(&project, &second)?;
    // The parser picks the first alias in lexical order, irrespective of table order.
    std::fs::write(
        home.join("config/permissions.toml"),
        format!(
            "schema_version = 1\n[projects.\"{}\"]\ntrust = 'limited'\n[projects.\"{}\"]\ntrust = 'all'\n",
            second.display(),
            first.display()
        ),
    )?;

    let show = ["permissions", "show", "--dir", "project", "--json"];
    assert_eq!(json(&home, &show)?["trust"], "all");
    success(&home, &["trust", "set", "none", "project"])?;
    assert_eq!(json(&home, &show)?["trust"], "none");
    Ok(())
}

#[test]
fn revoke_by_id_removes_only_the_listed_project_alias_rule() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let home = home.path().canonicalize()?;
    std::fs::create_dir(home.join("config"))?;
    let project = home.join("project");
    std::fs::create_dir(&project)?;
    let alias = home.join("alias");
    std::os::unix::fs::symlink(&project, &alias)?;
    std::fs::write(
        home.join("config/permissions.toml"),
        format!(
            "schema_version = 1\n[projects.\"{}\"]\ntrust = 'all'\ndeny = ['Read(.env)']\n[projects.\"{}\"]\ndeny = ['Read(.env)']\n",
            project.display(),
            alias.display()
        ),
    )?;

    let list = ["permissions", "list", "--json"];
    let rows: Vec<Value> = serde_json::from_value(json(&home, &list)?)?;
    let id = rows
        .iter()
        .find(|r| r["scope"] == alias.to_string_lossy().as_ref())
        .and_then(|r| r["id"].as_str())
        .ok_or_else(|| anyhow::anyhow!("missing alias rule ID"))?;
    success(&home, &["permissions", "revoke", id])?;

    let shown = json(
        &home,
        &["permissions", "show", "--dir", "project", "--json"],
    )?;
    assert_eq!(shown["deny"], serde_json::json!(["Read(.env)"]));
    let remaining: Vec<Value> = serde_json::from_value(json(&home, &list)?)?;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0]["scope"], project.to_string_lossy().as_ref());
    Ok(())
}

#[test]
fn revoke_by_id_removes_a_rule_from_an_unresolvable_project() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let home = home.path().canonicalize()?;
    std::fs::create_dir(home.join("config"))?;
    std::fs::write(home.join("was-a-dir"), "")?;
    let stale = home.join("was-a-dir/project");
    std::fs::write(
        home.join("config/permissions.toml"),
        format!(
            "schema_version = 1\n[projects.\"{}\"]\nallow = ['Read(.env)']\n",
            stale.display()
        ),
    )?;

    let list = ["permissions", "list", "--json"];
    let rows = json(&home, &list)?;
    assert_eq!(rows[0]["scope"], stale.to_string_lossy().as_ref());
    let id = rows[0]["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing stale rule ID"))?;
    success(&home, &["permissions", "revoke", id])?;
    assert_eq!(json(&home, &list)?, serde_json::json!([]));
    Ok(())
}

#[test]
fn headless_exec_selects_the_requested_permission_mode() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let home = home.path();
    let base = ["--bare", "--model", "hya/offline", "exec"];
    let out = success(
        home,
        &[&base[..], &["--permission-mode", "plan", "--json", "hello"]].concat(),
    )?;
    let modes: Vec<Value> = String::from_utf8(out.stdout)?
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["event"]["type"] == "session_permission_mode_set")
        .map(|v| v["event"]["mode"].clone())
        .collect();
    assert_eq!(modes, [serde_json::json!("plan")]);

    let absent = run(
        home,
        &[&base[..], &["--permission-mode", "auto", "hello"]].concat(),
    )?;
    assert!(!absent.status.success());
    let stderr = String::from_utf8(absent.stderr)?;
    assert!(
        stderr.contains("permission mode is not available"),
        "{stderr}"
    );

    let unknown = run(
        home,
        &[&base[..], &["--permission-mode", "nope", "hello"]].concat(),
    )?;
    assert!(!unknown.status.success());
    let stderr = String::from_utf8(unknown.stderr)?;
    assert!(stderr.contains("unknown permission mode"), "{stderr}");

    let both = run(
        home,
        &[
            &["--yolo"][..],
            &base[..],
            &["--permission-mode", "plan", "hello"],
        ]
        .concat(),
    )?;
    assert!(!both.status.success());
    assert!(String::from_utf8(both.stderr)?.contains("conflicts with --yolo"));
    Ok(())
}

#[test]
fn headless_exec_obeys_trust_and_never_saves_the_override() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let home = home.path();
    std::fs::create_dir(home.join(".hya"))?;
    std::fs::write(home.join(".hya/config.toml"), "invalid = [")?;
    let exec = ["--bare", "--model", "hya/offline", "exec", "hello"];
    let limited = success(home, &exec)?;
    let stderr = String::from_utf8(limited.stderr)?;
    assert_eq!(
        stderr.matches("opening in limited mode").count(),
        1,
        "{stderr}"
    );

    let forced = run(home, &[&["--trust", "all"][..], &exec].concat())?;
    assert!(!forced.status.success());
    assert!(String::from_utf8(forced.stderr)?.contains(".hya/config.toml"));
    assert_eq!(
        json(home, &["trust", "list", "--json"])?,
        serde_json::json!([])
    );

    success(home, &["trust", "all"])?;
    let trusted = run(home, &exec)?;
    assert!(!trusted.status.success());
    assert!(String::from_utf8(trusted.stderr)?.contains(".hya/config.toml"));

    success(home, &["trust", "none"])?;
    let blocked = run(home, &[&["--trust", "all"][..], &exec].concat())?;
    assert!(!blocked.status.success());
    let stderr = String::from_utf8(blocked.stderr)?;
    assert!(
        stderr.contains("permissions.toml") && stderr.contains("hya trust"),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn config_resolves_and_validates_the_profile_permissions_file() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let home = home.path();
    std::fs::create_dir_all(home.join("config/profiles"))?;
    std::fs::write(home.join("config/config.toml"), "schema_version = 3")?;
    std::fs::write(
        home.join("config/profiles/review.toml"),
        "permissions_file = 'rules.toml'",
    )?;
    let file = home.join("config/profiles/rules.toml");
    assert_eq!(
        json(home, &["config", "paths", "--profile", "review", "--json"])?["permissions_file"],
        file.to_string_lossy().as_ref()
    );
    std::fs::write(
        &file,
        "schema_version = 1\n[presets.review]\nallow = ['Read(']",
    )?;
    let output = run(home, &["config", "validate", "--profile", "review"])?;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.contains("rules.toml") && stderr.contains("Read("),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn show_without_session_preserves_legacy_output() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let expected = serde_json::json!({
        "default_mode": "default",
        "bypass_ignores_deny": false,
        "allow": [],
        "ask": [],
        "deny": [],
        "additional_directories": [],
        "trust": "limited",
    });
    assert_eq!(
        json(home.path(), &["permissions", "show", "--json"])?,
        expected
    );
    let human = success(home.path(), &["permissions", "show"])?;
    let expected_human = "default_mode = \"default\"\nbypass_ignores_deny = false\n\
        allow = []\nask = []\ndeny = []\nadditional_directories = []\ntrust = \"limited\"\n";
    assert_eq!(String::from_utf8(human.stdout)?, expected_human);
    Ok(())
}

#[tokio::test]
async fn show_session_grants_from_the_daemon_and_offline_projection() -> crate::common::TestResult {
    use hya_backend::store::SessionStore;
    use hya_native_v3_wire::domain::permission::{
        PermissionGrant, PermissionGrantBinding, PermissionGrantScope, PermissionSource,
    };
    use hya_native_v3_wire::domain::{Event, PermissionRequestId, SessionId};

    let home = tempfile::tempdir()?;
    let db = home.path().join("hya.db");
    let db = db.to_str().ok_or("non-UTF-8 test database path")?;
    let session = SessionId::new();
    let first_id = PermissionRequestId::new();
    let pattern = "git status *";
    {
        let store = SessionStore::connect(db).await?;
        store
            .append_event(
                session,
                &crate::events::project_session(
                    session,
                    None,
                    "hya-bare",
                    "hya/offline",
                    home.path().display().to_string(),
                ),
            )
            .await?;
        let grants = (0..105).map(|n| Event::PermissionGrantIssued {
            session,
            grant: PermissionGrant {
                id: if n == 0 {
                    first_id
                } else {
                    PermissionRequestId::new()
                }
                .to_string(),
                source: PermissionSource::User,
                scope: PermissionGrantScope::Session,
                pattern: pattern.into(),
                snapshot_generation: 7,
                binding: Some(PermissionGrantBinding {
                    selector: serde_json::json!({
                        "tool": "Bash", "pattern": pattern, "effect": "process_exec",
                        "shell_prefix": true, "operation": null, "directory": null,
                    }),
                    roots: vec![],
                    project: None,
                }),
                budget: Some(10),
            },
        });
        store.append_events(session, grants.collect()).await?;
        store
            .append_event(
                session,
                &Event::PermissionGrantBudgetChanged {
                    session,
                    id: first_id.to_string(),
                    budget: 4,
                },
            )
            .await?;
    }

    let session = session.to_string();
    let base = json(home.path(), &["permissions", "show", "--db", db, "--json"])?;
    let show = |extra: &[&str]| -> anyhow::Result<Vec<Value>> {
        let args = [
            &[
                "permissions",
                "show",
                "--json",
                "--session",
                &session,
                "--db",
                db,
            ][..],
            extra,
        ]
        .concat();
        let mut output = json(home.path(), &args)?;
        let grants = output
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("expected object"))?
            .remove("active_grants")
            .ok_or_else(|| anyhow::anyhow!("missing active grants"))?;
        assert_eq!(output, base);
        Ok(serde_json::from_value(grants)?)
    };
    let expected = |id: String| {
        serde_json::json!({
            "id": id, "session": session, "tool_or_effect": "Bash", "pattern": pattern,
            "scope": "session", "remaining_budget": 4,
        })
    };
    let offline = show(&[])?;
    assert_eq!(offline.len(), 105);
    assert!(offline.contains(&expected(first_id.to_string())));
    let human = success(
        home.path(),
        &["permissions", "show", "--session", &session, "--db", db],
    )?;
    assert!(String::from_utf8(human.stdout)?.contains("active_grants = [{"));

    let mut cmd = Command::new(crate::common::hya_bin());
    cmd.current_dir(home.path())
        .env_clear()
        .env("HYA_HOME", home.path())
        .env("HYA_DISABLE_LOCAL_DISCOVERY", "1")
        .env("HYA_DISABLE_MODELS_FETCH", "1")
        .args([
            "--db",
            db,
            "--bare",
            "--pure",
            "--model",
            "hya/offline",
            "server",
            "run",
            "--bind",
            "127.0.0.1:0",
        ]);
    let discovery = hya_backend::store::database_paths(db)?
        .ok_or("expected discovery path")?
        .discovery;
    let mut server =
        crate::common::ForegroundServer::start(cmd, "hya server listening on ", Some(&discovery))?;
    let live = show(&[])?;
    assert_eq!(live.len(), 105);
    let live_id = (first_id.as_uuid().as_u128() as u64).to_string();
    assert!(live.contains(&expected(live_id.clone())));
    assert_eq!(show(&["--backend", &server.url])?, live);
    let plain_db = home.path().join("plain.txt");
    std::fs::write(&plain_db, "not a SQLite database")?;
    let url = server.url.clone();
    let explicit = [
        "permissions",
        "show",
        "--json",
        "--session",
        &session,
        "--backend",
        &url,
        "--db",
        plain_db.to_str().ok_or("non-UTF-8 path")?,
    ];
    let mut report = base.clone();
    report["active_grants"] = Value::Array(live);
    assert_eq!(json(home.path(), &explicit)?, report);
    assert!(
        hya_api::sdk::Sdk::for_local_daemon(&server.url, "")?
            .revoke_session_grant(&session, &live_id)
            .await?
    );
    assert_eq!(show(&[])?.len(), 104);

    server.terminate()?;
    let failed = run(home.path(), &explicit)?;
    assert!(!failed.status.success());
    assert!(String::from_utf8(failed.stderr)?.contains("file is not a database"));
    assert_eq!(show(&["--backend", &server.url])?.len(), 104);
    Ok(())
}
