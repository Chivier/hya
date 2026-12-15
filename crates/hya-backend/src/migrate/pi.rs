//! Pi coding agent configuration migration adapter.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{Map, Value};

use super::MigrationAdapter;
use super::inspect::Inspection;
use super::plan::{
    ActionScope, CredentialNote, CredentialNoteKind, MigratedModelEntry, MigratedProvider,
    MigrationAction, MigrationContext, Scope, SecretClassification, SourceDiscovery, SourceKind,
    classify_api_key, has_markdown_entry_shallow, has_skill_entry_shallow,
    is_allowed_literal_header_name, is_hya_secret_ref, normalize_env_placeholder,
    validate_migration_url,
};
use crate::app::config;
use crate::provider::{ReasoningEffort, SecretString, valid_provider_id};

pub(crate) struct PiAdapter;

impl MigrationAdapter for PiAdapter {
    fn source(&self) -> SourceKind {
        SourceKind::Pi
    }

    fn display_name(&self) -> &'static str {
        SourceKind::Pi.display_name()
    }

    fn detect(&self, ctx: &MigrationContext) -> Vec<PathBuf> {
        let mut files = Vec::new();
        if let Some(dir) = ctx.pi_agent_dir() {
            for rel in [
                "settings.json",
                "models.json",
                "auth.json",
                "SYSTEM.md",
                "AGENTS.md",
            ] {
                let p = dir.join(rel);
                if p.is_file() {
                    files.push(p);
                }
            }
            if has_skill_entry_shallow(&dir.join("skills")) {
                files.push(dir.join("skills"));
            }
            if has_markdown_entry_shallow(&dir.join("prompts")) {
                files.push(dir.join("prompts"));
            }
        }
        if let Some(proj) = &ctx.project_dir {
            let pi_dir = proj.join(".pi");
            for rel in ["settings.json", "models.json", "SYSTEM.md"] {
                let p = pi_dir.join(rel);
                if p.is_file() {
                    files.push(p);
                }
            }
            if has_skill_entry_shallow(&pi_dir.join("skills")) {
                files.push(pi_dir.join("skills"));
            }
            if has_markdown_entry_shallow(&pi_dir.join("prompts")) {
                files.push(pi_dir.join("prompts"));
            }
        }
        files
    }

    fn inspect(&self, ctx: &MigrationContext, scope: Scope) -> Result<SourceDiscovery> {
        let mut out = Inspection::new(self.source());

        if scope.includes_user()
            && let Some(dir) = ctx.pi_agent_dir()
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

fn inspect_user(ctx: &MigrationContext, pi_dir: &Path, out: &mut Inspection) {
    let settings_path = pi_dir.join("settings.json");
    if let Some(obj) = out.json_object(&settings_path) {
        parse_pi_settings(
            &obj,
            ActionScope::User,
            &settings_path,
            &ctx.config_file,
            out,
        );
    }

    let models_path = pi_dir.join("models.json");
    if let Some(obj) = out.json_object(&models_path) {
        parse_pi_models(ctx, &obj, &models_path, out);
    }

    let auth_path = pi_dir.join("auth.json");
    if let Some(obj) = out.json_object(&auth_path) {
        parse_pi_auth(ctx, &obj, &auth_path, out);
    }

    for (filename, label) in [
        ("SYSTEM.md", "Pi SYSTEM.md"),
        ("AGENTS.md", "Pi user AGENTS.md"),
    ] {
        out.context(
            ActionScope::User,
            pi_dir.join(filename),
            &ctx.user_agents_md(),
            label,
        );
    }
    out.skills(
        ActionScope::User,
        &pi_dir.join("skills"),
        &ctx.user_skills_dir(),
    );
    out.commands(
        ActionScope::User,
        &pi_dir.join("prompts"),
        &ctx.user_commands_dir(),
    );
}

fn inspect_project(ctx: &MigrationContext, proj: &Path, out: &mut Inspection) {
    let pi_dir = proj.join(".pi");
    if !pi_dir.is_dir() {
        return;
    }

    if let Some(target_cfg) = ctx.project_config_file() {
        let settings_path = pi_dir.join("settings.json");
        if let Some(obj) = out.json_object(&settings_path) {
            parse_pi_settings(&obj, ActionScope::Project, &settings_path, &target_cfg, out);
        }
    }

    let proj_models = pi_dir.join("models.json");
    if proj_models.is_file() {
        out.found.files.push(proj_models.clone());
        out.unsupported(
            proj_models,
            ".pi/models.json".into(),
            "provider declarations are user-level in Hya `models.toml`".into(),
            Some("Move custom providers into `~/.config/hya/models.toml`.".into()),
        );
    }

    if let Some(target) = ctx.project_agents_md() {
        out.context(
            ActionScope::Project,
            pi_dir.join("SYSTEM.md"),
            &target,
            "Pi .pi/SYSTEM.md",
        );
    }
    if let Some(target) = ctx.project_skills_dir() {
        out.skills(ActionScope::Project, &pi_dir.join("skills"), &target);
    }
    if let Some(target) = ctx.project_commands_dir() {
        out.commands(ActionScope::Project, &pi_dir.join("prompts"), &target);
    }
}

fn parse_pi_settings(
    obj: &Map<String, Value>,
    scope: ActionScope,
    source_path: &Path,
    target_cfg: &Path,
    out: &mut Inspection,
) {
    let provider = obj
        .get("defaultProvider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let model = obj
        .get("defaultModel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(m) = model {
        let resolved = if m.contains('/') {
            Some(m.to_owned())
        } else if let Some(p) = provider {
            Some(format!("{p}/{m}"))
        } else {
            infer_pi_model_provider(m).map(|p| format!("{p}/{m}"))
        };
        match resolved {
            Some(full) => out.found.actions.push(MigrationAction::SetDefaultModel {
                scope,
                source: SourceKind::Pi,
                source_path: source_path.to_path_buf(),
                target_path: target_cfg.to_path_buf(),
                model: full,
            }),
            None => out.unsupported(
                source_path.to_path_buf(),
                format!("defaultModel = \"{m}\""),
                "could not determine provider prefix without `defaultProvider`".into(),
                Some("Set with `hya model default <provider>/<model>`.".into()),
            ),
        }
    }

    if let Some(thinking) = obj
        .get("defaultThinkingLevel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match ReasoningEffort::parse(thinking) {
            Some(parsed) => out.found.actions.push(MigrationAction::SetReasoning {
                scope,
                source: SourceKind::Pi,
                source_path: source_path.to_path_buf(),
                target_path: target_cfg.to_path_buf(),
                effort: parsed.as_str().to_owned(),
            }),
            None => out.unsupported(
                source_path.to_path_buf(),
                format!("defaultThinkingLevel = \"{thinking}\""),
                "unrecognized thinking level".into(),
                Some("Hya supports: none, minimal, low, medium, high, xhigh, max.".into()),
            ),
        }
    }

    const UNSUPPORTED_SETTINGS: &[(&str, &str, Option<&str>)] = &[
        (
            "theme",
            "Pi TUI themes differ from Hya `tui.toml` themes",
            Some("Configure themes in `~/.config/hya/tui.toml`."),
        ),
        (
            "extensions",
            "Pi JS extensions are not directly compatible with Hya",
            Some("See Hya plugins and bundles (`hya bundle search`)."),
        ),
        (
            "packages",
            "Pi packages are not directly compatible with Hya",
            Some("Install Hya bundles with `hya bundle install`."),
        ),
        (
            "keybindings",
            "Pi keybindings differ from Hya `tui.toml` shortcuts",
            Some("Configure shortcuts in `~/.config/hya/tui.toml`."),
        ),
        (
            "compaction",
            "Pi compaction thresholds map to Hya `[context]` settings",
            Some("Tune compaction under `[context]` in `config.toml`."),
        ),
    ];
    out.report_keys(source_path, UNSUPPORTED_SETTINGS, |k| {
        obj.get(k).is_some_and(|v| !v.is_null())
    });
}

fn infer_pi_model_provider(model: &str) -> Option<&'static str> {
    let lower = model.to_ascii_lowercase();
    if lower.starts_with("claude-") {
        Some("anthropic")
    } else if lower.starts_with("gpt-")
        || lower.starts_with("o1")
        || lower.starts_with("o3")
        || lower.starts_with("o4")
    {
        Some("openai")
    } else if lower.starts_with("gemini-") {
        Some("google")
    } else {
        None
    }
}

pub(crate) fn map_pi_api_kind(api: &str) -> Option<&'static str> {
    match api.trim().to_ascii_lowercase().as_str() {
        "anthropic-messages" | "anthropic" => Some("anthropic"),
        "openai-completions" | "openai" => Some("openai"),
        "openai-responses" | "openai-codex-responses" | "openai-response" => {
            Some("openai-response")
        }
        "google-generative-ai" | "google-vertex" | "google" => Some("google"),
        _ => None,
    }
}

fn parse_pi_models(
    ctx: &MigrationContext,
    obj: &Map<String, Value>,
    source_path: &Path,
    out: &mut Inspection,
) {
    let Some(providers) = obj.get("providers").and_then(Value::as_object) else {
        return;
    };

    for (id, val) in providers {
        let Some(p) = val.as_object() else { continue };
        if !valid_provider_id(id) {
            out.unsupported(
                source_path.to_path_buf(),
                format!("providers.{id}"),
                "invalid Hya provider identifier".into(),
                Some("Use ASCII letters, digits, `-`, and `_` (<= 64 chars).".into()),
            );
            continue;
        }

        let preset = config::provider_preset(id);
        let raw_api = p
            .get("api")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let kind = match raw_api {
            Some(api) => match map_pi_api_kind(api) {
                Some(k) => k.to_owned(),
                None => {
                    out.unsupported(
                        source_path.to_path_buf(),
                        format!("providers.{id}.api = \"{api}\""),
                        "unsupported Pi provider API kind".into(),
                        Some(
                            "Hya supports `anthropic`, `openai`, `openai-response`, and `google`."
                                .into(),
                        ),
                    );
                    continue;
                }
            },
            None => match preset {
                Some((k, _, _)) => k.to_owned(),
                None => {
                    out.unsupported(
                        source_path.to_path_buf(),
                        format!("providers.{id}"),
                        "custom provider is missing `api`".into(),
                        None,
                    );
                    continue;
                }
            },
        };

        let base_url = match p
            .get("baseUrl")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(u) => match validate_migration_url(u) {
                Ok(()) => Some(u.to_owned()),
                Err(e) => {
                    out.unsupported(
                        source_path.to_path_buf(),
                        format!("providers.{id}.baseUrl"),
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
                format!("providers.{id}"),
                "custom provider is missing `baseUrl`".into(),
                None,
            );
            continue;
        }

        let mut api_key_ref = None;
        let mut pending_literal_token: Option<SecretString> = None;
        if let Some(raw_key) = p
            .get("apiKey")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match classify_api_key(raw_key, true) {
                SecretClassification::Ref(r) => {
                    out.found.credential_notes.push(CredentialNote {
                        source: SourceKind::Pi,
                        source_path: source_path.to_path_buf(),
                        provider_id: id.clone(),
                        kind: CredentialNoteKind::EnvVarPreserved,
                        message: format!("preserved secret reference `{r}` in models.toml"),
                        hint: None,
                    });
                    api_key_ref = Some(r);
                }
                SecretClassification::ShellCommand => {
                    out.unsupported(
                        source_path.to_path_buf(),
                        format!("providers.{id}.apiKey"),
                        "Pi `!command` shell API key helpers are not supported in Hya"
                            .into(),
                        Some(format!(
                            "Store the key with `hya auth login {id} --api-key-stdin` or use `{{env:VAR}}`."
                        )),
                    );
                }
                SecretClassification::Literal(secret) => {
                    pending_literal_token = Some(SecretString::new(secret));
                }
            }
        }

        let mut headers = BTreeMap::new();
        if let Some(h) = p.get("headers").and_then(Value::as_object) {
            for (k, v) in h {
                if let Some(s) = v.as_str() {
                    let normalized = normalize_env_placeholder(s, false);
                    if !is_hya_secret_ref(&normalized) && !is_allowed_literal_header_name(k) {
                        out.unsupported(
                            source_path.to_path_buf(),
                            format!("providers.{id}.headers.{k}"),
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

        let mut models = Vec::new();
        if let Some(arr) = p.get("models").and_then(Value::as_array) {
            for item in arr {
                if let Some(mid) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    models.push(MigratedModelEntry {
                        id: mid.to_owned(),
                        ..Default::default()
                    });
                } else if let Some(mo) = item.as_object()
                    && let Some(mid) = mo
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    let display_name = mo
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
                        .map(str::to_owned);
                    let context_limit = mo
                        .get("contextWindow")
                        .and_then(Value::as_u64)
                        .and_then(|n| u32::try_from(n).ok())
                        .filter(|&n| n > 0);
                    let mut output_limit = mo
                        .get("maxTokens")
                        .and_then(Value::as_u64)
                        .and_then(|n| u32::try_from(n).ok())
                        .filter(|&n| n > 0);
                    if let (Some(c), Some(o)) = (context_limit, output_limit)
                        && o > c
                    {
                        output_limit = None;
                    }
                    let reasoning = mo.get("reasoning").and_then(Value::as_bool);
                    models.push(MigratedModelEntry {
                        id: mid.to_owned(),
                        display_name,
                        context_limit,
                        output_limit,
                        reasoning,
                    });
                }
            }
        }

        out.found.actions.push(MigrationAction::UpsertProvider {
            source: SourceKind::Pi,
            source_path: source_path.to_path_buf(),
            target_path: ctx.models_file.clone(),
            provider: MigratedProvider {
                id: id.clone(),
                kind,
                base_url,
                api_key_ref,
                headers,
                models,
            },
        });
        if let Some(token) = pending_literal_token {
            out.found.actions.push(MigrationAction::SaveCredential {
                source: SourceKind::Pi,
                source_path: source_path.to_path_buf(),
                target_path: ctx.auth_file.clone(),
                provider_id: id.clone(),
                token,
                note: "from Pi models.json literal apiKey".into(),
                requires_provider_route: true,
            });
        }
    }
}

fn parse_pi_auth(
    ctx: &MigrationContext,
    obj: &Map<String, Value>,
    source_path: &Path,
    out: &mut Inspection,
) {
    for (provider_id, val) in obj {
        if !valid_provider_id(provider_id) {
            out.unsupported(
                source_path.to_path_buf(),
                format!("auth.{provider_id}"),
                "invalid Hya provider identifier".into(),
                None,
            );
            continue;
        }
        if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            import_pi_auth_key(ctx, provider_id, s, source_path, out);
            continue;
        }
        let Some(entry) = val.as_object() else {
            continue;
        };
        let entry_type = entry
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        match entry_type {
            "api_key" => {
                if let Some(raw_key) = entry
                    .get("key")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    import_pi_auth_key(ctx, provider_id, raw_key, source_path, out);
                }
            }
            "oauth" => {
                let hint = if matches!(provider_id.as_str(), "openai-codex" | "openai") {
                    "Run `hya auth login openai --oauth chatgpt-plan`.".to_owned()
                } else {
                    format!("Run `hya auth login {provider_id}` to authenticate in Hya.")
                };
                out.found.credential_notes.push(CredentialNote {
                    source: SourceKind::Pi,
                    source_path: source_path.to_path_buf(),
                    provider_id: provider_id.clone(),
                    kind: CredentialNoteKind::OAuthHint,
                    message: "Pi OAuth credential skipped (raw OAuth tokens are not copied)".into(),
                    hint: Some(hint.clone()),
                });
                out.unsupported(
                    source_path.to_path_buf(),
                    format!("auth.{provider_id} (oauth)"),
                    "OAuth session tokens from Pi are intentionally not copied".into(),
                    Some(hint),
                );
            }
            other => {
                out.unsupported(
                    source_path.to_path_buf(),
                    format!("auth.{provider_id}"),
                    format!("unrecognized Pi auth entry type `{other}`"),
                    Some(format!("Authenticate via `hya auth login {provider_id}`.")),
                );
            }
        }
    }
}

fn import_pi_auth_key(
    ctx: &MigrationContext,
    provider_id: &str,
    raw_key: &str,
    source_path: &Path,
    out: &mut Inspection,
) {
    match classify_api_key(raw_key, true) {
        SecretClassification::Ref(r) => {
            out.found.credential_notes.push(CredentialNote {
                source: SourceKind::Pi,
                source_path: source_path.to_path_buf(),
                provider_id: provider_id.to_owned(),
                kind: CredentialNoteKind::EnvVarPreserved,
                message: format!(
                    "API key references `{r}`; ensure that environment variable is set"
                ),
                hint: None,
            });
        }
        SecretClassification::ShellCommand => {
            out.unsupported(
                source_path.to_path_buf(),
                format!("auth.{provider_id}"),
                "Pi `!command` shell key helpers are not supported in Hya".into(),
                Some(format!(
                    "Store the key with `hya auth login {provider_id} --api-key-stdin`."
                )),
            );
        }
        SecretClassification::Literal(secret) => {
            out.found.actions.push(MigrationAction::SaveCredential {
                source: SourceKind::Pi,
                source_path: source_path.to_path_buf(),
                target_path: ctx.auth_file.clone(),
                provider_id: provider_id.to_owned(),
                token: SecretString::new(secret),
                note: "from Pi auth.json".into(),
                requires_provider_route: false,
            });
        }
    }
}
