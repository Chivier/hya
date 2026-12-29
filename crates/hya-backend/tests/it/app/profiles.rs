use std::path::{Path, PathBuf};

use hya_backend::app::config::{ConfigSource, load_effective_config, show_profile};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "hya-profiles-{}",
            hya_native_v3_wire::domain::SessionId::new()
        ));
        std::fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write(root: &Path, suffix: &str, data: &str) -> anyhow::Result<PathBuf> {
    let path = root.join(suffix);
    std::fs::create_dir_all(path.parent().ok_or_else(|| anyhow::anyhow!("no parent"))?)?;
    std::fs::write(&path, data)?;
    Ok(path)
}

#[test]
fn merges_profiles_project_roots_and_external_bundle_keys() -> anyhow::Result<()> {
    let dir = Scratch::new()?;
    let root = dir.0.as_path();
    let config = write(
        root,
        "config.toml",
        r#"
schema_version = 3
default_agent = "base"
[plugins.check]
command = ["check"]
[plugins.check.config]
base = true
[bundles."acme/addon"]
base = true
"#,
    )?;
    let parent = write(
        root,
        "profiles/default.toml",
        r#"
default_agent = "parent"
models_file = "alternate.toml"
[bundles."acme/addon"]
list = [1, 2]
"#,
    )?;
    write(
        root,
        "profiles/review.toml",
        r#"
extends = "default"
default_agent = "profile"
[bundles."acme/addon"]
list = [3]
"#,
    )?;
    let external = write(
        root,
        "bundles/acme/addon.toml",
        "outside = true\nlist = [0]\n",
    )?;
    let primary = root.join("primary");
    let secondary = root.join("secondary");
    write(
        &secondary,
        ".hya/config.toml",
        "default_agent = 'secondary'",
    )?;
    write(&primary, ".hya/config.toml", "default_agent = 'primary'")?;
    let local = write(
        &secondary,
        ".hya/config.local.toml",
        r#"
default_agent = "local"
profile = "review"
[plugins.check]
enabled = false
[plugins.check.config]
local = true
"#,
    )?;

    let global = load_effective_config(&config, &[])?;
    assert_eq!(global.settings.active_profile(), "default");
    assert_eq!(global.table["default_agent"].as_str(), Some("parent"));
    let scoped = load_effective_config(&config, &[primary, secondary])?;
    assert_eq!(scoped.settings.active_profile(), "review");
    assert_eq!(scoped.settings.models_file(), Some("alternate.toml"));
    assert_eq!(scoped.table["default_agent"].as_str(), Some("local"));
    assert_eq!(
        scoped.table["plugins"]["check"]["enabled"].as_bool(),
        Some(false)
    );
    assert_eq!(
        scoped.table["plugins"]["check"]["config"]["base"].as_bool(),
        Some(true)
    );
    assert_eq!(
        scoped.table["plugins"]["check"]["config"]["local"].as_bool(),
        Some(true)
    );
    assert_eq!(
        scoped.settings.bundle_config_json("acme/addon"),
        serde_json::json!({"base": true, "list": [3], "outside": true})
    );
    let sources = &scoped.provenance;
    assert_eq!(
        sources[&vec!["default_agent".to_owned()]],
        vec![ConfigSource::ProjectLocal(local)]
    );
    assert_eq!(
        sources[&vec!["models_file".to_owned()]],
        vec![ConfigSource::Profile {
            name: "default".into(),
            path: parent
        }]
    );
    assert_eq!(
        sources[&vec!["bundles".into(), "acme/addon".into(), "outside".into()]],
        vec![ConfigSource::ExternalBundle(external)]
    );
    assert_eq!(
        show_profile(&config, "review")?.chain,
        ["default", "review"]
    );
    Ok(())
}

#[test]
fn rejects_forbidden_project_values_and_invalid_profile_chains() -> anyhow::Result<()> {
    let dir = Scratch::new()?;
    let root = dir.0.as_path();
    let config = write(root, "config.toml", "schema_version = 3")?;
    let project = root.join("project");
    for (contents, error) in [
        ("models_file = 'mine.toml'", "models_file"),
        ("[providers.bad]\napi_key = 'bad'", "providers"),
        (
            "[permission]\nmodel = 'danger'",
            "permissions and trust are user-local only",
        ),
        (
            "permissions_file = 'repo.toml'",
            "permissions and trust are user-local only",
        ),
        ("[plugins.bad]\ncommand = ['bad']", "plugins.bad.command"),
        ("[plugins.bad]\nenabled = false", "plugins.bad"),
        ("[bundles.builtin]\nprofile = 'bare'", "bundles.builtin"),
        (
            "[bundles]\nfull_tool_plane = ['acme/demo']",
            "full_tool_plane",
        ),
        ("profile = '../outside'", "invalid profile name"),
        ("profile = 'missing'", "must exist"),
    ] {
        let path = write(&project, ".hya/config.toml", contents)?;
        load_effective_config(&config, &[])?;
        let failure = load_effective_config(&config, std::slice::from_ref(&project))
            .err()
            .ok_or_else(|| anyhow::anyhow!("accepted {contents}"))?;
        let message = format!("{failure:#}");
        assert!(message.contains(error), "{message}");
        assert!(message.contains(&path.display().to_string()), "{message}");
    }
    write(root, "profiles/first.toml", "extends = 'second'")?;
    write(root, "profiles/second.toml", "extends = 'first'")?;
    let cycle = show_profile(&config, "first")
        .err()
        .ok_or_else(|| anyhow::anyhow!("expected cycle"))?;
    assert!(format!("{cycle:#}").contains("first -> second -> first"));
    write(root, "profiles/strict.toml", "schema_version = 3")?;
    let invalid = show_profile(&config, "strict")
        .err()
        .ok_or_else(|| anyhow::anyhow!("expected validation error"))?;
    assert!(format!("{invalid:#}").contains("schema_version"));
    for depth in 1..=9 {
        let contents = if depth == 1 {
            String::new()
        } else {
            format!("extends = 'p{}'", depth - 1)
        };
        write(root, &format!("profiles/p{depth}.toml"), &contents)?;
    }
    assert_eq!(show_profile(&config, "p8")?.chain.len(), 8);
    let depth = show_profile(&config, "p9")
        .err()
        .ok_or_else(|| anyhow::anyhow!("expected depth error"))?;
    assert!(format!("{depth:#}").contains("depth 8"));

    // A repository cannot select a profile whose preset switches to bypass.
    write(
        root,
        "permissions.toml",
        "schema_version = 1\n[presets.unsafe]\ndefault_mode = 'danger'\n",
    )?;
    write(
        root,
        "profiles/danger-prof.toml",
        "permission_preset = 'unsafe'\n",
    )?;
    write(&project, ".hya/config.toml", "profile = 'danger-prof'\n")?;
    let escalated = load_effective_config(&config, std::slice::from_ref(&project))
        .err()
        .ok_or_else(|| anyhow::anyhow!("expected danger profile escalation error"))?;
    assert!(format!("{escalated:#}").contains("danger"), "{escalated:#}");

    #[cfg(unix)]
    {
        let escaped = write(root, "outside.toml", "default_model = 'openai/gpt-5'\n")?;
        let link_project = root.join("symlink-project");
        std::fs::create_dir_all(link_project.join(".hya"))?;
        std::os::unix::fs::symlink(&escaped, link_project.join(".hya/config.toml"))?;
        let err = load_effective_config(&config, std::slice::from_ref(&link_project))
            .err()
            .ok_or_else(|| anyhow::anyhow!("expected symlink escape error"))?;
        assert!(
            format!("{err:#}").contains("escapes project root"),
            "{err:#}"
        );
    }
    Ok(())
}

#[test]
fn bypass_preset_guard_covers_local_project_config_and_only_project_selected_presets()
-> anyhow::Result<()> {
    let dir = Scratch::new()?;
    let root = dir.0.as_path();
    let config = write(root, "config.toml", "schema_version = 3\n")?;
    let project = root.join("project");
    write(
        root,
        "permissions.toml",
        "schema_version = 1\n[presets.auto]\ndefault_mode = 'bypass'\n",
    )?;
    write(root, "profiles/auto.toml", "permission_preset = 'auto'\n")?;
    write(root, "profiles/plain.toml", "default_agent = 'build'\n")?;

    write(&project, ".hya/config.local.toml", "profile = 'auto'\n")?;
    let local = load_effective_config(&config, std::slice::from_ref(&project))
        .err()
        .ok_or_else(|| anyhow::anyhow!("config.local.toml selected a bypass preset"))?;
    assert!(
        format!("{local:#}").contains("project configuration cannot select profile \"auto\""),
        "{local:#}"
    );
    std::fs::remove_file(project.join(".hya/config.local.toml"))?;

    write(
        root,
        "config.toml",
        "schema_version = 3\npermission_preset = 'auto'\n",
    )?;
    write(&project, ".hya/config.toml", "profile = 'plain'\n")?;
    let plain = load_effective_config(&config, std::slice::from_ref(&project))?;
    assert!(matches!(
        plain
            .provenance
            .get(&vec!["permission_preset".to_owned()])
            .and_then(|s| s.last()),
        Some(ConfigSource::BaseConfig(_))
    ));
    Ok(())
}
