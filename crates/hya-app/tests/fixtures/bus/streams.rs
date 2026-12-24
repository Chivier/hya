//! `test_bus_client` opens streams to `test_bus_stream` and to a Bun process.
#![allow(clippy::expect_used)]
use super::*;
use crate::app::config::{BusConfigFile, BusRouteAction, BusRouteRuleFile};
use crate::engine::hya_bus::{Access, CallContext, Error, StreamLimits, StreamRequest};

const PROVIDER: &str = "test/bus-stream";
const POINT: &str = "hya.api/stream";
const CONTRACT: &str = "test/text/normalize";
const JS: &str = "test/bus-js";
const JS_POINT: &str = "hya.api/js-stream";
const JS_CONTRACT: &str = "test/js/echo";

fn js_bundle() -> PreparedCatalog {
    process_bundle(&[("stream.js", include_str!("stream.js"))])
}

/// The same provider ID and mount point, served through the shared adapter.
fn adapter_bundle() -> PreparedCatalog {
    process_bundle(&[
        ("adapter.ts", include_str!("adapter.ts")),
        (
            "process.ts",
            include_str!("../../../../../bundle/shared/hya-bus-process/process.ts"),
        ),
    ])
}

/// A Bun process that runs the first of `files`.
fn process_bundle(files: &[(&str, &str)]) -> PreparedCatalog {
    let assets: String = files
        .iter()
        .map(|(path, _)| format!("  - {{ id: {}, path: {path} }}\n", path.replace('.', "-")))
        .collect();
    let manifest = format!(
        r#"kind: Bundle
schema_version: 2
identity: {{ id: test/bus-js, version: 1.0.0, publisher: test }}
namespace: bus-js
runtime:
  kind: js
  mode: process
  command: [bun, '${{BUNDLE_ROOT}}/{}']
assets:
{assets}"#,
        files[0].0
    );
    crate::bundle::prepare::prepare_package(BundleSource::new(
        "test-bus-js",
        [("bundle.yaml", manifest.as_str())]
            .iter()
            .chain(files)
            .map(|(path, text)| SourceFile::new(*path, *text))
            .collect(),
    ))
    .unwrap()
}

struct Streams {
    f: Fixture,
    registry: BundleRegistry,
    refresh: InstalledBundleRefresh,
}

impl Streams {
    async fn new(providers: Vec<PreparedCatalog>) -> Self {
        let f = Fixture::build_with_policy(Vec::new(), false, false, Vec::new(), None, None).await;
        let path = f._dir.path().join("registry.sqlite3");
        let registry = test_registry::connect(path.to_str().unwrap())
            .await
            .unwrap();
        let refresh = InstalledBundleRefresh::new(test_registry::source(path))
            .with_config_file(f._dir.path().join("config.toml"))
            .with_host_runtime(f.host.clone());
        let all = [agent_only_catalog(), prepare("client", "drivers")]
            .into_iter()
            .chain(providers);
        for (revision, catalog) in all.enumerate() {
            install_host_peer(&registry, &catalog, revision as u8 + 1).await;
        }
        assert!(
            refresh
                .refresh_explicit(&f.engine.runtime_registry())
                .await
                .unwrap()
        );
        f.engine.refresh_session_bundles(f.root).await.unwrap();
        let this = Self {
            f,
            registry,
            refresh,
        };
        this.allow(&[
            POINT,
            CONTRACT,
            "hya.api/legacy-stream",
            "hya.api/layered",
            JS_POINT,
            JS_CONTRACT,
        ]);
        this
    }

    fn allow(&self, points: &[&str]) {
        self.route(points, BusRouteAction::Allow);
    }

    fn route(&self, points: &[&str], action: BusRouteAction) {
        self.f.host.bus.policy.apply_config(BusConfigFile {
            mounts: BTreeMap::new(),
            routes: points
                .iter()
                .map(|point| BusRouteRuleFile {
                    caller: "test/bus-client".into(),
                    target: (*point).into(),
                    action,
                })
                .collect(),
        });
    }

    async fn run_until(&self, args: Value, cancel: CancellationToken) -> Result<Value, HostError> {
        let driver = self
            .f
            .engine
            .runtime_registry()
            .native_driver("test/bus-client:normalize")
            .unwrap();
        let request = DriverRequest {
            session: self.f.root,
            agent: None,
            model: None,
            workdir: self.f._dir.path().into(),
            args,
        };
        let report = tokio::time::timeout(Duration::from_secs(20), driver.run(request, cancel))
            .await
            .expect("the stream must not stall")?;
        Ok(serde_json::from_str(&report.stdout).unwrap())
    }

    async fn run(&self, args: Value) -> Value {
        self.run_until(args, CancellationToken::new())
            .await
            .unwrap()
    }

    /// Counters of the native provider, once every stream has ended there.
    async fn settled(&self) -> Value {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let reply = self.run(json!({ "point": POINT, "payload": {} })).await;
                let stats: Value =
                    serde_json::from_str(reply["payload"].as_str().unwrap()).unwrap();
                if stats["opened"] == stats["ended"] {
                    return stats;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the provider's conduits must close")
    }
}

async fn appears(path: &std::path::Path) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("marker");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hya_bus_native_streams_carry_records_both_ways() {
    let s = Streams::new(vec![prepare("stream", "apis, services")]).await;
    // Far more records than a window, first with the default limits.
    for (window, count, size) in [(0, 2000, 10), (16, 500, 0), (16, 200, 40_000)] {
        let echoed = s
            .run(json!({
                "own_contract": true, "metadata": { "mode": "echo" }, "then": "echo",
                "window": window, "count": count, "size": size, "vary": true,
            }))
            .await;
        let want = json!({
            "provider": PROVIDER, "revision": 1, "ordered": true, "pushed": null,
            "received": count, "same": true, "end": STATUS_CLOSED,
        });
        assert_eq!(echoed, want);
    }
    // Both directions fill up before either side reads.
    let full = s
        .run(json!({
            "stream": POINT, "metadata": { "mode": "duplex", "count": 300, "size": 9 },
            "then": "duplex", "window": 16, "count": 300,
        }))
        .await;
    assert_eq!(
        full,
        json!({ "provider": PROVIDER, "revision": 0, "pushed": null, "received": 300 })
    );
    let other = json!({ "namespace": "test/text", "operation": "normalize", "schema": 9 });
    assert_eq!(
        s.run(json!({ "exact": other, "metadata": {} })).await["error"],
        STATUS_FAILED_PRECONDITION
    );
    // The provider closes, so pushing fails too.
    let closed = s
        .run(json!({
            "stream": POINT, "preferred": PROVIDER, "then": "wait",
            "metadata": { "mode": "close", "count": 0 }, "window": 16,
        }))
        .await;
    assert_eq!(
        closed,
        json!({
            "provider": PROVIDER, "revision": 0, "received": 0, "end": STATUS_CLOSED,
            "pushed": STATUS_CLOSED,
        })
    );
    s.settled().await;
    s.f.engine.runtime_registry().shutdown_sources().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hya_bus_streams_open_only_with_an_accepting_provider() {
    let s = Streams::new(vec![
        prepare("stream", "apis, services"),
        prepare("a", "apis, hooks"),
    ])
    .await;
    // Both bundles offer the contract at the same rank.
    let error = async |args: Value| {
        let mut args = args;
        args.as_object_mut()
            .unwrap()
            .entry("metadata")
            .or_insert_with(|| json!({ "mode": "echo" }));
        s.run(args).await["error"].clone()
    };
    assert_eq!(
        error(json!({ "own_contract": true })).await,
        STATUS_FAILED_PRECONDITION
    );
    for (provider, code) in [
        (PROVIDER, Value::Null),
        ("test/bus-a", json!(STATUS_UNIMPLEMENTED)),
    ] {
        let args = json!({ "own_contract": true, "preferred": provider });
        assert_eq!(error(args).await, code, "{provider}");
    }
    for (metadata, code) in [
        (json!({ "mode": "refuse" }), STATUS_FAILED_PRECONDITION),
        (json!({ "mode": "wrong" }), STATUS_DATA_LOSS),
    ] {
        let args = json!({ "stream": POINT, "metadata": metadata });
        assert_eq!(error(args).await, code);
    }
    for point in ["hya.api/legacy-stream", "hya.api/layered"] {
        assert_eq!(
            error(json!({ "stream": point })).await,
            STATUS_UNIMPLEMENTED,
            "{point}"
        );
    }
    assert_eq!(
        error(json!({ "stream": "hya.api/nobody" })).await,
        STATUS_NOT_FOUND
    );

    // The provider answers only when it is cancelled.
    let cancel = CancellationToken::new();
    let hang = json!({ "stream": POINT, "metadata": { "mode": "hang" } });
    let (result, ()) = tokio::join!(s.run_until(hang, cancel.clone()), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel.cancel();
    });
    assert_eq!(result.unwrap()["error"], STATUS_CANCELLED);

    s.allow(&[POINT]);
    assert_eq!(error(json!({ "stream": POINT })).await, Value::Null);
    s.allow(&["hya.api/other"]);
    assert_eq!(
        error(json!({ "stream": POINT })).await,
        STATUS_PERMISSION_DENIED
    );
    s.allow(&[POINT]);
    // Refused and abandoned streams have closed their conduits too.
    assert_eq!(s.settled().await["opened"], 5);
    s.f.engine.runtime_registry().shutdown_sources().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hya_bus_discover_only_route_blocks_calls_and_streams() {
    let s = Streams::new(vec![
        prepare("stream", "apis, services"),
        prepare("a", "apis, hooks"),
    ])
    .await;
    let targets = [
        json!({ "own_contract": true, "preferred": PROVIDER, "metadata": { "mode": "echo" } }),
        json!({ "text": "x", "provider": "test/bus-a", "exact_v1": true }),
        // This one discovers the provider first.
        json!({ "text": "x", "provider": "test/bus-a" }),
    ];
    s.route(&["test/text/*"], BusRouteAction::DiscoverOnly);
    for args in &targets {
        let reply = s.run(args.clone()).await;
        assert_eq!(reply["error"], STATUS_PERMISSION_DENIED, "{args}: {reply}");
    }
    s.route(&["test/text/*"], BusRouteAction::Deny);
    for args in &targets {
        let reply = s.run(args.clone()).await;
        assert_eq!(reply["error"], STATUS_NOT_FOUND, "{args}: {reply}");
    }
    s.route(&["test/text/*"], BusRouteAction::Allow);
    for args in &targets {
        let reply = s.run(args.clone()).await;
        assert_eq!(reply["error"], Value::Null, "{args}: {reply}");
    }
    // By mount point, which only one bundle may serve here.
    s.registry.uninstall("test/bus-a").await.unwrap();
    let runtime = s.f.engine.runtime_registry();
    assert!(s.refresh.refresh_explicit(&runtime).await.unwrap());
    s.f.engine.refresh_session_bundles(s.f.root).await.unwrap();
    let point = json!({ "stream": CONTRACT, "metadata": { "mode": "echo" } });
    for (action, code) in [
        (BusRouteAction::Allow, Value::Null),
        (
            BusRouteAction::DiscoverOnly,
            json!(STATUS_PERMISSION_DENIED),
        ),
    ] {
        s.route(&["test/text/*"], action);
        assert_eq!(s.run(point.clone()).await["error"], code, "{action:?}");
    }
    s.f.engine.runtime_registry().shutdown_sources().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hya_bus_streams_end_with_the_call_or_either_generation() {
    let s = Streams::new(vec![prepare("stream", "apis, services")]).await;
    let hold = |opened: Option<&std::path::Path>| {
        json!({
            "stream": POINT, "metadata": { "mode": "hold" }, "count": 3,
            "then": opened.map(|_| "wait"), "opened": opened,
        })
    };
    // The call returns without closing anything.
    assert_eq!(s.run(hold(None)).await["pushed"], Value::Null);
    assert_eq!(s.settled().await["opened"], 1);

    let marker = s.f._dir.path().join("cancelled");
    let cancel = CancellationToken::new();
    let (result, ()) = tokio::join!(s.run_until(hold(Some(&marker)), cancel.clone()), async {
        appears(&marker).await;
        cancel.cancel();
    });
    assert_eq!(result.unwrap()["end"], STATUS_CLOSED);
    assert_eq!(s.settled().await["opened"], 2);

    // Retiring the provider ends the stream at once and waits for nothing.
    let marker = s.f._dir.path().join("retired");
    let (result, ()) = tokio::join!(s.run(hold(Some(&marker))), async {
        appears(&marker).await;
        s.registry.uninstall(PROVIDER).await.unwrap();
        let retire = async {
            let runtime = s.f.engine.runtime_registry();
            s.refresh.refresh_explicit(&runtime).await.unwrap()
        };
        assert!(
            tokio::time::timeout(Duration::from_secs(8), retire)
                .await
                .expect("an open stream must not delay retirement")
        );
    });
    assert_eq!(result["end"], STATUS_CLOSED);
    assert_eq!(result["pushed"], STATUS_CLOSED);
    s.f.engine.runtime_registry().shutdown_sources().await;
}

/// The endpoint itself bounds the handshake, and dropping an accepted peer
/// closes the provider's conduits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hya_bus_stream_acceptance_ends_at_the_deadline() {
    let catalog = prepare("stream", "apis, services");
    let s = Streams::new(vec![prepare("stream", "apis, services")]).await;
    let bundle = &catalog.bundles()[0];
    let file = s.refresh.config_file().to_path_buf();
    let resolver = BundleConfigResolver::new(file, BTreeMap::new());
    let config = BundleRuntimeConfig::capture(bundle, None, resolver.location(PROVIDER).unwrap());
    let key = (
        PROVIDER.to_owned(),
        fingerprint(bundle, &config, false).unwrap(),
        false,
    );
    let native = s.refresh.source_cache().get(&key).unwrap().native.unwrap();
    let streams = bus::offers(&native, &s.f.host).unwrap().streams;
    assert_eq!(streams.len(), 2, "revision 1 cannot open streams");
    let stream = streams.iter().find(|h| h.point == POINT).unwrap();
    let open = async |mode: &str, deadline_mono_ns: u64| {
        let cancel = CancellationToken::new();
        let mut ctx = CallContext::new(s.f.root, "test/bus-client", 1, deadline_mono_ns, cancel);
        ctx.access = Access::Point;
        ctx.mount_point = Some(POINT.into());
        let request = StreamRequest {
            stream_id: 1,
            limits: StreamLimits {
                delivery_class: DELIVERY_LOSSLESS_ORDERED,
                session_bytes: 1024,
                total_bytes: 2048,
                session_records: 4,
                total_records: 8,
            },
            metadata: json!({ "mode": mode }).to_string().into_bytes(),
        };
        stream.endpoint.open_stream(ctx, None, request).await.err()
    };
    let start = std::time::Instant::now();
    let deadline = monotonic_ns() + 200_000_000;
    assert_eq!(open("hang", deadline).await, Some(Error::Deadline));
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(open("hold", 1).await, Some(Error::Deadline));
    assert_eq!(open("hold", 0).await, None);
    assert_eq!(s.settled().await["opened"], 2);
    s.f.engine.runtime_registry().shutdown_sources().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hya_bus_native_streams_reach_a_process() {
    let s = Streams::new(vec![js_bundle()]).await;
    let dir = s.f._dir.path();
    let contract = json!({ "namespace": "test/js", "operation": "echo", "schema": 3 });
    // The caller reads one session of its choice, larger than both windows.
    let marker = dir.join("echo");
    let echoed = s
        .run(json!({
            "exact": contract, "then": "echo", "count": 500, "size": 100,
            "session": 9, "read": 9, "window": 16,
            "metadata": { "marker": marker },
        }))
        .await;
    assert_eq!(
        echoed,
        json!({
            "provider": JS, "revision": 1, "ordered": true, "pushed": null,
            "received": 500, "same": true, "end": STATUS_CLOSED,
        })
    );
    let end = async |marker: &std::path::Path| {
        appears(marker).await;
        serde_json::from_slice::<Value>(&std::fs::read(marker).unwrap()).unwrap()
    };
    let closed = end(&marker).await;
    assert_eq!((&closed["code"], &closed["seen"]), (&json!(0), &json!(500)));

    // The child sends more than a window and closes, normally or not.
    for code in [0, -32603] {
        let pushed = s
            .run(json!({
                "stream": JS_POINT, "then": "wait", "read": 7,
                "metadata": { "push": 150, "code": code },
            }))
            .await;
        assert_eq!(
            pushed,
            json!({
                "provider": JS, "revision": 0, "received": 150, "end": STATUS_CLOSED,
                "pushed": STATUS_CLOSED,
            })
        );
    }
    for (metadata, code) in [
        (json!({ "mode": "refuse" }), STATUS_FAILED_PRECONDITION),
        (json!({ "mode": "missing" }), STATUS_UNIMPLEMENTED),
    ] {
        let reply = s
            .run(json!({ "stream": JS_POINT, "metadata": metadata }))
            .await;
        assert_eq!(reply["error"], code);
    }
    // The call ends while the child's window is full.
    let marker = dir.join("sink");
    let left = s
        .run(json!({
            "stream": JS_POINT, "count": 20,
            "metadata": { "mode": "sink", "marker": marker },
        }))
        .await;
    assert_eq!(left["pushed"], Value::Null);
    let closed = end(&marker).await;
    assert_eq!(closed["reason"], "the caller's call ended");
    assert!(closed["seen"].as_u64().unwrap() <= 4);
    // A record that no frame can describe fails the stream on both sides.
    let marker = dir.join("kind");
    let vary = s
        .run(json!({
            "stream": JS_POINT, "then": "echo", "count": 5, "vary": true,
            "metadata": { "marker": marker },
        }))
        .await;
    assert_eq!(vary["received"], 0, "{vary}");
    assert_eq!(end(&marker).await["code"], -32603);

    // Removing the bundle stops its process and the stream.
    let marker = dir.join("retired");
    let (result, ()) = tokio::join!(
        s.run(json!({
            "stream": JS_POINT, "then": "wait", "opened": marker, "metadata": { "mode": "sink" },
        })),
        async {
            appears(&marker).await;
            s.registry.uninstall(JS).await.unwrap();
            let runtime = s.f.engine.runtime_registry();
            assert!(s.refresh.refresh_explicit(&runtime).await.unwrap());
            s.f.engine.refresh_session_bundles(s.f.root).await.unwrap();
        }
    );
    assert_eq!(result["end"], STATUS_CLOSED);
    s.f.engine.runtime_registry().shutdown_sources().await;
}

/// The shared JS adapter against the real bridge, with one child throughout.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hya_bus_native_streams_reach_the_shared_process_adapter() {
    let s = Streams::new(vec![adapter_bundle()]).await;
    let dir = s.f._dir.path();
    let pids = std::cell::RefCell::new(std::collections::BTreeSet::new());
    // Run one stream, then read what its handler saw until it returned.
    let run = async |name: &str, mut args: Value| {
        let marker = dir.join(name);
        args["stream"] = json!(JS_POINT);
        args["metadata"]["marker"] = json!(marker);
        let reply = s.run(args).await;
        appears(&marker).await;
        let mut seen: Value = serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
        let pid = seen.as_object_mut().unwrap().remove("pid").unwrap();
        pids.borrow_mut().insert(pid.to_string());
        assert_eq!(pids.borrow().len(), 1, "{name}: the child restarted");
        (reply, seen)
    };
    for mode in ["refuse", "reject"] {
        let args = json!({ "stream": JS_POINT, "metadata": { "mode": mode } });
        assert_eq!(s.run(args).await["error"], STATUS_FAILED_PRECONDITION);
    }
    let all =
        |seen: u64, sent: u64| json!({ "seen": seen, "sent": sent, "closed": true, "error": null });

    // Far past the window of either side, at once in both directions.
    let echo = json!({
        "then": "echo", "count": 500, "size": 100, "session": 9, "read": 9, "window": 16,
        "metadata": {},
    });
    let (reply, seen) = run("echo", echo).await;
    assert_eq!(
        reply,
        json!({
            "provider": JS, "revision": 0, "ordered": true, "pushed": null,
            "received": 500, "same": true, "end": STATUS_CLOSED,
        })
    );
    assert_eq!(seen, all(500, 0));

    // The handler answers only after the end of its input, even an empty one.
    for count in [0, 200] {
        let collect = json!({
            "then": "finish", "count": count, "size": 7, "metadata": { "mode": "collect" },
        });
        let (reply, seen) = run(&format!("collect-{count}"), collect).await;
        assert_eq!(
            reply,
            json!({
                "provider": JS, "revision": 0, "pushed": null,
                "received": count, "bytes": count * 7, "end": STATUS_CLOSED,
            })
        );
        assert_eq!(seen, all(count, 0));
    }

    // The handler ends its own direction first and still reads every record.
    let half = json!({
        "then": "answer", "count": 200, "metadata": { "mode": "half", "push": 150 },
    });
    let (reply, seen) = run("half", half).await;
    assert_eq!(
        reply,
        json!({
            "provider": JS, "revision": 0, "received": 150, "end": STATUS_CLOSED, "pushed": null,
        })
    );
    assert_eq!(seen, all(200, 150));

    // The handler closes both directions, normally or not.
    for code in [0, -32000] {
        let close = json!({
            "then": "wait", "metadata": { "mode": "close", "push": 150, "code": code },
        });
        let (reply, seen) = run(&format!("close{code}"), close).await;
        assert_eq!(
            reply,
            json!({
                "provider": JS, "revision": 0, "received": 150, "end": STATUS_CLOSED,
                "pushed": STATUS_CLOSED,
            })
        );
        assert_eq!(seen, all(0, 150));
    }
    // So does the caller, by returning with its stream open.
    let (reply, seen) = run("left", json!({ "metadata": {} })).await;
    assert_eq!(reply["pushed"], Value::Null, "{reply}");
    assert_eq!(seen, all(0, 0));
    s.f.engine.runtime_registry().shutdown_sources().await;
}

/// A writer may close right after its last accepted record.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hya_bus_streams_deliver_what_was_accepted_before_a_close() {
    let s = Streams::new(vec![prepare("stream", "apis, services"), js_bundle()]).await;
    let dir = s.f._dir.path();
    // The provider closes, with more records than both windows hold.
    let burst = s
        .run(json!({
            "stream": POINT, "then": "wait", "window": 16,
            "metadata": { "mode": "burst", "count": 300, "size": 9 },
        }))
        .await;
    assert_eq!(
        (&burst["received"], &burst["end"]),
        (&json!(300), &json!(STATUS_CLOSED))
    );
    // The caller closes, and the provider answers what it still receives.
    let finish = async |target: &str, count: u64, metadata: Value| {
        s.run(json!({
            "stream": target, "then": "finish", "window": 16,
            "count": count, "size": 7, "metadata": metadata,
        }))
        .await
    };
    let whole = |provider: &str, count: u64| {
        json!({
            "provider": provider, "revision": 0, "pushed": null,
            "received": count, "bytes": count * 7, "end": STATUS_CLOSED,
        })
    };
    let before = s.settled().await["received"].as_u64().unwrap();
    let echo = json!({ "mode": "echo" });
    assert_eq!(finish(POINT, 40, echo).await, whole(PROVIDER, 40));
    let received = s.settled().await["received"].as_u64().unwrap() - before;
    assert_eq!(received, 40);
    // The child answers each record only after the caller has closed, and then
    // only once its input has ended.
    for late in [json!({ "delay": 200 }), json!({ "mode": "collect" })] {
        assert_eq!(finish(JS_POINT, 20, late).await, whole(JS, 20));
    }
    assert_eq!(
        finish(JS_POINT, 0, json!({ "mode": "collect" })).await,
        whole(JS, 0)
    );

    // Closing both directions keeps the accepted records too.
    let marker = dir.join("left");
    let left = s
        .run(json!({
            "stream": JS_POINT, "then": "leave", "count": 200, "metadata": { "marker": marker },
        }))
        .await;
    assert_eq!(left["pushed"], Value::Null, "{left}");
    let closed: Value = serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
    assert_eq!((&closed["code"], &closed["seen"]), (&json!(0), &json!(200)));
    s.f.engine.runtime_registry().shutdown_sources().await;
}

/// The caller returns right after its close, with records still in transit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hya_bus_streams_drain_after_the_callers_call_has_ended() {
    let s = Streams::new(vec![prepare("stream", "apis, services"), js_bundle()]).await;
    let dir = s.f._dir.path();
    let release = dir.join("release");
    // Both conduits hold records, and the provider has read none of them.
    let upload = async |release: &std::path::Path| {
        let upload = json!({
            "stream": POINT, "then": "upload", "window": 16, "count": 30,
            "metadata": { "mode": "late", "release": release },
        });
        assert_eq!(s.run(upload).await["pushed"], Value::Null);
        // The drain lasts longer than this, but the session is free.
        let idle = s.f.engine.wait_service_work_idle(s.f.root);
        tokio::time::timeout(Duration::from_secs(1), idle)
            .await
            .expect("a drain must not keep the session busy")
            .unwrap();
        let runs = crate::app::runs::RunRegistry::default();
        assert!(runs.for_engine(&s.f.engine).start_run(s.f.root).is_some());
    };
    upload(&release).await;
    std::fs::write(&release, "").unwrap();
    assert_eq!(s.settled().await["received"], 30);

    // Cancelling the session's work still ends the drain at once.
    let release = dir.join("cancelled");
    upload(&release).await;
    s.f.engine.cancel_service_work(s.f.root).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    std::fs::write(&release, "").unwrap();
    assert_eq!(s.settled().await["received"], 30);

    // The provider replies to every record, and nobody reads the replies. They
    // fill both windows before it has read the whole upload.
    let echo = |then: &str, marker: &std::path::Path| {
        json!({
            "stream": POINT, "then": then, "window": 16, "count": 60,
            "metadata": { "mode": "echo", "marker": marker },
        })
    };
    let marker = dir.join("closed");
    assert_eq!(s.run(echo("upload", &marker)).await["pushed"], Value::Null);
    assert_eq!(s.settled().await["received"], 90);
    // Here the call goes on after the caller has closed both directions.
    let (left, ()) = tokio::join!(s.run(echo("leave", &marker)), async {
        while s.settled().await["received"] != 150 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        std::fs::write(&marker, "").unwrap();
    });
    assert_eq!(left["pushed"], Value::Null);

    let marker = async |name: &str, args: Value| {
        let marker = dir.join(name);
        let mut args = args;
        args["stream"] = json!(JS_POINT);
        args["metadata"]["marker"] = json!(marker);
        let reply = s.run(args.clone()).await;
        appears(&marker).await;
        let closed: Value = serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
        assert_eq!(closed["code"], 0, "{closed}");
        assert_eq!(closed["end"], args["count"].as_u64().unwrap() + 1);
        (reply, closed["seen"].clone())
    };
    let upload = json!({ "then": "upload", "count": 200, "metadata": {} });
    let (reply, seen) = marker("uploaded", upload).await;
    assert_eq!((&reply["pushed"], seen), (&Value::Null, json!(200)));
    // The record with the highest number overtakes those of the other session.
    let upload = json!({ "then": "upload", "count": 6, "last_session": 2, "metadata": {} });
    let (reply, seen) = marker("sessions", upload).await;
    assert_eq!((&reply["pushed"], seen), (&Value::Null, json!(6)));

    // The child ends its own direction first, and still gets every record.
    let answer = json!({
        "then": "answer", "count": 30, "metadata": { "mode": "half", "push": 10 },
    });
    let (reply, seen) = marker("answered", answer).await;
    assert_eq!(
        reply,
        json!({
            "provider": JS, "revision": 0, "received": 10, "end": STATUS_CLOSED, "pushed": null,
        })
    );
    assert_eq!(seen, 30);
    s.f.engine.runtime_registry().shutdown_sources().await;
}

/// One child serves every stream here, and must survive all of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hya_bus_process_streams_fail_alone_on_an_oversized_record() {
    let s = Streams::new(vec![js_bundle()]).await;
    let marker = s.f._dir.path().join("held");
    let hold = s.run(json!({
        "stream": JS_POINT, "then": "wait", "opened": marker, "metadata": { "mode": "sink" },
    }));
    let (held, ()) = tokio::join!(hold, async {
        appears(&marker).await;
        // The largest record that the default limits advertise.
        let size = (1 << 20) - size_of::<ConduitRecordHeader>();
        let echoed = s
            .run(json!({
                "stream": JS_POINT, "then": "finish", "count": 2, "size": size, "metadata": {},
            }))
            .await;
        assert_eq!(
            echoed,
            json!({
                "provider": JS, "revision": 0, "pushed": null,
                "received": 2, "bytes": 2 * size, "end": STATUS_CLOSED,
            })
        );
        // The child sends more, by a little or beyond any line limit.
        for bytes in [size + 1, 2 << 20, 17 << 20] {
            let pushed = s
                .run(json!({
                    "stream": JS_POINT, "then": "wait",
                    "metadata": { "push": 1, "bytes": bytes },
                }))
                .await;
            assert_eq!(
                (&pushed["received"], &pushed["end"]),
                (&json!(0), &json!(STATUS_CLOSED)),
                "{bytes}: {pushed}"
            );
        }
        // So does the caller, whose conduit admits it.
        let sent_marker = s.f._dir.path().join("sent");
        let sent = s
            .run(json!({
                "stream": JS_POINT, "then": "finish", "session_bytes": 16 << 20,
                "count": 1, "size": 13 << 20, "metadata": { "marker": sent_marker },
            }))
            .await;
        assert_eq!(
            (&sent["received"], &sent["end"]),
            (&json!(0), &json!(STATUS_CLOSED)),
            "{sent}"
        );
        // The child's window holds no more bytes than the stream may.
        appears(&sent_marker).await;
        let end: Value = serde_json::from_slice(&std::fs::read(&sent_marker).unwrap()).unwrap();
        assert_eq!(end["granted"], 2, "{end}");
        s.run(json!({ "stream": JS_POINT, "metadata": { "release": true } }))
            .await;
    });
    assert_eq!(held["received"], 1, "the connection must survive: {held}");
    s.f.engine.runtime_registry().shutdown_sources().await;
}
