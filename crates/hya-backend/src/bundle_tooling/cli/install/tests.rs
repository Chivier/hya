#![allow(clippy::unwrap_used)]

#[test]
fn install_confirmation_and_preview_formatting() {
    assert_eq!(super::format_schema_rows(&[]), "SCHEME TOOL WRITABLE\n");
    assert_eq!(
        super::format_schema_rows(&[crate::bundle::PreparedSchema {
            scheme: "db".into(),
            tool: "query".into(),
            writable: false,
        }]),
        "SCHEME TOOL WRITABLE\ndb query false\n"
    );
    let mut out = Vec::new();
    super::confirm_from(
        "Install x\n",
        "install",
        true,
        std::io::Cursor::new(""),
        &mut out,
    )
    .unwrap();
    assert!(out.is_empty());
    super::confirm_from(
        "Install x\n",
        "install",
        false,
        std::io::Cursor::new("YES\n"),
        &mut out,
    )
    .unwrap();
    assert!(String::from_utf8(out).unwrap().contains("[y/N]"));
    for input in ["n\n", ""] {
        let err = super::confirm_from(
            "Remove x\n",
            "remove",
            false,
            std::io::Cursor::new(input),
            &mut Vec::new(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("cancelled"), "{input:?}: {err}");
    }
    assert_eq!(
        super::action_label(&crate::app::bundle_registry::BundleInstallAction::Replace {
            installed_version: "1.0.0".into()
        }),
        "replace from=1.0.0"
    );
}

mod remote;
use crate::sigstore_fixture::{BUNDLE_CLAIMS, signed_fixture};

#[tokio::test]
async fn sigstore_install_binds_full_plane_to_the_exact_archive() {
    use crate::app::bundle_registry::BundleRegistry;
    use crate::bundle::TrustTier;
    use crate::bundle::{BundleCatalog, BundleSource, SourceFile};
    use clap::Parser;
    use sqlx::Connection as _;

    const CHILD: &str = "HYA_TEST_SIGSTORE_INSTALL_CHILD";
    const ID: &str = "hya/plan";
    const MANIFEST: &str = "kind: Bundle\nschema_version: 2\nidentity:\n  id: hya/plan\n  version: 1.0.0\n  publisher: hya\ntool_plane: full\n";

    // Keep the trust root and XDG overrides isolated from the other CLI tests.
    if std::env::var_os(CHILD).is_none() {
        let temp = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "bundle_tooling::cli::install::tests::sigstore_install_binds_full_plane_to_the_exact_archive",
                "--nocapture",
            ])
            .current_dir(temp.path())
            .env(CHILD, "1")
            .env_remove("HYA_HOME")
            .env("HYA_BUILTIN_BUNDLES", "bare")
            .env("XDG_DATA_HOME", temp.path())
            .env("HYA_SIGSTORE_TRUSTED_ROOT", temp.path().join("root.json"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}\n{stderr}");
        assert!(stdout.contains("test result: ok. 1 passed"), "{stdout}");
        assert!(stdout.contains("trust_tier=official"), "{stdout}");
        assert!(stdout.contains("trust_tier=local"), "{stdout}");
        return;
    }

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: crate::bundle_tooling::cli::BundleCommand,
    }

    async fn run(args: &[&str]) -> anyhow::Result<()> {
        let command = Cli::try_parse_from(args)?.command;
        crate::bundle_tooling::cli::dispatch::run(command, "sigstore-test.db".into(), &|_| {
            Box::pin(async { None })
        })
        .await
    }

    async fn assert_plane(registry: &BundleRegistry, tier: TrustTier, is_full: bool) {
        let snapshot = registry.snapshot_with_catalogs().await.unwrap();
        let [installed] = snapshot.bundles.as_slice() else {
            panic!("expected one installed bundle");
        };
        assert_eq!(installed.trust_tier, tier);
        let catalog = BundleCatalog::from_verified_catalogs(&[&installed.prepared]).unwrap();
        assert_eq!(catalog.grants_full_tool_plane(ID), is_full);
    }

    let source = |manifest: &str| {
        BundleSource::new(
            "sigstore-test",
            vec![SourceFile::new("bundle.yaml", manifest.as_bytes().to_vec())],
        )
    };
    let archive = crate::bundle_tooling::write_public_package(&source(MANIFEST)).unwrap();
    let (root, signature) = signed_fixture(&archive, BUNDLE_CLAIMS, false);
    std::fs::write("root.json", root).unwrap();
    std::fs::write("good.sigstore.json", &signature).unwrap();
    std::fs::write("bad.sigstore.json", "{}").unwrap();
    std::fs::write("test.hyabundle", &archive).unwrap();
    let registry_path = crate::app::bundle_registry_path();

    let error = run(&[
        "bundle",
        "install",
        "-y",
        "test.hyabundle",
        "--sigstore",
        "bad.sigstore.json",
    ])
    .await
    .unwrap_err();
    assert!(format!("{error:#}").contains("verify Sigstore bundle"));
    assert!(!registry_path.exists());

    let other_source = source(&format!("{MANIFEST}check:\n  command: [\"true\"]\n"));
    let other_archive = crate::bundle_tooling::write_public_package(&other_source).unwrap();
    std::fs::write("other.hyabundle", other_archive).unwrap();
    let error = run(&[
        "bundle",
        "install",
        "-y",
        "other.hyabundle",
        "--sigstore",
        "good.sigstore.json",
    ])
    .await
    .unwrap_err();
    assert!(format!("{error:#}").contains("verify Sigstore bundle"));
    assert!(!registry_path.exists());

    let error = run(&[
        "bundle",
        "install",
        "--scope",
        "project",
        "-y",
        "test.hyabundle",
        "--sigstore",
        "good.sigstore.json",
    ])
    .await
    .unwrap_err();
    assert!(error.to_string().contains("requires a user-scope"));
    assert!(!std::path::Path::new(".hya").exists());

    run(&["bundle", "install", "-y", "test.hyabundle"])
        .await
        .unwrap();
    let registry_path = registry_path.to_str().unwrap();
    let registry = BundleRegistry::connect(registry_path).await.unwrap();
    let snapshot = registry.snapshot().await.unwrap();
    let row = &snapshot.bundles[0];
    assert_eq!(row.trust_tier, TrustTier::Local);
    assert_eq!(row.archive_sha256, None);
    assert_eq!(row.sigstore_bundle_json, None);
    assert_plane(&registry, TrustTier::Local, false).await;
    let mut sql = sqlx::SqliteConnection::connect(registry_path)
        .await
        .unwrap();
    sqlx::query("UPDATE installed_bundle SET trust_tier = 'official'")
        .execute(&mut sql)
        .await
        .unwrap();
    assert_plane(&registry, TrustTier::Local, false).await;

    run(&[
        "bundle",
        "install",
        "-y",
        "test.hyabundle",
        "--sigstore",
        "good.sigstore.json",
    ])
    .await
    .unwrap();
    run(&["bundle", "info", "--scope", "user", ID])
        .await
        .unwrap();
    let snapshot = registry.snapshot().await.unwrap();
    let row = &snapshot.bundles[0];
    assert_eq!(row.trust_tier, TrustTier::Official);
    assert_eq!(row.archive_sha256, Some(row.source_digest));
    assert_eq!(
        row.sigstore_bundle_json.as_deref(),
        Some(signature.as_str())
    );
    assert_plane(&registry, TrustTier::Official, true).await;

    // A valid official proof copied alongside a different prepared payload
    // cannot grant that payload the full plane.
    let other = crate::bundle::prepare::prepare_package(other_source).unwrap();
    sqlx::query("UPDATE installed_bundle SET prepared_digest = ?, prepared_bytes = ?")
        .bind(other.digest())
        .bind(other.bytes())
        .execute(&mut sql)
        .await
        .unwrap();
    assert_plane(&registry, TrustTier::Local, false).await;
    run(&["bundle", "info", "--scope", "user", ID])
        .await
        .unwrap();
}
