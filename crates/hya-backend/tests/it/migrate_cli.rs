//! End-to-end integration tests for `hya migrate` across Claude Code, Codex, and Pi.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context as _, Result};
use serde_json::Value;

struct EnvFixture {
    _root: tempfile::TempDir,
    hya_home: PathBuf,
    home: PathBuf,
    project: PathBuf,
}

impl EnvFixture {
    fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let hya_home = root.path().join("hya-home");
        let home = root.path().join("user-home");
        let project = root.path().join("project");
        fs::create_dir_all(&hya_home)?;
        fs::create_dir_all(&home)?;
        fs::create_dir_all(&project)?;
        Ok(Self {
            _root: root,
            hya_home,
            home,
            project,
        })
    }

    fn write(&self, path: &Path, content: &str) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, content)?;
        Ok(())
    }

    fn run(&self, args: &[&str]) -> Result<Output> {
        Ok(Command::new(crate::common::hya_bin())
            .current_dir(&self.project)
            .env_clear()
            .env("HOME", &self.home)
            .env("HYA_HOME", &self.hya_home)
            .args(args)
            .output()?)
    }

    fn run_ok_text(&self, args: &[&str]) -> Result<(String, String)> {
        let out = self.run(args)?;
        let stdout = String::from_utf8(out.stdout)?;
        let stderr = String::from_utf8(out.stderr)?;
        assert!(
            out.status.success(),
            "command `hya {}` failed:\nstdout:\n{stdout}\nstderr:\n{stderr}",
            args.join(" ")
        );
        Ok((stdout, stderr))
    }

    fn run_ok_json(&self, args: &[&str]) -> Result<(Value, String, String)> {
        let (stdout, stderr) = self.run_ok_text(args)?;
        let json: Value = serde_json::from_str(&stdout)
            .with_context(|| format!("invalid JSON from `hya {}`: {stdout}", args.join(" ")))?;
        Ok((json, stdout, stderr))
    }

    fn assert_config_valid(&self) -> Result<()> {
        let (out, err) = self.run_ok_text(&["config", "validate"])?;
        assert!(out.contains("Configuration OK"), "{out}\n{err}");
        Ok(())
    }
}

fn snapshot_tree(root: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
    fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) -> Result<()> {
        if !dir.exists() {
            return Ok(());
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out)?;
            } else if path.is_file() {
                out.insert(path.clone(), fs::read(&path)?);
            }
        }
        Ok(())
    }
    let mut map = BTreeMap::new();
    walk(root, &mut map)?;
    Ok(map)
}

#[cfg(unix)]
fn assert_mode_0600(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = fs::metadata(path)?.permissions().mode() & 0o777;
    assert_eq!(
        mode,
        0o600,
        "expected 0600 on {}, got {mode:o}",
        path.display()
    );
    Ok(())
}

#[cfg(not(unix))]
fn assert_mode_0600(_path: &Path) -> Result<()> {
    Ok(())
}

#[test]
fn claude_code_migration_dry_run_apply_redaction_immutability_and_validate() -> Result<()> {
    let fx = EnvFixture::new()?;
    let ant_secret = "sk-ant-SECRET-CLAUDE-999";
    let mcp_secret = "mcp-secret-env-555";
    let argv_secret = "literal-mcp-argv-token-213";
    let hdr_secret = "hdr-secret-444";

    fx.write(
        &fx.home.join(".claude.json"),
        &format!(
            r#"{{
  "oauthAccount": {{ "emailAddress": "dev@example.test" }},
  "mcpServers": {{
    "filesystem": {{
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "/tmp", "--token", "{argv_secret}"],
      "env": {{
        "FS_TOKEN": "${{FS_TOKEN}}",
        "RAW_SECRET": "{mcp_secret}"
      }}
    }},
    "remote-docs": {{
      "type": "sse",
      "url": "https://mcp.example.test/sse",
      "headers": {{ "Authorization": "Bearer {hdr_secret}" }}
    }}
  }}
}}"#
        ),
    )?;

    fx.write(
        &fx.home.join(".claude/settings.json"),
        &format!(
            r#"{{
  "model": "claude-sonnet-4-6",
  "effortLevel": "high",
  "env": {{
    "ANTHROPIC_API_KEY": "{ant_secret}",
    "ANTHROPIC_BASE_URL": "https://api.anthropic.example/v1"
  }},
  "hooks": {{ "PreToolUse": [] }},
  "permissions": {{ "allow": ["Bash(git:*)"] }},
  "enabledPlugins": {{ "superpowers": true }}
}}"#
        ),
    )?;
    fx.write(
        &fx.home.join(".claude/settings.local.json"),
        r#"{ "model": "claude-opus-4-6" }"#,
    )?;
    fx.write(
        &fx.home.join(".claude/CLAUDE.md"),
        "# Personal Claude rules\n",
    )?;
    fx.write(
        &fx.home.join(".claude/commands/review.md"),
        "---\ndescription: Review PR\n---\nReview the diff.\n",
    )?;
    fx.write(
        &fx.home.join(".claude/commands/ops/deploy.md"),
        "Deploy safely.\n",
    )?;
    fx.write(
        &fx.home.join(".claude/skills/user-skill/SKILL.md"),
        "---\nname: user-skill\ndescription: User skill\n---\nBody\n",
    )?;

    // Project-level Claude Code artifacts
    fx.write(
        &fx.project.join(".mcp.json"),
        r#"{
  "mcpServers": {
    "repo-tools": {
      "command": "node",
      "args": ["./scripts/mcp.js"]
    }
  }
}"#,
    )?;
    fx.write(
        &fx.project.join(".claude/settings.json"),
        r#"{ "model": "sonnet", "permissions": { "deny": ["Read(.env)"] } }"#,
    )?;
    fx.write(&fx.project.join("CLAUDE.md"), "# Repo Claude rules\n")?;
    fx.write(&fx.project.join(".claude/commands/ship.md"), "Ship it.\n")?;
    fx.write(
        &fx.project.join(".claude/skills/repo-skill/SKILL.md"),
        "---\nname: repo-skill\ndescription: Repo skill\n---\nRepo skill body\n",
    )?;

    let before_home = snapshot_tree(&fx.home)?;
    let before_proj_claude = snapshot_tree(&fx.project.join(".claude"))?;
    let before_mcp_json = fs::read(fx.project.join(".mcp.json"))?;

    // 1) --dry-run (text + json) must not write any files and must never leak secrets.
    let (dry_text, dry_err) = fx.run_ok_text(&["migrate", "--from", "claude", "--dry-run"])?;
    for secret in [ant_secret, mcp_secret, hdr_secret, argv_secret] {
        assert!(
            !dry_text.contains(secret),
            "leaked secret in dry-run text: {dry_text}"
        );
        assert!(
            !dry_err.contains(secret),
            "leaked secret in dry-run stderr: {dry_err}"
        );
    }
    assert!(
        dry_text.contains("Dry run (no files modified)"),
        "{dry_text}"
    );
    assert!(!fx.hya_home.join("config/config.toml").exists());
    assert!(!fx.hya_home.join("data/auth.json").exists());
    assert!(!fx.project.join(".hya/config.toml").exists());
    assert!(!fx.project.join("AGENTS.md").exists());

    let (dry_json, dry_json_raw, dry_json_err) =
        fx.run_ok_json(&["migrate", "--from", "claude", "--dry-run", "--json"])?;
    for secret in [ant_secret, mcp_secret, hdr_secret, argv_secret] {
        assert!(
            !dry_json_raw.contains(secret) && !dry_json_err.contains(secret),
            "leaked secret in dry-run JSON: {dry_json_raw}"
        );
    }
    assert!(fs::read_dir(&fx.hya_home)?.next().is_none());
    assert!(!fx.project.join(".hya").exists());
    let server = dry_json["actions"]
        .as_array()
        .context("actions")?
        .iter()
        .find(|a| a["detail"]["name"] == "filesystem")
        .context("filesystem MCP")?;
    assert_eq!(server["detail"]["config"]["program"], "npx");
    assert_eq!(server["detail"]["config"]["arg_count"], 5);
    assert_eq!(dry_json["dry_run"], true);
    assert!(
        dry_json["already_interoperable"]
            .to_string()
            .contains(".claude/skills"),
        "{dry_json}"
    );
    let unsupported_str = dry_json["unsupported"].to_string();
    assert!(unsupported_str.contains("hooks"), "{dry_json}");
    assert!(unsupported_str.contains("permissions"), "{dry_json}");
    assert!(unsupported_str.contains("enabledPlugins"), "{dry_json}");
    assert!(
        unsupported_str.contains("hya bundle install --claude"),
        "{dry_json}"
    );

    // 2) Real apply
    let (apply_json, apply_raw, apply_err) =
        fx.run_ok_json(&["migrate", "--from", "claude", "--json"])?;
    for secret in [ant_secret, mcp_secret, hdr_secret, argv_secret] {
        assert!(
            !apply_raw.contains(secret),
            "leaked secret in apply JSON: {apply_raw}"
        );
        assert!(
            !apply_err.contains(secret),
            "leaked secret in apply stderr: {apply_err}"
        );
    }
    assert_eq!(apply_json["dry_run"], false);
    assert!(apply_json["summary"]["applied"].as_u64().unwrap_or(0) >= 8);

    // Verify user config.toml
    let user_cfg = fs::read_to_string(fx.hya_home.join("config/config.toml"))?;
    assert!(
        user_cfg.contains("default_model = \"anthropic/claude-opus-4-6\""),
        "{user_cfg}"
    );
    assert!(user_cfg.contains("reasoning = \"high\""), "{user_cfg}");
    assert!(user_cfg.contains("[mcp.filesystem]"), "{user_cfg}");
    assert!(user_cfg.contains("{env:FS_TOKEN}"), "{user_cfg}");
    assert!(user_cfg.contains("[mcp.remote-docs]"), "{user_cfg}");
    assert!(user_cfg.contains("transport = \"sse\""), "{user_cfg}");

    // Verify models.toml has NO raw secret
    let models_toml = fs::read_to_string(fx.hya_home.join("config/models.toml"))?;
    assert!(
        !models_toml.contains(ant_secret),
        "secret written to models.toml: {models_toml}"
    );
    assert!(
        models_toml.contains("[providers.anthropic]"),
        "{models_toml}"
    );
    assert!(
        models_toml.contains("base_url = \"https://api.anthropic.example/v1\""),
        "{models_toml}"
    );

    // Verify auth.json has the secret with 0600 permissions
    let auth_path = fx.hya_home.join("data/auth.json");
    assert_mode_0600(&auth_path)?;
    assert_eq!(
        hya_backend::app::auth::load_token_in(&fx.hya_home.join("data"), "anthropic")?.as_deref(),
        Some(ant_secret)
    );

    // Verify AGENTS.md, commands, and skills handling
    assert!(
        fs::read_to_string(fx.hya_home.join("config/AGENTS.md"))?
            .contains("# Personal Claude rules")
    );
    assert!(fx.hya_home.join("config/commands/review.md").is_file());
    assert!(fx.hya_home.join("config/commands/ops/deploy.md").is_file());
    // User ~/.claude/skills is auto-discovered, so NOT copied
    assert!(!fx.hya_home.join("config/skills/user-skill").exists());

    // Verify project files
    let proj_cfg = fs::read_to_string(fx.project.join(".hya/config.toml"))?;
    assert!(
        !proj_cfg.contains("schema_version"),
        "project config must not contain schema_version: {proj_cfg}"
    );
    assert!(
        proj_cfg.contains("default_model = \"anthropic/claude-sonnet-4-6\""),
        "{proj_cfg}"
    );
    assert!(proj_cfg.contains("[mcp.repo-tools]"), "{proj_cfg}");
    assert!(fs::read_to_string(fx.project.join("AGENTS.md"))?.contains("# Repo Claude rules"));
    assert!(fx.project.join(".hya/commands/ship.md").is_file());
    assert!(fx.project.join(".hya/skills/repo-skill/SKILL.md").is_file());

    // Verify source immutability
    assert_eq!(before_home, snapshot_tree(&fx.home)?);
    assert_eq!(
        before_proj_claude,
        snapshot_tree(&fx.project.join(".claude"))?
    );
    assert_eq!(before_mcp_json, fs::read(fx.project.join(".mcp.json"))?);

    // Verify `hya config validate` passes
    fx.assert_config_valid()?;
    Ok(())
}

#[test]
fn codex_migration_maps_providers_env_key_mcp_and_skips_oauth_tokens() -> Result<()> {
    let fx = EnvFixture::new()?;
    let api_secret = "sk-proj-SECRET-CODEX-888";
    let oauth_access = "eyJ-SECRET-CODEX-OAUTH-111";
    let oauth_refresh = "rt-SECRET-CODEX-REFRESH-222";

    fx.write(
        &fx.home.join(".codex/config.toml"),
        r#"
model = "gpt-5"
model_provider = "azure-custom"
model_reasoning_effort = "xhigh"
approval_policy = "on-request"
sandbox_mode = "workspace-write"

[model_providers.azure-custom]
base_url = "https://azure.example.test/openai/v1"
env_key = "AZURE_OPENAI_API_KEY"
wire_api = "responses"
http_headers = { "x-custom" = "val" }
env_http_headers = { "api-key" = "AZURE_HEADER_KEY" }

[model_providers.local-chat]
base_url = "http://127.0.0.1:8000/v1"
wire_api = "chat"

[mcp_servers.git]
command = "uvx"
args = ["mcp-server-git"]
env_vars = ["GIT_AUTHOR_NAME"]
tool_timeout_sec = 45
"#,
    )?;
    fx.write(
        &fx.home.join(".codex/auth.json"),
        &format!(
            r#"{{
  "OPENAI_API_KEY": "{api_secret}",
  "auth_mode": "chatgpt",
  "tokens": {{
    "access_token": "{oauth_access}",
    "refresh_token": "{oauth_refresh}"
  }}
}}"#
        ),
    )?;
    fx.write(
        &fx.home.join(".codex/skills/codex-skill/SKILL.md"),
        "---\nname: codex-skill\ndescription: Codex skill\n---\n",
    )?;
    fx.write(&fx.project.join("AGENTS.md"), "# Native AGENTS.md\n")?;
    fx.write(
        &fx.project.join(".codex/config.toml"),
        r#"
model = "gpt-5-mini"
[mcp_servers.proj-mcp]
url = "https://mcp.project.example/mcp"
"#,
    )?;

    let before_codex = snapshot_tree(&fx.home.join(".codex"))?;

    let (report, raw_stdout, raw_stderr) =
        fx.run_ok_json(&["migrate", "--from", "codex", "--json"])?;
    for secret in [api_secret, oauth_access, oauth_refresh] {
        assert!(
            !raw_stdout.contains(secret),
            "leaked secret in stdout: {raw_stdout}"
        );
        assert!(
            !raw_stderr.contains(secret),
            "leaked secret in stderr: {raw_stderr}"
        );
    }

    let user_cfg = fs::read_to_string(fx.hya_home.join("config/config.toml"))?;
    assert!(
        user_cfg.contains("default_model = \"azure-custom/gpt-5\""),
        "{user_cfg}"
    );
    assert!(user_cfg.contains("reasoning = \"xhigh\""), "{user_cfg}");
    assert!(user_cfg.contains("[mcp.git]"), "{user_cfg}");
    assert!(user_cfg.contains("timeout_ms = 45000"), "{user_cfg}");
    assert!(user_cfg.contains("{env:GIT_AUTHOR_NAME}"), "{user_cfg}");

    let models_toml = fs::read_to_string(fx.hya_home.join("config/models.toml"))?;
    assert!(
        models_toml.contains("[providers.azure-custom]"),
        "{models_toml}"
    );
    assert!(
        models_toml.contains("kind = \"openai-response\""),
        "{models_toml}"
    );
    assert!(
        models_toml.contains("api_key = \"{env:AZURE_OPENAI_API_KEY}\""),
        "{models_toml}"
    );
    assert!(
        models_toml.contains("{env:AZURE_HEADER_KEY}"),
        "{models_toml}"
    );
    assert!(
        models_toml.contains("[providers.local-chat]"),
        "{models_toml}"
    );
    assert!(models_toml.contains("kind = \"openai\""), "{models_toml}");
    assert!(!models_toml.contains(api_secret), "{models_toml}");

    // API key imported to auth.json (0600), OAuth tokens NOT copied, actionable hint emitted.
    let auth_path = fx.hya_home.join("data/auth.json");
    assert_mode_0600(&auth_path)?;
    let auth_raw = fs::read_to_string(&auth_path)?;
    assert!(
        !auth_raw.contains(oauth_access),
        "OAuth access token must never be copied"
    );
    assert!(
        !auth_raw.contains(oauth_refresh),
        "OAuth refresh token must never be copied"
    );
    assert_eq!(
        hya_backend::app::auth::load_token_in(&fx.hya_home.join("data"), "openai")?.as_deref(),
        Some(api_secret)
    );
    assert!(
        report["credential_notes"]
            .to_string()
            .contains("hya auth login openai --oauth chatgpt-plan"),
        "{report}"
    );
    assert!(
        report["already_interoperable"]
            .to_string()
            .contains(".codex/skills"),
        "{report}"
    );
    assert!(
        report["already_interoperable"]
            .to_string()
            .contains("AGENTS.md"),
        "{report}"
    );

    // Project config migrated cleanly
    let proj_cfg = fs::read_to_string(fx.project.join(".hya/config.toml"))?;
    assert!(
        proj_cfg.contains("default_model = \"openai/gpt-5-mini\""),
        "{proj_cfg}"
    );
    assert!(proj_cfg.contains("[mcp.proj-mcp]"), "{proj_cfg}");

    assert_eq!(before_codex, snapshot_tree(&fx.home.join(".codex"))?);
    fx.assert_config_valid()?;
    Ok(())
}

#[test]
fn pi_migration_maps_all_api_kinds_copies_skills_system_md_and_auth() -> Result<()> {
    let fx = EnvFixture::new()?;
    let models_secret = "sk-pi-SECRET-MODELS-777";
    let auth_secret = "sk-pi-SECRET-AUTH-666";

    fx.write(
        &fx.home.join(".pi/agent/settings.json"),
        r#"{
  "defaultProvider": "my-anthropic",
  "defaultModel": "claude-sonnet-4-6",
  "defaultThinkingLevel": "off",
  "theme": "dark",
  "extensions": ["./ext.ts"]
}"#,
    )?;
    fx.write(
        &fx.home.join(".pi/agent/models.json"),
        &format!(
            r#"{{
  "providers": {{
    "my-anthropic": {{
      "baseUrl": "https://ant.example.test/v1",
      "api": "anthropic-messages",
      "apiKey": "MY_ANTHROPIC_ENV_KEY",
      "models": [
        {{
          "id": "claude-sonnet-4-6",
          "name": "Claude Sonnet 4.6",
          "reasoning": true,
          "contextWindow": 200000,
          "maxTokens": 16384
        }}
      ]
    }},
    "my-openai-chat": {{
      "baseUrl": "https://chat.example.test/v1",
      "api": "openai-completions",
      "apiKey": "{models_secret}",
      "models": ["llama-3.3-70b"]
    }},
    "my-openai-resp": {{
      "baseUrl": "https://resp.example.test/v1",
      "api": "openai-responses",
      "apiKey": "${{RESP_KEY}}"
    }},
    "my-google": {{
      "baseUrl": "https://gemini.example.test/v1beta",
      "api": "google-generative-ai",
      "apiKey": "!op read op://vault/gemini"
    }}
  }}
}}"#
        ),
    )?;
    fx.write(
        &fx.home.join(".pi/agent/auth.json"),
        &format!(
            r#"{{
  "openrouter": {{ "type": "api_key", "key": "{auth_secret}" }},
  "openai-codex": {{ "type": "oauth", "access": "secret-oauth-access", "refresh": "secret-oauth-refresh" }}
}}"#
        ),
    )?;
    fx.write(
        &fx.home.join(".pi/agent/SYSTEM.md"),
        "# Pi system instructions\n",
    )?;
    fx.write(
        &fx.home.join(".pi/agent/skills/pi-playbook/SKILL.md"),
        "---\nname: pi-playbook\ndescription: Pi playbook\n---\nSteps...\n",
    )?;
    fx.write(
        &fx.project.join(".pi/settings.json"),
        r#"{ "defaultProvider": "my-openai-resp", "defaultModel": "gpt-5" }"#,
    )?;
    fx.write(
        &fx.project.join(".pi/skills/proj-pi/SKILL.md"),
        "---\nname: proj-pi\ndescription: Project Pi skill\n---\nBody\n",
    )?;

    let before_pi = snapshot_tree(&fx.home.join(".pi"))?;

    let (report, raw_out, raw_err) = fx.run_ok_json(&["migrate", "--from", "pi", "--json"])?;
    for secret in [
        models_secret,
        auth_secret,
        "secret-oauth-access",
        "secret-oauth-refresh",
    ] {
        assert!(
            !raw_out.contains(secret),
            "leaked secret in stdout: {raw_out}"
        );
        assert!(
            !raw_err.contains(secret),
            "leaked secret in stderr: {raw_err}"
        );
    }

    let user_cfg = fs::read_to_string(fx.hya_home.join("config/config.toml"))?;
    assert!(
        user_cfg.contains("default_model = \"my-anthropic/claude-sonnet-4-6\""),
        "{user_cfg}"
    );
    assert!(user_cfg.contains("reasoning = \"none\""), "{user_cfg}");

    let models_toml = fs::read_to_string(fx.hya_home.join("config/models.toml"))?;
    assert!(
        !models_toml.contains(models_secret),
        "literal key leaked into models.toml"
    );
    assert!(
        models_toml.contains("kind = \"anthropic\""),
        "{models_toml}"
    );
    assert!(
        models_toml.contains("api_key = \"{env:MY_ANTHROPIC_ENV_KEY}\""),
        "{models_toml}"
    );
    assert!(models_toml.contains("kind = \"openai\""), "{models_toml}");
    assert!(
        models_toml.contains("kind = \"openai-response\""),
        "{models_toml}"
    );
    assert!(
        models_toml.contains("api_key = \"{env:RESP_KEY}\""),
        "{models_toml}"
    );
    assert!(models_toml.contains("kind = \"google\""), "{models_toml}");

    // Literal keys stored in auth.json (0600)
    let auth_path = fx.hya_home.join("data/auth.json");
    assert_mode_0600(&auth_path)?;
    assert_eq!(
        hya_backend::app::auth::load_token_in(&fx.hya_home.join("data"), "my-openai-chat")?
            .as_deref(),
        Some(models_secret)
    );
    assert_eq!(
        hya_backend::app::auth::load_token_in(&fx.hya_home.join("data"), "openrouter")?.as_deref(),
        Some(auth_secret)
    );
    assert!(
        hya_backend::app::auth::load_token_in(&fx.hya_home.join("data"), "openai-codex")?.is_none()
    );
    assert!(
        report["credential_notes"]
            .to_string()
            .contains("hya auth login"),
        "{report}"
    );

    // Skills and SYSTEM.md copied
    assert!(
        fx.hya_home
            .join("config/skills/pi-playbook/SKILL.md")
            .is_file()
    );
    assert!(fx.project.join(".hya/skills/proj-pi/SKILL.md").is_file());
    assert!(
        fs::read_to_string(fx.hya_home.join("config/AGENTS.md"))?
            .contains("# Pi system instructions")
    );

    assert_eq!(before_pi, snapshot_tree(&fx.home.join(".pi"))?);
    fx.assert_config_valid()?;
    Ok(())
}

#[test]
fn conflict_preservation_comment_preservation_and_force_overwrite() -> Result<()> {
    let fx = EnvFixture::new()?;

    // Pre-populate existing Hya files WITH comments.
    fx.write(
        &fx.hya_home.join("config/config.toml"),
        r#"#:schema https://hya.ed-aisys.com/schema/v3/config.json
# user custom comment
schema_version = 3
default_model = "openai/gpt-4o"
reasoning = "low"

[mcp.shared]
command = ["existing-mcp"]
"#,
    )?;
    fx.write(
        &fx.hya_home.join("config/models.toml"),
        r#"#:schema https://hya.ed-aisys.com/schema/v3/models.json
# models comment
schema_version = 1

[providers.custom]
kind = "openai"
base_url = "https://existing.example/v1"
models = []
"#,
    )?;
    hya_backend::app::auth::JsonFileCredentialStore::new(fx.hya_home.join("data/auth.json")).save(
        "openai",
        &hya_backend::app::auth::AuthCredential::Api {
            token: "existing-openai-key".into(),
        },
    )?;
    fx.write(
        &fx.hya_home.join("config/AGENTS.md"),
        "# Existing Hya AGENTS\n",
    )?;
    fx.write(
        &fx.hya_home.join("config/commands/review.md"),
        "existing review\n",
    )?;

    // Conflicting sources
    fx.write(
        &fx.home.join(".codex/config.toml"),
        r#"
model = "gpt-5"
model_reasoning_effort = "high"

[model_providers.custom]
base_url = "https://new-codex.example/v1"
wire_api = "responses"

[mcp_servers.shared]
command = "new-mcp"

[mcp_servers.fresh]
command = "fresh-mcp"
"#,
    )?;
    fx.write(
        &fx.home.join(".codex/auth.json"),
        r#"{ "OPENAI_API_KEY": "new-openai-key" }"#,
    )?;
    fx.write(&fx.home.join(".claude/CLAUDE.md"), "# New Claude AGENTS\n")?;
    fx.write(&fx.home.join(".claude/commands/review.md"), "new review\n")?;

    // 1) Default (no --force): preserves all conflicts, adds non-conflicting `mcp.fresh`, preserves comments.
    let (report, _, _) = fx.run_ok_json(&["migrate", "--json"])?;
    assert!(
        report["summary"]["skipped_conflicts"].as_u64().unwrap_or(0) >= 6,
        "{report}"
    );
    assert_eq!(report["summary"]["overwritten"], 0, "{report}");

    let cfg = fs::read_to_string(fx.hya_home.join("config/config.toml"))?;
    assert!(cfg.contains("# user custom comment"), "{cfg}");
    assert!(cfg.contains("default_model = \"openai/gpt-4o\""), "{cfg}");
    assert!(cfg.contains("reasoning = \"low\""), "{cfg}");
    assert!(cfg.contains("existing-mcp"), "{cfg}");
    assert!(cfg.contains("[mcp.fresh]"), "{cfg}");

    let models = fs::read_to_string(fx.hya_home.join("config/models.toml"))?;
    assert!(models.contains("# models comment"), "{models}");
    assert!(models.contains("https://existing.example/v1"), "{models}");
    assert_eq!(
        hya_backend::app::auth::load_token_in(&fx.hya_home.join("data"), "openai")?.as_deref(),
        Some("existing-openai-key")
    );
    assert_eq!(
        fs::read_to_string(fx.hya_home.join("config/AGENTS.md"))?,
        "# Existing Hya AGENTS\n"
    );
    assert_eq!(
        fs::read_to_string(fx.hya_home.join("config/commands/review.md"))?,
        "existing review\n"
    );

    // 2) With --force: overwrites conflicting entries while preserving comments.
    let (force_report, _, _) = fx.run_ok_json(&["migrate", "--force", "--json"])?;
    assert!(
        force_report["summary"]["overwritten"].as_u64().unwrap_or(0) >= 6,
        "{force_report}"
    );

    let cfg2 = fs::read_to_string(fx.hya_home.join("config/config.toml"))?;
    assert!(cfg2.contains("# user custom comment"), "{cfg2}");
    assert!(cfg2.contains("default_model = \"openai/gpt-5\""), "{cfg2}");
    assert!(cfg2.contains("reasoning = \"high\""), "{cfg2}");
    assert!(cfg2.contains("new-mcp"), "{cfg2}");

    let models2 = fs::read_to_string(fx.hya_home.join("config/models.toml"))?;
    assert!(models2.contains("# models comment"), "{models2}");
    assert!(
        models2.contains("https://new-codex.example/v1"),
        "{models2}"
    );
    assert_eq!(
        hya_backend::app::auth::load_token_in(&fx.hya_home.join("data"), "openai")?.as_deref(),
        Some("new-openai-key")
    );
    assert!(
        fs::read_to_string(fx.hya_home.join("config/AGENTS.md"))?.contains("# New Claude AGENTS")
    );
    assert_eq!(
        fs::read_to_string(fx.hya_home.join("config/commands/review.md"))?,
        "new review\n"
    );

    // 3) Skipped provider conflict also skips its credential; forced replacement strips stale
    //    api_key/headers/auth.json when omitted and updates coherently when supplied.
    {
        let fx = EnvFixture::new()?;
        let new_token = "sk-new-endpoint-only-secret-123";
        let stale_token = "sk-stale-old-endpoint-secret-111";

        fx.write(
            &fx.hya_home.join("config/models.toml"),
            r#"# preserve top comment
schema_version = 1

[providers.corp]
kind = "openai-response"
base_url = "https://old-corp.example/v1"
api_key = "{env:OLD_CORP_KEY}"
headers = { "Authorization" = "{env:OLD_CORP_AUTH}", "X-Region" = "us-east-old" }
models = []

[providers.corp.compat]
headers = { "X-Compat-Auth" = "{env:OLD_COMPAT_AUTH}" }
"#,
        )?;
        fx.write(
            &fx.home.join(".codex/config.toml"),
            &format!(
                r#"
[model_providers.corp]
base_url = "https://new-corp.example/v1"
wire_api = "responses"
experimental_bearer_token = "{new_token}"
"#
            ),
        )?;

        let (rep, raw_out, raw_err) = fx.run_ok_json(&["migrate", "--from", "codex", "--json"])?;
        assert!(!raw_out.contains(new_token) && !raw_err.contains(new_token));
        assert_eq!(rep["summary"]["applied"], 0, "{rep}");
        assert_eq!(rep["summary"]["skipped_conflicts"], 2, "{rep}");
        assert!(
            hya_backend::app::auth::load_token_in(&fx.hya_home.join("data"), "corp")?.is_none(),
            "credential must not be saved when its provider endpoint conflicted and was skipped"
        );

        let (_, force_out, force_err) =
            fx.run_ok_json(&["migrate", "--from", "codex", "--force", "--json"])?;
        assert!(!force_out.contains(new_token) && !force_err.contains(new_token));
        assert_eq!(
            hya_backend::app::auth::load_token_in(&fx.hya_home.join("data"), "corp")?.as_deref(),
            Some(new_token)
        );

        // Save stale token and force-replace with an entry omitting api_key/headers/credentials.
        hya_backend::app::auth::JsonFileCredentialStore::new(fx.hya_home.join("data/auth.json"))
            .save(
                "corp",
                &hya_backend::app::auth::AuthCredential::Api {
                    token: stale_token.into(),
                },
            )?;
        fx.write(
            &fx.home.join(".codex/config.toml"),
            r#"
[model_providers.corp]
base_url = "https://stripped-corp.example/v1"
wire_api = "chat"
"#,
        )?;
        let (rep2, out2, err2) =
            fx.run_ok_json(&["migrate", "--from", "codex", "--force", "--json"])?;
        assert!(!out2.contains(stale_token) && !err2.contains(stale_token));
        assert_eq!(rep2["summary"]["overwritten"], 1, "{rep2}");
        let models = fs::read_to_string(fx.hya_home.join("config/models.toml"))?;
        assert!(models.contains("# preserve top comment"), "{models}");
        assert!(
            models.contains("https://stripped-corp.example/v1"),
            "{models}"
        );
        assert!(models.contains("kind = \"openai\""), "{models}");
        assert!(
            !models.contains("OLD_CORP_KEY")
                && !models.contains("api_key")
                && !models.contains("OLD_CORP_AUTH")
                && !models.contains("OLD_COMPAT_AUTH")
                && !models.contains("headers"),
            "stale api_key/headers/compat must be stripped on forced replacement: {models}"
        );
        assert!(
            hya_backend::app::auth::load_token_in(&fx.hya_home.join("data"), "corp")?.is_none()
        );
        fx.assert_config_valid()?;
    }

    fx.assert_config_valid()?;
    Ok(())
}

#[test]
fn scope_filters_starter_offline_replacement_and_idempotency() -> Result<()> {
    let fx = EnvFixture::new()?;

    // Empty environment exits cleanly with a friendly message.
    let (empty_out, _) = fx.run_ok_text(&["migrate"])?;
    assert!(
        empty_out.contains("No migratable configurations found"),
        "{empty_out}"
    );

    // Starter config with default_model = "hya/offline" should be updated without --force.
    fx.write(
        &fx.hya_home.join("config/config.toml"),
        "#:schema https://hya.ed-aisys.com/schema/v3/config.json\nschema_version = 3\ndefault_model = \"hya/offline\"\n",
    )?;
    fx.write(
        &fx.home.join(".claude/settings.json"),
        r#"{ "model": "claude-sonnet-4-6" }"#,
    )?;
    fx.write(&fx.project.join("CLAUDE.md"), "# Project guide\n")?;

    // --scope user touches user config only, NOT project AGENTS.md
    let (user_rep, _, _) = fx.run_ok_json(&["migrate", "--scope", "user", "--json"])?;
    assert_eq!(user_rep["summary"]["applied"], 1, "{user_rep}");
    assert!(
        fs::read_to_string(fx.hya_home.join("config/config.toml"))?
            .contains("default_model = \"anthropic/claude-sonnet-4-6\"")
    );
    assert!(!fx.project.join("AGENTS.md").exists());

    // --scope project touches project AGENTS.md only
    let (proj_rep, _, _) = fx.run_ok_json(&["migrate", "--scope", "project", "--json"])?;
    assert_eq!(proj_rep["summary"]["applied"], 1, "{proj_rep}");
    assert!(fx.project.join("AGENTS.md").is_file());

    // Re-running is idempotent
    let (rerun_rep, _, _) = fx.run_ok_json(&["migrate", "--json"])?;
    assert_eq!(rerun_rep["summary"]["applied"], 0, "{rerun_rep}");
    assert_eq!(rerun_rep["summary"]["overwritten"], 0, "{rerun_rep}");
    assert!(
        rerun_rep["summary"]["skipped_identical"]
            .as_u64()
            .unwrap_or(0)
            >= 2,
        "{rerun_rep}"
    );

    fx.assert_config_valid()?;
    Ok(())
}

#[test]
fn credential_bearing_urls_and_literal_header_allowlist_omit_secrets_without_leaking() -> Result<()>
{
    let fx = EnvFixture::new()?;
    let hdr_key_secret = "hdr-x-api-key-secret-111";
    let hdr_auth_secret = "Bearer hdr-auth-secret-222";
    let url_query_secret = "query-token-secret-333";
    let url_frag_secret = "frag-token-secret-444";
    let bad_url_secret = "bad-url-secret-555";
    let pi_hdr_secret = "pi-cookie-secret-666";
    let codex_iap_jwt = "eyJhbGciOiJFUzI1NiJ9.codex-iap-jwt-secret.sig123";
    let pi_iap_jwt = "eyJhbGciOiJFUzI1NiJ9.pi-iap-jwt-secret.sig456";
    let unlisted_val = "unlisted-custom-header-secret-789";

    fx.write(
        &fx.home.join(".codex/config.toml"),
        &format!(
            r#"
[model_providers.clean-with-hdrs]
base_url = "https://clean.example.test/v1"
wire_api = "responses"
http_headers = {{ "X-API-Key" = "{hdr_key_secret}", "Authorization" = "{hdr_auth_secret}", "X-Env-Key" = "${{MY_ENV_KEY}}", "X-Title" = "plain-ok" }}

[model_providers.query-frag-url]
base_url = "https://secret.example.test/v1?api_key={url_query_secret}#{url_frag_secret}"
wire_api = "responses"
experimental_bearer_token = "should-not-be-saved-for-omitted-provider"

[model_providers.bad-url]
base_url = "not a url {bad_url_secret}"
wire_api = "responses"

[model_providers.iap-codex]
base_url = "https://iap-codex.example.test/v1"
wire_api = "responses"
http_headers = {{ "X-Goog-IAP-JWT-Assertion" = "{codex_iap_jwt}", "X-Unlisted-Custom" = "{unlisted_val}", "OpenAI-Organization" = "org-123", "Anthropic-Version" = "2023-06-01", "X-Custom-Env" = "${{CUSTOM_ENV_HDR}}" }}
env_http_headers = {{ "X-Goog-IAP-JWT-Assertion-Ref" = "IAP_JWT_ENV" }}

[mcp_servers.secret-mcp]
url = "https://mcp.example.test/sse?token={url_query_secret}#{url_frag_secret}"
"#
        ),
    )?;
    fx.write(
        &fx.home.join(".pi/agent/models.json"),
        &format!(
            r#"{{
  "providers": {{
    "pi-hdr-test": {{
      "baseUrl": "https://pi.example.test/v1",
      "api": "openai-completions",
      "headers": {{
        "Cookie": "session={pi_hdr_secret}",
        "X-API-Key": "{{env:PI_API_KEY}}",
        "X-Tenant": "acme"
      }}
    }},
    "iap-pi": {{
      "baseUrl": "https://iap-pi.example.test/v1",
      "api": "anthropic-messages",
      "headers": {{
        "X-Goog-IAP-JWT-Assertion": "{pi_iap_jwt}",
        "X-Goog-IAP-JWT-Assertion-Env": "{{env:PI_IAP_JWT}}",
        "Authorization": "{{file:/run/secrets/pi-auth}}",
        "Anthropic-Beta": "prompt-caching-2024-07-31",
        "X-Region": "us-central1"
      }}
    }}
  }}
}}"#
        ),
    )?;

    let (json_val, raw_out, raw_err) = fx.run_ok_json(&["migrate", "--json"])?;
    let all_secrets = [
        hdr_key_secret,
        hdr_auth_secret,
        url_query_secret,
        url_frag_secret,
        bad_url_secret,
        pi_hdr_secret,
        codex_iap_jwt,
        pi_iap_jwt,
        unlisted_val,
    ];
    let models = fs::read_to_string(fx.hya_home.join("config/models.toml"))?;
    for secret in all_secrets {
        assert!(!raw_out.contains(secret), "leaked `{secret}` in stdout");
        assert!(!raw_err.contains(secret), "leaked `{secret}` in stderr");
        assert!(!models.contains(secret), "secret `{secret}` in models.toml");
    }

    for expected in [
        "X-Env-Key = \"{env:MY_ENV_KEY}\"",
        "X-Title = \"plain-ok\"",
        "X-API-Key = \"{env:PI_API_KEY}\"",
        "X-Tenant = \"acme\"",
        "X-Custom-Env = \"{env:CUSTOM_ENV_HDR}\"",
        "X-Goog-IAP-JWT-Assertion-Ref = \"{env:IAP_JWT_ENV}\"",
        "X-Goog-IAP-JWT-Assertion-Env = \"{env:PI_IAP_JWT}\"",
        "Authorization = \"{file:/run/secrets/pi-auth}\"",
        "OpenAI-Organization = \"org-123\"",
        "Anthropic-Version = \"2023-06-01\"",
        "Anthropic-Beta = \"prompt-caching-2024-07-31\"",
        "X-Region = \"us-central1\"",
    ] {
        assert!(
            models.contains(expected),
            "missing {expected} in:\n{models}"
        );
    }
    assert!(!models.contains("[providers.query-frag-url]"), "{models}");
    assert!(!models.contains("[providers.bad-url]"), "{models}");
    assert!(
        hya_backend::app::auth::load_token_in(&fx.hya_home.join("data"), "query-frag-url")?
            .is_none()
    );
    assert!(!fx.hya_home.join("config/config.toml").exists());

    let unsupported = json_val["unsupported"].to_string();
    for needle in [
        "X-API-Key",
        "Authorization",
        "Cookie",
        "query-frag-url",
        "bad-url",
        "model_providers.iap-codex.http_headers.X-Goog-IAP-JWT-Assertion",
        "model_providers.iap-codex.http_headers.X-Unlisted-Custom",
        "providers.iap-pi.headers.X-Goog-IAP-JWT-Assertion",
    ] {
        assert!(
            unsupported.contains(needle),
            "missing {needle} in {unsupported}"
        );
    }
    fx.assert_config_valid()?;
    Ok(())
}

#[test]
fn remote_mcp_headers_keep_references_and_omit_literal_secrets() -> Result<()> {
    let fx = EnvFixture::new()?;
    fx.write(
        &fx.home.join(".claude.json"),
        r#"{ "mcpServers": { "claude-docs": {
  "type": "http",
  "url": "https://claude.example.test/mcp",
  "headers": {
    "Authorization": "Bearer ${DOCS_TOKEN}",
    "X-Key": "${DOCS_KEY}",
    "X-Region": "eu",
    "X-Tenant": "${TENANT:-acme}",
    "X-Mixed": "literal-secret-1 ${DOCS_KEY}",
    "X-Literal": "literal-secret-2"
  }
} } }"#,
    )?;
    fx.write(
        &fx.home.join(".codex/config.toml"),
        r#"
[mcp_servers.codex-docs]
url = "https://codex.example.test/mcp"
bearer_token_env_var = "CODEX_DOCS_TOKEN"
http_headers = { X-Region = "us", X-Literal = "literal-secret-3" }
env_http_headers = { X-Key = "CODEX_DOCS_KEY", authorization = "CODEX_OLD", X-Bad = "not a name" }
"#,
    )?;

    let (report, stdout, stderr) = fx.run_ok_json(&["migrate", "--json"])?;
    let raw = fs::read_to_string(fx.hya_home.join("config/config.toml"))?;
    for text in [&stdout, &stderr, &raw] {
        assert!(!text.contains("literal-secret"), "{text}");
    }
    let config: toml::Table = toml::from_str(&raw)?;
    for (server, headers) in [
        (
            "claude-docs",
            toml::toml! {
                Authorization = "Bearer {env:DOCS_TOKEN}"
                X-Key = "{env:DOCS_KEY}"
                X-Region = "eu"
            },
        ),
        (
            "codex-docs",
            toml::toml! {
                Authorization = "Bearer {env:CODEX_DOCS_TOKEN}"
                X-Key = "{env:CODEX_DOCS_KEY}"
                X-Region = "us"
            },
        ),
    ] {
        assert_eq!(
            config["mcp"][server]["headers"].as_table(),
            Some(&headers),
            "{raw}"
        );
    }
    let unsupported = report["unsupported"].to_string();
    for item in [
        "mcpServers.claude-docs.headers.X-Tenant",
        "mcpServers.claude-docs.headers.X-Mixed",
        "mcpServers.claude-docs.headers.X-Literal",
        "mcp_servers.codex-docs.http_headers.X-Literal",
        "mcp_servers.codex-docs header X-Bad",
    ] {
        assert!(unsupported.contains(item), "missing {item}: {unsupported}");
    }
    fx.assert_config_valid()?;
    Ok(())
}

#[test]
fn an_unknown_effort_lists_every_supported_level() -> Result<()> {
    for (source, path, settings) in [
        (
            "claude",
            ".claude/settings.json",
            r#"{ "effortLevel": "bogus" }"#,
        ),
        (
            "codex",
            ".codex/config.toml",
            "model_reasoning_effort = \"bogus\"\n",
        ),
        (
            "pi",
            ".pi/agent/settings.json",
            r#"{ "defaultThinkingLevel": "bogus" }"#,
        ),
    ] {
        let fx = EnvFixture::new()?;
        fx.write(&fx.home.join(path), settings)?;
        let (_, raw, _) = fx.run_ok_json(&["migrate", "--from", source, "--dry-run", "--json"])?;
        assert!(
            raw.contains("none, minimal, low, medium, high, xhigh, max, ultra, persistent."),
            "{source}: {raw}"
        );
    }
    Ok(())
}

#[test]
fn migrate_preflight_path_traversal_symlink_and_encoding_safety() -> Result<()> {
    // 1. Source TOML parse diagnostics omit source excerpts and secrets.
    {
        let fx = EnvFixture::new()?;
        let secret = "sk-unterminated-toml-secret-987";
        fx.write(
            &fx.home.join(".codex/config.toml"),
            &format!("model = \"gpt-5\"\nexperimental_bearer_token = \"{secret}\n"),
        )?;
        let (json_val, json_raw, json_err) =
            fx.run_ok_json(&["migrate", "--from", "codex", "--dry-run", "--json"])?;
        assert!(!json_raw.contains(secret) && !json_err.contains(secret));
        let reason = json_val["unsupported"][0]["reason"].as_str().unwrap_or("");
        assert!(
            reason.contains("config.toml")
                && reason.contains("line 2")
                && reason.contains("column"),
            "{reason}"
        );
    }

    // 2. Malformed existing destination TOML and non-UTF-8 AGENTS.md fail preflight without writing or leaking.
    {
        let fx = EnvFixture::new()?;
        let secret = "broken-models-toml-secret-777";
        fx.write(
            &fx.home.join(".codex/config.toml"),
            "model = \"gpt-5\"\n[model_providers.my-prov]\nbase_url = \"https://prov.example.test/v1\"\nwire_api = \"responses\"\n",
        )?;
        fx.write(
            &fx.hya_home.join("config/models.toml"),
            &format!("schema_version = 1\nbroken = \"{secret}\n"),
        )?;
        let apply = fx.run(&["migrate", "--from", "codex"])?;
        assert!(!apply.status.success());
        assert!(!String::from_utf8(apply.stderr)?.contains(secret));
        assert!(!fx.hya_home.join("config/config.toml").exists());

        let fx_utf = EnvFixture::new()?;
        fx_utf.write(
            &fx_utf.home.join(".claude/CLAUDE.md"),
            "# New Claude rules\n",
        )?;
        let dst = fx_utf.hya_home.join("config/AGENTS.md");
        fs::create_dir_all(dst.parent().context("parent")?)?;
        let non_utf8 = vec![0xff, 0xfe, 0x00, 0x80, b'X'];
        fs::write(&dst, &non_utf8)?;
        assert!(
            !fx_utf
                .run(&["migrate", "--from", "claude"])?
                .status
                .success()
        );
        assert_eq!(fs::read(&dst)?, non_utf8);
    }

    // 3. No-force skill install preserves existing empty destination dir.
    {
        let fx = EnvFixture::new()?;
        let pi_skills = fx.home.join(".pi/agent/skills");
        fs::create_dir_all(pi_skills.join("existing-empty"))?;
        fs::write(
            pi_skills.join("existing-empty/SKILL.md"),
            "---\nname: existing-empty\ndescription: Existing empty skill\n---\nBody\n",
        )?;
        fs::create_dir_all(pi_skills.join("fresh-skill/sub"))?;
        fs::write(
            pi_skills.join("fresh-skill/SKILL.md"),
            "---\nname: fresh-skill\ndescription: Fresh skill\n---\nBody\n",
        )?;
        fs::write(pi_skills.join("fresh-skill/sub/notes.txt"), "nested\n")?;

        let dst_empty = fx.hya_home.join("config/skills/existing-empty");
        fs::create_dir_all(&dst_empty)?;
        let (rep, _, _) = fx.run_ok_json(&["migrate", "--from", "pi", "--json"])?;
        assert_eq!(rep["summary"]["applied"], 1, "{rep}");
        assert_eq!(rep["summary"]["skipped_conflicts"], 1, "{rep}");
        assert_eq!(fs::read_dir(&dst_empty)?.count(), 0);
        assert_eq!(
            fs::read_to_string(fx.hya_home.join("config/skills/fresh-skill/sub/notes.txt"))?,
            "nested\n"
        );
    }

    // 4. Unix backslash traversal, symlinked destination dirs (top-level & nested), and symlink cycles.
    #[cfg(unix)]
    {
        let fx = EnvFixture::new()?;
        let proj_cmds = fx.project.join(".claude/commands");
        fs::create_dir_all(&proj_cmds)?;
        fs::write(proj_cmds.join(r"..\escaped.md"), "pwned\n")?;
        fs::write(proj_cmds.join("safe.md"), "safe command\n")?;
        let _ = fx.run_ok_json(&[
            "migrate", "--from", "claude", "--scope", "project", "--json",
        ])?;
        assert!(fx.project.join(".hya/commands/safe.md").is_file());
        assert!(!fx.project.join(".hya/escaped.md").exists());
        assert!(
            !fx.project
                .join(".hya/commands")
                .join(r"..\escaped.md")
                .exists()
        );

        // Symlink cycle in source commands dir terminates cleanly for onboarding hint & dry-run.
        let cycle_cmds = fx.home.join(".claude/commands");
        fs::create_dir_all(cycle_cmds.join("sub"))?;
        fs::write(cycle_cmds.join("sub/good.md"), "hello\n")?;
        std::os::unix::fs::symlink(&cycle_cmds, cycle_cmds.join("sub/loop"))?;
        assert!(
            hya_backend::migrate::first_run_migration_hint(Some(&fx.home), Some(&fx.project))
                .as_deref()
                .is_some_and(|h| h.contains("Claude Code"))
        );
        let (dry_json, _, _) = fx.run_ok_json(&[
            "migrate",
            "--from",
            "claude",
            "--scope",
            "user",
            "--dry-run",
            "--json",
        ])?;
        let cmd_actions: Vec<_> = dry_json["actions"]
            .as_array()
            .context("actions")?
            .iter()
            .filter(|a| a["kind"] == "copy_command")
            .collect();
        assert_eq!(cmd_actions.len(), 1, "{cmd_actions:?}");
        assert_eq!(cmd_actions[0]["detail"]["name"], "sub/good.md");

        // Destination symlink rejection (top-level commands, nested commands/ops, and skills) keeps sources immutable.
        let fx_sym = EnvFixture::new()?;
        let src_cmds = fx_sym.home.join(".claude/commands/ops");
        fs::create_dir_all(&src_cmds)?;
        fs::write(src_cmds.join("deploy.md"), "deploy\n")?;
        let dst_cfg = fx_sym.hya_home.join("config");
        fs::create_dir_all(&dst_cfg)?;
        std::os::unix::fs::symlink(
            fx_sym.home.join(".claude/commands"),
            dst_cfg.join("commands"),
        )?;
        let before_claude = snapshot_tree(&fx_sym.home.join(".claude"))?;
        assert!(
            !fx_sym
                .run(&["migrate", "--from", "claude"])?
                .status
                .success()
        );
        fs::remove_file(dst_cfg.join("commands"))?;
        fs::create_dir_all(dst_cfg.join("commands"))?;
        std::os::unix::fs::symlink(&src_cmds, dst_cfg.join("commands/ops"))?;
        assert!(
            !fx_sym
                .run(&["migrate", "--from", "claude"])?
                .status
                .success()
        );
        assert_eq!(before_claude, snapshot_tree(&fx_sym.home.join(".claude"))?);

        let src_skills = fx_sym.home.join(".pi/agent/skills");
        fs::create_dir_all(src_skills.join("s1"))?;
        fs::write(src_skills.join("s1/SKILL.md"), "skill body\n")?;
        std::os::unix::fs::symlink(&src_skills, dst_cfg.join("skills"))?;
        let before_pi = snapshot_tree(&fx_sym.home.join(".pi"))?;
        assert!(!fx_sym.run(&["migrate", "--from", "pi"])?.status.success());
        assert_eq!(before_pi, snapshot_tree(&fx_sym.home.join(".pi"))?);
    }

    Ok(())
}
