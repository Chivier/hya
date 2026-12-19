use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use crate::bundle::TrustTier;
use crate::bundle::{BundleSource, SourceFile};
use axum::{
    Router,
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use clap::Parser;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::Connection as _;

use crate::bundle_tooling::{
    admin,
    cli::{BundleCommand, FindBackend, RunningBackend, dispatch::run},
    registry::ArtifactTarget,
};

use crate::sigstore_fixture::{ADVISORY_CLAIMS, BUNDLE_CLAIMS, signed_fixture};

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    bundle: BundleCommand,
}

async fn cli(args: &[&str]) -> anyhow::Result<()> {
    cli_with_backend(args, &|_| Box::pin(async { None })).await
}

async fn cli_with_backend(args: &[&str], backend: &FindBackend) -> anyhow::Result<()> {
    run(
        Cli::try_parse_from(std::iter::once("bundle").chain(args.iter().copied()))?.bundle,
        "remote-test.db".into(),
        backend,
    )
    .await
}

fn write(path: &Path, bytes: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn write_json(path: &Path, json: &Value) {
    write(path, serde_json::to_vec(json).unwrap());
}

fn release(root: &Path, name: &str, version: &str, requires: &[&str], native: bool) -> Value {
    let mut manifest = format!(
        "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/{name}, publisher: acme, version: {version} }}\n"
    );
    if !requires.is_empty() {
        let ids: Vec<_> = requires
            .iter()
            .map(|spec| spec.split_once('@').map_or(*spec, |(id, _)| id))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        manifest.push_str(&format!("requires: {}\n", json!(ids)));
    }
    let mut files = Vec::new();
    let runtime = if native {
        manifest.push_str("runtime: { kind: native, abi_version: 3, library: libfixture.so }\n");
        files.push(SourceFile::new(
            "libfixture.so",
            crate::package_fixture::native_library_fixture(crate::version::TARGET),
        ));
        "native"
    } else {
        "static"
    };
    files.push(SourceFile::new("bundle.yaml", manifest.into_bytes()));
    let mut artifact = write_artifact(root, name, version, files);
    if native {
        let target = ArtifactTarget::current().unwrap();
        artifact["target"] = json!(target.target);
        artifact["abi_major"] = json!(3);
    }
    json!({
        "version": version, "published_at": "2026-01-01T00:00:00Z", "requires": requires,
        "runtime_kind": runtime, "artifacts": [artifact]
    })
}

fn write_artifact(root: &Path, name: &str, version: &str, files: Vec<SourceFile>) -> Value {
    let bytes =
        crate::bundle_tooling::write_public_package(&BundleSource::new(name, files)).unwrap();
    let filename = format!("{name}-{version}.hyabundle");
    let path = format!("v2/artifacts/{filename}");
    write(&root.join(&path), &bytes);
    json!({
        "target": "any", "filename": filename, "download_url": path,
        "sha256": hex::encode(Sha256::digest(&bytes)), "size_bytes": bytes.len()
    })
}

fn bundle(root: &Path, name: &str, versions: &[Value], tier: &str) {
    write_json(
        &root.join(format!("v2/bundles/acme/{name}.json")),
        &json!({
            "schema_version": 2, "id": format!("acme/{name}"), "publisher": "acme",
            "versions": versions, "trust_tier": tier,
        }),
    );
}

fn index_entry(name: &str, version: &str) -> Value {
    json!({
        "id": format!("acme/{name}"), "publisher": "acme", "name": name, "summary": "",
        "runtime_kind": "static", "has_tui": false, "trust_tier": "local", "capabilities": [],
        "latest_version": version, "tags": [], "supported_targets": ["any"],
        "supports_source_build": false,
    })
}

async fn records() -> Vec<crate::app::bundle_registry::BundleRegistryRecord> {
    admin::existing_registry()
        .await
        .unwrap()
        .unwrap()
        .snapshot()
        .await
        .unwrap()
        .bundles
}

async fn serve_file(
    root: PathBuf,
    conditional: Arc<AtomicUsize>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let path = uri.path().trim_start_matches('/');
    let index = path == "v2/index.json";
    if index
        && headers
            .get(header::IF_NONE_MATCH)
            .is_some_and(|etag| etag == "\"fixture\"")
    {
        conditional.fetch_add(1, Ordering::Relaxed);
        return StatusCode::NOT_MODIFIED.into_response();
    }
    match fs::read(root.join(path)) {
        Ok(bytes) if index => ([(header::ETAG, "\"fixture\"")], bytes).into_response(),
        Ok(bytes) => bytes.into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

#[cfg(unix)]
async fn check_native_v3(root: &Path, target: &ArtifactTarget) {
    let v3 = crate::bundle_tooling::write_public_package(&BundleSource::new("v3-demo", vec![
        SourceFile::new(
            "bundle.yaml",
            "kind: Bundle\nschema_version: 2\nidentity: { id: acme/v3-demo, version: 1.0.0, publisher: acme }\nruntime: { kind: native, abi_version: 3, library: libfixture.so, encoding: protobuf, required_interfaces: [{ interface_id: 1, min_revision: 2 }] }\n",
        ),
        SourceFile::new("libfixture.so", crate::package_fixture::native_library_fixture(&target.target)),
    ])).unwrap();
    let path = "v2/artifacts/v3-demo-abi3.hyabundle";
    // Deliberately leave the v3 artifact absent: its requirements must reject it
    // during resolution, even when no compatible fallback exists.
    let mut dual = json!({
        "version": "1.0.0", "runtime_kind": "native", "published_at": "", "requires": [],
        "artifacts": [{
            "target": target.target, "abi_major": 3, "filename": "v3-demo-abi3.hyabundle",
            "download_url": path, "sha256": hex::encode(Sha256::digest(&v3)), "size_bytes": v3.len(),
            "encoding": "protobuf", "required_interfaces": [{ "interface_id": 1, "min_revision": 2 }],
            "future_artifact_field": true
        }]
    });
    let discovery_path = root.join(".well-known/hya-registry-v2.json");
    let discovery = json!({
        "protocol_version": 2, "name": "test", "index_url": "v2/index.json",
        "bundle_url_template": "v2/bundles/{publisher}/{name}.json",
        "profile_url_template": "v2/profiles/{name}.json",
        "future_discovery_field": true,
    });
    write_json(&discovery_path, &discovery);
    let publish = |version: &serde_json::Value| {
        let manifest = json!({
            "schema_version": 2, "id": "acme/v3-demo", "publisher": "acme",
            "trust_tier": "local", "versions": [version], "future_manifest_field": true
        });
        write(
            &root.join("v2/bundles/acme/v3-demo.json"),
            serde_json::to_vec(&manifest).unwrap(),
        );
    };
    publish(&dual);
    let rejected = cli(&["install", "acme/v3-demo", "-y"]).await.unwrap_err();
    assert!(
        rejected.to_string().contains("SessionStore revision 2"),
        "{rejected}"
    );
    assert!(
        !records()
            .await
            .iter()
            .any(|row| row.bundle_id == "acme/v3-demo")
    );
    let compatible = crate::bundle_tooling::write_public_package(&BundleSource::new("v3-demo", vec![
        SourceFile::new(
            "bundle.yaml",
            "kind: Bundle\nschema_version: 2\nidentity: { id: acme/v3-demo, version: 1.0.0, publisher: acme }\nruntime: { kind: native, abi_version: 3, library: libfixture.so, encoding: protobuf, required_interfaces: [{ interface_id: 1, min_revision: 1 }] }\n",
        ),
        SourceFile::new("libfixture.so", crate::package_fixture::native_library_fixture(&target.target)),
    ])).unwrap();
    let sha = hex::encode(Sha256::digest(&compatible));
    write(&root.join(path), &compatible);
    dual["artifacts"][0]["sha256"] = json!(sha);
    dual["artifacts"][0]["size_bytes"] = json!(compatible.len());
    dual["artifacts"][0]["required_interfaces"][0]["min_revision"] = json!(1);
    publish(&dual);
    cli(&["install", "acme/v3-demo", "-y"]).await.unwrap();
    assert!(
        records()
            .await
            .iter()
            .any(|row| row.bundle_id == "acme/v3-demo" && hex::encode(row.source_digest) == sha)
    );
    let saved_index = fs::read(root.join("v2/index.json")).ok();
    write_json(
        &root.join("v2/index.json"),
        &json!({
            "schema_version": 2, "generated_at": "", "profiles": ["native"],
            "bundles": [index_entry("v3-demo", "1.0.0")], "future_index_field": true
        }),
    );
    write_json(
        &root.join("v2/profiles/native.json"),
        &json!({
            "schema_version": 2, "name": "native", "version": "1.0.0",
            "description": "test v3 profile", "bundles": ["acme/v3-demo"], "future_profile_field": true
        }),
    );
    let dir = tempfile::tempdir().unwrap();
    let mirror = dir.path().join("mirror");
    cli(&[
        "mirror",
        "--profile",
        "native",
        "--target",
        &target.target,
        "--out",
        mirror.to_str().unwrap(),
    ])
    .await
    .unwrap();
    assert!(mirror.join(".well-known/hya-registry-v2.json").is_file());
    let mirror_url = reqwest::Url::from_directory_path(&mirror).unwrap();
    let client = crate::bundle_tooling::registry::RegistryClient::new(
        crate::bundle_tooling::registry::RegistryEntry {
            name: "mirror".into(),
            url: mirror_url.into(),
        },
    )
    .unwrap();
    let manifest = client.bundle("acme/v3-demo").await.unwrap().unwrap();
    assert_eq!(manifest.versions[0].artifacts[0].abi_major, Some(3));
    assert_eq!(manifest.versions[0].artifacts[0].sha256, sha);
    if let Some(saved) = saved_index {
        write(&root.join("v2/index.json"), saved);
    }
    std::fs::remove_file(discovery_path).unwrap();
}

async fn check_empty_registry_plan(cwd: &Path) {
    let root = cwd.join("conflicting-registry");
    let marker = cwd.join("check-ran.marker");
    for (name, requires) in [("first", Vec::new()), ("second", vec!["acme/first"])] {
        let manifest = format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/{name}, publisher: acme, version: 1.0.0 }}\nnamespace: shared\nrequires: {}\ncheck:\n  command: [sh, -c, \"touch '{}'\"]\n",
            json!(requires),
            marker.display()
        );
        let artifact = write_artifact(
            &root,
            name,
            "1.0.0",
            vec![SourceFile::new("bundle.yaml", manifest)],
        );
        let release = json!({
            "version": "1.0.0", "published_at": "", "requires": requires,
            "runtime_kind": "static", "artifacts": [artifact]
        });
        bundle(&root, name, &[release], "local");
    }

    let url = reqwest::Url::from_directory_path(&root).unwrap();
    let args = ["install", "acme/second", "--registry", url.as_str()];
    for yes in [true, false] {
        let mut args = args.to_vec();
        if yes {
            args.push("-y");
        }
        let error = cli(&args).await.unwrap_err();
        assert!(
            error.to_string().contains("NAMESPACE_CONFLICT: shared"),
            "{error:#}"
        );
        assert!(!marker.exists(), "a refused batch executed a self-check");
        assert!(!crate::app::bundle_registry_path().exists());
    }
}

#[cfg(unix)]
async fn check_skipped_namespace_owner(cwd: &Path, standalone: &Value) {
    let root = cwd.join("takeover-registry");
    // Advertise the installed bundle without serving its archive, so it must fast-skip.
    bundle(
        &root,
        "standalone",
        std::slice::from_ref(standalone),
        "local",
    );
    let target = ArtifactTarget::current().unwrap();
    let mut artifact = write_artifact(
        &root,
        "takeover",
        "1.0.0",
        vec![
            SourceFile::new(
                "bundle.yaml",
                "kind: Bundle\nschema_version: 2\nidentity: { id: acme/takeover, publisher: acme, version: 1.0.0 }\nnamespace: standalone\nruntime: { kind: native, abi_version: 3, library: libfixture.so }\n",
            ),
            SourceFile::new(
                "libfixture.so",
                crate::package_fixture::native_library_fixture(&target.target),
            ),
        ],
    );
    artifact["target"] = json!(target.target);
    artifact["abi_major"] = json!(3);
    bundle(
        &root,
        "takeover",
        &[json!({
            "version": "1.0.0", "published_at": "", "requires": [],
            "runtime_kind": "native", "artifacts": [artifact]
        })],
        "local",
    );
    write_json(
        &root.join("v2/profiles/takeover.json"),
        &json!({
            "schema_version": 2, "name": "takeover", "version": "1.0.0",
            "description": "test skipped namespace owner", "bundles": ["acme/standalone", "acme/takeover"]
        }),
    );

    let reg = admin::existing_registry().await.unwrap().unwrap();
    let before = reg.snapshot().await.unwrap();
    let url = reqwest::Url::from_directory_path(&root).unwrap();
    let error = cli(&[
        "install",
        "--profile",
        "takeover",
        "--registry",
        url.as_str(),
        "--overwrite",
        "-y",
    ])
    .await
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("bundle acme/takeover would displace requested bundle acme/standalone"),
        "{error:#}"
    );
    assert!(reg.snapshot().await.unwrap() == before);
    assert!(
        !reg.native_cache_dir().exists()
            || fs::read_dir(reg.native_cache_dir())
                .unwrap()
                .next()
                .is_none(),
        "a refused batch published a native library"
    );
}

async fn check_project_failed_batch(root: &Path, project: &Path, url: &str) {
    use crate::bundle_tooling::project_install::find_project_bundle;

    let first = release(root, "project-prefix", "1.0.0", &[], false);
    bundle(root, "project-prefix", &[first], "local");
    let artifact = write_artifact(
        root,
        "project-fail",
        "1.0.0",
        vec![SourceFile::new(
            "bundle.yaml",
            "kind: Bundle\nschema_version: 2\nidentity: { id: acme/project-fail, publisher: acme, version: 1.0.0 }\nrequires: [acme/project-prefix]\ncheck:\n  command: [sh, -c, 'exit 7']\n",
        )],
    );
    bundle(
        root,
        "project-fail",
        &[json!({
            "version": "1.0.0", "published_at": "", "requires": ["acme/project-prefix"],
            "runtime_kind": "static", "artifacts": [artifact]
        })],
        "local",
    );
    let backend_url = url.to_owned();
    let backend: &FindBackend = &move |_| {
        let url = backend_url.clone();
        Box::pin(async move { Some(RunningBackend { url, pid: 1 }) })
    };
    let error = cli_with_backend(
        &["install", "acme/project-fail", "--scope", "project", "-y"],
        backend,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("exit status: 7"), "{error:#}");
    assert!(find_project_bundle(project, "acme/project-prefix").is_err());
    assert!(find_project_bundle(project, "acme/project-fail").is_err());
}

async fn check_retirement(root: &Path, url: &str) {
    let reg = admin::open_registry().await.unwrap();
    let generation = reg.generation().await.unwrap();
    // A missing entry alone isn't enough: the signed manifest is still available.
    cli(&["registry", "add", "official", url]).await.unwrap();
    cli(&["update", "--all", "--retired-only"]).await.unwrap();
    assert_eq!(reg.generation().await.unwrap(), generation);
    let manifest = root.join("v2/bundles/acme/signed.json");
    let original = fs::read(&manifest).unwrap();
    write(&manifest, "invalid");
    cli(&["update", "--all", "--retired-only"]).await.unwrap();
    assert_eq!(reg.generation().await.unwrap(), generation);
    fs::remove_file(&manifest).unwrap();
    cli(&["update", "--all", "--retired-only", "--registry", "test"])
        .await
        .unwrap();
    assert_eq!(reg.generation().await.unwrap(), generation);
    cli(&["update", "acme/signed", "-y"]).await.unwrap();
    assert_eq!(
        reg.disabled_bundle_ids("default").await.unwrap(),
        std::collections::BTreeSet::from(["acme/signed".to_owned()])
    );
    cli(&["enable", "acme/signed"]).await.unwrap();
    let enabled = reg.generation().await.unwrap();
    cli(&["update", "--all", "--retired-only"]).await.unwrap();
    assert_eq!(reg.generation().await.unwrap(), enabled);
    assert!(reg.disabled_bundle_ids("default").await.unwrap().is_empty());
    write(&manifest, &original);
    cli(&["update", "--all", "--retired-only"]).await.unwrap();
    fs::remove_file(&manifest).unwrap();
    cli(&["upgrade", "acme/signed", "-y"]).await.unwrap();
    assert!(
        reg.disabled_bundle_ids("default")
            .await
            .unwrap()
            .contains("acme/signed")
    );
    cli(&["enable", "acme/signed"]).await.unwrap();
    write(&manifest, original);
    cli(&["registry", "remove", "official"]).await.unwrap();
}

#[tokio::test]
async fn remote_registry_cli_lifecycle() {
    const CHILD: &str = "HYA_TEST_REMOTE_REGISTRY_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let temp = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "bundle_tooling::cli::install_command_tests::remote::remote_registry_cli_lifecycle",
                "--nocapture",
            ])
            .current_dir(temp.path())
            .env(CHILD, "1")
            .env("RUST_MIN_STACK", "8388608")
            .env("HYA_BUILTIN_BUNDLES", "bare")
            .env("XDG_CONFIG_HOME", temp.path().join("config"))
            .env_remove("HYA_HOME")
            .env("XDG_DATA_HOME", temp.path().join("data"))
            .env("XDG_CACHE_HOME", temp.path().join("cache"))
            .env("HYA_SIGSTORE_TRUSTED_ROOT", temp.path().join("root.json"))
            .env_remove("HYA_REGISTRY_URL")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}\n{stderr}");
        assert_eq!(
            stderr.matches("acme/signed bundle is retired").count(),
            2,
            "{stderr}"
        );
        assert!(stderr.contains("hya bundle enable acme/signed"));
        assert!(stderr.contains("hya bundle remove acme/signed"));
        assert!(!stderr.contains("Do you want to remove"));
        assert!(
            stdout.contains("acme/top 1.0.0 static local yes test"),
            "{stdout}"
        );
        assert!(stdout.contains("trust_tier=official"), "{stdout}");
        let installed: Vec<_> = stdout
            .lines()
            .filter(|line| line.starts_with("installed acme/"))
            .take(3)
            .collect();
        assert!(installed[0].starts_with("installed acme/leaf"), "{stdout}");
        assert!(
            installed[1].starts_with("installed acme/middle"),
            "{stdout}"
        );
        assert!(installed[2].starts_with("installed acme/top"), "{stdout}");
        return;
    }

    let cwd = std::env::current_dir().unwrap();
    check_empty_registry_plan(&cwd).await;
    let root = cwd.join("registry");
    let leaf = release(&root, "leaf", "1.0.0", &[], false);
    let middle = release(&root, "middle", "1.0.0", &["acme/leaf"], false);
    let top = release(
        &root,
        "top",
        "1.0.0",
        &["acme/middle", "acme/leaf@1.0.0"],
        false,
    );
    bundle(&root, "leaf", std::slice::from_ref(&leaf), "local");
    bundle(&root, "middle", &[middle], "local");
    bundle(&root, "top", &[top], "local");
    write_json(
        &root.join("v2/index.json"),
        &json!({
            "schema_version": 2, "generated_at": "", "profiles": ["default"],
            "bundles": (["leaf", "middle", "top"].map(|name| index_entry(name, "1.0.0")))
        }),
    );
    write_json(
        &root.join("v2/profiles/default.json"),
        &json!({
            "schema_version": 2, "name": "default", "version": "1.0.0",
            "description": "test profile", "bundles": ["acme/top", "acme/leaf"]
        }),
    );

    let conditional = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let refreshes = Arc::new(AtomicUsize::new(0));
    let project_refreshes = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route(
            "/v2/bundles:refresh",
            axum::routing::post({
                let refreshes = refreshes.clone();
                let project_refreshes = project_refreshes.clone();
                let cwd = cwd.clone();
                move |axum::Json(request): axum::Json<Value>| async move {
                    if request["directory"] == json!(cwd) {
                        project_refreshes.fetch_add(1, Ordering::Relaxed);
                        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                    }
                    let attempt = refreshes.fetch_add(1, Ordering::Relaxed);
                    if attempt == 0 {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    let installed = admin::existing_registry()
                        .await
                        .unwrap()
                        .unwrap()
                        .installed_summaries()
                        .await
                        .unwrap()
                        .1;
                    let bundles: Vec<_> = installed
                        .values()
                        .filter(|row| attempt == 1 || row.bundle_id != "acme/signed")
                        .map(|row| json!({ "id": row.bundle_id, "preparedDigest": row.bundle.digest() }))
                        .collect();
                    axum::Json(json!({ "scope": "global", "bundles": bundles })).into_response()
                }
            }),
        )
        .fallback({
            let root = root.clone();
            let conditional = conditional.clone();
            move |uri, headers| serve_file(root.clone(), conditional.clone(), uri, headers)
        });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    assert!(
        cli(&["registry", "add", "bad", "http://example.com"])
            .await
            .is_err()
    );
    cli(&["search", "--remote", "--registry", &url, ""])
        .await
        .unwrap();
    assert!(
        cli(&["search", "--remote", "--registry", "http://example.com", ""])
            .await
            .unwrap_err()
            .to_string()
            .contains("registry URL must use HTTPS")
    );
    cli(&["install", "--profile", "default", "--registry", &url, "-y"])
        .await
        .unwrap();
    cli(&["registry", "remove", "official"]).await.unwrap();
    cli(&["registry", "add", "test", &url]).await.unwrap();
    cli(&["registry", "list", "--json"]).await.unwrap();
    cli(&["registry", "refresh", "test"]).await.unwrap();
    cli(&["search", "", "--remote"]).await.unwrap();
    assert_eq!(conditional.load(Ordering::Relaxed), 1);
    cli(&["info", "acme/top", "--registry", "test"])
        .await
        .unwrap();
    cli(&["search", "top", "--remote", "--installed"])
        .await
        .unwrap();
    assert_eq!(records().await.len(), 3);

    let standalone = release(&root, "standalone", "1.0.0", &[], false);
    let standalone_next = release(&root, "standalone", "2.0.0", &[], false);
    bundle(
        &root,
        "standalone",
        &[standalone.clone(), standalone_next],
        "local",
    );
    cli(&["install", "acme/standalone@1.0.0", "-y"])
        .await
        .unwrap();
    #[cfg(unix)]
    Box::pin(check_skipped_namespace_owner(&cwd, &standalone)).await;
    cli(&["upgrade", "--all", "-y"]).await.unwrap();
    assert!(
        records()
            .await
            .iter()
            .any(|r| r.bundle_id == "acme/standalone" && r.version == "2.0.0")
    );

    let secondary = cwd.join("secondary");
    let fresh = release(&root, "federated-fresh", "1.0.0", &[], false);
    bundle(&root, "federated-fresh", &[fresh], "local");
    let federated = release(
        &secondary,
        "federated",
        "1.0.0",
        &["acme/leaf", "acme/federated-fresh"],
        false,
    );
    bundle(&secondary, "federated", &[federated], "local");
    let secondary_url = reqwest::Url::from_directory_path(&secondary).unwrap();
    cli(&["registry", "add", "secondary", secondary_url.as_str()])
        .await
        .unwrap();
    cli(&["install", "acme/federated", "--scope", "project", "-y"])
        .await
        .unwrap();
    let project = cwd.join(".hya/bundles");
    assert!(
        crate::bundle_tooling::project_install::find_project_bundle(&project, "acme/federated")
            .is_ok()
    );
    assert!(
        crate::bundle_tooling::project_install::find_project_bundle(&project, "acme/leaf").is_err()
    );
    assert!(
        crate::bundle_tooling::project_install::find_project_bundle(
            &project,
            "acme/federated-fresh"
        )
        .is_ok()
    );
    cli(&["registry", "remove", "secondary"]).await.unwrap();
    Box::pin(check_project_failed_batch(&root, &project, &url)).await;
    assert_eq!(project_refreshes.load(Ordering::Relaxed), 0);

    let target = ArtifactTarget::current().unwrap();
    #[cfg(unix)]
    Box::pin(check_native_v3(&root, &ArtifactTarget::current().unwrap())).await;

    let mut cyclic = release(&root, "cyclic", "1.0.0", &[], false);
    cyclic["requires"] = json!(["acme/cyclic"]);
    bundle(&root, "cyclic", &[cyclic.clone()], "local");
    assert!(
        cli(&["install", "acme/cyclic", "-y"])
            .await
            .unwrap_err()
            .to_string()
            .contains("cyclic registry dependency")
    );
    cyclic["requires"] = json!([]);
    cyclic["artifacts"][0]["sha256"] = json!("0".repeat(64));
    bundle(&root, "cyclic", &[cyclic], "local");
    assert!(
        cli(&["install", "acme/cyclic", "-y"])
            .await
            .unwrap_err()
            .to_string()
            .contains("SHA-256 mismatch")
    );

    cli(&["registry", "add", "official", &url]).await.unwrap();
    let strict_install = ["install", "acme/leaf", "--registry", "official", "-y"];
    assert!(
        cli(&strict_install)
            .await
            .unwrap_err()
            .to_string()
            .contains("advisories_url")
    );
    write_json(
        &root.join(".well-known/hya-registry-v2.json"),
        &json!({
            "protocol_version": 2, "name": "official", "index_url": "v2/index.json",
            "bundle_url_template": "v2/bundles/{publisher}/{name}.json",
            "profile_url_template": "v2/profiles/{name}.json",
            "advisories_url": "v2/advisories.json",
        }),
    );
    assert!(
        cli(&strict_install)
            .await
            .unwrap_err()
            .to_string()
            .contains("advisories are missing")
    );
    cli(&["registry", "remove", "official"]).await.unwrap();

    let mut signed = release(&root, "signed", "1.0.0", &["acme/leaf"], false);
    let artifact = &mut signed["artifacts"][0];
    let archive = fs::read(root.join(artifact["download_url"].as_str().unwrap())).unwrap();
    let (artifact_root, artifact_proof) = signed_fixture(&archive, BUNDLE_CLAIMS, false);
    artifact["sigstore_bundle_url"] = json!("v2/artifacts/signed.sigstore.json");
    let signature = root.join("v2/artifacts/signed.sigstore.json");
    write(&signature, "{}");
    bundle(&root, "signed", std::slice::from_ref(&signed), "official");
    let advisories = serde_json::to_vec(&json!({
        "schema_version": 1, "generated_at": "2025-01-01T00:00:02Z",
        "advisories": [{
            "bundle_id": "acme/standalone", "version": "1.0.0",
            "sha256": standalone["artifacts"][0]["sha256"],
            "severity": "high", "reason": "fixture yank",
        }]
    }))
    .unwrap();
    let (trust_root, proof) = signed_fixture(&advisories, ADVISORY_CLAIMS, false);
    let mut roots: Value = serde_json::from_str(&artifact_root).unwrap();
    let advisory_root: Value = serde_json::from_str(&trust_root).unwrap();
    for key in ["tlogs", "ctlogs", "certificateAuthorities"] {
        roots[key]
            .as_array_mut()
            .unwrap()
            .extend(advisory_root[key].as_array().unwrap().iter().cloned());
    }
    write_json(&cwd.join("root.json"), &roots);
    write(&root.join("v2/advisories.json"), advisories);
    write(&root.join("v2/advisories.json.sigstore.json"), proof);
    assert!(cli(&["install", "acme/signed", "-y"]).await.is_err());
    write(&signature, artifact_proof);
    let reg = admin::open_registry().await.unwrap();
    let sha = signed["artifacts"][0]["sha256"].as_str().unwrap();
    let archive_path = reg
        .archive_cache_dir()
        .unwrap()
        .join(format!("{sha}.hyabundle"));
    let mut db = sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new().filename(crate::app::bundle_registry_path()),
    )
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER refuse_signed BEFORE INSERT ON installed_bundle
         WHEN NEW.bundle_id = 'acme/signed' BEGIN SELECT RAISE(ABORT, 'test write failure'); END",
    )
    .execute(&mut db)
    .await
    .unwrap();
    let signed_install = ["install", "acme/signed", "-y"];
    let error = cli(&signed_install).await.unwrap_err();
    assert!(
        error.to_string().contains("test write failure"),
        "{error:#}"
    );
    assert_eq!(
        fs::read_dir(archive_path.parent().unwrap())
            .unwrap()
            .count(),
        0
    );
    sqlx::query("DROP TRIGGER refuse_signed")
        .execute(&mut db)
        .await
        .unwrap();
    db.close().await.unwrap();

    let backend_url = url.clone();
    let backend: &FindBackend = &move |_| {
        let url = backend_url.clone();
        Box::pin(async move { Some(RunningBackend { url, pid: 1 }) })
    };
    let error = cli_with_backend(&signed_install, backend)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("503 Service Unavailable"),
        "{error:#}"
    );
    let generation = reg.snapshot().await.unwrap().generation;
    cli_with_backend(&signed_install, backend).await.unwrap();
    assert_eq!(refreshes.load(Ordering::Relaxed), 2);
    assert_eq!(reg.snapshot().await.unwrap().generation, generation);

    Box::pin(check_retirement(&root, &url)).await;

    let marker = cwd.join("unsigned-takeover.marker");
    let artifact = write_artifact(
        &root,
        "unsigned-takeover",
        "1.0.0",
        vec![SourceFile::new(
            "bundle.yaml",
            format!(
                "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/unsigned-takeover, publisher: acme, version: 1.0.0 }}\nnamespace: signed\ncheck:\n  command: [sh, -c, \"touch '{}'\"]\n",
                marker.display()
            ),
        )],
    );
    bundle(
        &root,
        "unsigned-takeover",
        &[json!({
            "version": "1.0.0", "published_at": "", "requires": [],
            "runtime_kind": "static", "artifacts": [artifact]
        })],
        "local",
    );
    let error = cli(&["install", "acme/unsigned-takeover", "--overwrite", "-y"])
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("replacing official bundle acme/signed requires official provenance"),
        "{error:#}"
    );
    assert!(
        !marker.exists(),
        "a refused takeover executed its self-check"
    );

    let mixed = release(&root, "mixed", "1.0.0", &["acme/signed"], false);
    bundle(&root, "mixed", &[mixed], "local");
    cli_with_backend(&["install", "acme/mixed", "-y"], backend)
        .await
        .unwrap();
    assert_eq!(refreshes.load(Ordering::Relaxed), 3);
    assert!(records().await.iter().any(|r| r.bundle_id == "acme/mixed"));

    bundle(&root, "leaf", std::slice::from_ref(&leaf), "verified");
    cli(&["registry", "add", "official", &url]).await.unwrap();
    assert!(
        cli(&strict_install)
            .await
            .unwrap_err()
            .to_string()
            .contains("official artifact acme/leaf requires a Sigstore bundle")
    );
    cli(&["registry", "remove", "official"]).await.unwrap();
    let error = cli(&["install", "acme/signed", "--require-official", "-y"])
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("official artifact acme/leaf requires a Sigstore bundle"),
        "{error:#}"
    );

    // A publisher's signed archive prerequisites cannot be suppressed in registry metadata.
    let mut omitted = signed.clone();
    omitted["requires"] = json!([]);
    bundle(&root, "signed", &[omitted], "official");
    let error = cli(&["install", "acme/signed", "-y"]).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("omits archive prerequisite acme/leaf"),
        "{error:#}"
    );

    let next = release(&root, "signed", "2.0.0", &[], false);
    bundle(&root, "signed", &[signed, next.clone()], "verified");
    fs::remove_file(&archive_path).unwrap();
    let summaries = reg.installed_summaries().await.unwrap().1;
    let summary = &summaries["acme/signed"];
    assert_eq!(summary.trust_tier, TrustTier::Local);
    assert!(summary.requires_official_replacement);

    let error = cli(&["upgrade", "acme/signed", "-y"]).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("official artifact acme/signed requires a Sigstore bundle"),
        "{error:#}"
    );
    let bytes =
        fs::read(root.join(next["artifacts"][0]["download_url"].as_str().unwrap())).unwrap();
    let inspection = admin::stage_and_inspect(&bytes).unwrap();
    let candidate = admin::verified_install_candidate(&inspection).unwrap();
    let Err(error) = admin::install_user_batch(
        &reg,
        crate::app::bundle_registry::NamespaceInstallPolicy::DenyConflicts,
        vec![(candidate, None)],
        &[],
    )
    .await
    else {
        panic!("write transaction accepted an unsigned official replacement");
    };
    assert!(
        error
            .to_string()
            .contains("replacing official bundle acme/signed requires official provenance"),
        "{error:#}"
    );

    cli(&["install", "acme/signed@1.0.0", "-y"]).await.unwrap();
    assert!(archive_path.is_file());
    assert_eq!(
        reg.installed_summaries().await.unwrap().1["acme/signed"].trust_tier,
        TrustTier::Official
    );
    assert!(
        records()
            .await
            .iter()
            .any(|record| record.bundle_id == "acme/signed"
                && record.version == "1.0.0"
                && record.trust_tier == TrustTier::Official)
    );

    assert!(
        cli(&["install", "acme/standalone@1.0.0", "-y"])
            .await
            .unwrap_err()
            .to_string()
            .contains("fixture yank")
    );

    cli(&[
        "mirror",
        "--profile",
        "default",
        "--target",
        &target.target,
        "--out",
        "mirror",
    ])
    .await
    .unwrap();
    cli(&["registry", "remove", "test"]).await.unwrap();
    server.abort();
    let _ = server.await;

    for name in ["top", "middle", "leaf"] {
        cli(&["remove", &format!("acme/{name}"), "-y"])
            .await
            .unwrap();
    }
    let url = reqwest::Url::from_directory_path(cwd.join("mirror")).unwrap();
    cli(&[
        "install",
        "--profile",
        "default",
        "--registry",
        url.as_str(),
        "-y",
    ])
    .await
    .unwrap();
    assert!(records().await.iter().any(|r| r.bundle_id == "acme/top"));

    let mirror_feed = cwd.join("mirror/v2/advisories.json");
    let mut older: Value = serde_json::from_slice(&fs::read(&mirror_feed).unwrap()).unwrap();
    older["generated_at"] = json!("2025-01-01T00:00:01Z");
    let older = serde_json::to_vec(&older).unwrap();
    let (trust_root, proof) = signed_fixture(&older, ADVISORY_CLAIMS, false);
    write(&cwd.join("root.json"), trust_root);
    write(&mirror_feed, older);
    write(&cwd.join("mirror/v2/advisories.json.sigstore.json"), proof);
    let error = cli(&[
        "install",
        "--profile",
        "default",
        "--registry",
        url.as_str(),
        "-y",
    ])
    .await
    .unwrap_err();
    assert!(error.to_string().contains("advisory rollback"), "{error:#}");
}

#[tokio::test]
async fn signed_bundle_snapshot_install() {
    const CHILD: &str = "HYA_TEST_SNAPSHOT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let tmp = tempfile::tempdir().unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["signed_bundle_snapshot_install", "--nocapture"])
            .current_dir(tmp.path())
            .env(CHILD, "1")
            .env("HYA_HOME", tmp.path().join("home"))
            .env("HYA_SIGSTORE_TRUSTED_ROOT", tmp.path().join("root.json"))
            .env(
                "HYA_REGISTRY_URL",
                reqwest::Url::from_file_path(tmp.path().join("registry.json"))
                    .unwrap()
                    .as_str(),
            )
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
    let root = std::env::current_dir().unwrap();
    let signer = crate::sigstore_fixture::FixtureSigner::new();
    write(&root.join("root.json"), signer.root());
    let mut claims = BUNDLE_CLAIMS;
    claims[2].1 = "https://github.com/chrono-foundry/hya";
    claims[3].1 = "https://github.com/chrono-foundry/hya/.github/workflows/release-bundle.yml@refs/tags/bundle-v1.0.0";
    claims[4].1 = "refs/tags/bundle-v1.0.0";
    let mut adv = claims;
    adv[3].1 = "https://github.com/chrono-foundry/hya/.github/workflows/bundle-advisories.yml@refs/tags/advisories-v1";
    adv[4].1 = "refs/tags/advisories-v1";
    let feed = serde_json::to_vec(
        &json!({"schema_version":1,"generated_at":"2026-01-01T00:00:00Z","advisories":[]}),
    )
    .unwrap();
    write(&root.join("advisories.json"), &feed);
    write(
        &root.join("advisories.json.sigstore.json"),
        signer.sign_fixture(&feed, adv, true),
    );
    let mut rel = release(&root, "snap", "1.0.0", &[], false);
    let art = &mut rel["artifacts"][0];
    let bytes = fs::read(root.join(art["download_url"].as_str().unwrap())).unwrap();
    art["sigstore_bundle_url"] = json!("snap.sigstore.json");
    write(
        &root.join("snap.sigstore.json"),
        signer.sign_fixture(&bytes, claims, true),
    );
    let mut entry = index_entry("snap", "1.0.0");
    entry["trust_tier"] = json!("official");
    let mut catalog = json!({"schema_version":1,"revision":2,"advisories_url":"advisories.json",
        "release":{"tag":"bundle-v1.0.0"},
        "index":{"schema_version":2,"profiles":["default"],"bundles":[entry]},
        "profiles":{"default":{"schema_version":2,"name":"default","bundles":["acme/snap@1.0.0"]}},
        "bundles":{"acme/snap":{"schema_version":2,"id":"acme/snap","publisher":"acme","trust_tier":"official","versions":[rel]}}});
    let publish = |doc: &Value, identity| {
        let data = serde_json::to_vec(doc).unwrap();
        write(&root.join("registry.json"), &data);
        write(
            &root.join("registry.json.sigstore.json"),
            signer.sign_fixture(&data, identity, true),
        );
    };
    let args = [
        "install",
        "--profile",
        "default",
        "--require-official",
        "-y",
    ];
    publish(&catalog, BUNDLE_CLAIMS);
    assert!(cli(&args).await.is_err());
    // A direct file URL (as used by Bot) has a generated registry name.
    // It must still authenticate a catalog claiming official packages.
    let url = std::env::var("HYA_REGISTRY_URL").unwrap();
    let direct = [
        "mirror",
        "--bundle",
        "acme/snap@1.0.0",
        "--registry",
        url.as_str(),
        "--target",
        crate::version::TARGET,
        "--out",
        "direct",
    ];
    assert!(cli(&direct).await.is_err());
    assert!(!root.join("direct").exists());

    let mut wrong_tag = catalog.clone();
    wrong_tag["release"]["tag"] = json!("bundle-v1.0.1");
    publish(&wrong_tag, claims);
    assert!(
        cli(&args)
            .await
            .unwrap_err()
            .to_string()
            .contains("signer tag mismatch")
    );
    let mut incomplete = catalog.clone();
    incomplete["index"]["bundles"] = json!([]);
    publish(&incomplete, claims);
    assert!(
        cli(&args)
            .await
            .unwrap_err()
            .to_string()
            .contains("incomplete bundle index")
    );
    // A catalog's advisories are bound to their own signer: the Registry v2
    // feed, though newer and officially signed, cannot drop the catalog's yank.
    let publish_feed = |generated_at: &str, advisories: Value, identity| {
        let data = serde_json::to_vec(
            &json!({"schema_version":1,"generated_at":generated_at,"advisories":advisories}),
        )
        .unwrap();
        write(&root.join("advisories.json"), &data);
        write(
            &root.join("advisories.json.sigstore.json"),
            signer.sign_fixture(&data, identity, true),
        );
    };
    let yank = json!([{"bundle_id":"acme/snap","version":"1.0.0",
        "sha256":catalog["bundles"]["acme/snap"]["versions"][0]["artifacts"][0]["sha256"],
        "severity":"high","reason":"test yank"}]);
    publish_feed("2026-01-02T00:00:00Z", yank, adv);
    publish(&catalog, claims);
    let error = cli(&args).await.unwrap_err();
    assert!(format!("{error:#}").contains("was yanked"), "{error:#}");
    publish_feed("2026-01-03T00:00:00Z", json!([]), ADVISORY_CLAIMS);
    let error = cli(&args).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("unexpected Fulcio source repository URI"),
        "{error:#}"
    );
    publish_feed("2026-01-03T00:00:00Z", json!([]), adv);
    cli(&args).await.unwrap();
    cli(&direct).await.unwrap();
    let installed = records().await;
    assert_eq!(installed.len(), 1);
    assert_eq!(installed[0].trust_tier, TrustTier::Official);
    cli(&[
        "mirror",
        "--bundle",
        "acme/snap@1.0.0",
        "--registry",
        "official",
        "--target",
        crate::version::TARGET,
        "--out",
        "selected",
    ])
    .await
    .unwrap();
    let selected: Value =
        serde_json::from_slice(&fs::read(root.join("selected/v2/profiles/selected.json")).unwrap())
            .unwrap();
    assert_eq!(selected["bundles"], json!(["acme/snap@1.0.0"]));
    // The mirror keeps the catalog's feed and signer. A local mirror may say so,
    // but not as the `official` registry, which shares its v2 rollback state.
    unsafe { std::env::set_var("HYA_HOME", root.join("mirror-home")) };
    let mirror = reqwest::Url::from_directory_path(root.join("selected")).unwrap();
    let from_mirror = ["install", "--profile", "selected", "-y"];
    cli(&[&from_mirror[..], &["--registry", mirror.as_str()][..]].concat())
        .await
        .unwrap();
    unsafe { std::env::set_var("HYA_REGISTRY_URL", mirror.as_str()) };
    let error = cli(&from_mirror).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("unexpected Fulcio source repository URI"),
        "{error:#}"
    );
    unsafe { std::env::set_var("HYA_REGISTRY_URL", &url) };
    // The marker is unsigned: once a registry name has rollback state from one
    // signer, a feed of the other signer is refused in either direction.
    let mirror_feed = |marker: bool, generated_at: &str, identity| {
        let path = root.join("selected/.well-known/hya-registry-v2.json");
        let mut disc: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        disc["catalog_advisories"] = json!(marker);
        write_json(&path, &disc);
        let data = serde_json::to_vec(
            &json!({"schema_version":1,"generated_at":generated_at,"advisories":[]}),
        )
        .unwrap();
        write(&root.join("selected/v2/advisories.json"), &data);
        write(
            &root.join("selected/v2/advisories.json.sigstore.json"),
            signer.sign_fixture(&data, identity, true),
        );
    };
    let with_mirror = [&from_mirror[..], &["--registry", mirror.as_str()][..]].concat();
    mirror_feed(false, "2026-01-05T00:00:00Z", ADVISORY_CLAIMS);
    let error = cli(&with_mirror).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("first used with the catalog advisory signer"),
        "{error:#}"
    );
    unsafe { std::env::set_var("HYA_HOME", root.join("mirror-home-v2")) };
    cli(&with_mirror).await.unwrap();
    mirror_feed(true, "2026-01-06T00:00:00Z", adv);
    let error = cli(&with_mirror).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("first used with the Registry v2 advisory signer"),
        "{error:#}"
    );
    unsafe { std::env::set_var("HYA_HOME", root.join("home")) };
    let mut changed = catalog.clone();
    changed["index"]["bundles"][0]["summary"] = json!("changed");
    publish(&changed, claims);
    assert!(
        cli(&args)
            .await
            .unwrap_err()
            .to_string()
            .contains("revision changed")
    );
    catalog["revision"] = json!(1);
    write_json(&root.join("registry.json"), &catalog);
    assert!(cli(&args).await.is_err());
    publish(&catalog, claims);
    let error = cli(&args).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("catalog rollback"),
        "{error:#}"
    );
}
