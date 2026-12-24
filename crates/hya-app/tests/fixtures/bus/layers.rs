//! `test_bus_layer` owns the top of several stacks and delegates below itself.
use super::*;
use crate::app::native_v3::bus::Directory;
use crate::tool::host_runtime::DriverReport;

const LAYER: &str = "test/bus-layer";

/// Install the client, the delegating bundle and its lower layer.
async fn layered(agents: &PreparedCatalog, scripts: Vec<Vec<FakeStep>>) -> Fixture {
    refreshable(agents, scripts).await.0
}

async fn refreshable(
    agents: &PreparedCatalog,
    scripts: Vec<Vec<FakeStep>>,
) -> (Fixture, InstalledBundleRefresh) {
    let f = Fixture::build_inner(scripts, false, false, Vec::new(), None).await;
    let path = f._dir.path().join("registry.sqlite3");
    let registry = test_registry::connect(path.to_str().unwrap())
        .await
        .unwrap();
    let refresh = InstalledBundleRefresh::new(test_registry::source(path))
        .with_config_file(f._dir.path().join("config.toml"))
        .with_host_runtime(f.host.clone());
    install_host_peer(&registry, agents, 1).await;
    for (revision, (name, capabilities)) in [
        ("client", "drivers"),
        ("a", "apis, hooks"),
        ("layer", "apis, tools"),
    ]
    .into_iter()
    .enumerate()
    {
        install_host_peer(&registry, &prepare(name, capabilities), revision as u8 + 2).await;
    }
    publish(&f, &refresh).await;
    f.engine.refresh_session_bundles(f.root).await.unwrap();
    (f, refresh)
}

async fn publish(f: &Fixture, refresh: &InstalledBundleRefresh) {
    let runtime = f.engine.runtime_registry();
    assert!(refresh.refresh_explicit(&runtime).await.unwrap());
}

async fn drive(f: &Fixture, args: Value) -> Value {
    let report = run(f, args, CancellationToken::new()).await.unwrap();
    serde_json::from_str(&report.stdout).unwrap()
}

async fn run(
    f: &Fixture,
    args: Value,
    cancel: CancellationToken,
) -> Result<DriverReport, HostError> {
    let driver = f
        .engine
        .runtime_registry()
        .native_driver("test/bus-client:normalize")
        .unwrap();
    let request = DriverRequest {
        session: f.root,
        agent: None,
        model: None,
        workdir: f._dir.path().into(),
        args,
    };
    tokio::time::timeout(Duration::from_secs(15), driver.run(request, cancel))
        .await
        .unwrap()
}

/// Call `point` and return what its top layer got from the layer below.
async fn below(f: &Fixture, point: &str, payload: Value) -> Value {
    let reply = drive(f, json!({ "point": point, "payload": payload })).await;
    assert_eq!(reply["provider"], LAYER, "{reply}");
    let payload: Value = serde_json::from_str(reply["payload"].as_str().unwrap()).unwrap();
    payload["below"].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hya_bus_native_layers_delegate_capabilities_and_apis() {
    let f = layered(host_catalog(), Vec::new()).await;
    // A system mount without a contract. The lower layer runs in `pure` mode.
    assert_eq!(
        below(&f, "hya.api/layered", json!({})).await,
        json!({ "provider": "test/bus-a", "revision": 0, "payload": "hya.api/layered@1" })
    );
    // The next layer of a contract mount serves the caller's exact contract.
    assert_eq!(
        below(&f, "test/text/normalize", json!("  x")).await,
        json!({ "provider": "test/bus-a", "revision": 1, "payload": "\"  x\"" })
    );
    // Without a capability handler, the next layer answers through its API. It
    // inherits the session, which the payload may only repeat.
    let offer = |session: Value| json!({ "method": "POST", "path": "/offer", "session": session });
    for session in [Value::Null, json!(f.root.to_string())] {
        let api = below(&f, "hya.api/host-peer", offer(session)).await;
        assert_eq!(api["provider"], ID, "{api}");
        let answer: Value = serde_json::from_str(api["payload"].as_str().unwrap()).unwrap();
        assert_eq!(answer["status"], 200);
        assert_eq!(api["events"].as_array().unwrap().len(), 1, "{api}");
    }

    let error = async |point: &str, payload| below(&f, point, payload).await["error"].clone();
    let other = offer(json!(SessionId::new().to_string()));
    assert_eq!(
        error("hya.api/host-peer", other).await,
        STATUS_PERMISSION_DENIED
    );
    assert_eq!(
        error("hya.api/alone", json!({})).await,
        STATUS_NOT_FOUND,
        "bottom of the stack"
    );
    // A provider's own status reaches its caller unchanged.
    let raised = async |point: &str, payload| {
        let reply = drive(&f, json!({ "point": point, "payload": payload })).await;
        reply["error"].clone()
    };
    assert_eq!(
        raised("hya.api/alone", json!({ "raise": true })).await,
        STATUS_NOT_FOUND
    );
    for code in STATUS_CANCELLED..=STATUS_UNAUTHENTICATED {
        let failed = raised("hya.api/layered", json!({ "fail": code })).await;
        assert_eq!(failed, code);
    }
    // Statuses outside the protocol's error codes are malformed replies.
    let failed = raised("hya.api/layered", json!({ "fail": 99 })).await;
    assert_eq!(failed, STATUS_DATA_LOSS);
    // A provider delegates on the point it is serving, and on no other.
    for other in ["hya.api/alone", "test/text/normalize", "hya.tool/read"] {
        assert_eq!(
            error("hya.api/layered", json!({ "on": other })).await,
            STATUS_PERMISSION_DENIED
        );
    }
    assert_eq!(
        error("hya.api/layered", json!({ "on": "hya.api/layered" })).await,
        Value::Null
    );
    // A provider cannot call its own layer by mount point.
    assert_eq!(
        error("hya.api/layered", json!({ "again": true })).await,
        STATUS_PERMISSION_DENIED
    );
    // The client serves no layer. A tool cannot be called by mount point.
    assert_eq!(
        drive(&f, json!({ "next": true })).await["error"],
        STATUS_FAILED_PRECONDITION
    );
    assert_eq!(
        drive(&f, json!({ "point": "hya.tool/read", "payload": {} })).await["error"],
        STATUS_UNIMPLEMENTED
    );
    f.engine.runtime_registry().shutdown_sources().await;
}

/// Events that a scoped provider offers reach the caller that it answers, on
/// every path. A pure provider may not offer any.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hya_bus_native_capabilities_offer_prepared_events() {
    let f = layered(host_catalog(), Vec::new()).await;
    let event = |bundle: &str, payload: &str| {
        json!([Event::Extension {
            session: f.root,
            bundle: bundle.into(),
            kind: "offered".into(),
            payload: json!(payload),
        }])
    };
    let offer = json!({ "offer": f.root.to_string() });
    let reply = drive(&f, json!({ "point": "hya.api/offered", "payload": offer })).await;
    assert_eq!(reply["events"], event(LAYER, "layer"), "{reply}");
    let lower = below(&f, "hya.api/offered", offer.clone()).await;
    assert_eq!(lower["events"], event("test/bus-a", "a"), "{lower}");
    // An exact contract, and a payload that needs an attachment of its own.
    for pad in [0, BINARY_MAX_PAYLOAD] {
        let text = json!({ "offer": f.root.to_string(), "pad": "x".repeat(pad) }).to_string();
        let args = json!({ "text": text, "exact_v1": true, "provider": LAYER, "events": true });
        let reply = drive(&f, args).await;
        assert_eq!(reply["events"], event(LAYER, "layer"), "{pad} {reply}");
        assert!(reply["payload"].as_str().unwrap().len() > pad);
    }
    let pure = below(&f, "hya.api/layered", offer).await;
    assert_eq!(pure["error"], STATUS_DATA_LOSS, "{pure}");
    f.engine.runtime_registry().shutdown_sources().await;
}

/// The API calls itself with no session, so only its call chain can stop it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hya_bus_native_api_cannot_reenter_itself_without_a_session() {
    let f = layered(host_catalog(), Vec::new()).await;
    let request = json!({ "method": "GET", "path": "/again" });
    let reply = drive(
        &f,
        json!({ "point": "hya.api/bus-layer", "payload": request }),
    )
    .await;
    let answer: Value = serde_json::from_str(reply["payload"].as_str().unwrap()).unwrap();
    assert_eq!(
        answer["body"],
        json!({ "depth": 0, "error": STATUS_UNAVAILABLE })
    );
    f.engine.runtime_registry().shutdown_sources().await;
}

/// The API below a layer stops with the call that delegated to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hya_bus_native_api_layer_ends_with_its_caller() {
    for retire in [false, true] {
        let (f, refresh) = refreshable(host_catalog(), Vec::new()).await;
        let marker = f._dir.path().join("held");
        let payload = json!({ "method": "POST", "path": "/hold", "body": { "marker": marker } });
        let cancel = CancellationToken::new();
        let args = json!({ "point": "hya.api/bus-a", "payload": payload });
        let call = run(&f, args, cancel.clone());
        let stop = async {
            while !marker.is_dir() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if retire {
                let path = f._dir.path().join("registry.sqlite3");
                let registry = test_registry::connect(path.to_str().unwrap())
                    .await
                    .unwrap();
                registry.uninstall(LAYER).await.unwrap();
                publish(&f, &refresh).await;
            } else {
                cancel.cancel();
            }
            while !marker.join("cancelled").is_dir() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let (_, stopped) = tokio::join!(call, tokio::time::timeout(Duration::from_secs(10), stop));
        assert!(stopped.is_ok(), "retire: {retire}");
        f.engine.runtime_registry().shutdown_sources().await;
    }
}

async fn read(f: &Fixture) -> Vec<Value> {
    use crate::fixtures::TestTurn as _;
    let agent = crate::fixtures::agent("build", "fake", f._dir.path().into());
    f.engine.admit_ok(f.root, "read".into()).await;
    let turn = f.engine.expect_stop(f.root, &agent);
    let stopped = tokio::time::timeout(Duration::from_secs(30), turn).await;
    let events = f.engine.store().replay(f.root).await.unwrap();
    assert!(stopped.is_ok(), "{events:?}");
    events
        .into_iter()
        .filter_map(|e| match e.event {
            Event::ToolResult { output, .. } => Some(output["below"].clone()),
            Event::ToolError { message, .. } => panic!("{message}"),
            _ => None,
        })
        .collect()
}

/// A bundle replaces the builtin `read` and reads through it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hya_bus_native_tool_delegates_to_the_builtin_with_its_permissions() {
    let outside = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(outside.path(), "secret").unwrap();
    let call = |args: Value| FakeStep::tool_round("read", args);
    let f = layered(
        &agent_only_catalog(),
        vec![
            call(json!({ "path": "hello.txt" })),
            call(json!({ "path": "hello.txt", "lower": { "path": outside.path() } })),
            call(json!({ "path": "hello.txt", "on": "hya.api/alone" })),
            FakeStep::text_round("done"),
        ],
    )
    .await;
    let results = read(&f).await;
    assert_eq!(results[0]["provider"], "builtin", "{results:?}");
    assert!(
        results[0]["payload"].as_str().unwrap().contains("fixture"),
        "{results:?}"
    );
    // The lower layer is authorized for its own input, not for the caller's.
    assert_eq!(results[1]["error"], STATUS_PERMISSION_DENIED, "{results:?}");
    assert!(!results[1].to_string().contains("secret"), "{results:?}");
    assert_eq!(results[2]["error"], STATUS_PERMISSION_DENIED);
    f.engine.runtime_registry().shutdown_sources().await;
}

/// The library loads with the first call, which is too late to decide who
/// serves the name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_native_library_that_does_not_load_leaves_the_call_to_the_next_provider() {
    struct NoLibrary;
    impl crate::tool_loader::LazyV3Loader for NoLibrary {
        fn load_v3(&self) -> Result<Arc<LoadedV3>, String> {
            Err("no such library".into())
        }
    }
    struct Owner(crate::tool_loader::NativeTools);
    impl crate::engine::RuntimeSourceOwner for Owner {
        fn register_native_tools(
            &self,
            registry: &crate::tool::ToolRegistry,
            serves: &dyn Fn(&str) -> bool,
        ) -> Result<(), String> {
            self.0.register(registry, serves)
        }
        fn native_tools(&self) -> Option<&crate::tool::ToolRegistrySnapshot> {
            Some(self.0.exports())
        }
    }
    let f = layered(
        &agent_only_catalog(),
        vec![
            FakeStep::tool_round("read", json!({ "path": "hello.txt" })),
            FakeStep::text_round("done"),
        ],
    )
    .await;
    let catalog = prepare("layer", "apis, tools");
    let generation = Negotiated::load(catalog.runtime_bundle(), false).unwrap();
    let tools = crate::tool_loader::prepare_v3_tools_lazy(
        catalog.bundle(),
        &generation.loaded.description,
        Arc::new(NoLibrary),
    )
    .unwrap();
    let source = crate::engine::RuntimeSource::new(
        crate::engine::RuntimeSourceId::bundle(LAYER),
        [7; 32],
        Arc::new(Owner(tools)),
        Vec::new(),
    );
    let runtime = f.engine.runtime_registry();
    runtime.refresh(|c| c.upsert_sources(vec![source])).unwrap();
    f.engine.refresh_session_bundles(f.root).await.unwrap();
    let owner = || {
        let table = runtime.mount_table();
        let stack = table.exclusive("hya.tool/read").unwrap();
        stack.active().unwrap().provider_id.clone()
    };
    // What discovery tells a bundle that asks for the providers of `read`.
    let directory = Directory {
        host: f.host.clone(),
        caller: std::sync::Weak::new(),
    };
    let selected = async |preferred: Option<&str>| {
        let ctx = crate::tool_loader::BusContext {
            session: Some(f.root),
            deadline_mono_ns: 0,
            cancel: CancellationToken::new(),
            layer: None,
            call_chain: Default::default(),
        };
        let found = directory.discover_mount_point(&ctx, "hya.tool/read", preferred);
        let found = found.await.unwrap();
        let index = usize::try_from(found.selected_index.unwrap()).unwrap();
        (found.matches[index].provider.clone(), found.matches.len())
    };
    assert_eq!(owner(), LAYER);
    assert_eq!(selected(None).await, (LAYER.into(), 2));
    // Output of the builtin, which no layer wrapped.
    assert_eq!(read(&f).await, [Value::Null]);
    assert_eq!(owner(), "builtin");
    f.engine.refresh_session_bundles(f.root).await.unwrap();
    assert_eq!(selected(None).await, ("builtin".into(), 2));
    assert_eq!(selected(Some(LAYER)).await, (LAYER.into(), 1));
    generation.loaded.shutdown().await;
    runtime.shutdown_sources().await;
}
