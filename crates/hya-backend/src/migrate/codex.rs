//! Codex CLI configuration migration adapter.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::Value as JV;
use toml::Value as TV;

use super::MigrationAdapter;
use super::inspect::Inspection;
use super::plan::{
    ActionScope, CredentialNote, CredentialNoteKind, InteroperableNote, MigratedMcpServer,
    MigratedProvider, MigrationAction, MigrationContext, Scope, SecretClassification,
    SourceDiscovery, SourceKind, classify_api_key, format_toml_error, has_skill_entry_shallow,
    is_allowed_literal_header_name, is_env_var_name, is_hya_secret_ref, normalize_env_placeholder,
    sanitize_mcp_name, validate_migration_url,
};
use crate::app::config;
use crate::provider::{ReasoningEffort, SecretString, valid_provider_id};

pub(crate) struct CodexAdapter;

impl MigrationAdapter for CodexAdapter {
    fn source(&self) -> SourceKind {
        SourceKind::Codex
    }

    fn display_name(&self) -> &'static str {
        SourceKind::Codex.display_name()
    }

    fn detect(&self, ctx: &MigrationContext) -> Vec<PathBuf> {
        let mut files = Vec::new();
        if let Some(dir) = ctx.codex_dir() {
            for rel in ["config.toml", "auth.json", "AGENTS.md"] {
                let p = dir.join(rel);
                if p.is_file() {
                    files.push(p);
                }
            }
            if has_skill_entry_shallow(&dir.join("skills")) {
                files.push(dir.join("skills"));
            }
        }
        if let Some(proj) = &ctx.project_dir {
            let p = proj.join(".codex/config.toml");
            if p.is_file() {
                files.push(p);
            }
        }
        files
    }

    fn inspect(&self, ctx: &MigrationContext, scope: Scope) -> Result<SourceDiscovery> {
        let mut out = Inspection::new(self.source());

        if scope.includes_user()
            && let Some(dir) = ctx.codex_dir()
        {
            inspect_user(ctx, &dir, &mut out);
        }

        if scope.includes_project()
            && let Some(proj) = &ctx.project_dir
        {
            inspect_project(ctx, proj, &mut out);
        }

        Ok(out.found)
    }
}

fn inspect_user(ctx: &MigrationContext, codex_dir: &Path, out: &mut Inspection) {
    let cfg_path = codex_dir.join("config.toml");
    if cfg_path.is_file() {
        inspect_codex_toml(ctx, &cfg_path, ActionScope::User, &ctx.config_file, out);
    }

    let auth_path = codex_dir.join("auth.json");
    if auth_path.is_file() {
        inspect_codex_auth(ctx, &auth_path, out);
    }

    out.context(
        ActionScope::User,
        codex_dir.join("AGENTS.md"),
        &ctx.user_agents_md(),
        "Codex ~/.codex/AGENTS.md",
    );
    out.native_skills(codex_dir.join("skills"), "~/.codex/skills");
}

fn inspect_project(ctx: &MigrationContext, proj: &Path, out: &mut Inspection) {
    let proj_codex = proj.join(".codex/config.toml");
    if proj_codex.is_file()
        && let Some(target_cfg) = ctx.project_config_file()
    {
        inspect_codex_toml(ctx, &proj_codex, ActionScope::Project, &target_cfg, out);
    }

    let proj_agents = proj.join("AGENTS.md");
    if proj_agents.is_file() && !out.found.files.is_empty() {
        out.found.already_interoperable.push(InteroperableNote {
            source: SourceKind::Codex,
            source_path: proj_agents,
            item: "AGENTS.md".into(),
            note: "Hya natively loads `AGENTS.md` files directly; no migration needed.".into(),
        });
    }
}

fn inspect_codex_toml(
    ctx: &MigrationContext,
    path: &Path,
    scope: ActionScope,
    target_cfg: &Path,
    out: &mut Inspection,
) {
    out.found.files.push(path.to_path_buf());
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            out.unsupported(
                path.to_path_buf(),
                "config.toml".into(),
                format!("failed to read file: {e}"),
                None,
            );
            return;
        }
    };
    let table: toml::Table = match toml::from_str(&raw) {
        Ok(t) => t,
        Err(e) => {
            out.unsupported(
                path.to_path_buf(),
                "config.toml".into(),
                format_toml_error(path, &raw, e.span(), e.message()),
                None,
            );
            return;
        }
    };

    let model_provider = table
        .get("model_provider")
        .and_then(TV::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(model) = table
        .get("model")
        .and_then(TV::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let resolved = if model.contains('/') {
            model.to_owned()
        } else {
            let provider = model_provider.unwrap_or("openai");
            format!("{provider}/{model}")
        };
        out.found.actions.push(MigrationAction::SetDefaultModel {
            scope,
            source: SourceKind::Codex,
            source_path: path.to_path_buf(),
            target_path: target_cfg.to_path_buf(),
            model: resolved,
        });
    }

    if let Some(effort) = table
        .get("model_reasoning_effort")
        .and_then(TV::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match ReasoningEffort::parse(effort) {
            Some(parsed) => out.found.actions.push(MigrationAction::SetReasoning {
                scope,
                source: SourceKind::Codex,
                source_path: path.to_path_buf(),
                target_path: target_cfg.to_path_buf(),
                effort: parsed.as_str().to_owned(),
            }),
            None => out.unsupported(
                path.to_path_buf(),
                format!("model_reasoning_effort = \"{effort}\""),
                "unrecognized reasoning effort value".into(),
                Some("Hya supports: none, minimal, low, medium, high, xhigh, max.".into()),
            ),
        }
    }

    if let Some(providers) = table.get("model_providers").and_then(TV::as_table) {
        if scope == ActionScope::Project {
            let ids: Vec<&str> = providers.keys().map(String::as_str).collect();
            out.unsupported(
                path.to_path_buf(),
                format!("model_providers ({})", ids.join(", ")),
                "provider definitions are user-level in Hya `models.toml`".into(),
                Some("Add custom providers in `~/.config/hya/models.toml` or via `hya provider add`.".into()),
            );
        } else {
            parse_codex_providers(ctx, providers, path, out);
        }
    }

    if let Some(servers) = table.get("mcp_servers").and_then(TV::as_table) {
        parse_codex_mcp(servers, scope, path, target_cfg, out);
    }

    report_unsupported_codex_keys(&table, path, out);
}

fn parse_codex_providers(
    ctx: &MigrationContext,
    providers: &toml::Table,
    source_path: &Path,
    out: &mut Inspection,
) {
    for (id, val) in providers {
        let Some(tbl) = val.as_table() else { continue };
        if !valid_provider_id(id) {
            out.unsupported(
                source_path.to_path_buf(),
                format!("model_providers.{id}"),
                "invalid Hya provider identifier".into(),
                Some("Use ASCII letters, digits, `-`, and `_` (<= 64 chars).".into()),
            );
            continue;
        }

        let preset = config::provider_preset(id);
        let wire_api = tbl
            .get("wire_api")
            .and_then(TV::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let kind = match wire_api {
            Some("responses") => "openai-response".to_owned(),
            Some("chat" | "chat_completions") => "openai".to_owned(),
            Some(other) => {
                out.unsupported(
                    source_path.to_path_buf(),
                    format!("model_providers.{id}.wire_api = \"{other}\""),
                    "unsupported Codex wire_api value".into(),
                    Some(
                        "Hya supports `openai-response`, `openai`, `anthropic`, and `google`."
                            .into(),
                    ),
                );
                continue;
            }
            None => preset
                .map(|(k, _, _)| k.to_owned())
                .unwrap_or_else(|| "openai-response".to_owned()),
        };

        let base_url = match tbl
            .get("base_url")
            .and_then(TV::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(u) => match validate_migration_url(u) {
                Ok(()) => Some(u.to_owned()),
                Err(e) => {
                    out.unsupported(
                        source_path.to_path_buf(),
                        format!("model_providers.{id}.base_url"),
                        e,
                        None,
                    );
                    continue;
                }
            },
            None => preset.map(|(_, u, _)| u.to_owned()),
        };

        if base_url.is_none() {
            out.unsupported(
                source_path.to_path_buf(),
                format!("model_providers.{id}"),
                "custom provider is missing `base_url`".into(),
                Some("Add `base_url` in `models.toml` or via `hya provider add`.".into()),
            );
            continue;
        }

        let mut api_key_ref = None;
        if let Some(env_key) = tbl
            .get("env_key")
            .and_then(TV::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if is_env_var_name(env_key) {
                let reference = format!("{{env:{env_key}}}");
                out.found.credential_notes.push(CredentialNote {
                    source: SourceKind::Codex,
                    source_path: source_path.to_path_buf(),
                    provider_id: id.clone(),
                    kind: CredentialNoteKind::EnvVarPreserved,
                    message: format!("preserved env var `{reference}` in models.toml"),
                    hint: None,
                });
                api_key_ref = Some(reference);
            } else {
                out.unsupported(
                    source_path.to_path_buf(),
                    format!("model_providers.{id}.env_key"),
                    "invalid environment variable name".into(),
                    None,
                );
            }
        }

        let mut pending_literal_token: Option<SecretString> = None;
        if let Some(tok) = tbl
            .get("experimental_bearer_token")
            .and_then(TV::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match classify_api_key(tok, false) {
                SecretClassification::Ref(r) => {
                    if api_key_ref.is_none() {
                        api_key_ref = Some(r);
                    }
                }
                SecretClassification::Literal(secret) => {
                    pending_literal_token = Some(SecretString::new(secret));
                }
                SecretClassification::ShellCommand => {}
            }
        }

        let mut headers = BTreeMap::new();
        if let Some(h) = tbl.get("http_headers").and_then(TV::as_table) {
            for (k, v) in h {
                if let Some(s) = v.as_str() {
                    let normalized = normalize_env_placeholder(s, false);
                    if !is_hya_secret_ref(&normalized) && !is_allowed_literal_header_name(k) {
                        out.unsupported(
                            source_path.to_path_buf(),
                            format!("model_providers.{id}.http_headers.{k}"),
                            "literal header value omitted to keep potential secrets out of models.toml"
                                .into(),
                            Some(
                                "Use an `{env:VAR}` or `{file:...}` secret reference in `models.toml` instead."
                                    .into(),
                            ),
                        );
                        continue;
                    }
                    headers.insert(k.clone(), normalized);
                }
            }
        }
        if let Some(h) = tbl.get("env_http_headers").and_then(TV::as_table) {
            for (k, v) in h {
                if let Some(env_name) = v.as_str().map(str::trim).filter(|n| is_env_var_name(n)) {
                    headers.insert(k.clone(), format!("{{env:{env_name}}}"));
                }
            }
        }

        if tbl
            .get("query_params")
            .and_then(TV::as_table)
            .is_some_and(|m| !m.is_empty())
        {
            out.unsupported(
                source_path.to_path_buf(),
                format!("model_providers.{id}.query_params"),
                "Hya provider declarations do not support static URL query_params tables".into(),
                None,
            );
        }

        out.found.actions.push(MigrationAction::UpsertProvider {
            source: SourceKind::Codex,
            source_path: source_path.to_path_buf(),
            target_path: ctx.models_file.clone(),
            provider: MigratedProvider {
                id: id.clone(),
                kind,
                base_url,
                api_key_ref,
                headers,
                models: Vec::new(),
            },
        });
        if let Some(token) = pending_literal_token {
            out.found.actions.push(MigrationAction::SaveCredential {
                source: SourceKind::Codex,
                source_path: source_path.to_path_buf(),
                target_path: ctx.auth_file.clone(),
                provider_id: id.clone(),
                token,
                note: "from Codex model_providers.experimental_bearer_token".into(),
                requires_provider_route: true,
            });
        }
    }
}

fn parse_codex_mcp(
    servers: &toml::Table,
    scope: ActionScope,
    source_path: &Path,
    target_cfg: &Path,
    out: &mut Inspection,
) {
    for (raw_name, val) in servers {
        let Some(tbl) = val.as_table() else { continue };
        let Some(name) = sanitize_mcp_name(raw_name) else {
            out.unsupported(
                source_path.to_path_buf(),
                format!("mcp_servers.{raw_name}"),
                "MCP server name is not a valid Hya server identifier".into(),
                Some("Use ASCII letters, digits, `-`, and `_` (without `__`).".into()),
            );
            continue;
        };

        let url = match tbl
            .get("url")
            .and_then(TV::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(u) => match validate_migration_url(u) {
                Ok(()) => Some(u.to_owned()),
                Err(e) => {
                    out.unsupported(
                        source_path.to_path_buf(),
                        format!("mcp_servers.{raw_name}.url"),
                        e,
                        None,
                    );
                    continue;
                }
            },
            None => None,
        };

        let mut command = Vec::new();
        if let Some(cmd) = tbl
            .get("command")
            .and_then(TV::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            command.push(cmd.to_owned());
            if let Some(args) = tbl.get("args").and_then(TV::as_array) {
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
                format!("mcp_servers.{raw_name}"),
                "MCP server entry has neither `command` nor `url`".into(),
                None,
            );
            continue;
        }

        let mut env = BTreeMap::new();
        if let Some(env_tbl) = tbl.get("env").and_then(TV::as_table) {
            for (k, v) in env_tbl {
                if let Some(s) = v.as_str() {
                    env.insert(k.clone(), normalize_env_placeholder(s, false));
                }
            }
        }
        if let Some(vars) = tbl.get("env_vars").and_then(TV::as_array) {
            for v in vars {
                if let Some(k) = v.as_str().map(str::trim).filter(|n| is_env_var_name(n)) {
                    env.entry(k.to_owned())
                        .or_insert_with(|| format!("{{env:{k}}}"));
                }
            }
        }

        for hdr_key in ["http_headers", "env_http_headers", "bearer_token_env_var"] {
            if tbl.contains_key(hdr_key) {
                out.unsupported(
                    source_path.to_path_buf(),
                    format!("mcp_servers.{raw_name}.{hdr_key}"),
                    "Hya `[mcp.<name>]` does not yet support static remote HTTP headers/bearer fields"
                            .into(),
                    Some("The MCP server URL was imported; use MCP OAuth or a local proxy for custom headers.".into()),
                );
            }
        }
        if tbl.contains_key("cwd") {
            out.unsupported(
                source_path.to_path_buf(),
                format!("mcp_servers.{raw_name}.cwd"),
                "Hya `[mcp.<name>]` does not have a per-server `cwd` override".into(),
                None,
            );
        }

        let enabled = tbl.get("enabled").and_then(TV::as_bool);
        let timeout_ms = tbl
            .get("tool_timeout_sec")
            .or_else(|| tbl.get("startup_timeout_sec"))
            .and_then(|v| {
                v.as_integer()
                    .and_then(|n| u64::try_from(n).ok())
                    .map(|s| s.saturating_mul(1000))
                    .or_else(|| {
                        v.as_float()
                            .filter(|f| *f > 0.0)
                            .map(|f| (f * 1000.0) as u64)
                    })
            });

        out.found.actions.push(MigrationAction::UpsertMcpServer {
            scope,
            source: SourceKind::Codex,
            source_path: source_path.to_path_buf(),
            target_path: target_cfg.to_path_buf(),
            name,
            config: MigratedMcpServer {
                command,
                env,
                url,
                transport: None,
                enabled,
                timeout_ms,
                description: None,
            },
        });
    }
}

fn inspect_codex_auth(ctx: &MigrationContext, auth_path: &Path, out: &mut Inspection) {
    out.found.files.push(auth_path.to_path_buf());
    let raw = match std::fs::read_to_string(auth_path) {
        Ok(s) => s,
        Err(e) => {
            out.unsupported(
                auth_path.to_path_buf(),
                "auth.json".into(),
                format!("failed to read file: {e}"),
                None,
            );
            return;
        }
    };
    let obj = match serde_json::from_str::<JV>(&raw) {
        Ok(JV::Object(m)) => m,
        Ok(_) => {
            out.unsupported(
                auth_path.to_path_buf(),
                "auth.json".into(),
                "expected a JSON object".into(),
                None,
            );
            return;
        }
        Err(e) => {
            out.unsupported(
                auth_path.to_path_buf(),
                "auth.json".into(),
                format!("invalid JSON: {e}"),
                None,
            );
            return;
        }
    };

    if let Some(key) = obj
        .get("OPENAI_API_KEY")
        .and_then(JV::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.found.actions.push(MigrationAction::SaveCredential {
            source: SourceKind::Codex,
            source_path: auth_path.to_path_buf(),
            target_path: ctx.auth_file.clone(),
            provider_id: "openai".into(),
            token: SecretString::new(key.to_owned()),
            note: "from Codex auth.json OPENAI_API_KEY".into(),
            requires_provider_route: false,
        });
    }

    let has_oauth = obj.get("tokens").and_then(JV::as_object).is_some_and(|t| {
        t.get("access_token")
            .and_then(JV::as_str)
            .is_some_and(|s| !s.trim().is_empty())
            || t.get("refresh_token")
                .and_then(JV::as_str)
                .is_some_and(|s| !s.trim().is_empty())
    }) || obj
        .get("auth_mode")
        .and_then(JV::as_str)
        .is_some_and(|m| m.eq_ignore_ascii_case("chatgpt"));

    if has_oauth {
        out.found.credential_notes.push(CredentialNote {
            source: SourceKind::Codex,
            source_path: auth_path.to_path_buf(),
            provider_id: "openai".into(),
            kind: CredentialNoteKind::OAuthHint,
            message: "Codex OAuth tokens detected (raw session tokens are not copied)".into(),
            hint: Some(
                "Run `hya auth login openai --oauth chatgpt-plan` (requires the `hya/openai-oauth` bundle)."
                    .into(),
            ),
        });
        out.unsupported(
            auth_path.to_path_buf(),
            "auth.json tokens (OAuth)".into(),
            "raw Codex OAuth session tokens are intentionally not copied".into(),
            Some("Run `hya auth login openai --oauth chatgpt-plan`.".into()),
        );
    }
}

fn report_unsupported_codex_keys(table: &toml::Table, path: &Path, out: &mut Inspection) {
    const KNOWN: &[(&str, &str, Option<&str>)] = &[
        (
            "approval_policy",
            "Codex approval_policy maps to Hya permission presets/modes in permissions.toml",
            Some("Configure with `hya permissions` or `permissions.toml`."),
        ),
        (
            "sandbox_mode",
            "Codex sandbox_mode has no direct config.toml key in Hya",
            Some("Manage checkout trust and rules with `hya trust` and `hya permissions`."),
        ),
        (
            "sandbox_workspace_write",
            "Codex sandbox_workspace_write settings are not directly mapped",
            Some("Configure filesystem rules in `permissions.toml`."),
        ),
        (
            "profiles",
            "Codex inline `[profiles.*]` sections map to standalone files in Hya",
            Some("Create profiles with `hya profile create <name>`."),
        ),
        (
            "shell_environment_policy",
            "Codex shell_environment_policy has no Hya config.toml equivalent",
            None,
        ),
        (
            "notify",
            "Codex notification hooks are not directly mapped",
            Some("Use Hya plugins/hooks; see docs/developers/plugins-and-hooks.md."),
        ),
        (
            "tui",
            "Codex TUI settings differ from Hya `tui.toml`",
            Some("Configure Hya's TUI in `~/.config/hya/tui.toml`."),
        ),
    ];

    out.report_keys(path, KNOWN, |k| table.contains_key(k));
}
