//! Verify that applying a preview respects concurrent user changes.
use super::apply::execute_plan;
use super::{
    CredentialNoteKind, MigrationContext, MigrationOptions, Scope, SourceKind, plan_migration,
};
use anyhow::{Context as _, Result};
use hya_app::app::auth::{AuthCredential, JsonFileCredentialStore};
use std::fs;

#[test]
fn post_preview_writes_to_configs_providers_and_files_are_not_overwritten() -> Result<()> {
    let root = tempfile::tempdir()?;

    // 1. User config.toml and auth.json written after preview are preserved.
    {
        let dir = root.path().join("claude");
        fs::create_dir_all(dir.join(".claude"))?;
        fs::write(
            dir.join(".claude/settings.json"),
            r#"{"model":"sonnet","env":{"ANTHROPIC_API_KEY":"sk-ant-source-secret"}}"#,
        )?;
        let ctx = MigrationContext {
            home_dir: Some(dir.clone()),
            config_dir: dir.clone(),
            config_file: dir.join("config.toml"),
            models_file: dir.join("models.toml"),
            auth_file: dir.join("auth.json"),
            project_dir: None,
        };
        let opts = MigrationOptions {
            sources: vec![SourceKind::Claude],
            scope: Scope::User,
            force: false,
            dry_run: false,
        };
        let plan = plan_migration(&ctx, &opts)?;
        fs::write(
            &ctx.config_file,
            "schema_version = 3\ndefault_model = \"other/model\"\n",
        )?;
        let store = JsonFileCredentialStore::new(ctx.auth_file.clone());
        store.save(
            "anthropic",
            &AuthCredential::Api {
                token: "other-token".into(),
            },
        )?;
        let report = execute_plan(&ctx, plan, false)?;
        assert_eq!(report.summary.skipped_conflicts, 2);
        assert_eq!(report.plan.conflicts.len(), 2);
        assert!(
            report
                .plan
                .credential_notes
                .iter()
                .any(|n| n.kind == CredentialNoteKind::ApiKeySkippedConflict)
        );
        assert!(
            !report
                .plan
                .credential_notes
                .iter()
                .any(|n| n.kind == CredentialNoteKind::ApiKeyImported)
        );
        assert!(fs::read_to_string(&ctx.config_file)?.contains("other/model"));
        assert_eq!(
            store
                .load("anthropic")?
                .context("credential")?
                .access_token(),
            "other-token"
        );
    }

    // 2. Under-lock provider conflict in models.toml skips the associated auth.json credential.
    {
        let dir = root.path().join("codex");
        fs::create_dir_all(dir.join(".codex"))?;
        fs::write(
            dir.join(".codex/config.toml"),
            r#"
[model_providers.custom]
base_url = "https://new-endpoint.example/v1"
wire_api = "responses"
experimental_bearer_token = "sk-new-endpoint-secret"
"#,
        )?;
        let ctx = MigrationContext {
            home_dir: Some(dir.clone()),
            config_dir: dir.join("hya-cfg"),
            config_file: dir.join("hya-cfg/config.toml"),
            models_file: dir.join("hya-cfg/models.toml"),
            auth_file: dir.join("hya-data/auth.json"),
            project_dir: None,
        };
        let opts = MigrationOptions {
            sources: vec![SourceKind::Codex],
            scope: Scope::User,
            force: false,
            dry_run: false,
        };
        let plan = plan_migration(&ctx, &opts)?;
        fs::create_dir_all(&ctx.config_dir)?;
        fs::write(
            &ctx.models_file,
            "schema_version = 1\n\n[providers.custom]\nkind = \"openai\"\nbase_url = \"https://old-endpoint.example/v1\"\nmodels = []\n",
        )?;

        let report = execute_plan(&ctx, plan, false)?;
        assert_eq!(report.summary.applied, 0, "{:?}", report.summary);
        assert_eq!(report.summary.skipped_conflicts, 2, "{:?}", report.summary);
        assert!(fs::read_to_string(&ctx.models_file)?.contains("https://old-endpoint.example/v1"));
        let store = JsonFileCredentialStore::new(ctx.auth_file.clone());
        assert!(
            store.load("custom")?.is_none(),
            "credential for skipped provider must not be saved under lock"
        );
    }

    // 3. AGENTS.md, command, and skill created after preview are not overwritten without --force.
    {
        let dir = root.path().join("pi");
        fs::create_dir_all(dir.join(".pi/agent/prompts"))?;
        fs::create_dir_all(dir.join(".pi/agent/skills/my-skill"))?;
        fs::write(dir.join(".pi/agent/SYSTEM.md"), "# Imported system\n")?;
        fs::write(dir.join(".pi/agent/prompts/run.md"), "imported command\n")?;
        fs::write(
            dir.join(".pi/agent/skills/my-skill/SKILL.md"),
            "imported skill\n",
        )?;

        let ctx = MigrationContext {
            home_dir: Some(dir.clone()),
            config_dir: dir.join("hya-cfg"),
            config_file: dir.join("hya-cfg/config.toml"),
            models_file: dir.join("hya-cfg/models.toml"),
            auth_file: dir.join("hya-data/auth.json"),
            project_dir: None,
        };
        let opts = MigrationOptions {
            sources: vec![SourceKind::Pi],
            scope: Scope::User,
            force: false,
            dry_run: false,
        };
        let plan = plan_migration(&ctx, &opts)?;

        fs::create_dir_all(ctx.user_commands_dir())?;
        fs::create_dir_all(ctx.user_skills_dir().join("my-skill"))?;
        fs::write(ctx.user_agents_md(), "# Concurrent AGENTS\n")?;
        fs::write(
            ctx.user_commands_dir().join("run.md"),
            "concurrent command\n",
        )?;
        fs::write(
            ctx.user_skills_dir().join("my-skill/SKILL.md"),
            "concurrent skill\n",
        )?;

        let report = execute_plan(&ctx, plan, false)?;
        assert_eq!(report.summary.applied, 0, "{:?}", report.summary);
        assert_eq!(report.summary.skipped_conflicts, 3, "{:?}", report.summary);
        assert_eq!(
            fs::read_to_string(ctx.user_agents_md())?,
            "# Concurrent AGENTS\n"
        );
        assert_eq!(
            fs::read_to_string(ctx.user_commands_dir().join("run.md"))?,
            "concurrent command\n"
        );
        assert_eq!(
            fs::read_to_string(ctx.user_skills_dir().join("my-skill/SKILL.md"))?,
            "concurrent skill\n"
        );
    }
    Ok(())
}
