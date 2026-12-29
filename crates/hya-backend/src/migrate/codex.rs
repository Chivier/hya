//! Codex CLI configuration migration adapter.

use std::path::{Path, PathBuf};

use serde_json::Value as JV;
use toml::Value as TV;

use super::inspect::{Builtin, Directory::Skills, Inspection, SUPPORTED_EFFORTS, Settings, probe};
use super::plan::{
    ActionScope, CredentialNote, CredentialNoteKind, InteroperableNote, MigratedProvider,
    MigrationAction, MigrationContext, Scope, SecretClassification, SourceKind, classify_api_key,
    format_toml_error, is_env_var_name,
};
use crate::provider::{ReasoningEffort, SecretString, valid_provider_id};
use hya_app::app::config;

pub(super) struct CodexAdapter;

impl Builtin for CodexAdapter {
    const SOURCE: SourceKind = SourceKind::Codex;

    fn files(ctx: &MigrationContext) -> Vec<PathBuf> {
        let mut files = Vec::new();
        if let Some(dir) = ctx.codex_dir() {
            probe(
                &mut files,
                &dir,
                &["config.toml", "auth.json", "AGENTS.md"],
                &[Skills("skills")],
            );
        }
        if let Some(proj) = &ctx.project_dir {
            probe(&mut files, proj, &[".codex/config.toml"], &[]);
        }
        files
    }

    fn inspect_home(ctx: &MigrationContext, scope: Scope, out: &mut Inspection) {
        if scope.includes_user()
            && let Some(dir) = ctx.codex_dir()
        {
            inspect_user(ctx, &dir, out);
        }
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
}

fn inspect_user(ctx: &MigrationContext, codex_dir: &Path, out: &mut Inspection) {
    let cfg_path = codex_dir.join("config.toml");
    if cfg_path.is_file() {
        inspect_codex_toml(ctx, &cfg_path, ActionScope::User, &ctx.config_file, out);
    }

    inspect_codex_auth(ctx, &codex_dir.join("auth.json"), out);

    out.context(
        ActionScope::User,
        codex_dir.join("AGENTS.md"),
        &ctx.user_agents_md(),
        "Codex ~/.codex/AGENTS.md",
    );
    out.native_skills(codex_dir.join("skills"), "~/.codex/skills");
}

fn inspect_codex_toml(
    ctx: &MigrationContext,
    path: &Path,
    scope: ActionScope,
    target_cfg: &Path,
    out: &mut Inspection,
) {
    let Some(raw) = out.read_config(path) else {
        return;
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

    let model_provider = table.text("model_provider");

    if let Some(model) = table.text("model") {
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

    if let Some(effort) = table.text("model_reasoning_effort") {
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
                Some(SUPPORTED_EFFORTS.into()),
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
        let wire_api = tbl.text("wire_api");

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

        let Some(base_url) = out.provider_url(
            source_path,
            format_args!("model_providers.{id}"),
            "base_url",
            tbl.text("base_url"),
            preset.map(|(_, url, _)| url),
            Some("Add `base_url` in `models.toml` or via `hya provider add`."),
        ) else {
            continue;
        };

        let mut api_key_ref = None;
        if let Some(env_key) = tbl.text("env_key") {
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
        if let Some(tok) = tbl.text("experimental_bearer_token") {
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

        let mut headers = out.provider_headers(
            source_path,
            format_args!("model_providers.{id}.http_headers"),
            tbl.pairs("http_headers"),
        );
        for (key, raw) in tbl.pairs("env_http_headers") {
            let env_name = raw.trim();
            if is_env_var_name(env_name) {
                headers.insert(key.clone(), format!("{{env:{env_name}}}"));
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
                base_url: Some(base_url),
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
        let Some((name, mut config)) = out.mcp_server(
            source_path,
            "mcp_servers",
            raw_name,
            tbl,
            "MCP server name is not a valid Hya server identifier",
        ) else {
            continue;
        };

        for name in tbl
            .strings("env_vars")
            .map(str::trim)
            .filter(|n| is_env_var_name(n))
        {
            config
                .env
                .entry(name.to_owned())
                .or_insert_with(|| format!("{{env:{name}}}"));
        }

        if config.url.is_some() {
            config.headers = out.mcp_headers(
                source_path,
                format_args!("mcp_servers.{raw_name}.http_headers"),
                tbl.pairs("http_headers"),
            );
            let from_env = tbl
                .pairs("env_http_headers")
                .map(|(header, var)| (header.as_str(), "", var.trim()));
            let bearer = tbl
                .text("bearer_token_env_var")
                .map(|var| ("Authorization", "Bearer ", var.trim()));
            for (header, scheme, var) in from_env.chain(bearer) {
                if is_env_var_name(var) {
                    config
                        .headers
                        .retain(|k, _| !k.eq_ignore_ascii_case(header));
                    config
                        .headers
                        .insert(header.to_owned(), format!("{scheme}{{env:{var}}}"));
                } else {
                    out.unsupported(
                        source_path.to_path_buf(),
                        format!("mcp_servers.{raw_name} header {header}"),
                        "invalid environment variable name".into(),
                        None,
                    );
                }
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

        config.enabled = tbl.get("enabled").and_then(TV::as_bool);
        config.timeout_ms = tbl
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
            config,
        });
    }
}

fn inspect_codex_auth(ctx: &MigrationContext, auth_path: &Path, out: &mut Inspection) {
    let Some(obj) = out.json_config(auth_path, Some("auth.json")) else {
        return;
    };

    if let Some(key) = obj.text("OPENAI_API_KEY") {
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

    let has_oauth = obj
        .get("tokens")
        .and_then(JV::as_object)
        .is_some_and(|t| t.text("access_token").is_some() || t.text("refresh_token").is_some())
        || obj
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
