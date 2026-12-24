//! Run externally built packages against a real driver and a scripted model.
//! Business contracts, sample inputs and expected observations stay downstream.
use super::*;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scenario {
    driver: String,
    args: Value,
    runs: Vec<Run>,
    binary: Option<BinaryCase>,
}

/// The external author owns the codec and supplies known bytes in both directions.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BinaryCase {
    schema_sha256: String,
    request_hex: String,
    provider: String,
    revision: u32,
    response_hex: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    /// Whether the provider is enabled.
    provider: bool,
    replies: Vec<String>,
    expected_stdout: String,
}

fn package(key: &str) -> PreparedCatalog {
    let path = std::env::var_os(key).unwrap_or_else(|| panic!("set {key}"));
    crate::bundle::inspect_public_package(&std::fs::read(path).unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires trusted consumer and provider packages plus a downstream scenario"]
async fn hya_bus_external_driver() {
    let file = std::env::var_os("HYA_BUS_SCENARIO").unwrap();
    let scenario: Scenario = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    assert!(scenario.runs.iter().any(|r| r.provider));
    assert!(scenario.runs.iter().any(|r| !r.provider));
    let replies = scenario
        .runs
        .iter()
        .flat_map(|run| &run.replies)
        .map(|s| FakeStep::text_round(s.as_str()))
        .collect();
    let f = Fixture::build_inner(replies, false, false, Vec::new(), None).await;
    let db = f._dir.path().join("registry.sqlite3");
    let registry = test_registry::connect(db.to_str().unwrap()).await.unwrap();
    let refresh = InstalledBundleRefresh::new(test_registry::source(db))
        .with_config_file(f._dir.path().join("config.toml"))
        .with_host_runtime(f.host.clone());
    let runtime = f.engine.runtime_registry();
    install_host_peer(&registry, &agent_only_catalog(), 1).await;
    install_host_peer(&registry, &package("HYA_BUS_CONSUMER"), 2).await;
    let provider = package("HYA_BUS_PROVIDER");
    install_host_peer(&registry, &provider, 3).await;
    let provider = provider.bundle().identity().id.clone();
    assert!(refresh.refresh_explicit(&runtime).await.unwrap());
    f.engine.refresh_session_bundles(f.root).await.unwrap();
    let driver = runtime.native_driver(&scenario.driver).unwrap();
    for run in scenario.runs {
        registry
            .set_bundle_enabled("default", &provider, run.provider)
            .await
            .unwrap();
        refresh.refresh_explicit(&runtime).await.unwrap();
        f.engine.refresh_session_bundles(f.root).await.unwrap();
        if let Some(case) = &scenario.binary {
            let call = driver.run_binary(
                BinaryDriverRequest {
                    session: f.root,
                    schema_sha256: hex::decode(&case.schema_sha256)
                        .unwrap()
                        .try_into()
                        .unwrap(),
                    payload: hex::decode(&case.request_hex).unwrap(),
                    deadline_mono_ns: 0,
                },
                CancellationToken::new(),
            );
            let result = tokio::time::timeout(Duration::from_secs(30), call)
                .await
                .unwrap();
            if run.provider {
                let reply = result.unwrap();
                assert_eq!(reply.provider, case.provider);
                assert_eq!(reply.revision, case.revision);
                assert_eq!(reply.payload, hex::decode(&case.response_hex).unwrap());
            } else {
                assert!(matches!(result, Err(HostError::NotFound(_))), "{result:?}");
            }
            eprintln!(
                "binary provider={} revision={} verified",
                run.provider, case.revision
            );
        }
        let call = driver.run(
            DriverRequest {
                session: f.root,
                agent: Some(AgentName::new("build")),
                model: Some(hya_native_v3_wire::domain::ModelRef::new("fake/priced")),
                workdir: f._dir.path().into(),
                args: scenario.args.clone(),
            },
            CancellationToken::new(),
        );
        let report = tokio::time::timeout(Duration::from_secs(30), call)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report.exit_code, 0);
        assert!(!run.expected_stdout.is_empty());
        assert!(report.stdout.contains(&run.expected_stdout), "{report:?}");
        eprintln!("provider={} {}", run.provider, report.stdout.trim());
    }
    drop(driver);
    runtime.shutdown_sources().await;
}
