//! Real C ABI calls through a session driver, a Hook and a Service. Build
//! test_bus_client, test_bus_a and test_bus_b as cdylibs before running.
use super::*;

#[path = "../../../../../tests/fixtures/bus_contract.rs"]
mod contract;

const READ: &str = r#"{
  "schema_version": 2, "name": "read", "description": "Read through the next layer.",
  "permission": "read_only", "overrides": "hya/bare", "entrypoint": { "native": "read" },
  "parameters": { "type": "object", "properties": { "path": { "type": "string" } } }
}"#;

fn prepare(name: &str, capabilities: &str) -> PreparedCatalog {
    let file = format!(
        "{}test_bus_{name}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let image = crate::app::native_test_support::peer_library(&format!("test_bus_{name}"));
    let interfaces = match name {
        "client" => "  optional_interfaces: [{ interface_id: 16, min_revision: 1 }]",
        "layer" => {
            r"  optional_interfaces: [{ interface_id: 16, min_revision: 2 }]
resources:
  tools: [{ id: read, path: read.json, overrides: hya/bare }]"
        }
        _ => "",
    };
    let manifest = format!(
        r#"kind: Bundle
schema_version: 2
identity: {{ id: test/bus-{name}, version: 1.0.0, publisher: test }}
runtime:
  kind: native
  abi_version: 3
  library: native/{file}
  capabilities: [{capabilities}]
{interfaces}
"#
    );
    crate::bundle::prepare::prepare_package(BundleSource::new(
        format!("test-bus-{name}"),
        vec![
            SourceFile::new("bundle.yaml", manifest),
            SourceFile::new(format!("native/{file}"), image),
        ]
        .into_iter()
        .chain((name == "layer").then(|| SourceFile::new("read.json", READ)))
        .collect(),
    ))
    .unwrap()
}

fn policy() -> String {
    let rules=[("test/bus-a",1),("test/bus-b",2)].map(|(provider,revision)|{
        let s=contract::spec(revision);
        json!({"caller":"test/bus-client","provider":provider,"namespace":s.namespace,
            "operation":s.operation,"major":s.major,"revision":s.revision,"schema_sha256":hex::encode(s.schema_sha256)})
    });
    json!({"rules":rules}).to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hya_bus_driver_discovers_then_invokes_across_refresh() {
    let f = Fixture::build_with_policy(Vec::new(), false, false, Vec::new(), None, Some(&policy()))
        .await;
    let path = f._dir.path().join("registry.sqlite3");
    let registry = test_registry::connect(path.to_str().unwrap())
        .await
        .unwrap();
    let refresh = InstalledBundleRefresh::new(test_registry::source(path))
        .with_config_file(f._dir.path().join("config.toml"))
        .with_host_runtime(f.host.clone());
    let runtime = f.engine.runtime_registry();
    // Preserve the session's original agent while replacing independent peers.
    install_host_peer(&registry, host_catalog(), 1).await;
    // The first binary call must activate a cached consumer. Its descriptor
    // records exports, not a live directory grant.
    let consumer = prepare("client", "drivers");
    cache_host_peer_descriptor(&consumer).await;
    install_host_peer(&registry, &consumer, 2).await;
    assert!(refresh.refresh_explicit(&runtime).await.unwrap());
    let client = runtime.native_driver("test/bus-client:normalize").unwrap();
    let typed = BinaryDriverRequest {
        session: f.root,
        schema_sha256: contract::spec(1).schema_sha256.try_into().unwrap(),
        payload: "  café  ".as_bytes().to_vec(),
        deadline_mono_ns: 0,
    };
    let binary = || client.run_binary(typed.clone(), CancellationToken::new());
    let normalized = BinaryDriverReport {
        provider: "test/bus-a".into(),
        revision: 1,
        payload: "café".as_bytes().to_vec(),
    };
    let run = async |args: Value| {
        let call = client.run(
            DriverRequest {
                session: f.root,
                agent: Some(AgentName::new("build")),
                model: Some(hya_native_v3_wire::domain::ModelRef::new("fake/priced")),
                workdir: f._dir.path().into(),
                args,
            },
            CancellationToken::new(),
        );
        let report = tokio::time::timeout(Duration::from_secs(15), call)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report.exit_code, 0);
        serde_json::from_str::<Value>(&report.stdout).unwrap()
    };
    let req = json!({"text":"  café  "});
    let a = json!({"provider":"test/bus-a","revision":1,"value":"café"});
    let b = json!({"provider":"test/bus-b","revision":2,"value":"café"});
    let missing = json!({"error":STATUS_NOT_FOUND});
    // A globally installed driver must not use a session from before its installation.
    assert!(matches!(
        binary().await,
        Err(HostError::PermissionDenied(_))
    ));
    assert_eq!(
        run(req.clone()).await,
        json!({"error":STATUS_PERMISSION_DENIED})
    );
    f.engine.refresh_session_bundles(f.root).await.unwrap();
    assert_eq!(run(req.clone()).await, missing);
    install_host_peer(&registry, &prepare("a", "apis, hooks"), 3).await;
    assert!(refresh.refresh_explicit(&runtime).await.unwrap());
    // Global publication must not switch an already pinned session.
    assert!(matches!(binary().await, Err(HostError::NotFound(_))));
    assert_eq!(run(req.clone()).await, missing);
    f.engine.refresh_session_bundles(f.root).await.unwrap();
    let typed_replies = futures::future::join_all((0..32).map(|_| binary())).await;
    assert_eq!(typed_replies, vec![Ok(normalized.clone()); 32]);
    check_slow_provider(client.as_ref(), &typed, f._dir.path()).await;
    assert_eq!(binary().await, Ok(normalized.clone()));
    check_binary_inputs(client.as_ref(), &typed).await;
    let replies = futures::future::join_all((0..32).map(|_| run(req.clone()))).await;
    assert_eq!(replies, vec![a.clone(); 32]);
    install_host_peer(&registry, &prepare("b", "apis, services"), 4).await;
    assert!(refresh.refresh_explicit(&runtime).await.unwrap());
    f.engine.refresh_session_bundles(f.root).await.unwrap();
    assert_eq!(run(req.clone()).await, b);
    assert_eq!(run(json!({"text":"café","provider":"test/bus-a"})).await, a);
    let exact = json!({"text":"café","exact_v1":true});
    assert_eq!(run(exact.clone()).await, a);
    // CLI metadata is validated before selection, even on an exact call.
    let with_model = |model: &str| {
        client.run(
            DriverRequest {
                session: f.root,
                agent: Some(AgentName::new("build")),
                model: Some(hya_native_v3_wire::domain::ModelRef::new(model)),
                workdir: f._dir.path().into(),
                args: exact.clone(),
            },
            CancellationToken::new(),
        )
    };
    assert!(matches!(
        with_model("invalid").await,
        Err(HostError::InvalidInput(_))
    ));
    let large = format!("fake/{}", "m".repeat(70 * 1024));
    assert!(with_model(&large).await.is_err());
    // The same JSON request can use the registered projection, or require
    // ordinary Run by asking for a specific provider. Both return full stdout.
    for text in [
        "  引号 \" 反斜杠 \\ emoji 🍎\n换行 \u{0} 完  ".to_string(),
        String::new(),
        "é".repeat(12 * 1024),
        "z".repeat(24 * 1024 + 1),
    ] {
        let selected = run(json!({"text":text,"exact_v1":true})).await;
        let ordinary = run(json!({"text":text,"exact_v1":true,"provider":"test/bus-a"})).await;
        assert_eq!(selected, ordinary);
        assert_eq!(
            selected,
            json!({"provider":"test/bus-a","revision":1,"value":text.trim()})
        );
    }
    // A legal business payload may exceed the control envelope after
    // escaping. Projected Run must report exactly the ordinary RPC limit.
    let oversized = async |projected: bool| {
        let mut args = json!({"text":"\u{1}".repeat(24 * 1024),"exact_v1":true});
        if !projected {
            args["provider"] = json!("test/bus-a");
        }
        client
            .run(
                DriverRequest {
                    session: f.root,
                    agent: None,
                    model: None,
                    workdir: f._dir.path().into(),
                    args,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap_err()
            .to_string()
    };
    let detail = oversized(true).await;
    assert!(detail.contains("exceeded limit"), "{detail}");
    assert_eq!(detail, oversized(false).await);
    let simultaneous = (0..32).map(|n| run(json!({"text":format!(" {n} "),"exact_v1":true})));
    for (n, response) in futures::future::join_all(simultaneous)
        .await
        .iter()
        .enumerate()
    {
        assert_eq!(response["value"], n.to_string());
    }
    // A policy change must take effect even for an existing binding, without
    // renegotiation, replacing the driver or reinstalling either provider.
    let policy_path = f._dir.path().join("bus-policy.json");
    let mut read_only: Value = serde_json::from_str(&policy()).unwrap();
    read_only["discover_only"] = json!(true);
    std::fs::write(&policy_path, read_only.to_string()).unwrap();
    refresh.refresh_explicit(&runtime).await.unwrap();
    // Discovery still selects B, but invocation is closed.
    assert!(matches!(
        binary().await,
        Err(HostError::PermissionDenied(_))
    ));
    assert_eq!(
        run(req.clone()).await,
        json!({"error":STATUS_PERMISSION_DENIED})
    );
    std::fs::write(&policy_path, r#"{"rules":[]}"#).unwrap();
    refresh.refresh_explicit(&runtime).await.unwrap();
    assert_eq!(run(req.clone()).await, missing);
    assert_eq!(run(exact.clone()).await, missing);
    assert!(matches!(binary().await, Err(HostError::NotFound(_))));
    std::fs::write(&policy_path, policy()).unwrap();
    refresh.refresh_explicit(&runtime).await.unwrap();
    assert_eq!(binary().await.unwrap(), normalized);
    assert_eq!(run(req.clone()).await, b);
    // The exact grant outranks this route, so NOT_FOUND here is the answer of
    // the provider and not a refusal by the policy.
    let fail = json!({"text":"fail:5","provider":"test/bus-a","exact_v1":true});
    assert_eq!(run(fail.clone()).await, missing);
    let mut routed: Value = serde_json::from_str(&policy()).unwrap();
    routed["routes"] =
        json!([{"caller":"test/bus-client","target":"test/text/*","action":"discover_only"}]);
    std::fs::write(&policy_path, routed.to_string()).unwrap();
    f.host.bus.policy.reload();
    assert_eq!(run(exact.clone()).await, a);
    assert_eq!(run(fail).await, missing);
    std::fs::write(&policy_path, policy()).unwrap();
    f.host.bus.policy.reload();
    registry
        .set_bundle_enabled("default", "test/bus-b", false)
        .await
        .unwrap();
    assert!(refresh.refresh_explicit(&runtime).await.unwrap());
    f.engine.refresh_session_bundles(f.root).await.unwrap();
    assert_eq!(run(req.clone()).await, a);
    assert_eq!(
        run(json!({"text":"café","provider":"test/bus-b"})).await,
        missing
    );
    registry
        .set_bundle_enabled("default", "test/bus-b", true)
        .await
        .unwrap();
    registry.uninstall("test/bus-a").await.unwrap();
    assert!(refresh.refresh_explicit(&runtime).await.unwrap());
    f.engine.refresh_session_bundles(f.root).await.unwrap();
    assert_eq!(
        run(exact).await,
        json!({"error":STATUS_FAILED_PRECONDITION})
    );
    assert_eq!(run(req.clone()).await, b);
    assert!(binary().await.is_err(), "no fallback to another schema");
    // Removing the consumer retires its generation, which a pinned binding
    // keeps. Ordinary Run still serves it, whether or not the projection
    // matches, and only the bus calls made inside Run are refused.
    registry.uninstall("test/bus-client").await.unwrap();
    assert!(refresh.refresh_explicit(&runtime).await.unwrap());
    let retired = json!({"error":STATUS_UNAVAILABLE});
    assert_eq!(run(req).await, retired);
    assert_eq!(run(json!({"text":"café","exact_v1":true})).await, retired);
    assert!(matches!(binary().await, Err(HostError::Unavailable(_))));
    drop(client);
    runtime.shutdown_sources().await;
}

async fn check_binary_inputs(client: &dyn NativeDriver, input: &BinaryDriverRequest) {
    let run = |request| client.run_binary(request, CancellationToken::new());
    let mut mismatch = input.clone();
    mismatch.schema_sha256[0] ^= 1;
    assert!(run(mismatch).await.is_err());
    let mut expired = input.clone();
    expired.deadline_mono_ns = 1;
    assert!(matches!(run(expired).await, Err(HostError::Unavailable(_))));
    let token = CancellationToken::new();
    token.cancel();
    assert_eq!(
        client.run_binary(input.clone(), token).await,
        Err(HostError::Cancelled)
    );
    let mut request = input.clone();
    for bytes in [
        vec![],
        b" a\0b ".to_vec(),
        vec![b'x'; 24 * 1024],
        vec![b'x'; 128 * 1024],
    ] {
        request.payload = bytes;
        let expected = std::str::from_utf8(&request.payload)
            .unwrap()
            .trim()
            .as_bytes();
        assert_eq!(run(request.clone()).await.unwrap().payload, expected);
    }
    for bytes in [vec![0xff], vec![0; BUS_MAX_PAYLOAD + 1]] {
        let mut request = input.clone();
        request.payload = bytes;
        assert!(matches!(
            run(request).await,
            Err(HostError::InvalidInput(_))
        ));
    }
}

#[path = "activation.rs"]
mod activation;

#[path = "execute_bounds.rs"]
mod execute_bounds;

// The layered bundle replaces the builtin `read`.
#[cfg(feature = "builtins")]
#[path = "layers.rs"]
mod layers;

#[path = "streams.rs"]
mod streams;

fn monotonic_ns() -> u64 {
    let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: clock_gettime writes a timespec on success.
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, time.as_mut_ptr()) },
        0
    );
    // SAFETY: the call above succeeded.
    let now = unsafe { time.assume_init() };
    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}

/// A provider already inside foreign code may outlive the caller's deadline.
async fn check_slow_provider(
    client: &dyn NativeDriver,
    input: &BinaryDriverRequest,
    root: &std::path::Path,
) {
    let marker = root.join("slow-provider");
    let mut request = input.clone();
    request.payload = format!("slow:{}", marker.display()).into_bytes();
    // Long enough for a loaded machine to reach the provider.
    request.deadline_mono_ns = monotonic_ns() + 2_000_000_000;
    let result = tokio::time::timeout(
        Duration::from_secs(15),
        client.run_binary(request, CancellationToken::new()),
    )
    .await
    .unwrap_or_else(|_| panic!("caller stuck after deadline"));
    assert!(
        matches!(result, Err(HostError::Unavailable(_))),
        "{result:?}"
    );
    let drained = marker.join("drained");
    assert!(marker.is_dir(), "provider had not started at the deadline");
    assert!(!drained.exists(), "caller waited for the provider to drain");
    std::fs::create_dir(marker.join("release")).unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        while !drained.is_dir() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("provider did not drain"));
}
