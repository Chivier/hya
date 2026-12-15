//! Claude Code configuration migration adapter.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{Map, Value};

use super::MigrationAdapter;
use super::inspect::Inspection;
use super::plan::{
    ActionScope, CredentialNote, CredentialNoteKind, MigratedMcpServer, MigratedProvider,
    MigrationAction, MigrationContext, Scope, SecretClassification, SourceDiscovery, SourceKind,
    classify_api_key, has_markdown_entry_shallow, has_skill_entry_shallow,
    normalize_env_placeholder, sanitize_mcp_name, validate_migration_url,
};
use crate::provider::{ReasoningEffort, SecretString};

pub(crate) struct ClaudeAdapter;

impl MigrationAdapter for ClaudeAdapter {
    fn source(&self) -> SourceKind {
        SourceKind::Claude
    }

    fn display_name(&self) -> &'static str {
        SourceKind::Claude.display_name()
    }

    fn detect(&self, ctx: &MigrationContext) -> Vec<PathBuf> {
        let mut files = Vec::new();
        if let Some(home) = &ctx.home_dir {
            push_if_file(&mut files, home.join(".claude.json"));
        }
        if let Some(claude_dir) = ctx.claude_dir() {
            for rel in [
                "settings.json",
                "settings.local.json",
                "CLAUDE.md",
                ".credentials.json",
            ] {
                push_if_file(&mut files, claude_dir.join(rel));
            }
            if has_markdown_entry_shallow(&claude_dir.join("commands")) {
                files.push(claude_dir.join("commands"));
            }
            if has_skill_entry_shallow(&claude_dir.join("skills")) {
                files.push(claude_dir.join("skills"));
            }
        }
        if let Some(proj) = &ctx.project_dir {
            for rel in [
                ".mcp.json",
                "CLAUDE.md",
                ".claude/CLAUDE.md",
                ".claude/settings.json",
                ".claude/settings.local.json",
            ] {
                push_if_file(&mut files, proj.join(rel));
            }
            if has_markdown_entry_shallow(&proj.join(".claude/commands")) {
                files.push(proj.join(".claude/commands"));
            }
            if has_skill_entry_shallow(&proj.join(".claude/skills")) {
                files.push(proj.join(".claude/skills"));
            }
        }
        files
    }

    fn inspect(&self, ctx: &MigrationContext, scope: Scope) -> Result<SourceDiscovery> {
        let mut out = Inspection::new(self.source());

        if scope.includes_user() {
            inspect_user(ctx, scope, &mut out);
        } else if scope.includes_project()
            && let Some(home) = &ctx.home_dir
        {
            // Project-only scope still checks project-keyed MCP entries inside `~/.claude.json`.
            inspect_claude_json_project_mcp(ctx, &home.join(".claude.json"), &mut out);
        }

        if scope.includes_project()
            && let Some(proj) = &ctx.project_dir
        {
            inspect_project(ctx, proj, &mut out);
        }

        Ok(out.found)
    }
}

fn push_if_file(out: &mut Vec<PathBuf>, p: PathBuf) {
    if p.is_file() {
        out.push(p);
    }
}

fn inspect_user(ctx: &MigrationContext, scope: Scope, out: &mut Inspection) {
    if let Some(home) = &ctx.home_dir {
        let claude_json = home.join(".claude.json");
        if let Some(obj) = out.json_object(&claude_json) {
            if let Some(servers) = obj.get("mcpServers").and_then(Value::as_object) {
                parse_mcp_servers(
                    servers,
                    ActionScope::User,
                    &claude_json,
                    &ctx.config_file,
                    out,
                );
            }
            if obj.get("oauthAccount").is_some_and(|v| !v.is_null()) {
                out.found.credential_notes.push(CredentialNote {
                    source: SourceKind::Claude,
                    source_path: claude_json.clone(),
                    provider_id: "anthropic".into(),
                    kind: CredentialNoteKind::OAuthHint,
                    message: "Claude Code OAuth session detected (not copied directly)".into(),
                    hint: Some(
                        "Authenticate in Hya with `hya auth login anthropic --api-key-stdin` or `hya provider add`."
                            .into(),
                    ),
                });
                out.unsupported(
                    claude_json.clone(),
                    "oauthAccount".into(),
                    "Claude Code OAuth credentials are not copied directly into Hya".into(),
                    Some(
                        "Use `hya auth login anthropic --api-key-stdin` or `hya provider add`."
                            .into(),
                    ),
                );
            }
            if scope.includes_project() {
                extract_claude_json_project_mcp(ctx, &claude_json, &obj, out);
            }
        }
    }

    let Some(claude_dir) = ctx.claude_dir() else {
        return;
    };

    // Merge ~/.claude/settings.json and ~/.claude/settings.local.json (local overrides base).
    inspect_settings_pair(
        &claude_dir.join("settings.json"),
        &claude_dir.join("settings.local.json"),
        ActionScope::User,
        ctx,
        &ctx.config_file,
        out,
    );

    let creds_path = claude_dir.join(".credentials.json");
    if creds_path.is_file() {
        out.found.files.push(creds_path.clone());
        out.found.credential_notes.push(CredentialNote {
            source: SourceKind::Claude,
            source_path: creds_path.clone(),
            provider_id: "anthropic".into(),
            kind: CredentialNoteKind::OAuthHint,
            message: "Claude Code `.credentials.json` OAuth tokens are not copied".into(),
            hint: Some(
                "Run `hya auth login anthropic --api-key-stdin` or configure a provider with `hya provider add`."
                    .into(),
            ),
        });
        out.unsupported(
            creds_path,
            ".credentials.json".into(),
            "Claude Code OAuth session tokens are not imported directly".into(),
            Some("Authenticate via `hya auth login`.".into()),
        );
    }

    out.context(
        ActionScope::User,
        claude_dir.join("CLAUDE.md"),
        &ctx.user_agents_md(),
        "Claude Code user CLAUDE.md",
    );
    out.commands(
        ActionScope::User,
        &claude_dir.join("commands"),
        &ctx.user_commands_dir(),
    );
    out.native_skills(claude_dir.join("skills"), "~/.claude/skills");
}

fn inspect_claude_json_project_mcp(
    ctx: &MigrationContext,
    claude_json: &Path,
    out: &mut Inspection,
) {
    if !claude_json.is_file() {
        return;
    }
    let Ok(raw) = std::fs::read_to_string(claude_json) else {
        return;
    };
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw) else {
        return;
    };
    let before = out.found.actions.len();
    extract_claude_json_project_mcp(ctx, claude_json, &obj, out);
    if out.found.actions.len() > before {
        out.found.files.push(claude_json.to_path_buf());
    }
}

fn extract_claude_json_project_mcp(
    ctx: &MigrationContext,
    claude_json: &Path,
    obj: &Map<String, Value>,
    out: &mut Inspection,
) {
    let (Some(proj), Some(proj_cfg)) = (&ctx.project_dir, ctx.project_config_file()) else {
        return;
    };
    let Some(projects) = obj.get("projects").and_then(Value::as_object) else {
        return;
    };
    let canon = proj.canonicalize().ok();
    for (key, val) in projects {
        let key_path = Path::new(key);
        let matches = key_path == proj.as_path()
            || canon.as_deref().is_some_and(|c| {
                key_path == c || key_path.canonicalize().ok().as_deref() == Some(c)
            });
        if matches && let Some(servers) = val.get("mcpServers").and_then(Value::as_object) {
            parse_mcp_servers(servers, ActionScope::Project, claude_json, &proj_cfg, out);
        }
    }
}

fn inspect_project(ctx: &MigrationContext, proj: &Path, out: &mut Inspection) {
    let Some(proj_cfg) = ctx.project_config_file() else {
        return;
    };

    let mcp_json = proj.join(".mcp.json");
    if let Some(obj) = out.json_object(&mcp_json)
        && let Some(servers) = obj.get("mcpServers").and_then(Value::as_object)
    {
        parse_mcp_servers(servers, ActionScope::Project, &mcp_json, &proj_cfg, out);
    }

    inspect_settings_pair(
        &proj.join(".claude/settings.json"),
        &proj.join(".claude/settings.local.json"),
        ActionScope::Project,
        ctx,
        &proj_cfg,
        out,
    );

    if let Some(target) = ctx.project_agents_md() {
        for (path, label) in [
            ("CLAUDE.md", "Claude Code project CLAUDE.md"),
            (".claude/CLAUDE.md", "Claude Code .claude/CLAUDE.md"),
        ] {
            if out.context(ActionScope::Project, proj.join(path), &target, label) {
                break;
            }
        }
    }
    if let Some(target) = ctx.project_commands_dir() {
        out.commands(
            ActionScope::Project,
            &proj.join(".claude/commands"),
            &target,
        );
    }
    if let Some(target) = ctx.project_skills_dir() {
        out.skills(ActionScope::Project, &proj.join(".claude/skills"), &target);
    }
}

fn inspect_settings_pair(
    base_path: &Path,
    local_path: &Path,
    scope: ActionScope,
    ctx: &MigrationContext,
    target_cfg: &Path,
    out: &mut Inspection,
) {
    let base = out.json_object(base_path);
    let local = out.json_object(local_path);
    if base.is_none() && local.is_none() {
        return;
    }

    // Track effective scalar values with the source file that supplied them.
    let mut model: Option<(String, PathBuf)> = None;
    let mut effort: Option<(String, PathBuf)> = None;
    let mut env_entries: BTreeMap<String, (String, PathBuf)> = BTreeMap::new();
    let mut mcp_entries: BTreeMap<String, (Value, PathBuf)> = BTreeMap::new();

    for (path, opt_map) in [(base_path, base), (local_path, local)] {
        let Some(map) = opt_map else { continue };

        if let Some(m) = map
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            model = Some((m.to_owned(), path.to_path_buf()));
        }

        if let Some(e) = map
            .get("effortLevel")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            effort = Some((e.to_owned(), path.to_path_buf()));
        }

        if let Some(env_map) = map.get("env").and_then(Value::as_object) {
            for (k, v) in env_map {
                if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    env_entries.insert(k.clone(), (s.to_owned(), path.to_path_buf()));
                }
            }
        }

        if let Some(servers) = map.get("mcpServers").and_then(Value::as_object) {
            for (k, v) in servers {
                mcp_entries.insert(k.clone(), (v.clone(), path.to_path_buf()));
            }
        }

        report_unsupported_claude_keys(&map, path, out);
    }

    if let Some((raw_model, src_path)) = model {
        match normalize_claude_model(&raw_model) {
            Some(normalized) => out.found.actions.push(MigrationAction::SetDefaultModel {
                scope,
                source: SourceKind::Claude,
                source_path: src_path,
                target_path: target_cfg.to_path_buf(),
                model: normalized,
            }),
            None => out.unsupported(
                src_path,
                format!("model = \"{raw_model}\""),
                "Hya requires `<provider>/<model>` format for default_model".into(),
                Some("Set with `hya model default <provider>/<model>`.".into()),
            ),
        }
    }

    if let Some((raw_effort, src_path)) = effort {
        match ReasoningEffort::parse(&raw_effort) {
            Some(parsed) => out.found.actions.push(MigrationAction::SetReasoning {
                scope,
                source: SourceKind::Claude,
                source_path: src_path,
                target_path: target_cfg.to_path_buf(),
                effort: parsed.as_str().to_owned(),
            }),
            None => out.unsupported(
                src_path,
                format!("effortLevel = \"{raw_effort}\""),
                "unrecognized reasoning effort level".into(),
                Some("Hya supports: none, minimal, low, medium, high, xhigh, max.".into()),
            ),
        }
    }

    for (name, (val, src_path)) in mcp_entries {
        let mut single = Map::new();
        single.insert(name, val);
        parse_mcp_servers(&single, scope, &src_path, target_cfg, out);
    }

    if !env_entries.is_empty() {
        if scope == ActionScope::Project {
            let keys: Vec<&str> = env_entries.keys().map(String::as_str).collect();
            let src_path = env_entries
                .values()
                .next()
                .map_or_else(|| base_path.to_path_buf(), |(_, p)| p.clone());
            out.unsupported(
                src_path,
                format!("env ({})", keys.join(", ")),
                "project-level environment variables and credentials are user-local in Hya".into(),
                Some("Configure provider credentials in user `auth.json` or `models.toml`.".into()),
            );
        } else {
            import_claude_env(ctx, &env_entries, out);
        }
    }
}

fn import_claude_env(
    ctx: &MigrationContext,
    env: &BTreeMap<String, (String, PathBuf)>,
    out: &mut Inspection,
) {
    // Anthropic provider keys from Claude Code `env`.
    let ant_key = env
        .get("ANTHROPIC_API_KEY")
        .or_else(|| env.get("ANTHROPIC_AUTH_TOKEN"));
    let ant_url = env.get("ANTHROPIC_BASE_URL");
    if ant_key.is_some() || ant_url.is_some() {
        let src_path = ant_key
            .or(ant_url)
            .map_or_else(PathBuf::new, |(_, p)| p.clone());
        let mut base_url_valid = true;
        let base_url = match ant_url {
            Some((u, p)) => match validate_migration_url(u) {
                Ok(()) => Some(u.clone()),
                Err(e) => {
                    out.unsupported(p.clone(), "env.ANTHROPIC_BASE_URL".into(), e, None);
                    base_url_valid = false;
                    None
                }
            },
            None => Some("https://api.anthropic.com/v1".to_owned()),
        };

        if base_url_valid {
            let mut api_key_ref = None;
            let mut pending_literal_token: Option<(SecretString, PathBuf)> = None;
            if let Some((raw_key, key_path)) = ant_key {
                match classify_api_key(raw_key, false) {
                    SecretClassification::Ref(r) => {
                        out.found.credential_notes.push(CredentialNote {
                            source: SourceKind::Claude,
                            source_path: key_path.clone(),
                            provider_id: "anthropic".into(),
                            kind: CredentialNoteKind::EnvVarPreserved,
                            message: format!("preserved secret reference `{r}` in models.toml"),
                            hint: None,
                        });
                        api_key_ref = Some(r);
                    }
                    SecretClassification::ShellCommand => {
                        out.unsupported(
                            key_path.clone(),
                            "env.ANTHROPIC_API_KEY".into(),
                            "shell command key helpers are not supported".into(),
                            Some(
                                "Store the API key via `hya auth login anthropic --api-key-stdin`."
                                    .into(),
                            ),
                        );
                    }
                    SecretClassification::Literal(tok) => {
                        pending_literal_token = Some((SecretString::new(tok), key_path.clone()));
                    }
                }
            }

            if base_url.is_some() || api_key_ref.is_some() || ant_key.is_some() {
                out.found.actions.push(MigrationAction::UpsertProvider {
                    source: SourceKind::Claude,
                    source_path: src_path,
                    target_path: ctx.models_file.clone(),
                    provider: MigratedProvider {
                        id: "anthropic".into(),
                        kind: "anthropic".into(),
                        base_url,
                        api_key_ref,
                        headers: BTreeMap::new(),
                        models: Vec::new(),
                    },
                });
                if let Some((token, key_path)) = pending_literal_token {
                    out.found.actions.push(MigrationAction::SaveCredential {
                        source: SourceKind::Claude,
                        source_path: key_path,
                        target_path: ctx.auth_file.clone(),
                        provider_id: "anthropic".into(),
                        token,
                        note: "from Claude Code settings env".into(),
                        requires_provider_route: true,
                    });
                }
            }
        }
    }

    let other_keys: Vec<(&str, &PathBuf)> = env
        .iter()
        .filter(|(k, _)| {
            !matches!(
                k.as_str(),
                "ANTHROPIC_API_KEY" | "ANTHROPIC_AUTH_TOKEN" | "ANTHROPIC_BASE_URL"
            )
        })
        .map(|(k, (_, p))| (k.as_str(), p))
        .collect();
    if !other_keys.is_empty() {
        let names: Vec<&str> = other_keys.iter().map(|(k, _)| *k).collect();
        out.unsupported(
            other_keys[0].1.clone(),
            format!("env ({})", names.join(", ")),
            "Claude Code custom `env` entries have no global Hya config equivalent".into(),
            Some(
                "Export non-provider variables in your shell environment or per-MCP `env`.".into(),
            ),
        );
    }
}

fn report_unsupported_claude_keys(map: &Map<String, Value>, path: &Path, out: &mut Inspection) {
    const KNOWN: &[(&str, &str, Option<&str>)] = &[
        (
            "hooks",
            "Claude Code hooks syntax is not directly compatible with Hya config.toml",
            Some("Use Hya sidecar plugins (`[plugins.<id>]`) or `hya bundle install --claude`."),
        ),
        (
            "permissions",
            "Claude Code permissions syntax differs from Hya permissions.toml",
            Some("Configure rules in `permissions.toml` or via `hya permissions add`."),
        ),
        (
            "enabledPlugins",
            "Claude Code plugins are managed as bundles in Hya",
            Some("Install compatible bundles with `hya bundle install --claude`."),
        ),
        (
            "extraKnownMarketplaces",
            "Claude Code plugin marketplaces use Hya bundle registries instead",
            Some("Manage registries with `hya bundle registry` or `hya bundle install --claude`."),
        ),
        (
            "plugins",
            "Claude Code plugin settings are managed as bundles in Hya",
            Some("Use `hya bundle install --claude`."),
        ),
        (
            "statusLine",
            "Claude Code statusLine scripts are replaced by Hya tui.toml statusline presets",
            Some("Configure statusline segments in `tui.toml`."),
        ),
        (
            "apiKeyHelper",
            "Shell command API key helpers are not supported in Hya",
            Some(
                "Use `hya auth login <provider> --api-key-stdin` or `{env:VAR}` in `models.toml`.",
            ),
        ),
        (
            "awsAuthRefresh",
            "Claude Code AWS auth refresh scripts are not supported in Hya",
            None,
        ),
    ];

    out.report_keys(path, KNOWN, |k| map.get(k).is_some_and(|v| !v.is_null()));
}

pub(crate) fn normalize_claude_model(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return None;
    }
    if let Some((provider, model)) = trimmed.split_once('/') {
        return (!provider.is_empty() && !model.is_empty()).then(|| trimmed.to_owned());
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("claude-") {
        return Some(format!("anthropic/{trimmed}"));
    }
    match lower.as_str() {
        "sonnet" => Some("anthropic/claude-sonnet-4-6".into()),
        "opus" => Some("anthropic/claude-opus-4-6".into()),
        "haiku" => Some("anthropic/claude-haiku-4-5".into()),
        _ => None,
    }
}

fn parse_mcp_servers(
    servers: &Map<String, Value>,
    scope: ActionScope,
    source_path: &Path,
    target_cfg: &Path,
    out: &mut Inspection,
) {
    for (raw_name, val) in servers {
        let Some(obj) = val.as_object() else {
            continue;
        };
        let Some(name) = sanitize_mcp_name(raw_name) else {
            out.unsupported(
                source_path.to_path_buf(),
                format!("mcpServers.{raw_name}"),
                "MCP server name cannot be represented as a valid Hya server identifier".into(),
                Some("Use ASCII letters, digits, `-`, and `_` (without `__`).".into()),
            );
            continue;
        };

        let url = match obj
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(u) => match validate_migration_url(u) {
                Ok(()) => Some(u.to_owned()),
                Err(e) => {
                    out.unsupported(
                        source_path.to_path_buf(),
                        format!("mcpServers.{raw_name}.url"),
                        e,
                        None,
                    );
                    continue;
                }
            },
            None => None,
        };

        let mut command = Vec::new();
        if let Some(cmd) = obj
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            command.push(cmd.to_owned());
            if let Some(args) = obj.get("args").and_then(Value::as_array) {
                for a in args {
                    if let Some(s) = a.as_str() {
                        command.push(s.to_owned());
                    }
                }
            }
        }

        if url.is_none() && command.is_empty() {
            out.unsupported(
                source_path.to_path_buf(),
                format!("mcpServers.{raw_name}"),
                "MCP server entry has neither `command` nor `url`".into(),
                None,
            );
            continue;
        }

        let transport = if url.is_some() {
            match obj.get("type").and_then(Value::as_str) {
                Some("sse") => Some("sse".to_owned()),
                Some("http" | "streamable-http" | "streamable_http") => Some("http".to_owned()),
                _ => None,
            }
        } else {
            None
        };

        let mut env = BTreeMap::new();
        if let Some(env_map) = obj.get("env").and_then(Value::as_object) {
            for (k, v) in env_map {
                if let Some(s) = v.as_str() {
                    env.insert(k.clone(), normalize_env_placeholder(s, false));
                }
            }
        }

        if let Some(headers) = obj.get("headers").and_then(Value::as_object)
            && !headers.is_empty()
        {
            let keys: Vec<&str> = headers.keys().map(String::as_str).collect();
            out.unsupported(
                source_path.to_path_buf(),
                format!("mcpServers.{raw_name}.headers ({})", keys.join(", ")),
                "Hya `[mcp.<name>]` does not yet support static HTTP `headers` fields"
                    .into(),
                Some(
                    "The server URL was imported; configure authentication via MCP OAuth or a local proxy if required."
                        .into(),
                ),
            );
        }

        let enabled = obj.get("disabled").and_then(Value::as_bool).map(|d| !d);
        let timeout_ms = obj
            .get("timeoutMs")
            .or_else(|| obj.get("timeout_ms"))
            .or_else(|| obj.get("timeout"))
            .and_then(Value::as_u64);

        out.found.actions.push(MigrationAction::UpsertMcpServer {
            scope,
            source: SourceKind::Claude,
            source_path: source_path.to_path_buf(),
            target_path: target_cfg.to_path_buf(),
            name,
            config: MigratedMcpServer {
                command,
                env,
                url,
                transport,
                enabled,
                timeout_ms,
                description: None,
            },
        });
    }
}
