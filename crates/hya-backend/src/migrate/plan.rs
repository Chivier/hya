//! Migration plan types, context resolution, secret redaction, and shared parsing helpers.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::app::{auth, config};
use crate::plugin::mcp::bridge::valid_server_name;
use crate::provider::SecretString;

/// Supported configuration sources for `hya migrate`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    Pi,
    Codex,
    Claude,
}

impl SourceKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::Codex => "codex",
            Self::Claude => "claude",
        }
    }

    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Pi => "Pi",
            Self::Codex => "Codex",
            Self::Claude => "Claude Code",
        }
    }
}

/// Scope filter for `hya migrate --scope`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    #[default]
    All,
    User,
    Project,
}

impl Scope {
    #[must_use]
    pub const fn includes_user(self) -> bool {
        matches!(self, Self::All | Self::User)
    }

    #[must_use]
    pub const fn includes_project(self) -> bool {
        matches!(self, Self::All | Self::Project)
    }
}

/// Scope of an individual migration action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ActionScope {
    User,
    Project,
}

/// Options controlling discovery, planning, and execution of a migration.
#[derive(Clone, Debug, Default)]
pub struct MigrationOptions {
    /// Explicit ordered sources (`--from`). Empty means auto-discover all sources.
    pub sources: Vec<SourceKind>,
    pub scope: Scope,
    pub dry_run: bool,
    pub force: bool,
}

/// Resolved source and target filesystem locations for a migration run.
#[derive(Clone, Debug)]
pub struct MigrationContext {
    pub home_dir: Option<PathBuf>,
    pub config_file: PathBuf,
    pub config_dir: PathBuf,
    pub models_file: PathBuf,
    pub auth_file: PathBuf,
    pub project_dir: Option<PathBuf>,
}

impl MigrationContext {
    /// Resolve migration paths from the active process environment and optional `--dir`.
    pub fn from_env(project_dir: Option<PathBuf>, scope: Scope) -> anyhow::Result<Self> {
        let home_dir = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let config_file = config::active_config_path();
        let config_dir = config_file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .or_else(crate::version::paths::config_dir)
            .unwrap_or_else(|| PathBuf::from(".config/hya"));
        let models_file = resolve_models_file(&config_file);
        let auth_file = auth::auth_file_path().unwrap_or_else(|| config_dir.join("auth.json"));
        let project_dir = if scope.includes_project() {
            match project_dir {
                Some(d) => Some(d),
                None => std::env::current_dir().ok(),
            }
        } else {
            project_dir
        };
        Ok(Self {
            home_dir,
            config_file,
            config_dir,
            models_file,
            auth_file,
            project_dir,
        })
    }

    #[must_use]
    pub fn project_config_file(&self) -> Option<PathBuf> {
        self.project_dir
            .as_ref()
            .map(|d| d.join(".hya").join("config.toml"))
    }

    #[must_use]
    pub fn user_agents_md(&self) -> PathBuf {
        self.config_dir.join("AGENTS.md")
    }

    #[must_use]
    pub fn project_agents_md(&self) -> Option<PathBuf> {
        self.project_dir.as_ref().map(|d| d.join("AGENTS.md"))
    }

    #[must_use]
    pub fn user_commands_dir(&self) -> PathBuf {
        self.config_dir.join("commands")
    }

    #[must_use]
    pub fn project_commands_dir(&self) -> Option<PathBuf> {
        self.project_dir
            .as_ref()
            .map(|d| d.join(".hya").join("commands"))
    }

    #[must_use]
    pub fn user_skills_dir(&self) -> PathBuf {
        self.config_dir.join("skills")
    }

    #[must_use]
    pub fn project_skills_dir(&self) -> Option<PathBuf> {
        self.project_dir
            .as_ref()
            .map(|d| d.join(".hya").join("skills"))
    }

    #[must_use]
    pub fn pi_agent_dir(&self) -> Option<PathBuf> {
        if let Some(p) = std::env::var_os("PI_CODING_AGENT_DIR").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(p));
        }
        self.home_dir.as_ref().map(|h| h.join(".pi").join("agent"))
    }

    #[must_use]
    pub fn codex_dir(&self) -> Option<PathBuf> {
        if let Some(p) = std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(p));
        }
        self.home_dir.as_ref().map(|h| h.join(".codex"))
    }

    #[must_use]
    pub fn claude_dir(&self) -> Option<PathBuf> {
        if let Some(p) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(p));
        }
        self.home_dir.as_ref().map(|h| h.join(".claude"))
    }
}

fn resolve_models_file(config_file: &Path) -> PathBuf {
    if let Some(env_models) = std::env::var_os("HYA_MODELS_CONFIG")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    {
        return env_models;
    }
    if let Ok(rep) = config::load_existing_layers(config_file, &[]) {
        return config::models_path_from_report(config_file, &rep);
    }
    config_file.with_file_name("models.toml")
}

/// Summary of an external configuration source discovered on disk.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DetectedSource {
    pub source: SourceKind,
    pub display_name: &'static str,
    pub files: Vec<PathBuf>,
}

/// MCP server definition to write into `[mcp.<name>]` in Hya's `config.toml`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MigratedMcpServer {
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub url: Option<String>,
    pub transport: Option<String>,
    pub enabled: Option<bool>,
    pub timeout_ms: Option<u64>,
    pub description: Option<String>,
}

impl MigratedMcpServer {
    /// Produce a redacted JSON representation (never exposing literal env values).
    #[must_use]
    pub fn redacted_json(&self) -> Value {
        let mut obj = Map::new();
        if let Some((program, args)) = self.command.split_first() {
            obj.insert("program".into(), json!(program));
            obj.insert("arg_count".into(), json!(args.len()));
        }
        if let Some(url) = &self.url {
            obj.insert("url".into(), json!(redact_url(url)));
        }
        if let Some(transport) = &self.transport {
            obj.insert("transport".into(), json!(transport));
        }
        if !self.env.is_empty() {
            let env: BTreeMap<String, String> = self
                .env
                .iter()
                .map(|(k, v)| (k.clone(), redact_secret_ref_or_mask(v)))
                .collect();
            obj.insert("env".into(), json!(env));
        }
        if let Some(enabled) = self.enabled {
            obj.insert("enabled".into(), json!(enabled));
        }
        if let Some(timeout_ms) = self.timeout_ms {
            obj.insert("timeout_ms".into(), json!(timeout_ms));
        }
        if let Some(desc) = &self.description {
            obj.insert("description".into(), json!(desc));
        }
        Value::Object(obj)
    }
}

/// Model metadata entry to write under `[providers.<id>.models]` in `models.toml`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct MigratedModelEntry {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
}

/// Provider definition to write into `[providers.<id>]` in `models.toml`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigratedProvider {
    pub id: String,
    pub kind: String,
    pub base_url: Option<String>,
    /// Only `{env:VAR}` or `{file:path}` references — never a literal secret.
    pub api_key_ref: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub models: Vec<MigratedModelEntry>,
}

impl MigratedProvider {
    #[must_use]
    pub fn redacted_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("id".into(), json!(self.id));
        obj.insert("kind".into(), json!(self.kind));
        if let Some(url) = &self.base_url {
            obj.insert("base_url".into(), json!(redact_url(url)));
        }
        if let Some(key_ref) = &self.api_key_ref {
            obj.insert("api_key".into(), json!(redact_secret_ref_or_mask(key_ref)));
        }
        if !self.headers.is_empty() {
            let hdrs: BTreeMap<String, String> = self
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), redact_secret_ref_or_mask(v)))
                .collect();
            obj.insert("headers".into(), json!(hdrs));
        }
        if !self.models.is_empty() {
            let ids: Vec<&str> = self.models.iter().map(|m| m.id.as_str()).collect();
            obj.insert("models".into(), json!(ids));
        }
        Value::Object(obj)
    }
}

// All actions carry the same provenance. A variant without an explicit
// scope is user-only. Keep the report key and payload alongside its name.
macro_rules! migration_actions {
    (@scope) => { ActionScope::User };
    (@scope $scope:ident) => { *$scope };
    ($($name:ident $(($scope:ident))? => $key:literal { $($payload:tt)* })+) => {
        /// A typed, atomic migration action produced by a source adapter.
        #[derive(Clone, Debug)]
        pub enum MigrationAction {
            $($name {
                $($scope: ActionScope,)?
                source: SourceKind,
                source_path: PathBuf,
                target_path: PathBuf,
                $($payload)*
            },)+
        }

        impl MigrationAction {
            #[must_use]
            pub const fn source(&self) -> SourceKind {
                match self { $(Self::$name { source, .. } => *source,)+ }
            }

            #[must_use]
            pub const fn scope(&self) -> ActionScope {
                match self { $(Self::$name { $($scope,)? .. } => migration_actions!(@scope $($scope)?),)+ }
            }

            #[must_use]
            pub fn source_path(&self) -> &Path {
                match self { $(Self::$name { source_path, .. } => source_path,)+ }
            }

            #[must_use]
            pub fn target_path(&self) -> &Path {
                match self { $(Self::$name { target_path, .. } => target_path,)+ }
            }

            #[must_use]
            pub const fn kind_str(&self) -> &'static str {
                match self { $(Self::$name { .. } => $key,)+ }
            }
        }
    };
}

migration_actions! {
    SetDefaultModel(scope) => "set_default_model" { model: String }
    SetReasoning(scope) => "set_reasoning" { effort: String }
    UpsertMcpServer(scope) => "upsert_mcp_server" { name: String, config: MigratedMcpServer }
    UpsertProvider => "upsert_provider" { provider: MigratedProvider }
    SaveCredential => "save_credential" {
        provider_id: String,
        token: SecretString,
        note: String,
        /// True when the credential came from a provider route definition in the same run
        /// and must be skipped if that provider route is skipped due to conflict.
        requires_provider_route: bool,
    }
    MergeContextMarkdown(scope) => "import_context_markdown" { source_label: String, content: String }
    CopyCommandFile(scope) => "copy_command" { name: String }
    CopySkillDir(scope) => "copy_skill" { name: String }
}

impl MigrationAction {
    /// Key uniquely identifying the setting/artifact targeted by this action.
    #[must_use]
    pub fn conflict_key(&self) -> String {
        match self {
            Self::SetDefaultModel { .. } => "default_model".into(),
            Self::SetReasoning { .. } => "reasoning".into(),
            Self::UpsertMcpServer { name, .. } => format!("mcp.{name}"),
            Self::UpsertProvider { provider, .. } => format!("providers.{}", provider.id),
            Self::SaveCredential { provider_id, .. } => format!("auth.{provider_id}"),
            Self::MergeContextMarkdown { .. } => "AGENTS.md".into(),
            Self::CopyCommandFile { name, .. } => format!("commands/{name}"),
            Self::CopySkillDir { name, .. } => format!("skills/{name}"),
        }
    }

    /// Secret-safe human summary for CLI preview and completion reports.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::SetDefaultModel {
                model, target_path, ..
            } => format!(
                "set default_model = \"{model}\" in {}",
                target_path.display()
            ),
            Self::SetReasoning {
                effort,
                target_path,
                ..
            } => format!("set reasoning = \"{effort}\" in {}", target_path.display()),
            Self::UpsertMcpServer {
                name,
                config,
                target_path,
                ..
            } => {
                let kind = if config.url.is_some() {
                    "remote"
                } else {
                    "stdio"
                };
                format!(
                    "import MCP server `{name}` ({kind}) into {}",
                    target_path.display()
                )
            }
            Self::UpsertProvider {
                provider,
                target_path,
                ..
            } => {
                let models_note = if provider.models.is_empty() {
                    String::new()
                } else {
                    format!(", {} model(s)", provider.models.len())
                };
                format!(
                    "import provider `{}` (kind = \"{}\"{models_note}) into {}",
                    provider.id,
                    provider.kind,
                    target_path.display()
                )
            }
            Self::SaveCredential {
                provider_id,
                target_path,
                note,
                ..
            } => format!(
                "save API key for `{provider_id}` into {} (0600; {note})",
                target_path.display()
            ),
            Self::MergeContextMarkdown {
                source_label,
                target_path,
                content,
                ..
            } => format!(
                "import {source_label} ({} bytes) into {}",
                content.len(),
                target_path.display()
            ),
            Self::CopyCommandFile {
                name, target_path, ..
            } => format!("copy command `{name}` to {}", target_path.display()),
            Self::CopySkillDir {
                name, target_path, ..
            } => format!("copy skill `{name}` to {}", target_path.display()),
        }
    }

    /// Secret-safe structured detail for `--json` output.
    #[must_use]
    pub fn redacted_detail_json(&self) -> Value {
        match self {
            Self::SetDefaultModel { model, .. } => json!({ "model": model }),
            Self::SetReasoning { effort, .. } => json!({ "effort": effort }),
            Self::UpsertMcpServer { name, config, .. } => {
                json!({ "name": name, "config": config.redacted_json() })
            }
            Self::UpsertProvider { provider, .. } => provider.redacted_json(),
            Self::SaveCredential {
                provider_id, note, ..
            } => json!({
                "provider_id": provider_id,
                "credential": "<redacted>",
                "note": note,
            }),
            Self::MergeContextMarkdown {
                source_label,
                content,
                ..
            } => json!({
                "source_label": source_label,
                "bytes": content.len(),
            }),
            Self::CopyCommandFile { name, .. } => json!({ "name": name }),
            Self::CopySkillDir { name, .. } => json!({ "name": name }),
        }
    }
}

/// How an action will be handled during apply given existing target state and `--force`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ActionDisposition {
    Apply,
    Overwrite { existing: String },
    SkipConflict { existing: String },
    SkipIdentical,
}

impl ActionDisposition {
    #[must_use]
    pub const fn will_write(&self) -> bool {
        matches!(self, Self::Apply | Self::Overwrite { .. })
    }
}

/// An action paired with its resolved disposition.
#[derive(Clone, Debug)]
pub struct PlannedAction {
    pub action: MigrationAction,
    pub disposition: ActionDisposition,
}

impl PlannedAction {
    #[must_use]
    pub fn to_redacted_json(&self) -> Value {
        json!({
            "source": self.action.source(),
            "scope": self.action.scope(),
            "kind": self.action.kind_str(),
            "key": self.action.conflict_key(),
            "source_path": self.action.source_path(),
            "target_path": self.action.target_path(),
            "disposition": self.disposition,
            "description": self.action.describe(),
            "detail": self.action.redacted_detail_json(),
        })
    }
}

/// Recorded conflict with an existing Hya setting or an earlier source in the same run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MigrationConflict {
    pub source: SourceKind,
    pub source_path: PathBuf,
    pub target_path: PathBuf,
    pub key: String,
    pub reason: String,
    pub will_overwrite: bool,
}

/// Source setting or feature that has no direct Hya equivalent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UnsupportedItem {
    pub source: SourceKind,
    pub source_path: PathBuf,
    pub item: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// Note for items Hya already discovers or supports natively without copying.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct InteroperableNote {
    pub source: SourceKind,
    pub source_path: PathBuf,
    pub item: String,
    pub note: String,
}

/// Category of credential handling note (never carries raw secret values).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialNoteKind {
    ApiKeyImported,
    ApiKeySkippedConflict,
    EnvVarPreserved,
    OAuthHint,
}

/// Secret-safe note about credentials discovered in a source tool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CredentialNote {
    pub source: SourceKind,
    pub source_path: PathBuf,
    pub provider_id: String,
    pub kind: CredentialNoteKind,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// Raw discovery output returned by a single [`super::MigrationAdapter`].
#[derive(Clone, Debug, Default)]
pub struct SourceDiscovery {
    pub files: Vec<PathBuf>,
    pub actions: Vec<MigrationAction>,
    pub unsupported: Vec<UnsupportedItem>,
    pub already_interoperable: Vec<InteroperableNote>,
    pub credential_notes: Vec<CredentialNote>,
}

/// Complete, inspected migration plan before any target files are modified.
#[derive(Clone, Debug)]
pub struct MigrationPlan {
    pub scope: Scope,
    pub force: bool,
    pub discovered_sources: Vec<DetectedSource>,
    pub actions: Vec<PlannedAction>,
    pub conflicts: Vec<MigrationConflict>,
    pub unsupported: Vec<UnsupportedItem>,
    pub already_interoperable: Vec<InteroperableNote>,
    pub credential_notes: Vec<CredentialNote>,
}

/// Aggregate counts for a plan or completed migration.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct MigrationSummary {
    pub total_actions: usize,
    pub to_apply: usize,
    pub to_overwrite: usize,
    pub skipped_conflicts: usize,
    pub skipped_identical: usize,
    pub unsupported: usize,
    pub already_interoperable: usize,
    pub applied: usize,
    pub overwritten: usize,
}

/// Result of executing (or previewing) a [`MigrationPlan`].
#[derive(Clone, Debug)]
pub struct MigrationReport {
    pub dry_run: bool,
    pub plan: MigrationPlan,
    pub summary: MigrationSummary,
}

impl MigrationPlan {
    #[must_use]
    pub fn summary(&self, applied: usize, overwritten: usize) -> MigrationSummary {
        let mut s = MigrationSummary {
            total_actions: self.actions.len(),
            unsupported: self.unsupported.len(),
            already_interoperable: self.already_interoperable.len(),
            applied,
            overwritten,
            ..Default::default()
        };
        for a in &self.actions {
            match a.disposition {
                ActionDisposition::Apply => s.to_apply += 1,
                ActionDisposition::Overwrite { .. } => s.to_overwrite += 1,
                ActionDisposition::SkipConflict { .. } => s.skipped_conflicts += 1,
                ActionDisposition::SkipIdentical => s.skipped_identical += 1,
            }
        }
        s
    }
}

impl MigrationReport {
    /// Render a strictly secret-free JSON report.
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        let actions: Vec<Value> = self
            .plan
            .actions
            .iter()
            .map(PlannedAction::to_redacted_json)
            .collect();
        json!({
            "dry_run": self.dry_run,
            "force": self.plan.force,
            "scope": self.plan.scope,
            "sources": self.plan.discovered_sources,
            "actions": actions,
            "conflicts": self.plan.conflicts,
            "unsupported": self.plan.unsupported,
            "already_interoperable": self.plan.already_interoperable,
            "credential_notes": self.plan.credential_notes,
            "summary": self.summary,
        })
    }

    /// Render a concise, secret-free human-readable report.
    #[must_use]
    pub fn render_text(&self, requested_sources: &[SourceKind]) -> String {
        use std::fmt::Write as _;

        let mut out = String::new();
        if self.plan.discovered_sources.is_empty() {
            if requested_sources.is_empty() {
                let _ = writeln!(
                    out,
                    "No migratable configurations found (checked Claude Code, Codex, and Pi)."
                );
            } else {
                let names: Vec<_> = requested_sources.iter().map(|s| s.display_name()).collect();
                let _ = writeln!(
                    out,
                    "No migratable configurations found for {}.",
                    names.join(", ")
                );
            }
            return out;
        }

        let mode = if self.dry_run {
            "Dry run (no files modified)"
        } else if self.plan.force {
            "Migration applied (--force)"
        } else {
            "Migration applied"
        };
        let _ = writeln!(out, "hya migrate — {mode}");
        let _ = writeln!(out);

        let _ = writeln!(out, "Discovered sources:");
        for src in &self.plan.discovered_sources {
            let _ = writeln!(
                out,
                "  - {} ({} file{})",
                src.display_name,
                src.files.len(),
                if src.files.len() == 1 { "" } else { "s" }
            );
        }

        let write_actions: Vec<_> = self
            .plan
            .actions
            .iter()
            .filter(|a| a.disposition.will_write())
            .collect();
        if !write_actions.is_empty() {
            let heading = if self.dry_run {
                "Planned changes:"
            } else {
                "Applied changes:"
            };
            let _ = writeln!(out, "\n{heading}");
            for a in write_actions {
                let tag = match a.disposition {
                    ActionDisposition::Apply => "+",
                    ActionDisposition::Overwrite { .. } => "~",
                    _ => " ",
                };
                let _ = writeln!(
                    out,
                    "  [{tag}] [{}] {}",
                    a.action.source().as_str(),
                    a.action.describe()
                );
            }
        }

        let skipped_identical = self
            .plan
            .actions
            .iter()
            .filter(|a| matches!(a.disposition, ActionDisposition::SkipIdentical))
            .count();
        if skipped_identical > 0 {
            let _ = writeln!(
                out,
                "\nAlready up to date: {skipped_identical} item{} unchanged.",
                if skipped_identical == 1 { "" } else { "s" }
            );
        }

        if !self.plan.conflicts.is_empty() {
            let _ = writeln!(out, "\nConflicts:");
            for c in &self.plan.conflicts {
                let verb = if c.will_overwrite {
                    if self.dry_run {
                        "would overwrite (--force)"
                    } else {
                        "overwritten (--force)"
                    }
                } else {
                    "skipped (pass --force to overwrite)"
                };
                let _ = writeln!(
                    out,
                    "  [!] [{}] {} in {}: {} — {verb}",
                    c.source.as_str(),
                    c.key,
                    c.target_path.display(),
                    c.reason
                );
            }
        }

        if !self.plan.already_interoperable.is_empty() {
            let _ = writeln!(out, "\nAlready natively supported by Hya (no copy needed):");
            for n in &self.plan.already_interoperable {
                let _ = writeln!(out, "  [=] [{}] {}: {}", n.source.as_str(), n.item, n.note);
            }
        }

        if !self.plan.credential_notes.is_empty() {
            let _ = writeln!(out, "\nCredentials:");
            for n in &self.plan.credential_notes {
                let _ = writeln!(
                    out,
                    "  [*] [{}] {}: {}",
                    n.source.as_str(),
                    n.provider_id,
                    n.message
                );
                if let Some(hint) = &n.hint {
                    let _ = writeln!(out, "      hint: {hint}");
                }
            }
        }

        if !self.plan.unsupported.is_empty() {
            let _ = writeln!(out, "\nUnsupported items:");
            for u in &self.plan.unsupported {
                let _ = writeln!(
                    out,
                    "  [-] [{}] {} ({}): {}",
                    u.source.as_str(),
                    u.item,
                    u.source_path.display(),
                    u.reason
                );
                if let Some(hint) = &u.hint {
                    let _ = writeln!(out, "      hint: {hint}");
                }
            }
        }

        let s = &self.summary;
        let _ = writeln!(out);
        if self.dry_run {
            let _ = writeln!(
                out,
                "Summary: {} to add, {} to overwrite, {} conflict(s) skipped, {} unchanged, {} unsupported, {} already interoperable.",
                s.to_apply,
                s.to_overwrite,
                s.skipped_conflicts,
                s.skipped_identical,
                s.unsupported,
                s.already_interoperable
            );
            if s.to_apply + s.to_overwrite > 0 {
                let _ = writeln!(out, "Run `hya migrate` without --dry-run to apply.");
            }
        } else {
            let _ = writeln!(
                out,
                "Summary: {} added, {} overwritten, {} conflict(s) skipped, {} unchanged, {} unsupported, {} already interoperable.",
                s.applied,
                s.overwritten,
                s.skipped_conflicts,
                s.skipped_identical,
                s.unsupported,
                s.already_interoperable
            );
        }
        out
    }
}

/// Returns `true` if `s` is a valid Hya `{env:VAR}` or `{file:...}` secret reference.
#[must_use]
pub(crate) fn is_hya_secret_ref(s: &str) -> bool {
    if let Some(name) = s.strip_prefix("{env:").and_then(|r| r.strip_suffix('}')) {
        return is_env_var_name(name);
    }
    if let Some(path) = s.strip_prefix("{file:").and_then(|r| r.strip_suffix('}')) {
        return !path.trim().is_empty();
    }
    false
}

/// Returns `true` if `name` is a valid ASCII environment variable identifier.
#[must_use]
pub(crate) fn is_env_var_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Convert `${VAR}` (or `$VAR` when `allow_bare_dollar` is true) into `{env:VAR}`.
#[must_use]
pub(crate) fn normalize_env_placeholder(raw: &str, allow_bare_dollar: bool) -> String {
    let trimmed = raw.trim();
    if is_hya_secret_ref(trimmed) {
        return trimmed.to_owned();
    }
    if let Some(name) = trimmed
        .strip_prefix("${")
        .and_then(|s| s.strip_suffix('}'))
        .filter(|n| is_env_var_name(n))
    {
        return format!("{{env:{name}}}");
    }
    if allow_bare_dollar
        && let Some(name) = trimmed.strip_prefix('$').filter(|n| is_env_var_name(n))
    {
        return format!("{{env:{name}}}");
    }
    raw.to_owned()
}

/// Classification of an API key value found in an external config file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SecretClassification {
    /// Already a `{env:VAR}` or `{file:...}` reference (safe for `models.toml`).
    Ref(String),
    /// Shell-command helper like `!op read ...` (unsupported in Hya).
    ShellCommand,
    /// Literal API key secret (must go into `auth.json` mode `0600`, never `models.toml`).
    Literal(String),
}

/// Classify an API key field from Pi/Claude/Codex configs.
///
/// When `treat_bare_upper_as_env` is true (Pi `models.json` convention), a bare
/// all-uppercase identifier with `_` (such as `OPENAI_API_KEY` or `CUSTOM_TOKEN`)
/// is treated as `{env:<NAME>}`.
#[must_use]
pub(crate) fn classify_api_key(raw: &str, treat_bare_upper_as_env: bool) -> SecretClassification {
    let trimmed = raw.trim();
    if trimmed.starts_with('!') {
        return SecretClassification::ShellCommand;
    }
    let normalized = normalize_env_placeholder(trimmed, true);
    if is_hya_secret_ref(&normalized) {
        return SecretClassification::Ref(normalized);
    }
    if treat_bare_upper_as_env
        && trimmed.len() >= 3
        && trimmed.contains('_')
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && trimmed
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_uppercase() || b == b'_')
    {
        return SecretClassification::Ref(format!("{{env:{trimmed}}}"));
    }
    SecretClassification::Literal(trimmed.to_owned())
}

/// Keep `{env:VAR}` / `{file:...}` references visible and redact literal values.
#[must_use]
pub(crate) fn redact_secret_ref_or_mask(val: &str) -> String {
    if is_hya_secret_ref(val.trim()) {
        val.trim().to_owned()
    } else {
        "<redacted>".to_owned()
    }
}

/// Redact any embedded credentials, query secrets, or fragments from URLs in human/JSON output.
#[must_use]
pub(crate) fn redact_url(raw: &str) -> String {
    match reqwest::Url::parse(raw) {
        Ok(mut u) => {
            if !u.username().is_empty() || u.password().is_some() {
                let _ = u.set_username("redacted");
                let _ = u.set_password(None);
            }
            if u.query().is_some() {
                u.set_query(Some("redacted"));
            }
            if u.fragment().is_some() {
                u.set_fragment(None);
            }
            u.to_string()
        }
        Err(_) => "<invalid-url>".to_owned(),
    }
}

/// Validate a URL for migration into config/models TOML, rejecting embedded credentials,
/// query strings, and fragments with value-free diagnostics.
pub(crate) fn validate_migration_url(raw: &str) -> Result<(), String> {
    config::validate_base_url(raw)?;
    let u = reqwest::Url::parse(raw).map_err(|e| format!("invalid URL: {e}"))?;
    if !u.username().is_empty() || u.password().is_some() {
        return Err(
            "URL contains embedded credentials and was omitted to keep secrets out of config"
                .into(),
        );
    }
    if u.query().is_some() {
        return Err(
            "URL contains a query string and was omitted to avoid writing URL secrets to config"
                .into(),
        );
    }
    if u.fragment().is_some() {
        return Err(
            "URL contains a fragment and was omitted to avoid writing URL secrets to config".into(),
        );
    }
    Ok(())
}

/// Strict allowlist of known non-secret HTTP metadata header names whose literal
/// values may be copied into `models.toml`. All other headers must use `{env:VAR}`
/// or `{file:...}` secret references.
#[must_use]
pub(crate) fn is_allowed_literal_header_name(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "anthropic-version"
            | "anthropic-beta"
            | "openai-organization"
            | "openai-project"
            | "http-referer"
            | "x-title"
            | "user-agent"
            | "accept"
            | "content-type"
            | "x-region"
            | "x-tenant"
    )
}

/// Format a TOML parse error with file path, parse category, and line/column location only,
/// never embedding raw source excerpts that could disclose secrets.
#[must_use]
pub(crate) fn format_toml_error(
    path: &Path,
    raw: &str,
    span: Option<std::ops::Range<usize>>,
    raw_msg: &str,
) -> String {
    let lower = raw_msg.to_ascii_lowercase();
    let category = if lower.contains("duplicate") {
        "duplicate key"
    } else if lower.contains("string") || lower.contains("escape") || lower.contains("newline") {
        "invalid string"
    } else if lower.contains("integer") || lower.contains("float") || lower.contains("number") {
        "invalid number"
    } else if lower.contains("date") || lower.contains("time") {
        "invalid datetime"
    } else if lower.contains("table") || lower.contains("array") {
        "invalid table or array"
    } else {
        "syntax error"
    };
    if let Some((line, col)) = span.and_then(|s| byte_offset_to_line_col(raw, s.start)) {
        format!(
            "invalid TOML in {} ({category} at line {line}, column {col})",
            path.display()
        )
    } else {
        format!("invalid TOML in {} ({category})", path.display())
    }
}

fn byte_offset_to_line_col(raw: &str, byte_offset: usize) -> Option<(usize, usize)> {
    let clamped = byte_offset.min(raw.len());
    let mut prefix_end = clamped;
    while prefix_end > 0 && !raw.is_char_boundary(prefix_end) {
        prefix_end -= 1;
    }
    let prefix = &raw[..prefix_end];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
    let col = prefix
        .rsplit('\n')
        .next()
        .map_or(1, |tail| tail.chars().count() + 1);
    Some((line, col))
}

/// Sanitize a source MCP server name to satisfy Hya's `valid_server_name` rule.
#[must_use]
pub(crate) fn sanitize_mcp_name(raw: &str) -> Option<String> {
    if valid_server_name(raw) {
        return Some(raw.to_owned());
    }
    let mapped: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let mut collapsed = String::with_capacity(mapped.len());
    let mut prev_underscore = false;
    for c in mapped.chars() {
        if c == '_' && prev_underscore {
            continue;
        }
        prev_underscore = c == '_';
        collapsed.push(c);
    }
    let cleaned = collapsed.trim_matches('-').to_owned();
    valid_server_name(&cleaned).then_some(cleaned)
}

/// Collect validated native relative paths of `.md` files beneath `root`, staying strictly
/// within `root`, skipping directory symlinks, and guarding against directory cycles.
pub(crate) fn collect_markdown_files(root: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut out = Vec::new();
    let Ok(canon_root) = root.canonicalize() else {
        return out;
    };
    let mut visited = BTreeSet::new();
    visited.insert(canon_root.clone());
    collect_markdown_inner(
        &canon_root,
        &canon_root,
        Path::new(""),
        &mut visited,
        &mut out,
    );
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn collect_markdown_inner(
    boundary: &Path,
    dir: &Path,
    rel: &Path,
    visited: &mut BTreeSet<PathBuf>,
    out: &mut Vec<(PathBuf, PathBuf)>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        let name = entry.file_name();
        let next_rel = rel.join(&name);
        if !is_safe_relative_path(&next_rel) {
            continue;
        }
        if ft.is_symlink() {
            // Never follow directory symlinks during discovery (prevents cycles and escapes).
            if path.canonicalize().is_ok_and(|c| c.is_dir()) {
                continue;
            }
        }
        let Ok(canon) = path.canonicalize() else {
            continue;
        };
        if !canon.starts_with(boundary) {
            continue;
        }
        if canon.is_dir() {
            if visited.insert(canon.clone()) {
                collect_markdown_inner(boundary, &canon, &next_rel, visited, out);
            }
        } else if canon.is_file()
            && canon
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("md"))
        {
            out.push((next_rel, path));
        }
    }
}

/// Shallow, non-recursive existence probe for markdown command/prompt directories.
/// Skips symlinks and never recurses, preventing hangs or stack overflow on directory cycles.
#[must_use]
pub(crate) fn has_markdown_entry_shallow(root: &Path) -> bool {
    const MAX_SHALLOW_ENTRIES: usize = 128;
    let Ok(meta) = std::fs::symlink_metadata(root) else {
        return false;
    };
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    for entry in entries.flatten().take(MAX_SHALLOW_ENTRIES) {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') {
            continue;
        }
        if ft.is_file()
            && Path::new(name_str)
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("md"))
        {
            return true;
        }
        if ft.is_dir()
            && let Ok(sub_entries) = std::fs::read_dir(entry.path())
        {
            for sub in sub_entries.flatten().take(MAX_SHALLOW_ENTRIES) {
                let Ok(sub_ft) = sub.file_type() else {
                    continue;
                };
                if sub_ft.is_symlink() || !sub_ft.is_file() {
                    continue;
                }
                if sub
                    .path()
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("md"))
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Shallow, non-recursive existence probe for skill directories.
#[must_use]
pub(crate) fn has_skill_entry_shallow(root: &Path) -> bool {
    const MAX_SHALLOW_ENTRIES: usize = 128;
    let Ok(meta) = std::fs::symlink_metadata(root) else {
        return false;
    };
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    for entry in entries.flatten().take(MAX_SHALLOW_ENTRIES) {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') {
            continue;
        }
        if ft.is_dir()
            || (ft.is_file()
                && Path::new(name_str)
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("md")))
        {
            return true;
        }
    }
    false
}

/// Collect direct skill entries (subdirectories or `.md` files) under `root`.
pub(crate) fn collect_skill_entries(root: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let Ok(canon_root) = root.canonicalize() else {
        return out;
    };
    let Ok(entries) = std::fs::read_dir(&canon_root) else {
        return out;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.starts_with('.') || !is_safe_relative_path(Path::new(&name)) {
            continue;
        }
        let path = entry.path();
        if ft.is_symlink() && path.canonicalize().is_ok_and(|c| c.is_dir()) {
            continue;
        }
        let Ok(canon) = path.canonicalize() else {
            continue;
        };
        if !canon.starts_with(&canon_root) {
            continue;
        }
        if canon.is_dir()
            || (canon.is_file()
                && canon
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("md")))
        {
            out.push((name, path));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Display name for a validated relative command path (uses `/` separator).
#[must_use]
pub(crate) fn relative_path_display(rel: &Path) -> String {
    rel.components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Strict relative path validator: requires one or more `Component::Normal` UTF-8 components
/// and rejects any component containing `/`, `\`, `..`, `.`, or NUL.
#[must_use]
pub(crate) fn is_safe_relative_path(path: &Path) -> bool {
    if path.as_os_str().is_empty() || path.is_absolute() {
        return false;
    }
    let mut has_component = false;
    for comp in path.components() {
        let Component::Normal(os) = comp else {
            return false;
        };
        let Some(s) = os.to_str() else {
            return false;
        };
        if s.is_empty()
            || s == "."
            || s == ".."
            || s.contains('/')
            || s.contains('\\')
            || s.contains('\0')
        {
            return false;
        }
        has_component = true;
    }
    has_component
}
