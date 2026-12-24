//! Installing and removing project-scope bundles under `.hya/bundles`, and the
//! runtime loading what an install wrote.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use hya_backend::app::bundle_registry::{
    BundleInstallAction, BundleRegistryError, NamespaceInstallPolicy,
};
use hya_backend::app::project_bundles::{install_times, load_project_bundles};
use hya_backend::bundle::SourceFile;
use hya_backend::bundle_tooling::project_install::{
    ProjectInstallError, install_project_bundle, plan_project_install, project_bundles,
    remove_project_bundle,
};
use hya_backend::engine::RuntimeCatalogRefresh as _;

const DENY: NamespaceInstallPolicy = NamespaceInstallPolicy::DenyConflicts;
const OVERWRITE: NamespaceInstallPolicy = NamespaceInstallPolicy::OverwriteConflicts;

fn temp_project() -> PathBuf {
    let root = crate::common::fixture_path!("hya-project-install-{pid}-{nanos}-{id}");
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn bundle_files(bundle_id: &str, namespace: &str, version: &str, prompt: &str) -> Vec<SourceFile> {
    let agent = bundle_id.replace('/', "-");
    vec![
        SourceFile::new(
            "bundle.yaml",
            format!(
                "kind: Bundle\nschema_version: 2\nidentity: {{ id: {bundle_id}, version: {version}, publisher: hya }}\nnamespace: {namespace}\nagents: [{{ id: {agent}-lead, role: main, prompt: prompts/lead.md }}]\n"
            ),
        ),
        SourceFile::new("prompts/lead.md", format!("{prompt}\n")),
    ]
}

fn project_ids(dir: &Path) -> Vec<String> {
    project_bundles(dir)
        .into_iter()
        .map(|b| b.unwrap().bundle_id().to_string())
        .collect()
}

#[test]
fn install_upgrade_conflicts_namespace_takeover_and_config_preservation() {
    let root = temp_project();
    let dir = root.join(".hya/bundles");
    let v1 = bundle_files("acme/tools", "shared", "1.0.0", "One.");

    // Plan does not create directories; install writes cleanly with no staging leftovers.
    let plan = plan_project_install(&dir, &v1, &[], DENY).unwrap();
    assert_eq!(plan.action, BundleInstallAction::Install);
    assert_eq!(plan.target, dir.join("acme__tools"));
    assert!(!dir.exists());

    assert_eq!(
        install_project_bundle(&dir, v1.clone(), &[], DENY)
            .unwrap()
            .action,
        BundleInstallAction::Install
    );
    assert_eq!(project_ids(&dir), vec!["acme/tools".to_string()]);
    assert_eq!(
        std::fs::read_dir(root.join(".hya"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>(),
        vec!["bundles".to_string()]
    );

    // User config.toml is excluded from bundle fingerprint and preserved across upgrades.
    let (before_cat, before_fp) = load_project_bundles(&dir).unwrap();
    let cfg = dir.join("acme__tools/config.toml");
    std::fs::write(&cfg, "key = \"kept\"\n").unwrap();
    std::fs::write(dir.join("acme__tools/.config.toml.lock"), "").unwrap();
    let (with_cfg, with_cfg_fp) = load_project_bundles(&dir).unwrap();
    assert_eq!(with_cfg_fp, before_fp);
    assert_eq!(with_cfg[0].digest(), before_cat[0].digest());
    assert_eq!(
        install_project_bundle(&dir, v1, &[], DENY).unwrap().action,
        BundleInstallAction::Unchanged
    );

    let mut v2 = bundle_files("acme/tools", "shared", "2.0.0", "Two.");
    v2.push(SourceFile::new("config.toml", "shipped = \"ignored\"\n"));
    assert_eq!(
        install_project_bundle(&dir, v2, &[], DENY).unwrap().action,
        BundleInstallAction::Replace {
            installed_version: "1.0.0".into(),
        }
    );
    assert_eq!(std::fs::read_to_string(&cfg).unwrap(), "key = \"kept\"\n");
    assert_eq!(
        std::fs::read_to_string(dir.join("acme__tools/prompts/lead.md")).unwrap(),
        "Two.\n"
    );

    // Downgrade and same-version content edit require overwrite.
    let v1_down = bundle_files("acme/tools", "shared", "1.0.0", "One.");
    assert!(matches!(
        plan_project_install(&dir, &v1_down, &[], DENY),
        Err(ProjectInstallError::Registry(
            BundleRegistryError::BundleDowngradeRequired { .. }
        ))
    ));
    let v2_edit = bundle_files("acme/tools", "shared", "2.0.0", "Edited.");
    assert!(matches!(
        plan_project_install(&dir, &v2_edit, &[], DENY),
        Err(ProjectInstallError::Registry(
            BundleRegistryError::BundleContentConflict { .. }
        ))
    ));
    install_project_bundle(&dir, v2_edit, &[], OVERWRITE).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.join("acme__tools/prompts/lead.md")).unwrap(),
        "Edited.\n"
    );

    // Namespace takeover displaces incumbent directory under Overwrite.
    let rival = bundle_files("acme/rival", "shared", "1.0.0", "Rival.");
    assert!(matches!(
        plan_project_install(&dir, &rival, &[], DENY),
        Err(ProjectInstallError::Registry(
            BundleRegistryError::NamespaceConflict { .. }
        ))
    ));
    let takeover = install_project_bundle(&dir, rival, &[], OVERWRITE).unwrap();
    assert_eq!(takeover.displaced.len(), 1);
    assert_eq!(takeover.displaced[0].bundle_id(), "acme/tools");
    assert_eq!(project_ids(&dir), vec!["acme/rival".to_string()]);
    assert!(!dir.join("acme__tools").exists());

    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn reserved_agent_occupied_dir_and_remove_by_id() {
    let root = temp_project();
    let dir = root.join(".hya/bundles");
    let files = bundle_files("acme/tools", "tools", "1.0.0", "Lead.");

    assert!(matches!(
        plan_project_install(&dir, &files, &["acme-tools-lead"], DENY),
        Err(ProjectInstallError::Registry(
            BundleRegistryError::BundleAgentIdReserved { .. }
        ))
    ));

    std::fs::create_dir_all(dir.join("acme__tools")).unwrap();
    std::fs::write(dir.join("acme__tools/notes.txt"), "hand written").unwrap();
    assert!(matches!(
        plan_project_install(&dir, &files, &[], OVERWRITE),
        Err(ProjectInstallError::DirectoryOccupied { .. })
    ));
    assert_eq!(
        std::fs::read_to_string(dir.join("acme__tools/notes.txt")).unwrap(),
        "hand written"
    );
    std::fs::remove_dir_all(dir.join("acme__tools")).unwrap();

    // Hand-authored custom directory is found and deleted by bundle ID.
    let custom = dir.join("my-tools");
    std::fs::create_dir_all(custom.join("prompts")).unwrap();
    for file in files {
        std::fs::write(custom.join(file.path()), file.bytes()).unwrap();
    }
    assert!(matches!(
        remove_project_bundle(&dir, "acme/missing"),
        Err(ProjectInstallError::Registry(
            BundleRegistryError::BundleNotFound { .. }
        ))
    ));
    let removed = remove_project_bundle(&dir, "acme/tools").unwrap();
    assert_eq!(removed.dir(), custom.as_path());
    assert!(!custom.exists());
    assert!(project_ids(&dir).is_empty());
    std::fs::remove_dir_all(&root).unwrap();
}

#[tokio::test]
async fn installed_project_bundle_reaches_only_its_project_scope() {
    let root = temp_project();
    let other = temp_project();
    let dir = root.join(".hya/bundles");
    install_project_bundle(
        &dir,
        bundle_files("acme/tools", "tools", "1.0.0", "Lead."),
        &[],
        DENY,
    )
    .unwrap();

    let runtime = Arc::new(hya_backend::engine::RuntimeRegistry::new(
        hya_backend::tool::ToolRegistry::default(),
        hya_backend::app::builtin_agent_catalog().unwrap(),
    ));
    let config = root.join("config.toml");
    hya_backend::app::config::set_project_trust(
        &config,
        &root,
        hya_backend::app::config::ProjectTrust::All,
    )
    .unwrap();
    let refresh = hya_backend::app::ProjectScopeRefresh::new(Arc::new(
        hya_backend::app::installed_bundle_refresh(root.join("registry.db"))
            .with_config_file(config),
    ));
    let scope = hya_backend::engine::CatalogScope::Project {
        id: hya_native_v3_wire::domain::ProjectId::new(),
        roots: vec![other.clone(), root.clone()],
    };
    refresh.refresh_if_changed(&runtime).await.unwrap();
    assert!(refresh.refresh_scope(&runtime, &scope).await.unwrap());
    assert!(
        runtime
            .bind_scoped(&scope, &root)
            .unwrap()
            .resolve_agent("acme-tools-lead")
            .is_some()
    );
    assert!(
        runtime
            .bind_turn(&root)
            .unwrap()
            .resolve_agent("acme-tools-lead")
            .is_none()
    );

    remove_project_bundle(&dir, "acme/tools").unwrap();
    assert!(
        refresh
            .refresh_scope_explicit(&runtime, &scope)
            .await
            .unwrap()
    );
    assert!(
        runtime
            .bind_scoped(&scope, &root)
            .unwrap()
            .resolve_agent("acme-tools-lead")
            .is_none()
    );
    std::fs::remove_dir_all(&root).unwrap();
    std::fs::remove_dir_all(&other).unwrap();
}

#[test]
fn a_project_bundle_keeps_its_install_time_until_it_is_removed() {
    let root = temp_project();
    let dir = root.join(".hya/bundles");
    let install = |id: &str, version: &str, policy| {
        let namespace = id.split_once('/').unwrap().1;
        let files = bundle_files(id, namespace, version, "Prompt.");
        install_project_bundle(&dir, files, &[], policy).unwrap();
    };
    let time = |id: &str| install_times(&dir).unwrap().get(id).copied();
    let later = || std::thread::sleep(std::time::Duration::from_millis(5));
    install("acme/one", "1.0.0", DENY);
    later();
    install("acme/two", "1.0.0", DENY);
    let (one, two) = (time("acme/one").unwrap(), time("acme/two").unwrap());
    assert!(one < two);
    later();
    install("acme/one", "2.0.0", DENY);
    install("acme/one", "2.0.0", DENY);
    assert_eq!(time("acme/one"), Some(one));

    remove_project_bundle(&dir, "acme/one").unwrap();
    assert_eq!((time("acme/one"), time("acme/two")), (None, Some(two)));
    install("acme/one", "2.0.0", DENY);
    assert!(time("acme/one").unwrap() > two);

    // A bundle copied by hand has no time, and an update gives it none.
    let copied = dir.join("copied");
    std::fs::create_dir_all(copied.join("prompts")).unwrap();
    for file in bundle_files("acme/copied", "copied", "1.0.0", "Prompt.") {
        std::fs::write(copied.join(file.path()), file.bytes()).unwrap();
    }
    install("acme/copied", "2.0.0", DENY);
    assert_eq!(time("acme/copied"), None);

    // The clock went back since the last install.
    let ahead = time("acme/one").unwrap() + 3_600_000;
    let recorded = std::collections::BTreeMap::from([("acme/two", two), ("acme/one", ahead)]);
    let file = dir.join(".install-times.json");
    std::fs::write(file, serde_json::to_string(&recorded).unwrap()).unwrap();
    install("acme/late", "1.0.0", DENY);
    assert_eq!(time("acme/late"), Some(ahead + 1));

    // A displaced bundle takes its time with it.
    let rival = bundle_files("acme/rival", "two", "1.0.0", "Rival.");
    install_project_bundle(&dir, rival, &[], OVERWRITE).unwrap();
    assert_eq!(time("acme/two"), None);
    assert!(time("acme/rival").is_some());
}
