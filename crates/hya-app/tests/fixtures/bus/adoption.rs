//! Run externally built packages against a real driver and a scripted model.
//! Business contracts, sample inputs and expected observations stay downstream.
use super::*;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scenario {
    driver: String,
    args: Value,
    policy: Value,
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
    grant: bool,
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
    assert!(scenario.runs.iter().any(|r| r.grant));
    assert!(scenario.runs.iter().any(|r| !r.grant));
    let replies = scenario
        .runs
        .iter()
        .flat_map(|run| &run.replies)
        .map(|s| FakeStep::text_round(s.as_str()))
        .collect();
    let policy = scenario.policy.to_string();
    let f =
        Fixture::build_with_policy(replies, false, false, Vec::new(), None, Some(&policy)).await;
    let db = f._dir.path().join("registry.sqlite3");
    let registry = test_registry::connect(db.to_str().unwrap()).await.unwrap();
    let refresh = InstalledBundleRefresh::new(test_registry::source(db))
        .with_config_file(f._dir.path().join("config.toml"))
        .with_host_runtime(f.host.clone());
    let runtime = f.engine.runtime_registry();
    // Only install an agent here. Keep the host-peer synchronization hooks out of these turns.
    let agents = crate::bundle::prepare::prepare_package(BundleSource::new(
        "driver-agent",
        vec![
            SourceFile::new(
                "bundle.yaml",
                r#"kind: Bundle
schema_version: 2
identity: { id: test/host-peer, version: 1.0.0, publisher: test }
default_agent: build
agents: [{ id: build, role: main, prompt: build.md }]
"#,
            ),
            SourceFile::new("build.md", "Follow the user's request."),
        ],
    ))
    .unwrap();
    install_host_peer(&registry, &agents, 1).await;
    install_host_peer(&registry, &package("HYA_BUS_CONSUMER"), 2).await;
    install_host_peer(&registry, &package("HYA_BUS_PROVIDER"), 3).await;
    assert!(refresh.refresh_explicit(&runtime).await.unwrap());
    f.engine.refresh_session_bundles(f.root).await.unwrap();
    let driver = runtime.native_driver(&scenario.driver).unwrap();
    for run in scenario.runs {
        std::fs::write(
            f._dir.path().join("bus-policy.json"),
            if run.grant {
                &policy
            } else {
                r#"{"rules":[]}"#
            },
        )
        .unwrap();
        refresh.refresh_explicit(&runtime).await.unwrap();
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
            if run.grant {
                let reply = result.unwrap();
                assert_eq!(reply.provider, case.provider);
                assert_eq!(reply.revision, case.revision);
                assert_eq!(reply.payload, hex::decode(&case.response_hex).unwrap());
            } else {
                assert!(matches!(result, Err(HostError::NotFound(_))), "{result:?}");
            }
            eprintln!(
                "binary grant={} revision={} verified",
                run.grant, case.revision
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
        eprintln!("grant={} {}", run.grant, report.stdout.trim());
    }
    drop(driver);
    runtime.shutdown_sources().await;
}
