use std::fs;

use clap::Parser;
use serde_json::{Value, json};

use super::preflight;
use crate::bundle_tooling::{
    admin,
    cli::{BundleCommand, dispatch::run},
};
use crate::cli_args::UpdatePreflightArgs;
use crate::registry_fixture::{bundle, release, write, write_json};
use crate::sigstore_fixture::{ADVISORY_CLAIMS, BUNDLE_CLAIMS, FixtureSigner};

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    bundle: BundleCommand,
}

async fn cli(args: &[&str]) -> anyhow::Result<()> {
    run(
        Cli::try_parse_from(std::iter::once("bundle").chain(args.iter().copied()))?.bundle,
        "update-test.db".into(),
        &|_| Box::pin(async { None }),
    )
    .await
}

async fn records() -> Vec<crate::app::bundle_registry::BundleRegistryRecord> {
    let registry = admin::existing_registry().await.unwrap().unwrap();
    registry.snapshot().await.unwrap().bundles
}

#[tokio::test]
async fn host_update_covers_every_official_bundle() {
    const CHILD: &str = "HYA_TEST_HOST_UPDATE_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let tmp = tempfile::tempdir().unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["host_update_covers_every_official_bundle", "--nocapture"])
            .current_dir(tmp.path())
            .env(CHILD, "1")
            .env("HYA_HOME", tmp.path().join("home"))
            .env("HYA_BUILTIN_BUNDLES", "bare")
            .env("HYA_SIGSTORE_TRUSTED_ROOT", tmp.path().join("root.json"))
            .env("RUST_MIN_STACK", "8388608")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }
    let cwd = std::env::current_dir().unwrap();
    let root = cwd.join("registry");
    let signer = FixtureSigner::new();
    write(&cwd.join("root.json"), signer.root());
    write_json(
        &root.join(".well-known/hya-registry-v2.json"),
        &json!({
            "protocol_version": 2, "name": "fixture", "index_url": "v2/index.json",
            "bundle_url_template": "v2/bundles/{publisher}/{name}.json",
            "advisories_url": "v2/advisories.json",
        }),
    );
    let feed = serde_json::to_vec(
        &json!({"schema_version": 1, "generated_at": "2026-01-01T00:00:00Z", "advisories": []}),
    )
    .unwrap();
    write(&root.join("v2/advisories.json"), &feed);
    write(
        &root.join("v2/advisories.json.sigstore.json"),
        signer.sign_fixture(&feed, ADVISORY_CLAIMS, false),
    );
    let signed = |name: &str, version: &str, requires: &[&str]| {
        let mut rel = release(&root, name, version, requires, false);
        let art = &mut rel["artifacts"][0];
        let bytes = fs::read(root.join(art["download_url"].as_str().unwrap())).unwrap();
        let proof = format!("v2/artifacts/{name}-{version}.sigstore.json");
        write(
            &root.join(&proof),
            signer.sign_fixture(&bytes, BUNDLE_CLAIMS, false),
        );
        art["sigstore_bundle_url"] = json!(proof);
        rel
    };
    let official = ["enabled", "disabled", "unsigned", "unmet", "pinned"];
    let mut first = std::collections::BTreeMap::new();
    for name in official {
        let rel = signed(name, "1.0.0", &[]);
        bundle(&root, name, std::slice::from_ref(&rel), "official");
        first.insert(name, rel);
    }
    let other = release(&root, "other", "1.0.0", &[], false);
    bundle(&root, "other", std::slice::from_ref(&other), "local");
    let url = reqwest::Url::from_directory_path(&root).unwrap();
    for name in official.into_iter().chain(["other"]) {
        let id = format!("acme/{name}");
        cli(&["install", &id, "--registry", url.as_str(), "-y"])
            .await
            .unwrap();
    }
    cli(&["disable", "acme/disabled"]).await.unwrap();

    // The second release of one official bundle introduces a prerequisite.
    bundle(&root, "new", &[signed("new", "1.0.0", &[])], "official");
    for (name, rel) in [
        ("enabled", signed("enabled", "2.0.0", &["acme/new"])),
        ("disabled", signed("disabled", "2.0.0", &[])),
        ("unsigned", release(&root, "unsigned", "2.0.0", &[], false)),
        ("unmet", signed("unmet", "2.0.0", &["acme/missing"])),
        ("pinned", signed("pinned", "2.0.0", &["acme/enabled@1.0.0"])),
    ] {
        bundle(&root, name, &[first[name].clone(), rel], "official");
    }
    let next = release(&root, "other", "2.0.0", &[], false);
    bundle(&root, "other", &[other, next], "local");

    // This version does not load `hya/workflow`, which an earlier one installed.
    let retired = cwd.join("retired");
    write(
        &retired.join("bundle.yaml"),
        "kind: Bundle\nschema_version: 2\nidentity: { id: hya/workflow, version: 0.2.8, publisher: hya }\nassets: [{ id: note, path: note.txt }]\n",
    );
    write(&retired.join("note.txt"), "note");
    cli(&["pack", "retired", "retired.hyabundle"])
        .await
        .unwrap();
    cli(&["install", "-y", "retired.hyabundle"]).await.unwrap();
    let refused = cli(&["enable", "hya/workflow"]).await.unwrap_err();
    assert!(refused.to_string().contains("retired"), "{refused:#}");

    let plan = cwd.join("plan.json");
    let update = async |mode: &str, registry: &str| {
        for args in [
            UpdatePreflightArgs {
                plan: Some(plan.clone()),
                staging_dir: Some(cwd.join("staged")),
                registry: Some(registry.to_owned()),
                ..Default::default()
            },
            UpdatePreflightArgs {
                commit: Some(plan.clone()),
                ..Default::default()
            },
        ] {
            preflight(&args, Some(mode)).await.unwrap();
        }
        let plan: Value = serde_json::from_slice(&fs::read(&plan).unwrap()).unwrap();
        plan["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                let text = |key: &str| s[key].as_str().unwrap().to_owned();
                (text("bundle_id"), text("reason"))
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let versions = async || {
        records()
            .await
            .into_iter()
            .map(|r| {
                (
                    r.bundle_id
                        .rsplit('/')
                        .next()
                        .unwrap_or_default()
                        .to_owned(),
                    r.version,
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let expected = |other: &str| {
        [
            ("disabled", "2.0.0"),
            ("enabled", "2.0.0"),
            ("new", "1.0.0"),
            ("other", other),
            ("pinned", "1.0.0"),
            ("unmet", "1.0.0"),
            ("unsigned", "1.0.0"),
            ("workflow", "0.2.8"),
        ]
        .map(|(name, version)| (name.to_owned(), version.to_owned()))
        .into()
    };

    let skipped = update("profile", url.as_str()).await;
    assert_eq!(versions().await, expected("1.0.0"));
    for (id, reason) in [
        ("acme/unsigned", "requires a Sigstore bundle"),
        ("acme/unmet", "acme/missing"),
        ("acme/pinned", "requires acme/enabled@1.0.0"),
        ("hya/workflow", "hya bundle remove hya/workflow"),
    ] {
        assert!(skipped[id].contains(reason), "{skipped:?}");
    }
    assert_eq!(skipped.len(), 4, "{skipped:?}");
    let reg = admin::open_registry().await.unwrap();
    assert_eq!(
        reg.disabled_bundle_ids("default").await.unwrap(),
        std::collections::BTreeSet::from(["acme/disabled".to_owned()])
    );

    assert_eq!(update("all", url.as_str()).await.len(), 4);
    assert_eq!(versions().await, expected("2.0.0"));

    // An unreachable registry leaves the bundles alone and does not fail the host update.
    assert_eq!(update("profile", "http://127.0.0.1:1/").await.len(), 7);
    assert_eq!(versions().await, expected("2.0.0"));
}
