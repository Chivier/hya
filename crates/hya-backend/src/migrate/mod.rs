//! Configuration migration from Pi, Codex, and Claude Code into Hya.
//!
//! External source directories are strictly read-only. Writes use Hya's
//! comment-preserving TOML editors (`config.toml`, `models.toml`) and the
//! `0600` credential store (`auth.json`).

mod apply;
mod claude;
mod codex;
mod inspect;
mod pi;
pub mod plan;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::Result;

pub use plan::{
    ActionDisposition, ActionScope, CredentialNote, CredentialNoteKind, DetectedSource,
    InteroperableNote, MigratedMcpServer, MigratedModelEntry, MigratedProvider, MigrationAction,
    MigrationConflict, MigrationContext, MigrationOptions, MigrationPlan, MigrationReport,
    MigrationSummary, PlannedAction, Scope, SourceDiscovery, SourceKind, UnsupportedItem,
};

/// Extensible read-only adapter for discovering and mapping one external tool's configuration.
pub trait MigrationAdapter: Send + Sync {
    fn source(&self) -> SourceKind;
    fn display_name(&self) -> &'static str;
    /// Fast, read-only check for discoverable configuration files belonging to this source.
    fn detect(&self, ctx: &MigrationContext) -> Vec<PathBuf>;
    /// Read-only inspection producing migration actions, unsupported items, and notes.
    fn inspect(&self, ctx: &MigrationContext, scope: Scope) -> Result<SourceDiscovery>;
}

/// Built-in migration adapters in default discovery priority order.
#[must_use]
pub fn all_adapters() -> Vec<Box<dyn MigrationAdapter>> {
    vec![
        Box::new(claude::ClaudeAdapter),
        Box::new(codex::CodexAdapter),
        Box::new(pi::PiAdapter),
    ]
}

fn select_adapters(requested: &[SourceKind]) -> Vec<Box<dyn MigrationAdapter>> {
    if requested.is_empty() {
        return all_adapters();
    }
    let mut seen = BTreeSet::new();
    let mut out: Vec<Box<dyn MigrationAdapter>> = Vec::new();
    for &kind in requested {
        if !seen.insert(kind) {
            continue;
        }
        let adapter: Box<dyn MigrationAdapter> = match kind {
            SourceKind::Claude => Box::new(claude::ClaudeAdapter),
            SourceKind::Codex => Box::new(codex::CodexAdapter),
            SourceKind::Pi => Box::new(pi::PiAdapter),
        };
        out.push(adapter);
    }
    out
}

/// Fast, non-blocking detector for existing Pi, Codex, and Claude Code configurations.
#[must_use]
pub fn detect_migratable_sources(
    home: Option<&Path>,
    project_dir: Option<&Path>,
) -> Vec<DetectedSource> {
    let dummy_dir = home
        .map(|h| h.join(".config/hya"))
        .unwrap_or_else(|| PathBuf::from(".config/hya"));
    let ctx = MigrationContext {
        home_dir: home.map(Path::to_path_buf),
        config_file: dummy_dir.join("config.toml"),
        models_file: dummy_dir.join("models.toml"),
        auth_file: dummy_dir.join("auth.json"),
        config_dir: dummy_dir,
        project_dir: project_dir.map(Path::to_path_buf),
    };
    let mut found = Vec::new();
    for adapter in all_adapters() {
        let mut files = adapter.detect(&ctx);
        if !files.is_empty() {
            files.sort();
            files.dedup();
            found.push(DetectedSource {
                source: adapter.source(),
                display_name: adapter.display_name(),
                files,
            });
        }
    }
    found
}

/// Build an actionable one-line onboarding tip when external tool configs exist.
#[must_use]
pub fn first_run_migration_hint(home: Option<&Path>, project_dir: Option<&Path>) -> Option<String> {
    let found = detect_migratable_sources(home, project_dir);
    if found.is_empty() {
        return None;
    }
    let names: Vec<&str> = found.iter().map(|s| s.display_name).collect();
    Some(format!(
        "Detected existing configuration from {}. Run `hya migrate --dry-run` to preview importing it.",
        names.join(", ")
    ))
}

pub(crate) fn first_run_migration_hint_from_env() -> Option<String> {
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let cwd = std::env::current_dir().ok();
    first_run_migration_hint(home.as_deref(), cwd.as_deref())
}

/// Inspect requested (or all) external sources and produce a complete, read-only [`MigrationPlan`].
pub fn plan_migration(ctx: &MigrationContext, opts: &MigrationOptions) -> Result<MigrationPlan> {
    let adapters = select_adapters(&opts.sources);
    let mut discoveries = Vec::with_capacity(adapters.len());
    for adapter in adapters {
        let disc = adapter.inspect(ctx, opts.scope)?;
        discoveries.push((adapter.source(), disc));
    }
    apply::build_plan(ctx, opts, discoveries)
}

/// Plan and execute (unless `opts.dry_run`) a configuration migration.
pub fn run_migration(ctx: &MigrationContext, opts: &MigrationOptions) -> Result<MigrationReport> {
    let plan = plan_migration(ctx, opts)?;
    apply::execute_plan(ctx, plan, opts.dry_run)
}

pub(crate) fn cmd_migrate(args: crate::cli_args::MigrateArgs) -> Result<()> {
    let scope = match args.scope {
        crate::cli_args::MigrateScope::All => Scope::All,
        crate::cli_args::MigrateScope::User => Scope::User,
        crate::cli_args::MigrateScope::Project => Scope::Project,
    };
    let sources: Vec<SourceKind> = args
        .from
        .into_iter()
        .map(|s| match s {
            crate::cli_args::MigrateSource::Pi => SourceKind::Pi,
            crate::cli_args::MigrateSource::Codex => SourceKind::Codex,
            crate::cli_args::MigrateSource::Claude => SourceKind::Claude,
        })
        .collect();
    let ctx = MigrationContext::from_env(args.dir, scope)?;
    let opts = MigrationOptions {
        sources: sources.clone(),
        scope,
        dry_run: args.dry_run,
        force: args.force,
    };
    let report = run_migration(&ctx, &opts)?;
    if args.json {
        crate::cli_io::print_json(&report.to_json_value())?;
    } else {
        print!("{}", report.render_text(&sources));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::migrate::claude::normalize_claude_model;
    use crate::migrate::pi::map_pi_api_kind;
    use crate::migrate::plan::{
        SecretClassification, classify_api_key, redact_secret_ref_or_mask, redact_url,
        sanitize_mcp_name,
    };

    #[test]
    fn helpers_normalize_models_keys_names_and_redact_secrets() {
        assert_eq!(
            normalize_claude_model("claude-sonnet-4-6").as_deref(),
            Some("anthropic/claude-sonnet-4-6")
        );
        assert_eq!(
            normalize_claude_model("sonnet").as_deref(),
            Some("anthropic/claude-sonnet-4-6")
        );
        assert_eq!(
            normalize_claude_model("openrouter/anthropic/claude-3.5-sonnet").as_deref(),
            Some("openrouter/anthropic/claude-3.5-sonnet")
        );
        assert_eq!(normalize_claude_model("unknown-bare"), None);

        assert_eq!(map_pi_api_kind("anthropic-messages"), Some("anthropic"));
        assert_eq!(map_pi_api_kind("openai-completions"), Some("openai"));
        assert_eq!(map_pi_api_kind("openai-responses"), Some("openai-response"));
        assert_eq!(map_pi_api_kind("google-generative-ai"), Some("google"));
        assert_eq!(map_pi_api_kind("bedrock-converse-stream"), None);

        assert_eq!(
            classify_api_key("OPENAI_API_KEY", true),
            SecretClassification::Ref("{env:OPENAI_API_KEY}".into())
        );
        assert_eq!(
            classify_api_key("${MY_KEY}", false),
            SecretClassification::Ref("{env:MY_KEY}".into())
        );
        assert_eq!(
            classify_api_key("!op read op://vault/key", true),
            SecretClassification::ShellCommand
        );
        assert_eq!(
            classify_api_key("sk-ant-literal-secret", true),
            SecretClassification::Literal("sk-ant-literal-secret".into())
        );

        assert_eq!(
            sanitize_mcp_name("my.server__v1").as_deref(),
            Some("my-server_v1")
        );
        assert_eq!(redact_secret_ref_or_mask("{env:OK}"), "{env:OK}");
        assert_eq!(redact_secret_ref_or_mask("raw-secret"), "<redacted>");
        let redacted = redact_url("https://user:pass@example.com/v1?key=secret#fragsecret");
        assert!(!redacted.contains("pass"), "{redacted}");
        assert!(!redacted.contains("secret"), "{redacted}");
        assert!(!redacted.contains("fragsecret"), "{redacted}");
        assert!(!redacted.contains('#'), "{redacted}");
    }

    #[test]
    fn first_run_detector_lists_discovered_sources_without_mutating() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let proj = dir.path().join("proj");
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::create_dir_all(proj.join(".claude")).unwrap();

        // Empty dirs -> no hint
        assert!(first_run_migration_hint(Some(&home), Some(&proj)).is_none());

        std::fs::write(home.join(".codex/config.toml"), "model = \"gpt-5\"\n").unwrap();
        std::fs::write(proj.join("CLAUDE.md"), "# Repo rules\n").unwrap();

        let hint = first_run_migration_hint(Some(&home), Some(&proj)).unwrap();
        assert!(hint.contains("Claude Code"), "{hint}");
        assert!(hint.contains("Codex"), "{hint}");
        assert!(hint.contains("hya migrate --dry-run"), "{hint}");
    }
}
