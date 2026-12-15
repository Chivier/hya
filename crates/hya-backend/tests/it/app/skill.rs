//! Integration tests for `hya_backend::app`: skill tool execution and catalog precedence.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use hya_backend::engine::skill_catalog::{
    discover, discover_skills_from_dirs_with_diagnostics, skill_dirs_for,
};
use hya_backend::tool::{PermissionPlane, PermissionPolicy, SkillPlane, ToolCtx, ToolError};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::app::support::{EnvVarGuard, env_lock};

fn tempdir() -> PathBuf {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("hya-skill-it-{nanos}-{}-{id}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(&dir).unwrap()
}

fn write_skill(dir: &Path, name: &str, description: &str, body: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\n{body}"),
    )
    .unwrap();
}

fn ctx_with(policy: PermissionPolicy, skills: SkillPlane, workdir: PathBuf) -> ToolCtx {
    let (permission, _rx) = PermissionPlane::new(policy);
    let mut ctx = ToolCtx::new(workdir, permission, CancellationToken::new());
    ctx.skills = skills;
    ctx.roots = vec![PathBuf::from(".")];
    ctx
}

#[tokio::test]
async fn skill_tool_loads_content_checks_permission_and_reports_missing() {
    let root = tempdir();
    let dir = root.join("writer");
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    write_skill(
        &dir,
        "writer",
        "Writes concise text",
        "Use short sentences.\n",
    );
    std::fs::write(dir.join("scripts/run.sh"), "#!/bin/sh\n").unwrap();
    let tool = hya_backend::core_kernel::kernel::tools::skill_tool();
    let snapshot = Arc::new(discover_skills_from_dirs_with_diagnostics(&[root]).skills);

    let out = tool
        .execute(
            &ctx_with(
                crate::common::policy(&["Skill(writer)"], &[]),
                SkillPlane::from_snapshot(Arc::clone(&snapshot)),
                PathBuf::from("."),
            ),
            json!({ "name": "writer" }),
        )
        .await
        .unwrap();
    assert_eq!(out["title"], "Loaded skill: writer");
    assert_eq!(
        out["metadata"]["dir"].as_str(),
        Some(dir.to_string_lossy().as_ref())
    );
    let output = out["output"].as_str().unwrap();
    assert!(output.contains("<skill_content name=\"writer\">"));
    assert!(output.contains("Use short sentences."));
    assert!(output.contains("scripts/run.sh"));

    let denied = tool
        .execute(
            &ctx_with(
                crate::common::policy(&[], &["Skill(writer)"]),
                SkillPlane::from_snapshot(snapshot),
                PathBuf::from("."),
            ),
            json!({ "name": "writer" }),
        )
        .await;
    assert!(matches!(denied, Err(ToolError::Permission(_))));

    let missing = tool
        .execute(
            &ctx_with(
                crate::common::policy(&["Skill(missing)"], &[]),
                SkillPlane::default(),
                PathBuf::from("."),
            ),
            json!({ "name": "missing" }),
        )
        .await;
    assert!(matches!(missing, Err(ToolError::Other(msg)) if msg.contains("skill not found")));
}

#[tokio::test]
async fn skill_tool_honors_root_fallback_precedence_and_workdir_discovery() {
    crate::common::isolate!(
        skill_tool_honors_root_fallback_precedence_and_workdir_discovery,
        Some("app_skill_root_fallback")
    );
    let first_root = tempdir();
    let second_root = tempdir();
    let second_dir = second_root.join("writer");
    write_skill(
        &second_dir,
        "writer",
        "Writes concise text",
        "Second root content.\n",
    );
    let tool = hya_backend::core_kernel::kernel::tools::skill_tool();

    // Falls back to second root when first root lacks the skill.
    let out = tool
        .execute(
            &ctx_with(
                crate::common::policy(&["Skill(writer)"], &[]),
                SkillPlane::from_snapshot(Arc::new(
                    discover_skills_from_dirs_with_diagnostics(&[
                        first_root.clone(),
                        second_root.clone(),
                    ])
                    .skills,
                )),
                PathBuf::from("."),
            ),
            json!({ "name": "writer" }),
        )
        .await
        .unwrap();
    assert!(
        out["output"]
            .as_str()
            .unwrap()
            .contains("Second root content.")
    );

    // Prefers first root when both define the same name.
    let first_dir = first_root.join("writer");
    write_skill(
        &first_dir,
        "writer",
        "Writes concise text",
        "First root content.\n",
    );
    let out = tool
        .execute(
            &ctx_with(
                crate::common::policy(&["Skill(writer)"], &[]),
                SkillPlane::from_snapshot(Arc::new(
                    discover_skills_from_dirs_with_diagnostics(&[first_root, second_root]).skills,
                )),
                PathBuf::from("."),
            ),
            json!({ "name": "writer" }),
        )
        .await
        .unwrap();
    let output = out["output"].as_str().unwrap();
    assert!(output.contains("First root content.") && !output.contains("Second root content."));

    // Discovered workdir skill reaches the tool with isolated HOME.
    let _lock = env_lock().await;
    let home = tempdir();
    let workdir = tempdir();
    let mut env = EnvVarGuard::new();
    env.set("HOME", &home);
    write_skill(
        &workdir.join(".hya/skills/writer"),
        "writer",
        "Writes from workspace",
        "Workspace skill body.\n",
    );
    let out = tool
        .execute(
            &ctx_with(
                crate::common::policy(&["Skill(writer)"], &[]),
                SkillPlane::from_snapshot(Arc::new(discover(Some(&workdir), &[]).skills)),
                workdir,
            ),
            json!({ "name": "writer" }),
        )
        .await
        .unwrap();
    assert!(
        out["output"]
            .as_str()
            .unwrap()
            .contains("Workspace skill body.")
    );
}

#[tokio::test]
async fn skill_catalog_directory_order_uses_first_match() {
    crate::common::isolate!(
        skill_catalog_directory_order_uses_first_match,
        Some("app_skill_catalog_order")
    );
    let _lock = env_lock().await;
    let home = tempdir();
    let workdir = tempdir();
    let mut env = EnvVarGuard::new();
    env.remove("HYA_HOME");
    env.remove("XDG_CONFIG_HOME");
    env.set("HOME", &home);

    let dirs = skill_dirs_for(&workdir, &[]);
    assert_eq!(dirs[0], workdir.join(".hya/skills"));
    assert_eq!(dirs[1], home.join(".config/hya/skills"));
    assert_eq!(dirs[2], home.join(".claude/skills"));
    assert_eq!(dirs[3], workdir.join(".agents/skills"));
    assert_eq!(dirs[4], home.join(".codex/skills"));
    assert_eq!(dirs[5], home.join(".agents/skills"));
    assert!(
        !dirs
            .iter()
            .any(|d| d.to_string_lossy().contains("opencode"))
    );

    write_skill(
        &workdir.join(".hya/skills/z-local"),
        "shared",
        "Local shared",
        "local body",
    );
    write_skill(
        &workdir.join(".hya/skills/a-local"),
        "local-only",
        "Local only",
        "local only",
    );
    write_skill(
        &home.join(".config/hya/skills/shared"),
        "shared",
        "Home shared",
        "home body",
    );
    write_skill(
        &home.join(".config/hya/skills/b-home"),
        "home-only",
        "Home only",
        "home only",
    );
    let skills = discover(Some(&workdir), &[]).skills;
    let names = skills.iter().map(|s| s.name.as_str()).collect::<Vec<_>>();
    assert_eq!(names, vec!["local-only", "shared", "home-only"]);
    let shared = skills.iter().find(|s| s.name == "shared").unwrap();
    assert_eq!(shared.description, "Local shared");
    assert_eq!(shared.content, "local body");

    // A local skill can use a name that used to be bundled.
    write_skill(
        &workdir.join(".hya/skills/native-authoring"),
        "agent-bundle-authoring",
        "Native authoring",
        "native authoring body",
    );
    let merged = discover(Some(&workdir), &[]).skills;
    let authoring = merged
        .iter()
        .filter(|s| s.name == "agent-bundle-authoring")
        .collect::<Vec<_>>();
    assert_eq!(authoring.len(), 1);
    assert_eq!(
        authoring[0].origin,
        hya_backend::tool::SkillCatalogOrigin::Filesystem
    );
    assert_eq!(authoring[0].content, "native authoring body");
}

#[test]
fn bare_runtime_registers_the_core_skill_tool() {
    let registry = hya_backend::app::bare_tool_registry();
    assert!(registry.resolve("skill").is_some());
}
